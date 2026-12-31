//! SQLite implementation of [`GitStore`] (`RB-04`, `RB-04b`).
//!
//! Operates directly against the canonical repository SQLite tables
//! (`reference`, `reflog`, `object_index`, `object_obliteration`, `notes`,
//! `revision_ordinal`, `revision_ordinal_meta`, and `agent_bridge_publication`)
//! inside single `BEGIN IMMEDIATE` write transactions (`begin_write_transaction`).

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use git_internal::hash::{HashKind, ObjectHash};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectOptions, ConnectionTrait, Database,
    DatabaseConnection, EntityTrait, ModelTrait, QueryFilter, QueryOrder, QuerySelect, Statement,
    Value,
};

use crate::{
    internal::{
        config::ConfigKv,
        db::{
            DatabaseRole, begin_write_transaction,
            schema::{create_database_for_role, establish_connection_for_role},
            sqlite_pool_options, sqlite_schema_contains,
        },
        metadata::{MetadataKv, MetadataScope},
        model::{
            reference::{self, ConfigKind},
            reflog,
        },
    },
    storage::{
        backend::StorageBackendKind,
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
            is_valid_bridge_operation_id, missing_local_head_detail,
            obliteration_fenced_read_error, obliteration_fenced_write_error,
            remote_head_symbolic_display_target, remote_head_symbolic_stored_target,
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
        sqlite::map_sqlite_db_err,
    },
};

const CREATE_BRIDGE_PUBLICATION_SQL: &str = "\
CREATE TABLE IF NOT EXISTS agent_bridge_publication ( \
    operation_id TEXT PRIMARY KEY, \
    commit_oid TEXT NOT NULL, \
    phase TEXT NOT NULL DEFAULT 'published' \
)";

/// SQLite-backed implementation of [`GitStore`].
#[derive(Clone)]
pub struct SqliteGitStore {
    conn: DatabaseConnection,
    #[cfg(all(test, feature = "test-bridge-hooks"))]
    isolated: bool,
    read_only: bool,
}

impl std::fmt::Debug for SqliteGitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteGitStore")
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

fn map_sqlite_config_kv_err(context: &'static str, err: anyhow::Error) -> StorageBackendError {
    let msg = format!("{err:#}");
    if msg.contains("database is locked")
        || msg.contains("database table is locked")
        || msg.contains("SQLITE_BUSY")
    {
        return StorageBackendError::WriteLockBusy {
            role: DatabaseRole::Repository,
            waited_ms: 0,
        };
    }
    StorageBackendError::BackendInternal {
        detail: format!(
            "sqlite {} operation failed ({context})",
            DatabaseRole::Repository
        ),
    }
}

async fn ensure_bridge_publication_table(conn: &DatabaseConnection) -> StorageResult<()> {
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        CREATE_BRIDGE_PUBLICATION_SQL.to_string(),
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "create agent_bridge_publication table",
            err,
        )
    })?;
    let col_row = conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM pragma_table_info('agent_bridge_publication') WHERE name = 'phase'"
                .to_string(),
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "inspect agent_bridge_publication columns",
                err,
            )
        })?;
    let count: i64 = col_row
        .ok_or_else(|| StorageBackendError::BackendInternal {
            detail: "failed to inspect agent_bridge_publication phase column".to_string(),
        })?
        .try_get_by_index(0)
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode agent_bridge_publication column count",
                err,
            )
        })?;
    if count == 0 {
        conn.execute_raw(Statement::from_string(
            backend,
            "ALTER TABLE agent_bridge_publication ADD COLUMN phase TEXT NOT NULL DEFAULT 'published'"
                .to_string(),
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "add phase column to agent_bridge_publication",
                err,
            )
        })?;
    }
    Ok(())
}

impl SqliteGitStore {
    /// Create a brand-new repository SQLite database at `path` and initialize
    /// all repository schema tables (including `agent_bridge_publication`).
    pub async fn create(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path_str =
            path.as_ref()
                .to_str()
                .ok_or_else(|| StorageBackendError::BackendInternal {
                    detail: "sqlite repository database path must be valid UTF-8".to_string(),
                })?;
        let conn = create_database_for_role(path_str, DatabaseRole::Repository)
            .await
            .map_err(|err| StorageBackendError::io("create sqlite git store", err))?;
        ensure_bridge_publication_table(&conn).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                path.as_ref(),
                std::fs::Permissions::from_mode(
                    crate::storage::config_store::REPOSITORY_CONFIG_FILE_MODE,
                ),
            )
            .map_err(|err| StorageBackendError::io("chmod sqlite git store to 0600", err))?;
        }
        Ok(Self {
            conn,
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            isolated: false,
            read_only: false,
        })
    }

    /// Open an existing writable repository SQLite database at `path`.
    pub async fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path_str =
            path.as_ref()
                .to_str()
                .ok_or_else(|| StorageBackendError::BackendInternal {
                    detail: "sqlite repository database path must be valid UTF-8".to_string(),
                })?;
        let conn = establish_connection_for_role(path_str, DatabaseRole::Repository)
            .await
            .map_err(|err| StorageBackendError::io("open sqlite git store", err))?;
        ensure_bridge_publication_table(&conn).await?;
        Ok(Self {
            conn,
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            isolated: false,
            read_only: false,
        })
    }

    /// Open an existing repository SQLite database strictly read-only without
    /// creating files or running DDL migrations.
    pub async fn open_read_only(path: impl AsRef<Path>) -> StorageResult<Self> {
        crate::utils::util::check_protected_repository_path(path.as_ref())
            .map_err(|err| StorageBackendError::io("open sqlite Git store read-only", err))?;
        let filename = std::path::absolute(path.as_ref())
            .map_err(|err| StorageBackendError::io("resolve sqlite git read-only path", err))?;
        if filename.to_str().is_none() {
            return Err(StorageBackendError::BackendInternal {
                detail: "sqlite repository database path must be valid UTF-8".to_string(),
            });
        }
        let mut options = ConnectOptions::new("sqlite://storage-git-readonly");
        options.max_connections(1);
        options.sqlx_logging(false);
        options.map_sqlx_sqlite_pool_opts(sqlite_pool_options);
        options.map_sqlx_sqlite_opts(move |opts| {
            opts.filename(&filename)
                .read_only(true)
                .create_if_missing(false)
                .busy_timeout(Duration::from_secs(30))
        });
        let conn = Database::connect(options).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "open sqlite git store read-only",
                err,
            )
        })?;
        Ok(Self {
            conn,
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            isolated: false,
            read_only: true,
        })
    }

    /// Wrap an already-opened repository [`DatabaseConnection`].
    pub fn from_connection(conn: DatabaseConnection, read_only: bool) -> Self {
        Self {
            conn,
            read_only,
            #[cfg(all(test, feature = "test-bridge-hooks"))]
            isolated: false,
        }
    }

    fn ensure_writable(&self) -> StorageResult<()> {
        if self.read_only {
            return Err(StorageBackendError::BackendInternal {
                detail: "cannot mutate a read-only git store".to_string(),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_ref_cas_inner(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        expected_ref_gen: Option<u64>,
        new_target: Option<&RefTarget>,
        delete_reflogs: Option<(&str, Option<&str>, &[i64])>,
        reflogs: &[ReflogWrite],
        publication: Option<&BridgePublicationRecord>,
    ) -> StorageResult<(RefCasOutcome, Vec<i64>, Option<u64>)> {
        self.ensure_writable()?;
        if expected_ref_gen.is_some() {
            return Err(StorageBackendError::UnsupportedBackend {
                requested: "sqlite".to_string(),
                detail: "per-ref expected_ref_gen CAS is not supported on SQLite because SQLite reference writers update rows in place; use a single SQLite write transaction instead".to_string(),
            });
        }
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
            ensure_bridge_publication_table(&self.conn).await?;
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin git ref cas transaction",
                err,
            )
        })?;

        let (outcome, written_reflog_ids) = Self::apply_ref_cas_in_txn(
            &txn,
            key,
            expected,
            new_target,
            delete_reflogs,
            reflogs,
            publication,
        )
        .await?;
        if matches!(outcome, RefCasOutcome::CasConflict { .. }) {
            drop(txn);
            return Ok((outcome, Vec::new(), None));
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit git ref cas transaction",
                err,
            )
        })?;

        Ok((outcome, written_reflog_ids, None))
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_ref_cas_in_txn<C: ConnectionTrait>(
        txn: &C,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        delete_reflogs: Option<(&str, Option<&str>, &[i64])>,
        reflogs: &[ReflogWrite],
        publication: Option<&BridgePublicationRecord>,
    ) -> StorageResult<(RefCasOutcome, Vec<i64>)> {
        let existing_model = find_ref_model_in_conn(txn, key).await?;
        let actual_target = match &existing_model {
            Some(model) => Some(decode_target_from_model(key, model)?),
            None => None,
        };

        if actual_target.as_ref() != expected {
            return Ok((
                RefCasOutcome::CasConflict {
                    actual: actual_target,
                },
                Vec::new(),
            ));
        }

        // Resolve symbolic `HEAD` when binding a bridge publication so switching
        // `Symbolic(branch -> X)` to `Direct(X)` cannot publish a record without
        // actually moving `HEAD` to a new commit OID.
        if let (Some(pub_rec), Some(RefTarget::Symbolic(sym_branch))) =
            (publication, &actual_target)
        {
            let branch_key = RefKey::LocalBranch {
                name: sym_branch.clone(),
            };
            if let Some(branch_model) = find_ref_model_in_conn(txn, &branch_key).await?
                && let RefTarget::Direct(resolved_oid) =
                    decode_target_from_model(&branch_key, &branch_model)?
                && resolved_oid == pub_rec.commit_oid
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: "bridge publication requires HEAD to move to a new commit OID"
                        .to_string(),
                });
            }
        }

        // When updating a `LocalBranch`, verify any accompanying `"HEAD"` reflog
        // entries belong to a worktree whose `LocalHead` points symbolically to
        // this branch, and when binding a bridge publication verify the branch
        // is actually the live symbolic target of a worktree's `LocalHead`.
        if let RefKey::LocalBranch { name: branch_name } = key {
            for entry in reflogs {
                if entry.ref_name == REFLOG_HEAD_REF_NAME {
                    let head_key = RefKey::LocalHead {
                        worktree_id: entry.worktree_id.clone(),
                    };
                    let head_model = find_ref_model_in_conn(txn, &head_key).await?;
                    let head_target = match &head_model {
                        Some(m) => Some(decode_target_from_model(&head_key, m)?),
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
                let symbolic_holders = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(ConfigKind::Head))
                    .filter(reference::Column::Remote.is_null())
                    .filter(reference::Column::Name.eq(branch_name.as_str()))
                    .all(txn)
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "verify symbolic HEAD for bridge publication",
                            err,
                        )
                    })?;
                if symbolic_holders.is_empty() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "bridge publication requires the updated LocalBranch to be checked out by HEAD"
                            .to_string(),
                    });
                }
            }
        }

        // Enforce worktree symbolic HEAD exclusivity consistently with SQLite's
        // `idx_name_kind` and `RedbGitStore`: no two worktrees may hold symbolic
        // `HEAD` pointing to the same branch simultaneously.
        if let (
            RefKey::LocalHead {
                worktree_id: target_wt,
            },
            Some(RefTarget::Symbolic(branch_name)),
        ) = (key, new_target)
        {
            let conflicting = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Head))
                .filter(reference::Column::Remote.is_null())
                .filter(reference::Column::Name.eq(branch_name.as_str()))
                .all(txn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "check duplicate symbolic HEAD across worktrees",
                        err,
                    )
                })?;
            if conflicting
                .iter()
                .any(|row| row.worktree_id.as_deref() != target_wt.as_deref())
            {
                return Err(StorageBackendError::BackendInternal {
                    detail: "branch is already checked out as symbolic HEAD in another worktree"
                        .to_string(),
                });
            }
        }

        // Enforce D/F namespace exclusivity for `refs/tags/*` inside the same
        // SQLite write transaction so `refs/tags/foo` and `refs/tags/foo/bar`
        // can never coexist.
        if let (RefKey::Tag { name: tag_name }, Some(_)) = (key, new_target) {
            let full_tag = if tag_name.starts_with("refs/tags/") {
                tag_name.clone()
            } else {
                format!("refs/tags/{tag_name}")
            };
            let tag_rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Tag))
                .all(txn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "list tags for D/F conflict check",
                        err,
                    )
                })?;
            let existing_tags: Vec<String> = tag_rows
                .into_iter()
                .filter_map(|row| row.name)
                .map(|n| {
                    if n.starts_with("refs/tags/") {
                        n
                    } else {
                        format!("refs/tags/{n}")
                    }
                })
                .collect();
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

        // Apply ref mutation. Replace existing rows via delete+insert inside the
        // same write transaction when the target actually changes so SQLite's
        // AUTOINCREMENT `reference.id` monotonically advances for ABA safety.
        let ref_changed = actual_target.as_ref() != new_target;
        if ref_changed {
            match (existing_model, new_target) {
                (Some(model), Some(target)) => {
                    let (name_col, commit_col) = encode_columns_for_update(key, target);
                    let mut active: reference::ActiveModel = model.into();
                    active.name = Set(name_col);
                    active.commit = Set(commit_col);
                    active.update(txn).await.map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "update reference row", err)
                    })?;
                }
                (None, Some(target)) => {
                    let active = build_insert_model(key, target);
                    active.insert(txn).await.map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "insert reference row", err)
                    })?;
                }
                (Some(model), None) => {
                    model.delete(txn).await.map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "delete reference row", err)
                    })?;
                }
                (None, None) => {}
            }
        }

        // Delete specific reflog entries atomically inside the same transaction.
        if let Some((del_ref_name, del_wt, del_ids)) = delete_reflogs
            && !del_ids.is_empty()
        {
            let mut del = reflog::Entity::delete_many()
                .filter(reflog::Column::RefName.eq(del_ref_name))
                .filter(reflog::Column::Id.is_in(del_ids.iter().copied()));
            del = match del_wt {
                Some(wt) => del.filter(reflog::Column::WorktreeId.eq(wt)),
                None => del.filter(reflog::Column::WorktreeId.is_null()),
            };
            del.exec(txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "delete reflog rows in cas", err)
            })?;
        }

        // Append reflog entries atomically in the same transaction.
        let mut written_reflog_ids = Vec::with_capacity(reflogs.len());
        for entry in reflogs {
            let active = reflog::ActiveModel {
                ref_name: Set(entry.ref_name.clone()),
                old_oid: Set(entry.old_oid.clone()),
                new_oid: Set(entry.new_oid.clone()),
                timestamp: Set(entry.timestamp),
                committer_name: Set(entry.committer_name.clone()),
                committer_email: Set(entry.committer_email.clone()),
                action: Set(entry.action.clone()),
                message: Set(entry.message.clone()),
                worktree_id: Set(entry.worktree_id.clone()),
                ..Default::default()
            };
            let inserted = active.insert(txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "insert reflog row", err)
            })?;
            written_reflog_ids.push(inserted.id);
        }

        // Bind `agent_bridge_publication` atomically in the same transaction.
        if let Some(pub_rec) = publication {
            let backend = txn.get_database_backend();
            let existing_pub = query_bridge_publication_in_conn(txn, &pub_rec.operation_id).await?;
            match existing_pub {
                Some(prev) if prev.commit_oid == pub_rec.commit_oid => {
                    txn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "UPDATE agent_bridge_publication SET phase = ? WHERE operation_id = ? AND commit_oid = ?",
                        [
                            pub_rec.phase.as_str().into(),
                            pub_rec.operation_id.clone().into(),
                            pub_rec.commit_oid.clone().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "update agent_bridge_publication row",
                            err,
                        )
                    })?;
                }
                Some(_) => {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "bridge operation is already bound to a different commit; refusing to publish"
                            .to_string(),
                    });
                }
                None => {
                    txn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO agent_bridge_publication (operation_id, commit_oid, phase) VALUES (?, ?, ?)",
                        [
                            pub_rec.operation_id.clone().into(),
                            pub_rec.commit_oid.clone().into(),
                            pub_rec.phase.as_str().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "insert agent_bridge_publication row",
                            err,
                        )
                    })?;
                }
            }
        }

        Ok((
            RefCasOutcome::Applied {
                previous: actual_target,
                current: new_target.cloned(),
            },
            written_reflog_ids,
        ))
    }
}

async fn find_ref_model_in_conn<C: ConnectionTrait>(
    conn: &C,
    key: &RefKey,
) -> StorageResult<Option<reference::Model>> {
    let query = match key {
        RefKey::LocalHead { worktree_id } => {
            let q = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Head))
                .filter(reference::Column::Remote.is_null());
            match worktree_id {
                Some(wt) => q.filter(reference::Column::WorktreeId.eq(wt.as_str())),
                None => q.filter(reference::Column::WorktreeId.is_null()),
            }
        }
        RefKey::RemoteHead { remote } => reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Head))
            .filter(reference::Column::Remote.eq(remote.as_str()))
            .filter(reference::Column::WorktreeId.is_null()),
        RefKey::LocalBranch { name } => reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Branch))
            .filter(reference::Column::Name.eq(name.as_str()))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::WorktreeId.is_null()),
        RefKey::RemoteBranch { remote, name } => reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Branch))
            .filter(reference::Column::Name.eq(name.as_str()))
            .filter(reference::Column::Remote.eq(remote.as_str()))
            .filter(reference::Column::WorktreeId.is_null()),
        RefKey::Tag { name } => reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Tag))
            .filter(reference::Column::Name.eq(name.as_str()))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::WorktreeId.is_null()),
    };
    let rows = query
        .all(conn)
        .await
        .map_err(|err| map_sqlite_db_err(DatabaseRole::Repository, "query reference row", err))?;
    if rows.len() > 1 {
        return Err(StorageBackendError::BackendInternal {
            detail: "ambiguous duplicate reference rows found for single RefKey".to_string(),
        });
    }
    Ok(rows.into_iter().next())
}

fn decode_target_from_model(key: &RefKey, model: &reference::Model) -> StorageResult<RefTarget> {
    match key {
        RefKey::LocalHead { .. } | RefKey::RemoteHead { .. } => {
            if let Some(name) = &model.name {
                if name.is_empty() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "corrupt symbolic HEAD with empty branch name".to_string(),
                    });
                }
                Ok(RefTarget::Symbolic(name.clone()))
            } else if let Some(commit) = &model.commit {
                if commit.is_empty() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "corrupt detached HEAD with empty commit OID".to_string(),
                    });
                }
                Ok(RefTarget::Direct(commit.clone()))
            } else {
                Err(StorageBackendError::BackendInternal {
                    detail: "corrupt HEAD row missing both symbolic branch and commit OID"
                        .to_string(),
                })
            }
        }
        RefKey::LocalBranch { .. } | RefKey::RemoteBranch { .. } | RefKey::Tag { .. } => {
            let commit =
                model
                    .commit
                    .as_ref()
                    .ok_or_else(|| StorageBackendError::BackendInternal {
                        detail: "corrupt branch/tag row missing commit OID".to_string(),
                    })?;
            if commit.is_empty() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt branch/tag row with empty commit OID".to_string(),
                });
            }
            Ok(RefTarget::Direct(commit.clone()))
        }
    }
}

fn decode_record_from_model(model: reference::Model) -> StorageResult<RefRecord> {
    let key = match model.kind {
        ConfigKind::Head => match &model.remote {
            None => RefKey::LocalHead {
                worktree_id: model.worktree_id.clone(),
            },
            Some(remote) => {
                if model.worktree_id.is_some() {
                    return Err(StorageBackendError::BackendInternal {
                        detail: "corrupt remote HEAD row carrying non-NULL worktree_id".to_string(),
                    });
                }
                RefKey::RemoteHead {
                    remote: remote.clone(),
                }
            }
        },
        ConfigKind::Branch => {
            if model.worktree_id.is_some() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt branch row carrying non-NULL worktree_id".to_string(),
                });
            }
            let name = model
                .name
                .clone()
                .ok_or_else(|| StorageBackendError::BackendInternal {
                    detail: "corrupt branch row missing name".to_string(),
                })?;
            match &model.remote {
                None => RefKey::LocalBranch { name },
                Some(remote) => RefKey::RemoteBranch {
                    remote: remote.clone(),
                    name,
                },
            }
        }
        ConfigKind::Tag => {
            if model.remote.is_some() || model.worktree_id.is_some() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "corrupt tag row carrying remote or worktree_id".to_string(),
                });
            }
            let name = model
                .name
                .clone()
                .ok_or_else(|| StorageBackendError::BackendInternal {
                    detail: "corrupt tag row missing name".to_string(),
                })?;
            RefKey::Tag { name }
        }
    };
    let target = decode_target_from_model(&key, &model)?;
    Ok(RefRecord { key, target })
}

fn encode_columns_for_update(key: &RefKey, target: &RefTarget) -> (Option<String>, Option<String>) {
    match key {
        RefKey::LocalHead { .. } | RefKey::RemoteHead { .. } => match target {
            RefTarget::Symbolic(branch) => (Some(branch.clone()), None),
            RefTarget::Direct(oid) => (None, Some(oid.clone())),
        },
        RefKey::LocalBranch { name } | RefKey::RemoteBranch { name, .. } | RefKey::Tag { name } => {
            match target {
                RefTarget::Direct(oid) => (Some(name.clone()), Some(oid.clone())),
                RefTarget::Symbolic(oid) => (Some(name.clone()), Some(oid.clone())),
            }
        }
    }
}

fn build_insert_model(key: &RefKey, target: &RefTarget) -> reference::ActiveModel {
    let (name_col, commit_col) = encode_columns_for_update(key, target);
    let (kind, remote, worktree_id) = match key {
        RefKey::LocalHead { worktree_id } => (ConfigKind::Head, None, worktree_id.clone()),
        RefKey::RemoteHead { remote } => (ConfigKind::Head, Some(remote.clone()), None),
        RefKey::LocalBranch { .. } => (ConfigKind::Branch, None, None),
        RefKey::RemoteBranch { remote, .. } => (ConfigKind::Branch, Some(remote.clone()), None),
        RefKey::Tag { .. } => (ConfigKind::Tag, None, None),
    };
    reference::ActiveModel {
        name: Set(name_col),
        kind: Set(kind),
        commit: Set(commit_col),
        remote: Set(remote),
        worktree_id: Set(worktree_id),
        ..Default::default()
    }
}

async fn query_bridge_publication_in_conn<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
) -> StorageResult<Option<BridgePublicationRecord>> {
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT operation_id, commit_oid, phase FROM agent_bridge_publication WHERE operation_id = ?",
            [operation_id.into()],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "query agent_bridge_publication row",
                err,
            )
        })?;
    let Some(row) = row else {
        return Ok(None);
    };
    let op_id: String = row.try_get_by_index(0).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode agent_bridge_publication operation_id",
            err,
        )
    })?;
    let commit_oid: String = row.try_get_by_index(1).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode agent_bridge_publication commit_oid",
            err,
        )
    })?;
    let phase_str: String = row.try_get_by_index(2).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode agent_bridge_publication phase",
            err,
        )
    })?;
    Ok(Some(BridgePublicationRecord {
        operation_id: op_id,
        commit_oid,
        phase: BridgePublicationPhase::parse(&phase_str)?,
    }))
}

fn is_unborn_reserved_branch_model(model: &reference::Model) -> bool {
    model.kind == ConfigKind::Branch
        && model.commit.is_none()
        && model.remote.is_none()
        && model.worktree_id.is_none()
        && matches!(
            model.name.as_deref(),
            Some("intent" | "traces" | "agent-traces")
        )
}

async fn sqlite_read_scoped_head_opt<C: ConnectionTrait>(
    conn: &C,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<Option<RefTarget>, UpdateRefBatchRejection>> {
    let head_key = RefKey::LocalHead {
        worktree_id: worktree_id.map(str::to_string),
    };
    let Some(model) = find_ref_model_in_conn(conn, &head_key).await? else {
        return Ok(Ok(None));
    };
    let target = decode_target_from_model(&head_key, &model)?;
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

async fn sqlite_read_scoped_head<C: ConnectionTrait>(
    conn: &C,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<RefTarget, UpdateRefBatchRejection>> {
    match sqlite_read_scoped_head_opt(conn, worktree_id, hash_kind).await? {
        Ok(Some(head)) => Ok(Ok(head)),
        Ok(None) => Ok(Err(UpdateRefBatchRejection::Storage(
            missing_local_head_detail(worktree_id),
        ))),
        Err(rej) => Ok(Err(rej)),
    }
}

async fn sqlite_read_pseudo_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let wt_key = worktree_id.unwrap_or("");
    let stmt = Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT target_oid FROM pseudo_reference WHERE name = ? AND COALESCE(worktree_id, '') = ? LIMIT 1",
        [name.into(), wt_key.into()],
    );
    let row = match conn.query_one_raw(stmt).await {
        Ok(row) => row,
        Err(err) if err.to_string().contains("no such table: pseudo_reference") => {
            return Ok(None);
        }
        Err(err) => {
            return Err(map_sqlite_db_err(
                DatabaseRole::Repository,
                "read pseudo_reference row",
                err,
            ));
        }
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let target_oid: String = row.try_get_by_index(0).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode pseudo_reference target_oid",
            err,
        )
    })?;
    Ok(Some(target_oid))
}

async fn sqlite_upsert_pseudo_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target_oid: &str,
    worktree_id: Option<&str>,
) -> StorageResult<()> {
    let backend = conn.get_database_backend();
    let wt_key = worktree_id.unwrap_or("");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "DELETE FROM pseudo_reference WHERE name = ? AND COALESCE(worktree_id, '') = ?",
        [name.into(), wt_key.into()],
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "replace pseudo_reference row (delete)",
            err,
        )
    })?;
    let wt_val: Value = match worktree_id {
        Some(wt) => wt.into(),
        None => Value::String(None),
    };
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO pseudo_reference (name, target_oid, worktree_id) VALUES (?, ?, ?)",
        [name.into(), target_oid.into(), wt_val],
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(DatabaseRole::Repository, "insert pseudo_reference row", err)
    })?;
    Ok(())
}

async fn sqlite_delete_pseudo_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<()> {
    let wt_key = worktree_id.unwrap_or("");
    let res = conn
        .execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "DELETE FROM pseudo_reference WHERE name = ? AND COALESCE(worktree_id, '') = ?",
            [name.into(), wt_key.into()],
        ))
        .await;
    match res {
        Ok(_) => Ok(()),
        Err(err) if err.to_string().contains("no such table: pseudo_reference") => Ok(()),
        Err(err) => Err(map_sqlite_db_err(
            DatabaseRole::Repository,
            "delete pseudo_reference row",
            err,
        )),
    }
}

async fn sqlite_read_generic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
) -> StorageResult<Option<String>> {
    let stmt = Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT target_oid FROM generic_reference WHERE name = ? LIMIT 1",
        [name.into()],
    );
    let row = match conn.query_one_raw(stmt).await {
        Ok(row) => row,
        Err(err) if err.to_string().contains("no such table: generic_reference") => {
            return Ok(None);
        }
        Err(err) => {
            return Err(map_sqlite_db_err(
                DatabaseRole::Repository,
                "read generic_reference row",
                err,
            ));
        }
    };
    let Some(row) = row else {
        return Ok(None);
    };
    row.try_get_by_index::<String>(0).map(Some).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode generic_reference target_oid",
            err,
        )
    })
}

async fn sqlite_list_generic_refs_in_conn<C: ConnectionTrait>(
    conn: &C,
) -> StorageResult<Vec<(String, String)>> {
    let stmt = Statement::from_string(
        conn.get_database_backend(),
        "SELECT name, target_oid FROM generic_reference ORDER BY name ASC".to_string(),
    );
    let rows = match conn.query_all_raw(stmt).await {
        Ok(rows) => rows,
        Err(err) if err.to_string().contains("no such table: generic_reference") => {
            return Ok(Vec::new());
        }
        Err(err) => {
            return Err(map_sqlite_db_err(
                DatabaseRole::Repository,
                "list generic_reference rows",
                err,
            ));
        }
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get_by_index(0).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode generic_reference name",
                err,
            )
        })?;
        let target_oid: String = row.try_get_by_index(1).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode generic_reference target_oid",
                err,
            )
        })?;
        out.push((name, target_oid));
    }
    Ok(out)
}

async fn sqlite_upsert_generic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target_oid: &str,
) -> StorageResult<()> {
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO generic_reference (name, target_oid) VALUES (?, ?) \
         ON CONFLICT(name) DO UPDATE SET target_oid = excluded.target_oid",
        [name.into(), target_oid.into()],
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "upsert generic_reference row",
            err,
        )
    })?;
    Ok(())
}

async fn sqlite_delete_generic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
) -> StorageResult<()> {
    let res = conn
        .execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "DELETE FROM generic_reference WHERE name = ?",
            [name.into()],
        ))
        .await;
    match res {
        Ok(_) => Ok(()),
        Err(err) if err.to_string().contains("no such table: generic_reference") => Ok(()),
        Err(err) => Err(map_sqlite_db_err(
            DatabaseRole::Repository,
            "delete generic_reference row",
            err,
        )),
    }
}

async fn sqlite_apply_notes_sync_in_conn<C: ConnectionTrait>(
    conn: &C,
    syncs: &[UpdateRefNotesSync],
) -> StorageResult<Result<(), UpdateRefBatchRejection>> {
    let backend = conn.get_database_backend();
    for sync in syncs {
        match sync {
            UpdateRefNotesSync::ReplaceAll { notes_ref, entries } => {
                conn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM notes WHERE notes_ref = ?",
                    [notes_ref.as_str().into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "clear notes rows in update-ref batch",
                        err,
                    )
                })?;
                for (object, blob) in entries {
                    conn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
                        [
                            notes_ref.as_str().into(),
                            object.as_str().into(),
                            blob.as_str().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "insert synced note row in update-ref batch",
                            err,
                        )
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
                            conn.execute_raw(Statement::from_sql_and_values(
                                backend,
                                "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?) \
                                 ON CONFLICT(notes_ref, object) DO UPDATE SET blob = excluded.blob",
                                [
                                    notes_ref.as_str().into(),
                                    object.as_str().into(),
                                    blob.as_str().into(),
                                ],
                            ))
                            .await
                            .map_err(|err| {
                                map_sqlite_db_err(
                                    DatabaseRole::Repository,
                                    "upsert note row in atomic batch",
                                    err,
                                )
                            })?;
                        }
                        UpdateRefNoteOp::InsertIfAbsent { object, blob } => {
                            let res = conn
                                .execute_raw(Statement::from_sql_and_values(
                                    backend,
                                    "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?) \
                                     ON CONFLICT(notes_ref, object) DO NOTHING",
                                    [
                                        notes_ref.as_str().into(),
                                        object.as_str().into(),
                                        blob.as_str().into(),
                                    ],
                                ))
                                .await
                                .map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "insert note if absent in atomic batch",
                                        err,
                                    )
                                })?;
                            if res.rows_affected() == 0 {
                                let actual = conn
                                    .query_one_raw(Statement::from_sql_and_values(
                                        backend,
                                        "SELECT blob FROM notes WHERE notes_ref = ? AND object = ? LIMIT 1",
                                        [notes_ref.as_str().into(), object.as_str().into()],
                                    ))
                                    .await
                                    .ok()
                                    .flatten()
                                    .and_then(|r| r.try_get_by_index::<String>(0).ok());
                                return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                    notes_ref: notes_ref.clone(),
                                    object: object.clone(),
                                    actual_blob: actual,
                                }));
                            }
                        }
                        UpdateRefNoteOp::UpdateIfMatches {
                            object,
                            expected_blob,
                            new_blob,
                        } => {
                            let res = conn
                                .execute_raw(Statement::from_sql_and_values(
                                    backend,
                                    "UPDATE notes SET blob = ? WHERE notes_ref = ? AND object = ? AND blob = ?",
                                    [
                                        new_blob.as_str().into(),
                                        notes_ref.as_str().into(),
                                        object.as_str().into(),
                                        expected_blob.as_str().into(),
                                    ],
                                ))
                                .await
                                .map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update note CAS in atomic batch",
                                        err,
                                    )
                                })?;
                            if res.rows_affected() == 0 {
                                let actual = conn
                                    .query_one_raw(Statement::from_sql_and_values(
                                        backend,
                                        "SELECT blob FROM notes WHERE notes_ref = ? AND object = ? LIMIT 1",
                                        [notes_ref.as_str().into(), object.as_str().into()],
                                    ))
                                    .await
                                    .ok()
                                    .flatten()
                                    .and_then(|r| r.try_get_by_index::<String>(0).ok());
                                return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                    notes_ref: notes_ref.clone(),
                                    object: object.clone(),
                                    actual_blob: actual,
                                }));
                            }
                        }
                        UpdateRefNoteOp::DeleteIfMatches {
                            object,
                            expected_blob,
                        } => {
                            let res = conn
                                .execute_raw(Statement::from_sql_and_values(
                                    backend,
                                    "DELETE FROM notes WHERE notes_ref = ? AND object = ? AND blob = ?",
                                    [
                                        notes_ref.as_str().into(),
                                        object.as_str().into(),
                                        expected_blob.as_str().into(),
                                    ],
                                ))
                                .await
                                .map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "delete note CAS in atomic batch",
                                        err,
                                    )
                                })?;
                            if res.rows_affected() == 0 && !best_effort_deletes {
                                let actual = conn
                                    .query_one_raw(Statement::from_sql_and_values(
                                        backend,
                                        "SELECT blob FROM notes WHERE notes_ref = ? AND object = ? LIMIT 1",
                                        [notes_ref.as_str().into(), object.as_str().into()],
                                    ))
                                    .await
                                    .ok()
                                    .flatten()
                                    .and_then(|r| r.try_get_by_index::<String>(0).ok());
                                return Ok(Err(UpdateRefBatchRejection::NotesConflict {
                                    notes_ref: notes_ref.clone(),
                                    object: object.clone(),
                                    actual_blob: actual,
                                }));
                            }
                        }
                        UpdateRefNoteOp::Delete { object } => {
                            conn.execute_raw(Statement::from_sql_and_values(
                                backend,
                                "DELETE FROM notes WHERE notes_ref = ? AND object = ?",
                                [notes_ref.as_str().into(), object.as_str().into()],
                            ))
                            .await
                            .map_err(|err| {
                                map_sqlite_db_err(
                                    DatabaseRole::Repository,
                                    "delete note row in atomic batch",
                                    err,
                                )
                            })?;
                        }
                    }
                }
            }
        }
    }
    Ok(Ok(()))
}

async fn sqlite_read_symbolic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    let scope_key = if name.starts_with("refs/") {
        ""
    } else {
        worktree_id.unwrap_or("")
    };
    let stmt = Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT target FROM symbolic_reference WHERE name = ? AND COALESCE(worktree_id, '') = ? LIMIT 1",
        [name.into(), scope_key.into()],
    );
    let row = match conn.query_one_raw(stmt).await {
        Ok(row) => row,
        Err(err)
            if err
                .to_string()
                .contains("no such table: symbolic_reference") =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(map_sqlite_db_err(
                DatabaseRole::Repository,
                "read symbolic_reference row",
                err,
            ));
        }
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let target: String = row.try_get_by_index(0).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode symbolic_reference target",
            err,
        )
    })?;
    Ok(Some(target))
}

async fn sqlite_upsert_symbolic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    target: &str,
    worktree_id: Option<&str>,
) -> StorageResult<()> {
    let backend = conn.get_database_backend();
    let effective_wt = if name.starts_with("refs/") {
        None
    } else {
        worktree_id
    };
    let wt_key = effective_wt.unwrap_or("");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "DELETE FROM symbolic_reference WHERE name = ? AND COALESCE(worktree_id, '') = ?",
        [name.into(), wt_key.into()],
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "replace symbolic_reference row (delete)",
            err,
        )
    })?;
    let wt_val: Value = match effective_wt {
        Some(wt) => wt.into(),
        None => Value::String(None),
    };
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES (?, ?, ?)",
        [name.into(), target.into(), wt_val],
    ))
    .await
    .map_err(|err| {
        let msg = err.to_string();
        if msg.contains("SY-14 guard:") {
            StorageBackendError::BackendInternal { detail: msg }
        } else {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "insert symbolic_reference row",
                err,
            )
        }
    })?;
    Ok(())
}

async fn sqlite_delete_symbolic_ref_in_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    worktree_id: Option<&str>,
) -> StorageResult<bool> {
    let wt_key = if name.starts_with("refs/") {
        ""
    } else {
        worktree_id.unwrap_or("")
    };
    let res = conn
        .execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "DELETE FROM symbolic_reference WHERE name = ? AND COALESCE(worktree_id, '') = ?",
            [name.into(), wt_key.into()],
        ))
        .await;
    match res {
        Ok(exec) => Ok(exec.rows_affected() > 0),
        Err(err)
            if err
                .to_string()
                .contains("no such table: symbolic_reference") =>
        {
            Ok(false)
        }
        Err(err) => Err(map_sqlite_db_err(
            DatabaseRole::Repository,
            "delete symbolic_reference row",
            err,
        )),
    }
}

async fn sqlite_read_ref_state<C: ConnectionTrait>(
    conn: &C,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<BatchRefState, UpdateRefBatchRejection>> {
    match target {
        UpdateRefBatchTarget::Head => {
            match sqlite_read_scoped_head_opt(conn, worktree_id, hash_kind).await? {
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
            let Some(model) = find_ref_model_in_conn(conn, &key).await? else {
                return Ok(Ok(BatchRefState::Absent));
            };
            match decode_target_from_model(&key, &model)? {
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
            match sqlite_read_pseudo_ref_in_conn(conn, name, worktree_id).await? {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::RootSymref { name } => {
            match sqlite_read_symbolic_ref_in_conn(conn, name, worktree_id).await? {
                Some(sym) => Ok(Ok(BatchRefState::Symbolic(sym))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::LocalBranch { name } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = sqlite_read_symbolic_ref_in_conn(conn, &full_ref, None).await? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            let key = RefKey::LocalBranch { name: name.clone() };
            let model = find_ref_model_in_conn(conn, &key).await?;
            match model
                .filter(|m| !is_unborn_reserved_branch_model(m))
                .and_then(|m| m.commit)
            {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::RemoteBranch { remote, name } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = sqlite_read_symbolic_ref_in_conn(conn, &full_ref, None).await? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            match sqlite_resolve_remote_branch(conn, remote, name).await? {
                Ok((_, _, Some(oid))) => Ok(Ok(BatchRefState::Direct(oid))),
                Ok((_, _, None)) => Ok(Ok(BatchRefState::Absent)),
                Err(rej) => Ok(Err(rej)),
            }
        }
        UpdateRefBatchTarget::Tag { .. } => {
            let full_ref = target.full_ref_name();
            if let Some(sym) = sqlite_read_symbolic_ref_in_conn(conn, &full_ref, None).await? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            let key = RefKey::Tag { name: full_ref };
            let model = find_ref_model_in_conn(conn, &key).await?;
            match model.and_then(|m| m.commit) {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
        UpdateRefBatchTarget::Generic { name } => {
            if let Some(sym) = sqlite_read_symbolic_ref_in_conn(conn, name, None).await? {
                return Ok(Ok(BatchRefState::Symbolic(sym)));
            }
            match sqlite_read_generic_ref_in_conn(conn, name).await? {
                Some(oid) => Ok(Ok(BatchRefState::Direct(oid))),
                None => Ok(Ok(BatchRefState::Absent)),
            }
        }
    }
}

/// Follow symbolic ref hops starting from `target` until reaching a non-symbolic
/// target (`Direct` or `Absent`), returning `(effective_target, current_oid, via_head)`.
async fn sqlite_deref_target<C: ConnectionTrait>(
    conn: &C,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<(UpdateRefBatchTarget, Option<String>, bool), UpdateRefBatchRejection>> {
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
        let state = match sqlite_read_ref_state(conn, &cur_target, worktree_id, hash_kind).await? {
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

async fn sqlite_load_remote_heads_map<C: ConnectionTrait>(
    conn: &C,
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
            if let Some(model) = find_ref_model_in_conn(conn, &key).await? {
                let target = decode_target_from_model(&key, &model)?;
                map.insert(remote.clone(), target);
            }
        }
    }
    Ok(map)
}

async fn sqlite_delete_direct_row_if_exists<C: ConnectionTrait>(
    conn: &C,
    target: &UpdateRefBatchTarget,
    worktree_id: Option<&str>,
) -> StorageResult<Option<String>> {
    match target {
        UpdateRefBatchTarget::Head => {
            let key = RefKey::LocalHead {
                worktree_id: worktree_id.map(str::to_string),
            };
            if let Some(row) = find_ref_model_in_conn(conn, &key).await? {
                let old = row.commit.clone();
                row.delete(conn).await.map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete HEAD direct row", err)
                })?;
                return Ok(old);
            }
            Ok(None)
        }
        UpdateRefBatchTarget::RemoteHead { remote } => {
            let key = RefKey::RemoteHead {
                remote: remote.clone(),
            };
            if let Some(row) = find_ref_model_in_conn(conn, &key).await? {
                let old = row.commit.clone();
                row.delete(conn).await.map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "delete remote HEAD direct row",
                        err,
                    )
                })?;
                return Ok(old);
            }
            Ok(None)
        }
        UpdateRefBatchTarget::LocalBranch { name } => {
            let key = RefKey::LocalBranch { name: name.clone() };
            if let Some(row) = find_ref_model_in_conn(conn, &key).await? {
                let old = row.commit.clone();
                row.delete(conn).await.map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete local branch row", err)
                })?;
                return Ok(old);
            }
            Ok(None)
        }
        UpdateRefBatchTarget::RemoteBranch { remote, name } => {
            if let Ok((_, Some(row), old)) =
                sqlite_resolve_remote_branch(conn, remote, name).await?
            {
                row.delete(conn).await.map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete remote branch row", err)
                })?;
                return Ok(old);
            }
            Ok(None)
        }
        UpdateRefBatchTarget::Tag { .. } => {
            let key = RefKey::Tag {
                name: target.full_ref_name(),
            };
            if let Some(row) = find_ref_model_in_conn(conn, &key).await? {
                let old = row.commit.clone();
                row.delete(conn).await.map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete tag row", err)
                })?;
                return Ok(old);
            }
            Ok(None)
        }
        UpdateRefBatchTarget::Generic { name } => {
            let old = sqlite_read_generic_ref_in_conn(conn, name).await?;
            if old.is_some() {
                sqlite_delete_generic_ref_in_conn(conn, name).await?;
            }
            Ok(old)
        }
        UpdateRefBatchTarget::PseudoRef { .. } | UpdateRefBatchTarget::RootSymref { .. } => {
            Ok(None)
        }
    }
}

async fn sqlite_check_local_branch_guards<C: ConnectionTrait>(
    conn: &C,
    branch_name: &str,
    full_ref: &str,
    own_worktree_id: Option<&str>,
) -> StorageResult<Result<(), UpdateRefBatchRejection>> {
    let head_rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(ConfigKind::Head))
        .filter(reference::Column::Remote.is_null())
        .filter(reference::Column::Name.eq(branch_name))
        .all(conn)
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "query local HEAD worktree guard",
                err,
            )
        })?;
    if let Some(other) = head_rows
        .into_iter()
        .find(|row| row.worktree_id.as_deref() != own_worktree_id)
    {
        return Ok(Err(UpdateRefBatchRejection::CheckedOutElsewhere {
            ref_name: full_ref.to_string(),
            branch: branch_name.to_string(),
            worktree: other.worktree_id.unwrap_or_else(|| "(main)".to_string()),
        }));
    }
    let protected = match MetadataKv::is_protected_with_conn(conn, branch_name).await {
        Ok(v) => v,
        Err(err) => return Ok(Err(UpdateRefBatchRejection::Storage(err.to_string()))),
    };
    if protected {
        return Ok(Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "protected".to_string(),
        }));
    }
    let archived = match MetadataKv::is_archived_with_conn(conn, branch_name).await {
        Ok(v) => v,
        Err(err) => return Ok(Err(UpdateRefBatchRejection::Storage(err.to_string()))),
    };
    if archived {
        return Ok(Err(UpdateRefBatchRejection::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "archived".to_string(),
        }));
    }
    Ok(Ok(()))
}

async fn sqlite_resolve_remote_branch<C: ConnectionTrait>(
    conn: &C,
    remote: &str,
    short_name: &str,
) -> StorageResult<
    Result<(RefKey, Option<reference::Model>, Option<String>), UpdateRefBatchRejection>,
> {
    let full_ref = format!("refs/remotes/{remote}/{short_name}");
    let full_key = RefKey::RemoteBranch {
        remote: remote.to_string(),
        name: full_ref.clone(),
    };
    let short_key = RefKey::RemoteBranch {
        remote: remote.to_string(),
        name: short_name.to_string(),
    };
    let full_model = find_ref_model_in_conn(conn, &full_key).await?;
    let short_model = find_ref_model_in_conn(conn, &short_key).await?;
    if full_model.is_some() && short_model.is_some() {
        return Ok(Err(UpdateRefBatchRejection::Storage(format!(
            "corrupt reference table: duplicate remote branch rows for '{full_ref}'"
        ))));
    }
    match (full_model, short_model) {
        (Some(row), None) => {
            let oid = row.commit.clone();
            Ok(Ok((full_key, Some(row), oid)))
        }
        (None, Some(row)) => {
            let oid = row.commit.clone();
            Ok(Ok((short_key, Some(row), oid)))
        }
        (None, None) => Ok(Ok((full_key, None, None))),
        (Some(_), Some(_)) => Ok(Err(UpdateRefBatchRejection::Storage(format!(
            "corrupt reference table: duplicate remote branch rows for '{full_ref}'"
        )))),
    }
}

async fn sqlite_read_target_current<C: ConnectionTrait>(
    conn: &C,
    target: &UpdateRefBatchTarget,
    no_deref: bool,
    worktree_id: Option<&str>,
    hash_kind: HashKind,
) -> StorageResult<Result<Option<String>, UpdateRefBatchRejection>> {
    if !no_deref {
        if *target == UpdateRefBatchTarget::Head {
            match sqlite_read_scoped_head_opt(conn, worktree_id, hash_kind).await? {
                Ok(None) => {
                    return Ok(Err(UpdateRefBatchRejection::Storage(
                        missing_local_head_detail(worktree_id),
                    )));
                }
                Ok(Some(_)) => {}
                Err(rej) => return Ok(Err(rej)),
            }
        }
        return match sqlite_deref_target(conn, target, worktree_id, hash_kind).await? {
            Ok((_, oid, _)) => Ok(Ok(oid)),
            Err(rej) => Ok(Err(rej)),
        };
    }
    // `no_deref == true`: resolve current OID for CAS/verify (if currently
    // symbolic, dereference for CAS comparison matching Git).
    match sqlite_read_ref_state(conn, target, worktree_id, hash_kind).await? {
        Ok(BatchRefState::Absent) => Ok(Ok(None)),
        Ok(BatchRefState::Direct(oid)) => Ok(Ok(Some(oid))),
        Ok(BatchRefState::Symbolic(_)) => {
            match sqlite_deref_target(conn, target, worktree_id, hash_kind).await? {
                Ok((_, oid, _)) => Ok(Ok(oid)),
                Err(rej) => Ok(Err(rej)),
            }
        }
        Err(rej) => Ok(Err(rej)),
    }
}

#[async_trait]
impl GitStore for SqliteGitStore {
    fn backend(&self) -> StorageBackendKind {
        StorageBackendKind::Sqlite
    }

    async fn get_ref(&self, key: &RefKey) -> StorageResult<Option<RefTarget>> {
        validate_ref_key(key)?;
        let Some(model) = find_ref_model_in_conn(&self.conn, key).await? else {
            return Ok(None);
        };
        if is_unborn_reserved_branch_model(&model) {
            return Ok(None);
        }
        decode_target_from_model(key, &model).map(Some)
    }

    async fn list_refs(&self, worktree_id: Option<&str>) -> StorageResult<Vec<RefRecord>> {
        validate_worktree_filter(worktree_id)?;
        let rows = reference::Entity::find()
            .order_by_asc(reference::Column::Id)
            .all(&self.conn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list reference rows", err)
            })?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            if is_unborn_reserved_branch_model(&row) {
                continue;
            }
            let rec = decode_record_from_model(row)?;
            if rec.key.visible_to_worktree(worktree_id) {
                records.push(rec);
            }
        }
        records.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(records)
    }

    async fn list_all_local_heads(&self) -> StorageResult<Vec<RefRecord>> {
        let rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .order_by_asc(reference::Column::Id)
            .all(&self.conn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list local HEAD rows", err)
            })?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            records.push(decode_record_from_model(row)?);
        }
        records.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(records)
    }

    async fn update_ref_cas(
        &self,
        key: &RefKey,
        expected: Option<&RefTarget>,
        new_target: Option<&RefTarget>,
        reflogs: &[ReflogWrite],
    ) -> StorageResult<RefCasOutcome> {
        let (outcome, _, _) = self
            .update_ref_cas_inner(key, expected, None, new_target, None, reflogs, None)
            .await?;
        Ok(outcome)
    }

    async fn update_refs_cas_batch_atomic(
        &self,
        ops: &[RefCasBatchOp],
    ) -> StorageResult<RefBatchCasOutcome> {
        if ops.is_empty() {
            return Ok(RefBatchCasOutcome::Applied);
        }
        self.ensure_writable()?;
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
        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin git ref cas batch transaction",
                err,
            )
        })?;
        for (index, op) in ops.iter().enumerate() {
            let (outcome, _) = Self::apply_ref_cas_in_txn(
                &txn,
                &op.key,
                op.expected.as_ref(),
                op.new_target.as_ref(),
                None,
                &op.reflogs,
                None,
            )
            .await?;
            if let RefCasOutcome::CasConflict { actual } = outcome {
                drop(txn);
                return Ok(RefBatchCasOutcome::CasConflict { index, actual });
            }
        }
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit git ref cas batch transaction",
                err,
            )
        })?;
        Ok(RefBatchCasOutcome::Applied)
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
        self.update_ref_cas_inner(
            key,
            expected,
            expected_ref_gen,
            new_target,
            delete_reflogs,
            append_reflogs,
            None,
        )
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
        let (outcome, _, _) = self
            .update_ref_cas_inner(
                key,
                expected,
                None,
                new_target,
                None,
                reflogs,
                Some(publication),
            )
            .await?;
        Ok(outcome)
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
        self.ensure_writable()?;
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
        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin git ref batch delete transaction",
                err,
            )
        })?;
        for (idx, (key, reflog_name)) in keys_and_reflog_names.iter().enumerate() {
            let Some(existing) = find_ref_model_in_conn(&txn, key).await? else {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: format!("reference '{key:?}' not found"),
                });
            };
            sea_orm::IntoActiveModel::into_active_model(existing)
                .delete(&txn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete git ref in batch", err)
                })?;
            if let Some(name) = reflog_name {
                let mut del =
                    reflog::Entity::delete_many().filter(reflog::Column::RefName.eq(name.as_str()));
                if name == REFLOG_HEAD_REF_NAME {
                    del = match key.worktree_id() {
                        Some(wt) => del.filter(reflog::Column::WorktreeId.eq(wt)),
                        None => del.filter(reflog::Column::WorktreeId.is_null()),
                    };
                } else {
                    del = del.filter(reflog::Column::WorktreeId.is_null());
                }
                del.exec(&txn).await.map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete reflog rows in batch", err)
                })?;
            }
            if idx == 0
                && let Some(detail) = failpoint_after_first_for_test
            {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: detail.to_string(),
                });
            }
        }
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit git ref batch delete transaction",
                err,
            )
        })
    }

    async fn rename_local_branch_atomic(
        &self,
        req: &RenameBranchRequest,
    ) -> StorageResult<RenameBranchOutcome> {
        self.ensure_writable()?;
        let old_key = RefKey::LocalBranch {
            name: req.old_name.clone(),
        };
        let new_key = RefKey::LocalBranch {
            name: req.new_name.clone(),
        };
        validate_ref_key(&old_key)?;
        validate_ref_key(&new_key)?;
        validate_worktree_filter(req.current_worktree_id.as_deref())?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin git branch rename transaction",
                err,
            )
        })?;

        let Some(old_row) = reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Branch))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(&req.old_name))
            .one(&txn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "read source branch row", err)
            })?
        else {
            let _ = txn.rollback().await;
            return Ok(RenameBranchOutcome::SourceNotFound);
        };
        let old_commit =
            old_row
                .commit
                .clone()
                .ok_or_else(|| StorageBackendError::BackendInternal {
                    detail: format!("source branch '{}' has no commit target", req.old_name),
                })?;

        let existing_new = reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Branch))
            .filter(reference::Column::Remote.is_null())
            .filter(reference::Column::Name.eq(&req.new_name))
            .one(&txn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "read destination branch row", err)
            })?;
        let destination_existed = existing_new.is_some();
        if crate::internal::branch::is_ai_managed_branch(&req.new_name) {
            let _ = txn.rollback().await;
            return Ok(RenameBranchOutcome::DestinationLocked);
        }
        if destination_existed && !req.force {
            let _ = txn.rollback().await;
            return Ok(RenameBranchOutcome::DestinationExists);
        }

        if let Some(conflicting) = crate::internal::branch::Branch::find_df_conflict_with_conn(
            &txn,
            &req.new_name,
            None,
            Some(&req.old_name),
        )
        .await
        .map_err(|err| StorageBackendError::BackendInternal {
            detail: err.to_string(),
        })? {
            let _ = txn.rollback().await;
            return Ok(RenameBranchOutcome::NamespaceConflict { conflicting });
        }

        let head_rows = reference::Entity::find()
            .filter(reference::Column::Kind.eq(ConfigKind::Head))
            .filter(reference::Column::Remote.is_null())
            .all(&txn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "read local HEAD rows", err)
            })?;
        let mut current_head_row = None;
        for row in head_rows {
            let is_current_wt = row.worktree_id.as_deref() == req.current_worktree_id.as_deref();
            if let Some(ref branch) = row.name {
                if branch == &req.old_name {
                    if is_current_wt {
                        current_head_row = Some(row);
                    } else {
                        let wt = row.worktree_id.unwrap_or_else(|| "main".to_string());
                        let _ = txn.rollback().await;
                        return Ok(RenameBranchOutcome::CheckedOutElsewhere {
                            branch: req.old_name.clone(),
                            worktree_id: wt,
                        });
                    }
                } else if branch == &req.new_name {
                    let _ = txn.rollback().await;
                    if is_current_wt {
                        return Ok(RenameBranchOutcome::DestinationCheckedOutInCurrentWorktree);
                    }
                    return Ok(RenameBranchOutcome::CheckedOutElsewhere {
                        branch: req.new_name.clone(),
                        worktree_id: row.worktree_id.unwrap_or_else(|| "main".to_string()),
                    });
                }
            }
        }

        if let Some(dst_row) = existing_new {
            let dst_active: reference::ActiveModel = dst_row.into();
            dst_active.delete(&txn).await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "replace destination branch row (delete)",
                    err,
                )
            })?;
        }
        // SY-05: if destination is a `refs/heads/<new_name>` symbolic reference,
        // remove it inside the same write transaction before inserting the new
        // direct branch row so the SY-14 cross-table trigger accepts the insert.
        let dst_sym_ref = format!("refs/heads/{}", req.new_name);
        let _ = txn
            .execute_raw(Statement::from_sql_and_values(
                txn.get_database_backend(),
                "DELETE FROM symbolic_reference WHERE name = ? AND worktree_id IS NULL",
                [dst_sym_ref.clone().into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "replace destination symbolic_reference row (delete)",
                    err,
                )
            })?;
        let active = reference::ActiveModel {
            name: Set(Some(req.new_name.clone())),
            kind: Set(ConfigKind::Branch),
            commit: Set(Some(old_commit.clone())),
            remote: Set(None),
            worktree_id: Set(None),
            ..Default::default()
        };
        active.insert(&txn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "insert destination branch row",
                err,
            )
        })?;
        let old_active: reference::ActiveModel = old_row.into();
        old_active.delete(&txn).await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "delete source branch row", err)
        })?;
        if let Some(head_row) = current_head_row {
            let wt = head_row.worktree_id.clone();
            let head_active: reference::ActiveModel = head_row.into();
            head_active.delete(&txn).await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "replace HEAD for renamed branch (delete)",
                    err,
                )
            })?;
            let new_head = reference::ActiveModel {
                name: Set(Some(req.new_name.clone())),
                kind: Set(ConfigKind::Head),
                commit: Set(None),
                remote: Set(None),
                worktree_id: Set(wt),
                ..Default::default()
            };
            new_head.insert(&txn).await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "insert HEAD for renamed branch",
                    err,
                )
            })?;
        }

        let old_ref_name = format!("refs/heads/{}", req.old_name);
        let new_ref_name = format!("refs/heads/{}", req.new_name);
        let stale_dst = reflog::Entity::find()
            .filter(reflog::Column::RefName.eq(&new_ref_name))
            .filter(reflog::Column::WorktreeId.is_null())
            .all(&txn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "read stale dst reflogs", err)
            })?;
        for row in stale_dst {
            let active: reflog::ActiveModel = row.into();
            active.delete(&txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "delete stale dst reflog", err)
            })?;
        }
        let old_logs = reflog::Entity::find()
            .filter(reflog::Column::RefName.eq(&old_ref_name))
            .filter(reflog::Column::WorktreeId.is_null())
            .order_by_asc(reflog::Column::Id)
            .all(&txn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "read source reflogs", err)
            })?;
        let mut max_old_ts: i64 = 0;
        for row in old_logs {
            if row.timestamp > max_old_ts {
                max_old_ts = row.timestamp;
            }
            let copied = reflog::ActiveModel {
                ref_name: Set(new_ref_name.clone()),
                old_oid: Set(row.old_oid.clone()),
                new_oid: Set(row.new_oid.clone()),
                committer_name: Set(row.committer_name.clone()),
                committer_email: Set(row.committer_email.clone()),
                timestamp: Set(row.timestamp),
                action: Set(row.action.clone()),
                message: Set(row.message.clone()),
                worktree_id: Set(row.worktree_id.clone()),
                ..Default::default()
            };
            copied.insert(&txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "insert migrated reflog", err)
            })?;
            let old_log_active: reflog::ActiveModel = row.into();
            old_log_active.delete(&txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "delete old reflog", err)
            })?;
        }
        let append_model = reflog::ActiveModel {
            ref_name: Set(new_ref_name),
            old_oid: Set(old_commit.clone()),
            new_oid: Set(old_commit.clone()),
            committer_name: Set(req.append_reflog.committer_name.clone()),
            committer_email: Set(req.append_reflog.committer_email.clone()),
            timestamp: Set(req.append_reflog.timestamp.max(max_old_ts)),
            action: Set(req.append_reflog.action.clone()),
            message: Set(req.append_reflog.message.clone()),
            worktree_id: Set(None),
            ..Default::default()
        };
        append_model.insert(&txn).await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "insert rename reflog entry", err)
        })?;

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit git branch rename transaction",
                err,
            )
        })?;
        Ok(RenameBranchOutcome::Applied {
            commit_oid: old_commit,
            destination_existed,
        })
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
        let has_head = commands
            .iter()
            .any(|cmd| cmd.target == UpdateRefBatchTarget::Head);
        let scoped_head = if has_head {
            match sqlite_read_scoped_head_opt(&self.conn, worktree_id, hash_kind).await? {
                Ok(head) => head,
                Err(rej) => return Ok(Some((None, rej))),
            }
        } else {
            None
        };
        let remote_heads = sqlite_load_remote_heads_map(&self.conn, commands).await?;
        if let Err(rej) =
            update_ref_check_canonical_aliases(commands, scoped_head.as_ref(), &remote_heads)
        {
            return Ok(Some((None, rej)));
        }

        let mut created_or_updated_local: Vec<(usize, String)> = Vec::new();
        let mut deleted_local: HashSet<String> = HashSet::new();
        let mut created_or_updated_tags: Vec<(usize, String)> = Vec::new();
        let mut deleted_tags: HashSet<String> = HashSet::new();
        let mut created_or_updated_generic: Vec<(usize, String)> = Vec::new();
        let mut deleted_generic: HashSet<String> = HashSet::new();

        for (idx, cmd) in commands.iter().enumerate() {
            let full_ref = cmd.target.full_ref_name();

            // Symbolic-ref operations (`symref-create` / `symref-update` / `symref-delete` / `symref-verify`).
            if cmd.op.is_symref() {
                if matches!(
                    cmd.op,
                    UpdateRefBatchOp::SymrefDelete { .. } | UpdateRefBatchOp::SymrefVerify { .. }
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
                    if matches!(cmd.op, UpdateRefBatchOp::SymrefUpdate { .. }) && !cmd.no_deref {
                        match sqlite_deref_target(&self.conn, &cmd.target, worktree_id, hash_kind)
                            .await?
                        {
                            Ok((t, _, _)) => t,
                            Err(rej) => return Ok(Some((Some(idx), rej))),
                        }
                    } else {
                        cmd.target.clone()
                    };
                let eff_name = effective_target.full_ref_name();
                #[cfg(all(test, feature = "test-bridge-hooks"))]
                if self.isolated
                    && let Some(symbolic) = super::proposed_owner(cmd)
                    && let Err(e) = check_owner(&self.conn, &eff_name, symbolic).await
                {
                    return Ok(Some((
                        Some(idx),
                        UpdateRefBatchRejection::Storage(e.to_string()),
                    )));
                }
                let state = match sqlite_read_ref_state(
                    &self.conn,
                    &effective_target,
                    worktree_id,
                    hash_kind,
                )
                .await?
                {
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

            // Direct operations (`update` / `create` / `delete` / `verify`).
            let is_verify = cmd.op.is_verify();
            let (effective_target, current) = if cmd.no_deref {
                let cur = match sqlite_read_target_current(
                    &self.conn,
                    &cmd.target,
                    true,
                    worktree_id,
                    hash_kind,
                )
                .await?
                {
                    Ok(v) => v,
                    Err(rej) => return Ok(Some((Some(idx), rej))),
                };
                (cmd.target.clone(), cur)
            } else {
                if cmd.target == UpdateRefBatchTarget::Head && scoped_head.is_none() {
                    return Ok(Some((
                        Some(idx),
                        UpdateRefBatchRejection::Storage(missing_local_head_detail(worktree_id)),
                    )));
                }
                match sqlite_deref_target(&self.conn, &cmd.target, worktree_id, hash_kind).await? {
                    Ok((eff, cur, _)) => (eff, cur),
                    Err(rej) => return Ok(Some((Some(idx), rej))),
                }
            };

            #[cfg(all(test, feature = "test-bridge-hooks"))]
            if self.isolated
                && let Some(symbolic) = super::proposed_owner(cmd)
                && let Err(e) =
                    check_owner(&self.conn, &effective_target.full_ref_name(), symbolic).await
            {
                return Ok(Some((
                    Some(idx),
                    UpdateRefBatchRejection::Storage(e.to_string()),
                )));
            }
            if !is_verify
                && let UpdateRefBatchTarget::LocalBranch { name } = &effective_target
                && let Err(rej) = sqlite_check_local_branch_guards(
                    &self.conn,
                    name,
                    &effective_target.full_ref_name(),
                    worktree_id,
                )
                .await?
            {
                return Ok(Some((Some(idx), rej)));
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
                ) => created_or_updated_local.push((idx, name.clone())),
                (UpdateRefBatchTarget::LocalBranch { name }, UpdateRefBatchOp::Delete { .. }) => {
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
                ) => created_or_updated_generic.push((idx, name.clone())),
                (UpdateRefBatchTarget::Generic { name }, UpdateRefBatchOp::Delete { .. }) => {
                    deleted_generic.insert(name.clone());
                }
                _ => {}
            }
        }

        if !created_or_updated_local.is_empty() {
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Branch))
                .filter(reference::Column::Remote.is_null())
                .all(&self.conn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "list local branches for D/F", err)
                })?;
            let mut projected: Vec<String> = rows
                .into_iter()
                .filter(|r| !is_unborn_reserved_branch_model(r))
                .filter_map(|r| r.name)
                .filter(|n| !deleted_local.contains(n))
                .collect();
            for (_, name) in &created_or_updated_local {
                if !projected.iter().any(|n| n == name) {
                    projected.push(name.clone());
                }
            }
            for (idx, branch_name) in &created_or_updated_local {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    branch_name,
                    projected.iter().map(String::as_str),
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

        if !created_or_updated_tags.is_empty() {
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Tag))
                .all(&self.conn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "list tags for D/F", err)
                })?;
            let mut projected: Vec<String> = rows
                .into_iter()
                .filter_map(|r| r.name)
                .map(|n| {
                    if n.starts_with("refs/tags/") {
                        n
                    } else {
                        format!("refs/tags/{n}")
                    }
                })
                .filter(|n| !deleted_tags.contains(n))
                .collect();
            for (_, name) in &created_or_updated_tags {
                if !projected.iter().any(|n| n == name) {
                    projected.push(name.clone());
                }
            }
            for (idx, tag_name) in &created_or_updated_tags {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    tag_name,
                    projected.iter().map(String::as_str),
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

        if !created_or_updated_generic.is_empty() {
            let generic_rows = sqlite_list_generic_refs_in_conn(&self.conn).await?;
            let mut projected: Vec<String> = generic_rows
                .into_iter()
                .map(|(n, _)| n)
                .filter(|n| !deleted_generic.contains(n))
                .collect();
            for (_, name) in &created_or_updated_generic {
                if !projected.iter().any(|n| n == name) {
                    projected.push(name.clone());
                }
            }
            for (idx, generic_name) in &created_or_updated_generic {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    generic_name,
                    projected.iter().map(String::as_str),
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
    }

    async fn apply_update_ref_batch_atomic(
        &self,
        req: &UpdateRefBatchRequest,
    ) -> StorageResult<UpdateRefBatchOutcome> {
        self.ensure_writable()?;
        validate_update_ref_batch_commands(req.worktree_id.as_deref(), &req.commands)?;
        validate_update_ref_notes_sync(&req.notes_sync)?;
        if req.commands.is_empty() && req.notes_sync.is_empty() {
            return Ok(UpdateRefBatchOutcome::Applied(Vec::new()));
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin atomic update-ref batch transaction",
                err,
            )
        })?;
        let zero_oid = ObjectHash::zero_str(req.hash_kind);

        let committer_name = match &req.reflog_meta.committer_name {
            Some(name) => name.clone(),
            None => match ConfigKv::get_with_conn(&txn, "user.name").await {
                Ok(Some(entry)) => entry.value,
                Ok(None) => "mega".to_string(),
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(map_sqlite_config_kv_err(
                        "read user.name for update-ref batch reflog",
                        err,
                    ));
                }
            },
        };
        let committer_email = match &req.reflog_meta.committer_email {
            Some(email) => email.clone(),
            None => match ConfigKv::get_with_conn(&txn, "user.email").await {
                Ok(Some(entry)) => entry.value,
                Ok(None) => "admin@mega.org".to_string(),
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(map_sqlite_config_kv_err(
                        "read user.email for update-ref batch reflog",
                        err,
                    ));
                }
            },
        };

        let has_head = req
            .commands
            .iter()
            .any(|cmd| cmd.target == UpdateRefBatchTarget::Head);
        let mut scoped_head = if has_head {
            match sqlite_read_scoped_head_opt(&txn, req.worktree_id.as_deref(), req.hash_kind)
                .await?
            {
                Ok(head) => head,
                Err(rejection) => {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: None,
                        rejection,
                    });
                }
            }
        } else {
            None
        };
        let mut scoped_head_loaded = has_head;
        let remote_heads = sqlite_load_remote_heads_map(&txn, &req.commands).await?;

        if let Err(rejection) =
            update_ref_check_canonical_aliases(&req.commands, scoped_head.as_ref(), &remote_heads)
        {
            drop(txn);
            return Ok(UpdateRefBatchOutcome::Rejected {
                failed_index: None,
                rejection,
            });
        }

        let mut created_or_updated_local: Vec<(usize, String)> = Vec::new();
        let mut created_or_updated_tags: Vec<(usize, String)> = Vec::new();
        let mut created_or_updated_generic: Vec<(usize, String)> = Vec::new();
        let mut created_or_updated_symref_shared: Vec<(usize, String)> = Vec::new();
        let mut outcomes: Vec<UpdateRefCommandOutcome> = Vec::with_capacity(req.commands.len());

        let make_log = |ref_name: String,
                        old_oid: String,
                        new_oid: String,
                        worktree_id: Option<String>| ReflogWrite {
            ref_name,
            old_oid,
            new_oid,
            timestamp: req.reflog_meta.timestamp,
            committer_name: committer_name.clone(),
            committer_email: committer_email.clone(),
            action: req.reflog_meta.action.clone(),
            message: req.reflog_meta.message.clone(),
            worktree_id,
        };
        let mut reflog_writes: Vec<ReflogWrite> = Vec::new();

        for (idx, cmd) in req.commands.iter().enumerate() {
            let full_ref = cmd.target.full_ref_name();

            // 1. Symbolic-ref commands (`symref-create`, `symref-update`, `symref-delete`, `symref-verify`).
            if cmd.op.is_symref() {
                if matches!(
                    cmd.op,
                    UpdateRefBatchOp::SymrefDelete { .. } | UpdateRefBatchOp::SymrefVerify { .. }
                ) && !cmd.no_deref
                {
                    let kw = if matches!(cmd.op, UpdateRefBatchOp::SymrefDelete { .. }) {
                        "symref-delete"
                    } else {
                        "symref-verify"
                    };
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection: UpdateRefBatchRejection::Storage(format!(
                            "{kw}: cannot operate with deref mode"
                        )),
                    });
                }
                let effective_target =
                    if matches!(cmd.op, UpdateRefBatchOp::SymrefUpdate { .. }) && !cmd.no_deref {
                        match sqlite_deref_target(
                            &txn,
                            &cmd.target,
                            req.worktree_id.as_deref(),
                            req.hash_kind,
                        )
                        .await?
                        {
                            Ok((t, _, _)) => t,
                            Err(rejection) => {
                                drop(txn);
                                return Ok(UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                });
                            }
                        }
                    } else {
                        cmd.target.clone()
                    };
                let eff_name = effective_target.full_ref_name();
                let state = match sqlite_read_ref_state(
                    &txn,
                    &effective_target,
                    req.worktree_id.as_deref(),
                    req.hash_kind,
                )
                .await?
                {
                    Ok(s) => s,
                    Err(rejection) => {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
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
                            req.hash_kind,
                        ) {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection,
                            });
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
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(format!(
                                    "cannot lock ref '{eff_name}': expected symref, found regular ref"
                                )),
                            });
                        }
                        if let Err(rejection) = update_ref_check_symref_expected(
                            &eff_name,
                            expected.as_ref(),
                            &state,
                            req.hash_kind,
                        ) {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection,
                            });
                        }
                        match &effective_target {
                            UpdateRefBatchTarget::Head => {
                                let _ = sqlite_delete_direct_row_if_exists(
                                    &txn,
                                    &effective_target,
                                    req.worktree_id.as_deref(),
                                )
                                .await?;
                            }
                            UpdateRefBatchTarget::RemoteHead { .. } => {
                                let _ = sqlite_delete_direct_row_if_exists(
                                    &txn,
                                    &effective_target,
                                    None,
                                )
                                .await?;
                            }
                            _ => {
                                let _ = sqlite_delete_symbolic_ref_in_conn(
                                    &txn,
                                    &eff_name,
                                    req.worktree_id.as_deref(),
                                )
                                .await?;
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
                            req.hash_kind,
                        ) {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection,
                            });
                        }
                        match &effective_target {
                            UpdateRefBatchTarget::Head => {
                                let key = RefKey::LocalHead {
                                    worktree_id: req.worktree_id.clone(),
                                };
                                let stored = head_symbolic_stored_target(new_target);
                                let target_val = RefTarget::Symbolic(stored);
                                if let Some(row) = find_ref_model_in_conn(&txn, &key).await? {
                                    let (name_col, commit_col) =
                                        encode_columns_for_update(&key, &target_val);
                                    let mut active: reference::ActiveModel = row.into();
                                    active.name = Set(name_col);
                                    active.commit = Set(commit_col);
                                    active.update(&txn).await.map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "update HEAD symref in batch",
                                            err,
                                        )
                                    })?;
                                } else {
                                    build_insert_model(&key, &target_val)
                                        .insert(&txn)
                                        .await
                                        .map_err(|err| {
                                            map_sqlite_db_err(
                                                DatabaseRole::Repository,
                                                "insert HEAD symref in batch",
                                                err,
                                            )
                                        })?;
                                }
                            }
                            UpdateRefBatchTarget::RemoteHead { remote } => {
                                let key = RefKey::RemoteHead {
                                    remote: remote.clone(),
                                };
                                let stored = remote_head_symbolic_stored_target(remote, new_target);
                                let target_val = RefTarget::Symbolic(stored);
                                if let Some(row) = find_ref_model_in_conn(&txn, &key).await? {
                                    let (name_col, commit_col) =
                                        encode_columns_for_update(&key, &target_val);
                                    let mut active: reference::ActiveModel = row.into();
                                    active.name = Set(name_col);
                                    active.commit = Set(commit_col);
                                    active.update(&txn).await.map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "update remote HEAD symref in batch",
                                            err,
                                        )
                                    })?;
                                } else {
                                    build_insert_model(&key, &target_val)
                                        .insert(&txn)
                                        .await
                                        .map_err(|err| {
                                            map_sqlite_db_err(
                                                DatabaseRole::Repository,
                                                "insert remote HEAD symref in batch",
                                                err,
                                            )
                                        })?;
                                }
                            }
                            _ => {
                                #[cfg(all(test, feature = "test-bridge-hooks"))]
                                if self.isolated
                                    && let Err(e) = check_owner(&txn, &eff_name, true).await
                                {
                                    drop(txn);
                                    return Ok(UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection: UpdateRefBatchRejection::Storage(e.to_string()),
                                    });
                                }
                                // Atomically clear any exact-name direct ref before inserting
                                // into `symbolic_reference` so SY-14 triggers permit replacement.
                                if matches!(state, BatchRefState::Direct(_)) {
                                    let _ = sqlite_delete_direct_row_if_exists(
                                        &txn,
                                        &effective_target,
                                        req.worktree_id.as_deref(),
                                    )
                                    .await?;
                                }
                                if let Err(err) = sqlite_upsert_symbolic_ref_in_conn(
                                    &txn,
                                    &eff_name,
                                    new_target,
                                    req.worktree_id.as_deref(),
                                )
                                .await
                                {
                                    drop(txn);
                                    return Ok(UpdateRefBatchOutcome::Rejected {
                                        failed_index: Some(idx),
                                        rejection: UpdateRefBatchRejection::Storage(
                                            err.to_string(),
                                        ),
                                    });
                                }
                                if eff_name.starts_with("refs/") {
                                    created_or_updated_symref_shared.push((idx, eff_name.clone()));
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
                            new: Some(format!("ref:{new_target}")),
                        });
                    }
                    _ => {}
                }
                continue;
            }

            // 2. Direct verify command.
            if let UpdateRefBatchOp::Verify { expected } = &cmd.op {
                let current = match sqlite_read_target_current(
                    &txn,
                    &cmd.target,
                    cmd.no_deref,
                    req.worktree_id.as_deref(),
                    req.hash_kind,
                )
                .await?
                {
                    Ok(v) => v,
                    Err(rejection) => {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                };
                if let Err(rejection) =
                    update_ref_check_verify(&full_ref, expected.as_ref(), &current, req.hash_kind)
                {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection,
                    });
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
                let cur = match sqlite_read_target_current(
                    &txn,
                    &cmd.target,
                    true,
                    req.worktree_id.as_deref(),
                    req.hash_kind,
                )
                .await?
                {
                    Ok(v) => v,
                    Err(rejection) => {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                };
                (cmd.target.clone(), cur, false)
            } else {
                if cmd.target == UpdateRefBatchTarget::Head && scoped_head.is_none() {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection: UpdateRefBatchRejection::Storage(missing_local_head_detail(
                            req.worktree_id.as_deref(),
                        )),
                    });
                }
                match sqlite_deref_target(
                    &txn,
                    &cmd.target,
                    req.worktree_id.as_deref(),
                    req.hash_kind,
                )
                .await?
                {
                    Ok(triple) => triple,
                    Err(rejection) => {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                }
            };

            if matches!(&effective_target, UpdateRefBatchTarget::LocalBranch { .. })
                && !scoped_head_loaded
            {
                scoped_head = match sqlite_read_scoped_head_opt(
                    &txn,
                    req.worktree_id.as_deref(),
                    req.hash_kind,
                )
                .await?
                {
                    Ok(head) => head,
                    Err(rejection) => {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                };
                scoped_head_loaded = true;
            }

            let eff_full_ref = effective_target.full_ref_name();
            let via_attached_head = via_attached_head
                || match (&effective_target, scoped_head.as_ref()) {
                    (UpdateRefBatchTarget::LocalBranch { .. }, Some(RefTarget::Symbolic(_))) => {
                        match sqlite_deref_target(
                            &txn,
                            &UpdateRefBatchTarget::Head,
                            req.worktree_id.as_deref(),
                            req.hash_kind,
                        )
                        .await?
                        {
                            Ok((head_target, _, _)) => head_target == effective_target,
                            Err(rejection) => {
                                drop(txn);
                                return Ok(UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                });
                            }
                        }
                    }
                    _ => false,
                };
            // If `--no-deref` targets a ref that is currently a `symbolic_reference` row:
            // check CAS against the dereferenced OID, remove the symref row, and either
            // stop (for delete) or fall through to insert the direct ref row!
            let mut cas_already_checked = false;
            if cmd.no_deref
                && !matches!(
                    effective_target,
                    UpdateRefBatchTarget::Head
                        | UpdateRefBatchTarget::RemoteHead { .. }
                        | UpdateRefBatchTarget::PseudoRef { .. }
                )
                && sqlite_read_symbolic_ref_in_conn(&txn, &eff_full_ref, req.worktree_id.as_deref())
                    .await?
                    .is_some()
            {
                if matches!(cmd.op, UpdateRefBatchOp::Create { .. }) {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection: UpdateRefBatchRejection::MustNotExist {
                            ref_name: full_ref,
                            actual: current_for_cas.unwrap_or_else(|| zero_oid.clone()),
                        },
                    });
                }
                if let Err(rejection) = update_ref_check_cas(
                    &full_ref,
                    expected_owned.as_ref(),
                    &current_for_cas,
                    req.hash_kind,
                ) {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection,
                    });
                }
                cas_already_checked = true;
                let _ = sqlite_delete_symbolic_ref_in_conn(
                    &txn,
                    &eff_full_ref,
                    req.worktree_id.as_deref(),
                )
                .await?;
                if new_value.is_none() {
                    let old_for_log = current_for_cas.clone().unwrap_or_else(|| zero_oid.clone());
                    reflog_writes.push(make_log(eff_full_ref, old_for_log, zero_oid.clone(), None));
                    outcomes.push(UpdateRefCommandOutcome {
                        old: current_for_cas,
                        new: None,
                    });
                    continue;
                }
            }

            match &effective_target {
                UpdateRefBatchTarget::LocalBranch { name } => {
                    if let Err(rejection) = sqlite_check_local_branch_guards(
                        &txn,
                        name,
                        &eff_full_ref,
                        req.worktree_id.as_deref(),
                    )
                    .await?
                    {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    let key = RefKey::LocalBranch { name: name.clone() };
                    let existing = find_ref_model_in_conn(&txn, &key).await?;
                    let current = if cas_already_checked {
                        current_for_cas.clone()
                    } else {
                        existing
                            .as_ref()
                            .filter(|m| !is_unborn_reserved_branch_model(m))
                            .and_then(|m| m.commit.clone())
                    };
                    if !cas_already_checked
                        && let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current,
                            req.hash_kind,
                        )
                    {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        match existing {
                            Some(row) => {
                                let mut active: reference::ActiveModel = row.into();
                                active.commit = Set(Some(new_oid.to_string()));
                                active.update(&txn).await.map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update local branch in batch",
                                        err,
                                    )
                                })?;
                            }
                            None => {
                                build_insert_model(&key, &RefTarget::Direct(new_oid.to_string()))
                                    .insert(&txn)
                                    .await
                                    .map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "insert local branch in batch",
                                            err,
                                        )
                                    })?;
                            }
                        }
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
                                req.worktree_id.clone(),
                            ));
                        }
                        outcomes.push(UpdateRefCommandOutcome {
                            old: current,
                            new: Some(new_oid.to_string()),
                        });
                    } else if let Some(row) = existing {
                        let old_oid = row.commit.clone().unwrap_or_else(|| zero_oid.clone());
                        row.delete(&txn).await.map_err(|err| {
                            map_sqlite_db_err(
                                DatabaseRole::Repository,
                                "delete local branch in batch",
                                err,
                            )
                        })?;
                        if let Err(err) = MetadataKv::delete_all_for_target_with_conn(
                            &txn,
                            MetadataScope::Branch,
                            name,
                        )
                        .await
                        {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(err.to_string()),
                            });
                        }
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
                                req.worktree_id.clone(),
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
                    let existing = sqlite_read_generic_ref_in_conn(&txn, name).await?;
                    let current = if cas_already_checked {
                        current_for_cas.clone()
                    } else {
                        existing.clone()
                    };
                    if !cas_already_checked
                        && let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current,
                            req.hash_kind,
                        )
                    {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        #[cfg(all(test, feature = "test-bridge-hooks"))]
                        if self.isolated
                            && let Err(e) = check_owner(&txn, name, false).await
                        {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(e.to_string()),
                            });
                        }
                        if let Err(err) =
                            sqlite_upsert_generic_ref_in_conn(&txn, name, new_oid).await
                        {
                            drop(txn);
                            return Ok(UpdateRefBatchOutcome::Rejected {
                                failed_index: Some(idx),
                                rejection: UpdateRefBatchRejection::Storage(err.to_string()),
                            });
                        }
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
                    } else if let Some(old_oid) = existing {
                        sqlite_delete_generic_ref_in_conn(&txn, name).await?;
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
                    let current =
                        sqlite_read_pseudo_ref_in_conn(&txn, name, req.worktree_id.as_deref())
                            .await?;
                    if let Err(rejection) = update_ref_check_cas(
                        &full_ref,
                        expected_owned.as_ref(),
                        &current,
                        req.hash_kind,
                    ) {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        sqlite_upsert_pseudo_ref_in_conn(
                            &txn,
                            name,
                            new_oid,
                            req.worktree_id.as_deref(),
                        )
                        .await?;
                        outcomes.push(UpdateRefCommandOutcome {
                            old: current,
                            new: Some(new_oid.to_string()),
                        });
                    } else if let Some(old_oid) = current {
                        sqlite_delete_pseudo_ref_in_conn(&txn, name, req.worktree_id.as_deref())
                            .await?;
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
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(idx),
                        rejection: UpdateRefBatchRejection::Storage(format!(
                            "cannot write direct OID to root symbolic ref '{name}'"
                        )),
                    });
                }
                UpdateRefBatchTarget::RemoteHead { remote } => {
                    let key = RefKey::RemoteHead {
                        remote: remote.clone(),
                    };
                    let existing = find_ref_model_in_conn(&txn, &key).await?;
                    if let Err(rejection) = update_ref_check_cas(
                        &full_ref,
                        expected_owned.as_ref(),
                        &current_for_cas,
                        req.hash_kind,
                    ) {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        let target = RefTarget::Direct(new_oid.to_string());
                        match existing {
                            Some(row) => {
                                let (name_col, commit_col) =
                                    encode_columns_for_update(&key, &target);
                                let mut active: reference::ActiveModel = row.into();
                                active.name = Set(name_col);
                                active.commit = Set(commit_col);
                                active.update(&txn).await.map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update remote HEAD in batch",
                                        err,
                                    )
                                })?;
                            }
                            None => {
                                build_insert_model(&key, &target)
                                    .insert(&txn)
                                    .await
                                    .map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "insert remote HEAD in batch",
                                            err,
                                        )
                                    })?;
                            }
                        }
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
                    } else if let Some(row) = existing {
                        let old_oid = current_for_cas.unwrap_or_else(|| zero_oid.clone());
                        row.delete(&txn).await.map_err(|err| {
                            map_sqlite_db_err(
                                DatabaseRole::Repository,
                                "delete remote HEAD in batch",
                                err,
                            )
                        })?;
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
                    let (key, existing, direct_current) =
                        match sqlite_resolve_remote_branch(&txn, remote, name).await? {
                            Ok(v) => v,
                            Err(rejection) => {
                                drop(txn);
                                return Ok(UpdateRefBatchOutcome::Rejected {
                                    failed_index: Some(idx),
                                    rejection,
                                });
                            }
                        };
                    let current = if cas_already_checked {
                        current_for_cas.clone()
                    } else {
                        direct_current
                    };
                    if !cas_already_checked
                        && let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current,
                            req.hash_kind,
                        )
                    {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        match existing {
                            Some(row) => {
                                let mut active: reference::ActiveModel = row.into();
                                active.commit = Set(Some(new_oid.to_string()));
                                active.update(&txn).await.map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update remote branch in batch",
                                        err,
                                    )
                                })?;
                            }
                            None => {
                                build_insert_model(&key, &RefTarget::Direct(new_oid.to_string()))
                                    .insert(&txn)
                                    .await
                                    .map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "insert remote branch in batch",
                                            err,
                                        )
                                    })?;
                            }
                        }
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
                    } else if let Some(row) = existing {
                        let old_oid = row.commit.clone().unwrap_or_else(|| zero_oid.clone());
                        row.delete(&txn).await.map_err(|err| {
                            map_sqlite_db_err(
                                DatabaseRole::Repository,
                                "delete remote branch in batch",
                                err,
                            )
                        })?;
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
                    let existing = find_ref_model_in_conn(&txn, &key).await?;
                    let current = if cas_already_checked {
                        current_for_cas.clone()
                    } else {
                        existing.as_ref().and_then(|m| m.commit.clone())
                    };
                    if !cas_already_checked
                        && let Err(rejection) = update_ref_check_cas(
                            &full_ref,
                            expected_owned.as_ref(),
                            &current,
                            req.hash_kind,
                        )
                    {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    if let Some(new_oid) = new_value {
                        created_or_updated_tags.push((idx, eff_full_ref.clone()));
                        match existing {
                            Some(row) => {
                                let mut active: reference::ActiveModel = row.into();
                                active.commit = Set(Some(new_oid.to_string()));
                                active.update(&txn).await.map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update tag in batch",
                                        err,
                                    )
                                })?;
                            }
                            None => {
                                build_insert_model(&key, &RefTarget::Direct(new_oid.to_string()))
                                    .insert(&txn)
                                    .await
                                    .map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "insert tag in batch",
                                            err,
                                        )
                                    })?;
                            }
                        }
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
                    } else if let Some(row) = existing {
                        let old_oid = row.commit.clone().unwrap_or_else(|| zero_oid.clone());
                        row.delete(&txn).await.map_err(|err| {
                            map_sqlite_db_err(DatabaseRole::Repository, "delete tag in batch", err)
                        })?;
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
                    // Reached for detached HEAD (deref or no-deref), `--no-deref HEAD`
                    // on attached/unborn/absent HEAD, and `-d HEAD` on detached/no-deref HEAD.
                    if let Err(rejection) = update_ref_check_cas(
                        REFLOG_HEAD_REF_NAME,
                        expected_owned.as_ref(),
                        &current_for_cas,
                        req.hash_kind,
                    ) {
                        drop(txn);
                        return Ok(UpdateRefBatchOutcome::Rejected {
                            failed_index: Some(idx),
                            rejection,
                        });
                    }
                    let key = RefKey::LocalHead {
                        worktree_id: req.worktree_id.clone(),
                    };
                    let existing = find_ref_model_in_conn(&txn, &key).await?;
                    if let Some(new_oid) = new_value {
                        let target = RefTarget::Direct(new_oid.to_string());
                        match existing {
                            Some(row) => {
                                let (name_col, commit_col) =
                                    encode_columns_for_update(&key, &target);
                                let mut active: reference::ActiveModel = row.into();
                                active.name = Set(name_col);
                                active.commit = Set(commit_col);
                                active.update(&txn).await.map_err(|err| {
                                    map_sqlite_db_err(
                                        DatabaseRole::Repository,
                                        "update HEAD in batch",
                                        err,
                                    )
                                })?;
                            }
                            None => {
                                build_insert_model(&key, &target)
                                    .insert(&txn)
                                    .await
                                    .map_err(|err| {
                                        map_sqlite_db_err(
                                            DatabaseRole::Repository,
                                            "insert HEAD in batch",
                                            err,
                                        )
                                    })?;
                            }
                        }
                        let old_for_log =
                            current_for_cas.clone().unwrap_or_else(|| zero_oid.clone());
                        reflog_writes.push(make_log(
                            REFLOG_HEAD_REF_NAME.to_string(),
                            old_for_log,
                            new_oid.to_string(),
                            req.worktree_id.clone(),
                        ));
                        outcomes.push(UpdateRefCommandOutcome {
                            old: current_for_cas,
                            new: Some(new_oid.to_string()),
                        });
                    } else if let Some(row) = existing {
                        let old_oid = current_for_cas.unwrap_or_else(|| zero_oid.clone());
                        row.delete(&txn).await.map_err(|err| {
                            map_sqlite_db_err(DatabaseRole::Repository, "delete HEAD in batch", err)
                        })?;
                        reflog_writes.push(make_log(
                            REFLOG_HEAD_REF_NAME.to_string(),
                            old_oid.clone(),
                            zero_oid.clone(),
                            req.worktree_id.clone(),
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

        if !created_or_updated_local.is_empty() {
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Branch))
                .filter(reference::Column::Remote.is_null())
                .all(&txn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "list local branches for D/F", err)
                })?;
            let live_names: Vec<String> = rows
                .into_iter()
                .filter(|r| !is_unborn_reserved_branch_model(r))
                .filter_map(|r| r.name)
                .collect();
            for (idx, branch_name) in &created_or_updated_local {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    branch_name,
                    live_names.iter().map(String::as_str),
                    Some(branch_name.as_str()),
                ) {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(*idx),
                        rejection: UpdateRefBatchRejection::NamespaceConflict {
                            ref_name: format!("refs/heads/{branch_name}"),
                            conflicting,
                        },
                    });
                }
            }
        }

        if !created_or_updated_tags.is_empty() {
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(ConfigKind::Tag))
                .all(&txn)
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "list tags for D/F", err)
                })?;
            let live_tags: Vec<String> = rows
                .into_iter()
                .filter_map(|r| r.name)
                .map(|n| {
                    if n.starts_with("refs/tags/") {
                        n
                    } else {
                        format!("refs/tags/{n}")
                    }
                })
                .collect();
            for (idx, tag_name) in &created_or_updated_tags {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    tag_name,
                    live_tags.iter().map(String::as_str),
                    Some(tag_name.as_str()),
                ) {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(*idx),
                        rejection: UpdateRefBatchRejection::NamespaceConflict {
                            ref_name: tag_name.clone(),
                            conflicting,
                        },
                    });
                }
            }
        }

        if !created_or_updated_generic.is_empty() || !created_or_updated_symref_shared.is_empty() {
            let generic_rows = sqlite_list_generic_refs_in_conn(&txn).await?;
            let live_generic: Vec<String> = generic_rows.into_iter().map(|(n, _)| n).collect();
            let sym_rows = match txn
                .query_all_raw(Statement::from_string(
                    txn.get_database_backend(),
                    "SELECT name FROM symbolic_reference WHERE worktree_id IS NULL AND substr(name, 1, 5) = 'refs/'"
                        .to_string(),
                ))
                .await
            {
                Ok(rows) => rows,
                Err(err)
                    if err
                        .to_string()
                        .contains("no such table: symbolic_reference") =>
                {
                    Vec::new()
                }
                Err(err) => {
                    drop(txn);
                    return Err(map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "list symbolic_reference for generic ref D/F check",
                        err,
                    ));
                }
            };
            let mut live_symrefs: Vec<String> = Vec::with_capacity(sym_rows.len());
            for row in sym_rows {
                let name: String = row.try_get_by_index(0).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode symbolic_reference name for generic ref D/F check",
                        err,
                    )
                })?;
                live_symrefs.push(name);
            }
            for (idx, generic_name) in &created_or_updated_generic {
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    generic_name,
                    live_generic.iter().map(String::as_str),
                    Some(generic_name.as_str()),
                ) {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(*idx),
                        rejection: UpdateRefBatchRejection::NamespaceConflict {
                            ref_name: generic_name.clone(),
                            conflicting,
                        },
                    });
                }
                if live_symrefs.iter().any(|s| s == generic_name)
                    || crate::internal::branch::find_df_conflict_branch(
                        generic_name,
                        live_symrefs.iter().map(String::as_str),
                        None,
                    )
                    .is_some()
                {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(*idx),
                        rejection: UpdateRefBatchRejection::Storage(format!(
                            "SY-14 guard: generic reference '{generic_name}' conflicts with symbolic_reference row"
                        )),
                    });
                }
            }
            for (idx, sym_name) in &created_or_updated_symref_shared {
                if live_generic.iter().any(|g| g == sym_name)
                    || crate::internal::branch::find_df_conflict_branch(
                        sym_name,
                        live_generic.iter().map(String::as_str),
                        None,
                    )
                    .is_some()
                {
                    drop(txn);
                    return Ok(UpdateRefBatchOutcome::Rejected {
                        failed_index: Some(*idx),
                        rejection: UpdateRefBatchRejection::Storage(format!(
                            "SY-14 guard: symbolic_reference '{sym_name}' conflicts with generic_reference row"
                        )),
                    });
                }
            }
        }

        for entry in reflog_writes {
            let active = reflog::ActiveModel {
                ref_name: Set(entry.ref_name),
                old_oid: Set(entry.old_oid),
                new_oid: Set(entry.new_oid),
                timestamp: Set(entry.timestamp),
                committer_name: Set(entry.committer_name),
                committer_email: Set(entry.committer_email),
                action: Set(entry.action),
                message: Set(entry.message),
                worktree_id: Set(entry.worktree_id),
                ..Default::default()
            };
            active.insert(&txn).await.map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "insert reflog in batch", err)
            })?;
        }

        if !req.notes_sync.is_empty()
            && let Err(rejection) = sqlite_apply_notes_sync_in_conn(&txn, &req.notes_sync).await?
        {
            drop(txn);
            return Ok(UpdateRefBatchOutcome::Rejected {
                failed_index: None,
                rejection,
            });
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit atomic update-ref batch transaction",
                err,
            )
        })?;

        Ok(UpdateRefBatchOutcome::Applied(outcomes))
    }

    async fn get_pseudo_ref(
        &self,
        name: &str,
        worktree_id: Option<&str>,
    ) -> StorageResult<Option<String>> {
        validate_non_empty_identifier(name, "pseudo-ref name")?;
        validate_worktree_filter(worktree_id)?;
        sqlite_read_pseudo_ref_in_conn(&self.conn, name, worktree_id).await
    }

    async fn list_pseudo_refs(
        &self,
        worktree_id: Option<&str>,
    ) -> StorageResult<Vec<(String, String)>> {
        validate_worktree_filter(worktree_id)?;
        let wt_key = worktree_id.unwrap_or("");
        let stmt = Statement::from_sql_and_values(
            self.conn.get_database_backend(),
            "SELECT name, target_oid FROM pseudo_reference WHERE COALESCE(worktree_id, '') = ? ORDER BY name ASC",
            [wt_key.into()],
        );
        let rows = match self.conn.query_all_raw(stmt).await {
            Ok(rows) => rows,
            Err(err) if err.to_string().contains("no such table: pseudo_reference") => {
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list pseudo_reference rows",
                    err,
                ));
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode pseudo_reference name",
                    err,
                )
            })?;
            let target_oid: String = row.try_get_by_index(1).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode pseudo_reference target_oid",
                    err,
                )
            })?;
            out.push((name, target_oid));
        }
        Ok(out)
    }

    async fn delete_worktree_pseudo_refs(&self, worktree_id: &str) -> StorageResult<usize> {
        self.ensure_writable()?;
        validate_non_empty_identifier(worktree_id, "worktree_id")?;
        let stmt = Statement::from_sql_and_values(
            self.conn.get_database_backend(),
            "DELETE FROM pseudo_reference WHERE worktree_id = ?",
            [worktree_id.into()],
        );
        match self.conn.execute_raw(stmt).await {
            Ok(exec) => Ok(exec.rows_affected() as usize),
            Err(err) if err.to_string().contains("no such table: pseudo_reference") => Ok(0),
            Err(err) => Err(map_sqlite_db_err(
                DatabaseRole::Repository,
                "delete worktree pseudo_reference rows",
                err,
            )),
        }
    }

    async fn list_symbolic_refs(
        &self,
        worktree_id: Option<&str>,
    ) -> StorageResult<Vec<(String, String)>> {
        validate_worktree_filter(worktree_id)?;
        let backend = self.conn.get_database_backend();
        let stmt = match worktree_id {
            None => Statement::from_string(
                backend,
                "SELECT name, target FROM symbolic_reference WHERE worktree_id IS NULL ORDER BY name ASC"
                    .to_string(),
            ),
            Some(wt) => Statement::from_sql_and_values(
                backend,
                "SELECT name, target FROM symbolic_reference \
                 WHERE (substr(name, 1, 5) = 'refs/' AND worktree_id IS NULL) \
                    OR (substr(name, 1, 5) <> 'refs/' AND worktree_id = ?) \
                 ORDER BY name ASC",
                [wt.into()],
            ),
        };
        let rows = match self.conn.query_all_raw(stmt).await {
            Ok(rows) => rows,
            Err(err)
                if err
                    .to_string()
                    .contains("no such table: symbolic_reference") =>
            {
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list symbolic_reference rows",
                    err,
                ));
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode symbolic_reference name",
                    err,
                )
            })?;
            let target: String = row.try_get_by_index(1).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode symbolic_reference target",
                    err,
                )
            })?;
            out.push((name, target));
        }
        Ok(out)
    }

    async fn get_generic_ref(&self, name: &str) -> StorageResult<Option<String>> {
        validate_non_empty_identifier(name, "generic ref name")?;
        sqlite_read_generic_ref_in_conn(&self.conn, name).await
    }

    async fn list_generic_refs(&self) -> StorageResult<Vec<(String, String)>> {
        sqlite_list_generic_refs_in_conn(&self.conn).await
    }

    async fn publish_commit_fenced_atomic(
        &self,
        req: &FencedCommitRequest,
    ) -> StorageResult<FencedCommitOutcome> {
        self.ensure_writable()?;
        validate_fenced_commit_request(req)?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin fenced commit publish transaction",
                err,
            )
        })?;
        let zero_oid = ObjectHash::zero_str(req.hash_kind);

        let scoped_head =
            match sqlite_read_scoped_head(&txn, req.worktree_id.as_deref(), req.hash_kind).await? {
                Ok(head) => head,
                Err(UpdateRefBatchRejection::Storage(detail)) => {
                    let _ = txn.rollback().await;
                    return Err(StorageBackendError::BackendInternal { detail });
                }
                Err(other) => {
                    let _ = txn.rollback().await;
                    return Err(StorageBackendError::BackendInternal {
                        detail: format!("failed to read scoped HEAD: {other:?}"),
                    });
                }
            };

        if let Some(expected_ref) = &req.expected_head_ref {
            let ref_matches = match (expected_ref, &scoped_head) {
                (FencedExpectedHeadRef::Branch(expected), RefTarget::Symbolic(actual)) => {
                    actual == expected
                }
                (FencedExpectedHeadRef::Detached, RefTarget::Direct(_)) => true,
                _ => false,
            };
            if !ref_matches {
                let _ = txn.rollback().await;
                return Ok(FencedCommitOutcome::FenceChanged {
                    detail: "HEAD reference drifted from expected commit fence".to_string(),
                });
            }
        }

        let (branch_opt, previous_oid, reflog_writes_plan) = match scoped_head {
            RefTarget::Symbolic(branch_name) => {
                let branch_key = RefKey::LocalBranch {
                    name: branch_name.clone(),
                };
                validate_ref_key(&branch_key)?;
                let existing_row = find_ref_model_in_conn(&txn, &branch_key).await?;
                let existing_oid = existing_row
                    .as_ref()
                    .filter(|m| !is_unborn_reserved_branch_model(m))
                    .and_then(|m| m.commit.clone());

                if let Some(expected_parent) = &req.expected_parent {
                    let parent_matches = match expected_parent {
                        FencedExpectedParent::Commit(oid) => {
                            existing_oid.as_deref() == Some(oid.as_str())
                        }
                        FencedExpectedParent::Unborn => existing_oid.is_none(),
                    };
                    if !parent_matches {
                        let _ = txn.rollback().await;
                        return Ok(FencedCommitOutcome::FenceChanged {
                            detail: format!(
                                "branch '{branch_name}' drifted from expected parent commit fence"
                            ),
                        });
                    }
                }

                let heads = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(ConfigKind::Head))
                    .filter(reference::Column::Remote.is_null())
                    .filter(reference::Column::Name.eq(&branch_name))
                    .all(&txn)
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "check branch checkout across worktrees in fenced commit",
                            err,
                        )
                    })?;
                if let Some(other) = heads
                    .into_iter()
                    .find(|row| row.worktree_id != req.worktree_id)
                {
                    let _ = txn.rollback().await;
                    return Ok(FencedCommitOutcome::CheckedOutElsewhere {
                        branch: branch_name,
                        worktree: other.worktree_id.unwrap_or_else(|| "(main)".to_string()),
                    });
                }

                let all_local_rows = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(ConfigKind::Branch))
                    .filter(reference::Column::Remote.is_null())
                    .all(&txn)
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(
                            DatabaseRole::Repository,
                            "list local branches for fenced commit D/F check",
                            err,
                        )
                    })?;
                let live_names: Vec<String> = all_local_rows
                    .into_iter()
                    .filter(|r| !is_unborn_reserved_branch_model(r))
                    .filter_map(|r| r.name)
                    .collect();
                if let Some(conflicting) = crate::internal::branch::find_df_conflict_branch(
                    &branch_name,
                    live_names.iter().map(String::as_str),
                    Some(branch_name.as_str()),
                ) {
                    let _ = txn.rollback().await;
                    return Err(StorageBackendError::RefNamespaceConflict {
                        target: branch_name,
                        conflicting,
                    });
                }

                let new_target = RefTarget::Direct(req.commit_id.clone());
                validate_ref_target(&branch_key, &new_target)?;
                match existing_row {
                    Some(row) => {
                        let mut active: reference::ActiveModel = row.into();
                        active.commit = Set(Some(req.commit_id.clone()));
                        active.update(&txn).await.map_err(|err| {
                            map_sqlite_db_err(
                                DatabaseRole::Repository,
                                "update local branch in fenced commit publish",
                                err,
                            )
                        })?;
                    }
                    None => {
                        build_insert_model(&branch_key, &new_target)
                            .insert(&txn)
                            .await
                            .map_err(|err| {
                                map_sqlite_db_err(
                                    DatabaseRole::Repository,
                                    "insert local branch in fenced commit publish",
                                    err,
                                )
                            })?;
                    }
                }

                let old_oid = existing_oid.clone().unwrap_or(zero_oid);
                let logs = vec![
                    (
                        REFLOG_HEAD_REF_NAME.to_string(),
                        old_oid.clone(),
                        req.worktree_id.clone(),
                    ),
                    (format!("refs/heads/{branch_name}"), old_oid, None),
                ];
                (Some(branch_name), existing_oid, logs)
            }
            RefTarget::Direct(current_oid) => {
                if let Some(expected_parent) = &req.expected_parent {
                    let parent_matches = match expected_parent {
                        FencedExpectedParent::Commit(oid) => current_oid == *oid,
                        FencedExpectedParent::Unborn => false,
                    };
                    if !parent_matches {
                        let _ = txn.rollback().await;
                        return Ok(FencedCommitOutcome::FenceChanged {
                            detail: "detached HEAD drifted from expected parent commit fence"
                                .to_string(),
                        });
                    }
                }
                let head_key = RefKey::LocalHead {
                    worktree_id: req.worktree_id.clone(),
                };
                validate_ref_key(&head_key)?;
                let Some(row) = find_ref_model_in_conn(&txn, &head_key).await? else {
                    let _ = txn.rollback().await;
                    return Err(StorageBackendError::BackendInternal {
                        detail: missing_local_head_detail(req.worktree_id.as_deref()),
                    });
                };
                let new_target = RefTarget::Direct(req.commit_id.clone());
                validate_ref_target(&head_key, &new_target)?;
                let (name_col, commit_col) = encode_columns_for_update(&head_key, &new_target);
                let mut active: reference::ActiveModel = row.into();
                active.name = Set(name_col);
                active.commit = Set(commit_col);
                active.update(&txn).await.map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "update detached HEAD in fenced commit publish",
                        err,
                    )
                })?;

                let logs = vec![(
                    REFLOG_HEAD_REF_NAME.to_string(),
                    current_oid.clone(),
                    req.worktree_id.clone(),
                )];
                (None, Some(current_oid), logs)
            }
        };

        let committer_name = match &req.reflog_meta.committer_name {
            Some(name) => name.clone(),
            None => match ConfigKv::get_with_conn(&txn, "user.name").await {
                Ok(Some(entry)) => entry.value,
                Ok(None) => "mega".to_string(),
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(map_sqlite_config_kv_err(
                        "read user.name for fenced commit reflog",
                        err,
                    ));
                }
            },
        };
        let committer_email = match &req.reflog_meta.committer_email {
            Some(email) => email.clone(),
            None => match ConfigKv::get_with_conn(&txn, "user.email").await {
                Ok(Some(entry)) => entry.value,
                Ok(None) => "admin@mega.org".to_string(),
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(map_sqlite_config_kv_err(
                        "read user.email for fenced commit reflog",
                        err,
                    ));
                }
            },
        };

        for (ref_name, old_oid, worktree_id) in reflog_writes_plan {
            let active = reflog::ActiveModel {
                ref_name: Set(ref_name),
                old_oid: Set(old_oid),
                new_oid: Set(req.commit_id.clone()),
                timestamp: Set(req.reflog_meta.timestamp),
                committer_name: Set(committer_name.clone()),
                committer_email: Set(committer_email.clone()),
                action: Set(req.reflog_meta.action.clone()),
                message: Set(req.reflog_meta.message.clone()),
                worktree_id: Set(worktree_id),
                ..Default::default()
            };
            active.insert(&txn).await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "insert reflog in fenced commit publish",
                    err,
                )
            })?;
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit fenced commit publish transaction",
                err,
            )
        })?;

        Ok(FencedCommitOutcome::Applied {
            branch: branch_opt,
            previous_oid,
        })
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

        if limit == Some(0) {
            return Ok(Vec::new());
        }

        let mut query = reflog::Entity::find().filter(reflog::Column::RefName.eq(ref_name));
        query = match worktree_id {
            Some(wt) => query.filter(reflog::Column::WorktreeId.eq(wt)),
            None => query.filter(reflog::Column::WorktreeId.is_null()),
        };
        query = query.order_by_desc(reflog::Column::Id);
        if let Some(max) = limit {
            query = query.limit(u64::try_from(max).unwrap_or(u64::MAX));
        }
        let rows = query
            .all(&self.conn)
            .await
            .map_err(|err| map_sqlite_db_err(DatabaseRole::Repository, "list reflog rows", err))?;

        Ok(rows
            .into_iter()
            .map(|row| ReflogEntry {
                id: row.id,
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
            .collect())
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

        let backend = self.conn.get_database_backend();
        let stmt = match worktree_id {
            Some(wt) => Statement::from_sql_and_values(
                backend,
                "SELECT \
                    (SELECT COUNT(*) FROM reflog WHERE ref_name = ? AND worktree_id = ?) AS total_count, \
                    r.id, r.ref_name, r.old_oid, r.new_oid, r.timestamp, \
                    r.committer_name, r.committer_email, r.action, r.message, r.worktree_id \
                 FROM (SELECT 1) AS _dummy \
                 LEFT JOIN ( \
                    SELECT id, ref_name, old_oid, new_oid, timestamp, \
                           committer_name, committer_email, action, message, worktree_id \
                    FROM reflog \
                    WHERE ref_name = ? AND worktree_id = ? \
                    ORDER BY id DESC \
                    LIMIT 1 \
                 ) AS r ON 1 = 1",
                [ref_name.into(), wt.into(), ref_name.into(), wt.into()],
            ),
            None => Statement::from_sql_and_values(
                backend,
                "SELECT \
                    (SELECT COUNT(*) FROM reflog WHERE ref_name = ? AND worktree_id IS NULL) AS total_count, \
                    r.id, r.ref_name, r.old_oid, r.new_oid, r.timestamp, \
                    r.committer_name, r.committer_email, r.action, r.message, r.worktree_id \
                 FROM (SELECT 1) AS _dummy \
                 LEFT JOIN ( \
                    SELECT id, ref_name, old_oid, new_oid, timestamp, \
                           committer_name, committer_email, action, message, worktree_id \
                    FROM reflog \
                    WHERE ref_name = ? AND worktree_id IS NULL \
                    ORDER BY id DESC \
                    LIMIT 1 \
                 ) AS r ON 1 = 1",
                [ref_name.into(), ref_name.into()],
            ),
        };
        let row = self
            .conn
            .query_one_raw(stmt)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "query reflog fence summary", err)
            })?
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "reflog fence summary query returned zero rows".to_string(),
            })?;
        let raw_count: i64 = row.try_get_by_index(0).map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "decode reflog fence count", err)
        })?;
        let count =
            usize::try_from(raw_count).map_err(|_| StorageBackendError::BackendInternal {
                detail: format!("reflog fence count out of range: {raw_count}"),
            })?;
        let latest_id: Option<i64> = row.try_get_by_index(1).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode reflog fence latest id",
                err,
            )
        })?;
        let latest = match latest_id {
            Some(id) => Some(ReflogEntry {
                id,
                ref_name: row.try_get_by_index(2).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode reflog fence ref_name",
                        err,
                    )
                })?,
                old_oid: row.try_get_by_index(3).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode reflog fence old_oid", err)
                })?,
                new_oid: row.try_get_by_index(4).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode reflog fence new_oid", err)
                })?,
                timestamp: row.try_get_by_index(5).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode reflog fence timestamp",
                        err,
                    )
                })?,
                committer_name: row.try_get_by_index(6).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode reflog fence committer_name",
                        err,
                    )
                })?,
                committer_email: row.try_get_by_index(7).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode reflog fence committer_email",
                        err,
                    )
                })?,
                action: row.try_get_by_index(8).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode reflog fence action", err)
                })?,
                message: row.try_get_by_index(9).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode reflog fence message", err)
                })?,
                worktree_id: row.try_get_by_index(10).map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "decode reflog fence worktree_id",
                        err,
                    )
                })?,
            }),
            None => None,
        };
        Ok((count, latest))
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
        let mut del = reflog::Entity::delete_many()
            .filter(reflog::Column::RefName.eq(ref_name))
            .filter(reflog::Column::Id.is_in(ids.iter().copied()));
        del = match worktree_id {
            Some(wt) => del.filter(reflog::Column::WorktreeId.eq(wt)),
            None => del.filter(reflog::Column::WorktreeId.is_null()),
        };
        let res = del.exec(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "delete reflog rows", err)
        })?;
        Ok(usize::try_from(res.rows_affected).unwrap_or(usize::MAX))
    }

    async fn list_all_reflogs(&self) -> StorageResult<Vec<ReflogEntry>> {
        let rows = reflog::Entity::find()
            .order_by_desc(reflog::Column::Id)
            .all(&self.conn)
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list all reflog rows", err)
            })?;
        Ok(rows
            .into_iter()
            .map(|row| ReflogEntry {
                id: row.id,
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
            .collect())
    }

    async fn prepare_bridge_publication(
        &self,
        operation_id: &str,
        commit_oid: &str,
    ) -> StorageResult<()> {
        self.ensure_writable()?;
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
        ensure_bridge_publication_table(&self.conn).await?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin prepare bridge publication transaction",
                err,
            )
        })?;
        let existing = query_bridge_publication_in_conn(&txn, operation_id).await?;
        match existing {
            Some(prev) if prev.commit_oid == commit_oid => {
                // Idempotent: keep `published` if already published, or `prepared`.
                drop(txn);
                return Ok(());
            }
            Some(_) => {
                return Err(StorageBackendError::BackendInternal {
                    detail: "bridge operation is already bound to a different commit".to_string(),
                });
            }
            None => {
                let backend = txn.get_database_backend();
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO agent_bridge_publication (operation_id, commit_oid, phase) VALUES (?, ?, 'prepared')",
                    [operation_id.into(), commit_oid.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "insert prepared agent_bridge_publication row",
                        err,
                    )
                })?;
            }
        }
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit prepare bridge publication transaction",
                err,
            )
        })?;
        Ok(())
    }

    async fn get_bridge_publication(
        &self,
        operation_id: &str,
    ) -> StorageResult<Option<BridgePublicationRecord>> {
        if operation_id.is_empty() || operation_id.contains('\0') {
            return Ok(None);
        }
        if self.read_only
            && !sqlite_schema_contains(&self.conn, "table", "agent_bridge_publication")
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "check agent_bridge_publication table existence",
                        err,
                    )
                })?
        {
            return Ok(None);
        }
        query_bridge_publication_in_conn(&self.conn, operation_id).await
    }

    async fn list_bridge_publications(&self) -> StorageResult<Vec<BridgePublicationRecord>> {
        if self.read_only
            && !sqlite_schema_contains(&self.conn, "table", "agent_bridge_publication")
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "check agent_bridge_publication table existence",
                        err,
                    )
                })?
        {
            return Ok(Vec::new());
        }
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT operation_id, commit_oid, phase FROM agent_bridge_publication ORDER BY operation_id ASC"
                    .to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list agent_bridge_publication rows",
                    err,
                )
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let op_id: String = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode bridge operation_id", err)
            })?;
            let commit_oid: String = row.try_get_by_index(1).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode bridge commit_oid", err)
            })?;
            let phase_str: String = row.try_get_by_index(2).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode bridge phase", err)
            })?;
            out.push(BridgePublicationRecord {
                operation_id: op_id,
                commit_oid,
                phase: BridgePublicationPhase::parse(&phase_str)?,
            });
        }
        Ok(out)
    }

    async fn upsert_object_index_batch(&self, records: &[ObjectIndexRecord]) -> StorageResult<()> {
        self.ensure_writable()?;
        for rec in records {
            validate_object_index_record(rec)?;
        }
        if records.is_empty() {
            return Ok(());
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin upsert_object_index_batch transaction",
                err,
            )
        })?;

        // Enforce the `object_obliteration` write fence across the entire batch
        // inside the same write transaction before mutating any row.
        let distinct_oids: BTreeSet<&str> = records.iter().map(|r| r.o_id.as_str()).collect();
        check_oids_not_obliterated_for_write_in_conn(&txn, &distinct_oids).await?;

        const UPSERT_CHUNK: usize = 150;
        let backend = txn.get_database_backend();
        for chunk in records.chunks(UPSERT_CHUNK) {
            let mut sql = String::from(
                "INSERT INTO object_index \
                 (o_id, o_type, o_size, repo_id, created_at, is_synced) VALUES ",
            );
            let mut values = Vec::with_capacity(chunk.len() * 6);
            for (idx, rec) in chunk.iter().enumerate() {
                if idx != 0 {
                    sql.push_str(", ");
                }
                sql.push_str("(?, ?, ?, ?, ?, ?)");
                values.extend([
                    Value::from(rec.o_id.clone()),
                    Value::from(rec.o_type.clone()),
                    Value::from(rec.o_size),
                    Value::from(rec.repo_id.clone()),
                    Value::from(rec.created_at),
                    Value::from(i32::from(rec.is_synced)),
                ]);
            }
            sql.push_str(
                " ON CONFLICT(repo_id, o_id) DO UPDATE SET \
                 o_type = CASE \
                   WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                    AND substr(object_index.o_type, 1, 6) != 'agent_' \
                   THEN excluded.o_type ELSE object_index.o_type END, \
                 o_size = CASE \
                   WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                    AND substr(object_index.o_type, 1, 6) != 'agent_' \
                   THEN excluded.o_size ELSE object_index.o_size END, \
                 is_synced = CASE \
                   WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                    AND substr(object_index.o_type, 1, 6) != 'agent_' \
                   THEN 0 ELSE object_index.is_synced END",
            );
            txn.execute_raw(Statement::from_sql_and_values(backend, sql, values))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "upsert object_index batch chunk",
                        err,
                    )
                })?;
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit upsert_object_index_batch transaction",
                err,
            )
        })?;
        Ok(())
    }

    async fn get_object_index(
        &self,
        repo_id: &str,
        o_id: &str,
    ) -> StorageResult<Option<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        validate_hex_oid(o_id, "object_index o_id")?;
        let backend = self.conn.get_database_backend();
        // Single SQL statement guarantees atomic MVCC snapshot visibility across
        // both `object_obliteration` and `object_index` on read-only & read-write connections.
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT \
                   (SELECT state FROM object_obliteration WHERE oid = ? LIMIT 1) AS fence_state, \
                   oi.repo_id, oi.o_id, oi.o_type, oi.o_size, oi.created_at, oi.is_synced \
                 FROM (SELECT 1) AS _probe \
                 LEFT JOIN object_index oi ON oi.repo_id = ? AND oi.o_id = ?",
                [o_id.into(), repo_id.into(), o_id.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "get fenced object_index row", err)
            })?
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "fenced object_index probe query returned zero rows".to_string(),
            })?;

        let fence_state: Option<String> = row.try_get_by_index(0).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode object_obliteration fence_state",
                err,
            )
        })?;
        if let Some(state_str) = fence_state {
            let state = ObliterationState::parse(&state_str)?;
            return Err(obliteration_fenced_read_error(state));
        }

        let found_repo: Option<String> = row.try_get_by_index(1).map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "decode object_index repo_id", err)
        })?;
        let Some(found_repo) = found_repo else {
            return Ok(None);
        };
        let found_oid: String = row.try_get_by_index(2).map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_id", err)
        })?;
        let o_type: String = row.try_get_by_index(3).map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_type", err)
        })?;
        let o_size: i64 = row.try_get_by_index(4).map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_size", err)
        })?;
        let created_at: i64 = row.try_get_by_index(5).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode object_index created_at",
                err,
            )
        })?;
        let is_synced: i32 = row.try_get_by_index(6).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode object_index is_synced",
                err,
            )
        })?;
        Ok(Some(ObjectIndexRecord {
            repo_id: found_repo,
            o_id: found_oid,
            o_type,
            o_size,
            created_at,
            is_synced: is_synced != 0,
        }))
    }

    async fn get_object_index_preserved_address(
        &self,
        repo_id: &str,
        o_id: &str,
    ) -> StorageResult<Option<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        validate_hex_oid(o_id, "object_index o_id")?;
        let backend = self.conn.get_database_backend();
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT repo_id, o_id, o_type, o_size, created_at, is_synced \
                 FROM object_index WHERE repo_id = ? AND o_id = ?",
                [repo_id.into(), o_id.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "get preserved object_index address",
                    err,
                )
            })?;
        let Some(row) = row else {
            return Ok(None);
        };
        decode_object_index_row(&row).map(Some)
    }

    async fn list_object_index_by_repo(
        &self,
        repo_id: &str,
        synced_filter: Option<bool>,
    ) -> StorageResult<Vec<ObjectIndexRecord>> {
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        let backend = self.conn.get_database_backend();
        let stmt = match synced_filter {
            Some(synced) => Statement::from_sql_and_values(
                backend,
                "SELECT oi.repo_id, oi.o_id, oi.o_type, oi.o_size, oi.created_at, oi.is_synced \
                 FROM object_index oi \
                 WHERE oi.repo_id = ? AND oi.is_synced = ? \
                   AND NOT EXISTS (SELECT 1 FROM object_obliteration ob WHERE ob.oid = oi.o_id) \
                 ORDER BY oi.o_id ASC",
                [repo_id.into(), i32::from(synced).into()],
            ),
            None => Statement::from_sql_and_values(
                backend,
                "SELECT oi.repo_id, oi.o_id, oi.o_type, oi.o_size, oi.created_at, oi.is_synced \
                 FROM object_index oi \
                 WHERE oi.repo_id = ? \
                   AND NOT EXISTS (SELECT 1 FROM object_obliteration ob WHERE ob.oid = oi.o_id) \
                 ORDER BY oi.o_id ASC",
                [repo_id.into()],
            ),
        };
        let rows = self.conn.query_all_raw(stmt).await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "list object_index rows", err)
        })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_object_index_row(&row)?);
        }
        Ok(out)
    }

    async fn mark_object_index_synced(
        &self,
        repo_id: &str,
        o_ids: &[String],
    ) -> StorageResult<usize> {
        self.ensure_writable()?;
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        for oid in o_ids {
            validate_hex_oid(oid, "object_index o_id")?;
        }
        if o_ids.is_empty() {
            return Ok(0);
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin mark_object_index_synced transaction",
                err,
            )
        })?;
        let distinct_oids: BTreeSet<&str> = o_ids.iter().map(String::as_str).collect();
        check_oids_not_obliterated_for_write_in_conn(&txn, &distinct_oids).await?;

        let backend = txn.get_database_backend();
        let mut updated = 0usize;
        let ordered: Vec<&str> = distinct_oids.into_iter().collect();
        for chunk in ordered.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "UPDATE object_index SET is_synced = 1 \
                 WHERE repo_id = ? AND is_synced = 0 AND o_id IN ({placeholders})"
            );
            let mut values = Vec::with_capacity(chunk.len() + 1);
            values.push(Value::from(repo_id.to_string()));
            for oid in chunk {
                values.push(Value::from((*oid).to_string()));
            }
            let res = txn
                .execute_raw(Statement::from_sql_and_values(backend, sql, values))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "mark object_index synced", err)
                })?;
            updated += usize::try_from(res.rows_affected()).unwrap_or(usize::MAX);
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit mark_object_index_synced transaction",
                err,
            )
        })?;
        Ok(updated)
    }

    async fn delete_object_index_rows(
        &self,
        repo_id: &str,
        o_ids: &[String],
    ) -> StorageResult<usize> {
        self.ensure_writable()?;
        validate_non_empty_identifier(repo_id, "object_index repo_id")?;
        if o_ids.is_empty() {
            return Ok(0);
        }
        let backend = self.conn.get_database_backend();
        let mut deleted = 0usize;
        for chunk in o_ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql =
                format!("DELETE FROM object_index WHERE repo_id = ? AND o_id IN ({placeholders})");
            let mut values = Vec::with_capacity(chunk.len() + 1);
            values.push(Value::from(repo_id.to_string()));
            for oid in chunk {
                values.push(Value::from(oid.clone()));
            }
            let res = self
                .conn
                .execute_raw(Statement::from_sql_and_values(backend, sql, values))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete object_index rows", err)
                })?;
            deleted += usize::try_from(res.rows_affected()).unwrap_or(usize::MAX);
        }
        Ok(deleted)
    }

    async fn begin_object_obliteration(
        &self,
        req: &ObliterationRequest,
    ) -> StorageResult<ObjectObliterationRecord> {
        self.ensure_writable()?;
        validate_obliteration_request(req)?;
        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin object_obliteration transaction",
                err,
            )
        })?;
        let backend = txn.get_database_backend();
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR IGNORE INTO object_obliteration \
             (oid, hash_kind, state, reason, actor, approval_source, requested_at, tombstone_written_at, payload_deleted_at, updated_at) \
             VALUES (?, ?, 'obliterating', ?, ?, ?, ?, ?, NULL, ?)",
            [
                req.oid.clone().into(),
                req.hash_kind.as_str().into(),
                req.reason.clone().into(),
                req.actor.clone().into(),
                req.approval_source.clone().into(),
                req.recorded_at.clone().into(),
                req.recorded_at.clone().into(),
                req.recorded_at.clone().into(),
            ],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "insert object_obliteration tombstone",
                err,
            )
        })?;

        let record = query_obliteration_by_oid_and_kind(&txn, &req.oid, req.hash_kind)
            .await?
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "object_obliteration tombstone was not visible after insert".to_string(),
            })?;
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit object_obliteration transaction",
                err,
            )
        })?;
        Ok(record)
    }

    async fn mark_object_obliterated(
        &self,
        oid: &str,
        hash_kind: ObjectHashKind,
        deleted_at: &str,
    ) -> StorageResult<ObjectObliterationRecord> {
        self.ensure_writable()?;
        validate_oid_for_hash_kind(oid, hash_kind)?;
        validate_non_empty_identifier(deleted_at, "obliteration deleted_at")?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin mark_object_obliterated transaction",
                err,
            )
        })?;
        let Some(existing) = query_obliteration_by_oid_and_kind(&txn, oid, hash_kind).await? else {
            return Err(StorageBackendError::NotFound {
                resource: "object_obliteration tombstone".to_string(),
            });
        };
        if existing.state == ObliterationState::Obliterated {
            drop(txn);
            return Ok(existing);
        }
        let backend = txn.get_database_backend();
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "UPDATE object_obliteration \
             SET state = 'obliterated', payload_deleted_at = ?, updated_at = ? \
             WHERE oid = ? AND hash_kind = ?",
            [
                deleted_at.into(),
                deleted_at.into(),
                oid.into(),
                hash_kind.as_str().into(),
            ],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "update object_obliteration to obliterated",
                err,
            )
        })?;

        let updated = query_obliteration_by_oid_and_kind(&txn, oid, hash_kind)
            .await?
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "object_obliteration tombstone disappeared after finalize".to_string(),
            })?;
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit mark_object_obliterated transaction",
                err,
            )
        })?;
        Ok(updated)
    }

    async fn get_object_obliteration(
        &self,
        oid: &str,
    ) -> StorageResult<Option<ObjectObliterationRecord>> {
        validate_hex_oid(oid, "object_obliteration oid")?;
        let backend = self.conn.get_database_backend();
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT oid, hash_kind, state, reason, actor, approval_source, \
                        requested_at, tombstone_written_at, payload_deleted_at, updated_at \
                 FROM object_obliteration WHERE oid = ? ORDER BY hash_kind ASC LIMIT 1",
                [oid.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "query object_obliteration by oid",
                    err,
                )
            })?;
        match row {
            Some(row) => decode_obliteration_row(&row).map(Some),
            None => Ok(None),
        }
    }

    async fn is_object_obliterated(&self, oid: &str) -> StorageResult<bool> {
        Ok(self.get_object_obliteration(oid).await?.is_some())
    }

    async fn list_incomplete_obliterations(&self) -> StorageResult<Vec<ObjectObliterationRecord>> {
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT oid, hash_kind, state, reason, actor, approval_source, \
                        requested_at, tombstone_written_at, payload_deleted_at, updated_at \
                 FROM object_obliteration WHERE state = 'obliterating' \
                 ORDER BY oid ASC, hash_kind ASC"
                    .to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list incomplete object_obliteration rows",
                    err,
                )
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_obliteration_row(&row)?);
        }
        Ok(out)
    }

    async fn list_obliterated_oids(&self) -> StorageResult<Vec<String>> {
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT DISTINCT oid FROM object_obliteration ORDER BY oid ASC".to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list obliterated OIDs", err)
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode obliterated oid", err)
            })?);
        }
        Ok(out)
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
        // committed while `read_payload` ran, discard the bytes (or replace a
        // post-unlink error) and fail closed with the obliteration fence error.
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

        self.ensure_writable()?;
        validate_object_index_record(record)?;

        let state = Arc::new(Mutex::new(CancelState::Pending));
        let mut guard = CancelOnDrop {
            state: Arc::clone(&state),
            armed: true,
        };
        let worker_state = Arc::clone(&state);
        let conn = self.conn.clone();
        let rec = record.clone();

        // Own the SQLite `BEGIN IMMEDIATE` transaction inside a spawned worker
        // task rather than the caller's future. If the caller cancels or drops
        // this future while `write_payload` is running, the worker keeps the
        // SQLite write lock held until `write_payload` returns, and only then
        // rolls back the transaction — preventing any concurrent obliteration
        // from interleaving with an in-flight payload write.
        let worker = tokio::spawn(async move {
            let is_cancelled = || -> bool {
                worker_state
                    .lock()
                    .map(|s| *s == CancelState::Cancelled)
                    .unwrap_or(true)
            };
            if is_cancelled() {
                return Err(StorageBackendError::BackendInternal {
                    detail: "sqlite fenced object write cancelled before starting".to_string(),
                });
            }

            let txn = begin_write_transaction(&conn).await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "begin run_fenced_object_write transaction",
                    err,
                )
            })?;

            if is_cancelled() {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: "sqlite fenced object write cancelled after acquiring write lock"
                        .to_string(),
                });
            }

            let mut distinct = BTreeSet::new();
            distinct.insert(rec.o_id.as_str());
            if let Err(err) = check_oids_not_obliterated_for_write_in_conn(&txn, &distinct).await {
                let _ = txn.rollback().await;
                return Err(err);
            }

            if is_cancelled() {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: "sqlite fenced object write cancelled before payload write".to_string(),
                });
            }

            // Move `txn` ownership onto the blocking OS thread alongside
            // `write_payload` so SQLite's `BEGIN IMMEDIATE` write lock remains
            // held until `write_payload` exits — even if the caller cancels the
            // future AND the originating Tokio runtime executes
            // `shutdown_background()` or `shutdown_timeout()`.
            let (txn, payload_res) = tokio::task::spawn_blocking(move || {
                let res = write_payload();
                (txn, res)
            })
            .await
            .map_err(|err| StorageBackendError::BackendInternal {
                detail: format!("fenced object write task failed: {err}"),
            })?;

            if let Err(err) = payload_res {
                let _ = txn.rollback().await;
                return Err(err);
            }

            if is_cancelled() {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: "sqlite fenced object write cancelled during payload write".to_string(),
                });
            }

            let backend = txn.get_database_backend();
            if let Err(err) = txn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO object_index \
                     (o_id, o_type, o_size, repo_id, created_at, is_synced) VALUES (?, ?, ?, ?, ?, ?) \
                     ON CONFLICT(repo_id, o_id) DO UPDATE SET \
                       o_type = CASE \
                         WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                          AND substr(object_index.o_type, 1, 6) != 'agent_' \
                         THEN excluded.o_type ELSE object_index.o_type END, \
                       o_size = CASE \
                         WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                          AND substr(object_index.o_type, 1, 6) != 'agent_' \
                         THEN excluded.o_size ELSE object_index.o_size END, \
                       is_synced = CASE \
                         WHEN substr(excluded.o_type, 1, 6) = 'agent_' \
                          AND substr(object_index.o_type, 1, 6) != 'agent_' \
                         THEN 0 ELSE object_index.is_synced END",
                    [
                        Value::from(rec.o_id.clone()),
                        Value::from(rec.o_type.clone()),
                        Value::from(rec.o_size),
                        Value::from(rec.repo_id.clone()),
                        Value::from(rec.created_at),
                        Value::from(i32::from(rec.is_synced)),
                    ],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "upsert fenced object_index row",
                        err,
                    )
                })
            {
                let _ = txn.rollback().await;
                return Err(err);
            }

            let cancelled_before_commit = {
                let mut st =
                    worker_state
                        .lock()
                        .map_err(|_| StorageBackendError::BackendInternal {
                            detail: "sqlite fenced write cancellation state poisoned".to_string(),
                        })?;
                if *st == CancelState::Cancelled {
                    true
                } else {
                    *st = CancelState::Committing;
                    false
                }
            };
            if cancelled_before_commit {
                let _ = txn.rollback().await;
                return Err(StorageBackendError::BackendInternal {
                    detail: "sqlite fenced object write cancelled before commit".to_string(),
                });
            }

            txn.commit().await.map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "commit run_fenced_object_write transaction",
                    err,
                )
            })?;
            Ok(())
        });

        let result = worker
            .await
            .map_err(|err| StorageBackendError::BackendInternal {
                detail: format!("sqlite fenced object write worker failed: {err}"),
            })?;
        guard.armed = false;
        result
    }

    async fn get_note(&self, notes_ref: &str, object: &str) -> StorageResult<Option<NoteRecord>> {
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        let blob = find_note_blob_in_conn(&self.conn, notes_ref, object).await?;
        Ok(blob.map(|blob| NoteRecord {
            notes_ref: notes_ref.to_string(),
            object: object.to_string(),
            blob,
        }))
    }

    async fn list_notes(&self, notes_ref: &str) -> StorageResult<Vec<NoteRecord>> {
        validate_notes_ref(notes_ref)?;
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                "SELECT notes_ref, object, blob FROM notes WHERE notes_ref = ? ORDER BY object ASC",
                [notes_ref.into()],
            ))
            .await
            .map_err(|err| map_sqlite_db_err(DatabaseRole::Repository, "list notes rows", err))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(NoteRecord {
                notes_ref: row.try_get_by_index(0).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note notes_ref", err)
                })?,
                object: row.try_get_by_index(1).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note object", err)
                })?,
                blob: row.try_get_by_index(2).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note blob", err)
                })?,
            });
        }
        Ok(out)
    }

    async fn list_all_notes(&self) -> StorageResult<Vec<NoteRecord>> {
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT notes_ref, object, blob FROM notes ORDER BY notes_ref ASC, object ASC"
                    .to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list all notes rows", err)
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(NoteRecord {
                notes_ref: row.try_get_by_index(0).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note notes_ref", err)
                })?,
                object: row.try_get_by_index(1).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note object", err)
                })?,
                blob: row.try_get_by_index(2).map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "decode note blob", err)
                })?,
            });
        }
        Ok(out)
    }

    async fn put_note(
        &self,
        notes_ref: &str,
        object: &str,
        blob: &str,
        overwrite: bool,
    ) -> StorageResult<NoteWriteOutcome> {
        self.ensure_writable()?;
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        validate_hex_oid(blob, "note blob OID")?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "begin put_note transaction", err)
        })?;
        let existing = find_note_blob_in_conn(&txn, notes_ref, object).await?;
        let backend = txn.get_database_backend();
        let outcome = match existing {
            None => {
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
                    [notes_ref.into(), object.into(), blob.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "insert note row", err)
                })?;
                NoteWriteOutcome::Inserted
            }
            Some(existing_blob) if !overwrite => {
                drop(txn);
                return Ok(NoteWriteOutcome::AlreadyExists { existing_blob });
            }
            Some(previous_blob) => {
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "UPDATE notes SET blob = ? WHERE notes_ref = ? AND object = ?",
                    [blob.into(), notes_ref.into(), object.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "update note row", err)
                })?;
                NoteWriteOutcome::Replaced { previous_blob }
            }
        };
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(DatabaseRole::Repository, "commit put_note transaction", err)
        })?;
        Ok(outcome)
    }

    async fn remove_note_cas(
        &self,
        notes_ref: &str,
        object: &str,
        expected_blob: Option<&str>,
    ) -> StorageResult<bool> {
        self.ensure_writable()?;
        validate_notes_ref(notes_ref)?;
        validate_hex_oid(object, "note object OID")?;
        if let Some(exp) = expected_blob {
            validate_hex_oid(exp, "note expected_blob OID")?;
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin remove_note_cas transaction",
                err,
            )
        })?;
        let backend = txn.get_database_backend();
        let res = match expected_blob {
            Some(exp) => txn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM notes WHERE notes_ref = ? AND object = ? AND blob = ?",
                    [notes_ref.into(), object.into(), exp.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete note row cas", err)
                })?,
            None => txn
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM notes WHERE notes_ref = ? AND object = ?",
                    [notes_ref.into(), object.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "delete note row", err)
                })?,
        };
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit remove_note_cas transaction",
                err,
            )
        })?;
        Ok(res.rows_affected() > 0)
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
        self.ensure_writable()?;
        for (notes_ref, op) in ops {
            validate_notes_ref(notes_ref)?;
            validate_note_cas_op(op)?;
        }
        if ops.is_empty() {
            return Ok(NoteBatchOutcome::Applied {
                inserted: 0,
                updated: 0,
                deleted: 0,
            });
        }

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin apply_multi_ref_notes_cas_batch transaction",
                err,
            )
        })?;
        let backend = txn.get_database_backend();
        let mut inserted = 0usize;
        let mut updated = 0usize;
        let mut deleted = 0usize;

        for (notes_ref, op) in ops {
            match op {
                NoteCasOp::InsertIfAbsent { object, blob } => {
                    if let Some(actual) = find_note_blob_in_conn(&txn, notes_ref, object).await? {
                        drop(txn);
                        return Ok(NoteBatchOutcome::CasConflict {
                            object: object.clone(),
                            actual_blob: Some(actual),
                        });
                    }
                    txn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
                        [
                            notes_ref.clone().into(),
                            object.clone().into(),
                            blob.clone().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "batch insert note row", err)
                    })?;
                    inserted += 1;
                }
                NoteCasOp::UpdateIfMatches {
                    object,
                    expected_blob,
                    new_blob,
                } => {
                    let actual = find_note_blob_in_conn(&txn, notes_ref, object).await?;
                    if actual.as_deref() != Some(expected_blob.as_str()) {
                        drop(txn);
                        return Ok(NoteBatchOutcome::CasConflict {
                            object: object.clone(),
                            actual_blob: actual,
                        });
                    }
                    txn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "UPDATE notes SET blob = ? WHERE notes_ref = ? AND object = ? AND blob = ?",
                        [
                            new_blob.clone().into(),
                            notes_ref.clone().into(),
                            object.clone().into(),
                            expected_blob.clone().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "batch update note row", err)
                    })?;
                    updated += 1;
                }
                NoteCasOp::DeleteIfMatches {
                    object,
                    expected_blob,
                } => {
                    let actual = find_note_blob_in_conn(&txn, notes_ref, object).await?;
                    if actual.as_deref() != Some(expected_blob.as_str()) {
                        drop(txn);
                        return Ok(NoteBatchOutcome::CasConflict {
                            object: object.clone(),
                            actual_blob: actual,
                        });
                    }
                    txn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "DELETE FROM notes WHERE notes_ref = ? AND object = ? AND blob = ?",
                        [
                            notes_ref.clone().into(),
                            object.clone().into(),
                            expected_blob.clone().into(),
                        ],
                    ))
                    .await
                    .map_err(|err| {
                        map_sqlite_db_err(DatabaseRole::Repository, "batch delete note row", err)
                    })?;
                    deleted += 1;
                }
            }
        }

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit apply_multi_ref_notes_cas_batch transaction",
                err,
            )
        })?;
        Ok(NoteBatchOutcome::Applied {
            inserted,
            updated,
            deleted,
        })
    }

    async fn get_revision_ordinal_meta(
        &self,
        ref_name: &str,
    ) -> StorageResult<Option<RevisionOrdinalMeta>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        query_revision_ordinal_meta_in_conn(&self.conn, ref_name).await
    }

    async fn list_revision_ordinal_metas(&self) -> StorageResult<Vec<RevisionOrdinalMeta>> {
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT ref_name, tip_oid, replace_sig, max_ordinal, built_at \
                 FROM revision_ordinal_meta ORDER BY ref_name ASC"
                    .to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list revision_ordinal_meta rows",
                    err,
                )
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(decode_revision_ordinal_meta_row(&row)?);
        }
        Ok(out)
    }

    async fn replace_revision_ordinals(
        &self,
        meta: &RevisionOrdinalMeta,
        entries: &[(i64, String)],
    ) -> StorageResult<()> {
        self.ensure_writable()?;
        validate_revision_ordinal_entries(meta, entries)?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin replace_revision_ordinals transaction",
                err,
            )
        })?;
        let backend = txn.get_database_backend();
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM revision_ordinal WHERE ref_name = ?",
            [meta.ref_name.clone().into()],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "clear revision_ordinal rows for rebuild",
                err,
            )
        })?;

        insert_revision_ordinal_rows_in_conn(&txn, &meta.ref_name, entries).await?;
        upsert_revision_ordinal_meta_in_conn(&txn, meta).await?;

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit replace_revision_ordinals transaction",
                err,
            )
        })?;
        Ok(())
    }

    async fn append_revision_ordinals(
        &self,
        ref_name: &str,
        expected_tip_oid: &str,
        expected_replace_sig: &str,
        new_meta: &RevisionOrdinalMeta,
        suffix_oids: &[String],
    ) -> StorageResult<RevisionOrdinalAppendOutcome> {
        self.ensure_writable()?;
        validate_revision_ordinal_append(
            ref_name,
            expected_tip_oid,
            expected_replace_sig,
            new_meta,
            suffix_oids,
        )?;

        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin append_revision_ordinals transaction",
                err,
            )
        })?;
        let actual = query_revision_ordinal_meta_in_conn(&txn, ref_name).await?;
        let Some(existing) = actual else {
            drop(txn);
            return Ok(RevisionOrdinalAppendOutcome::Stale { actual: None });
        };
        if existing.tip_oid != expected_tip_oid || existing.replace_sig != expected_replace_sig {
            drop(txn);
            return Ok(RevisionOrdinalAppendOutcome::Stale {
                actual: Some(existing),
            });
        }
        let suffix_len =
            i64::try_from(suffix_oids.len()).map_err(|_| StorageBackendError::BackendInternal {
                detail: "revision_ordinal suffix count overflowed i64".to_string(),
            })?;
        let expected_new_max = existing
            .max_ordinal
            .checked_add(suffix_len)
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "revision_ordinal max_ordinal overflowed i64".to_string(),
            })?;
        if new_meta.max_ordinal != expected_new_max {
            return Err(StorageBackendError::BackendInternal {
                detail:
                    "revision_ordinal append new_meta.max_ordinal does not match existing + suffix"
                        .to_string(),
            });
        }

        let mut rows = Vec::with_capacity(suffix_oids.len());
        let mut ord = existing.max_ordinal;
        for oid in suffix_oids {
            ord += 1;
            rows.push((ord, oid.clone()));
        }
        insert_revision_ordinal_rows_in_conn(&txn, ref_name, &rows).await?;
        upsert_revision_ordinal_meta_in_conn(&txn, new_meta).await?;

        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit append_revision_ordinals transaction",
                err,
            )
        })?;
        Ok(RevisionOrdinalAppendOutcome::Applied {
            meta: new_meta.clone(),
        })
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
        let backend = self.conn.get_database_backend();
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT oid FROM revision_ordinal WHERE ref_name = ? AND ordinal = ? LIMIT 1",
                [ref_name.into(), ordinal.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "query revision_ordinal by ordinal",
                    err,
                )
            })?;
        match row {
            Some(row) => row.try_get_by_index::<String>(0).map(Some).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode revision_ordinal oid", err)
            }),
            None => Ok(None),
        }
    }

    async fn find_revision_ordinal_by_oid(
        &self,
        ref_name: &str,
        oid: &str,
    ) -> StorageResult<Option<i64>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        validate_hex_oid(oid, "revision_ordinal oid")?;
        let backend = self.conn.get_database_backend();
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT ordinal FROM revision_ordinal WHERE ref_name = ? AND oid = ? LIMIT 1",
                [ref_name.into(), oid.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "query revision_ordinal by oid",
                    err,
                )
            })?;
        match row {
            Some(row) => row.try_get_by_index::<i64>(0).map(Some).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode revision_ordinal ordinal",
                    err,
                )
            }),
            None => Ok(None),
        }
    }

    async fn list_revision_ordinals(&self, ref_name: &str) -> StorageResult<Vec<(i64, String)>> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        let backend = self.conn.get_database_backend();
        let rows = self
            .conn
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                "SELECT ordinal, oid FROM revision_ordinal WHERE ref_name = ? ORDER BY ordinal ASC",
                [ref_name.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "list revision_ordinal rows", err)
            })?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let ordinal: i64 = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode revision_ordinal ordinal",
                    err,
                )
            })?;
            let oid: String = row.try_get_by_index(1).map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "decode revision_ordinal oid", err)
            })?;
            out.push((ordinal, oid));
        }
        Ok(out)
    }

    async fn count_revision_ordinals(&self, ref_name: &str) -> StorageResult<u64> {
        validate_non_empty_identifier(ref_name, "revision_ordinal ref_name")?;
        let backend = self.conn.get_database_backend();
        let row = self
            .conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT COUNT(*) FROM revision_ordinal WHERE ref_name = ?",
                [ref_name.into()],
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(DatabaseRole::Repository, "count revision_ordinal rows", err)
            })?
            .ok_or_else(|| StorageBackendError::BackendInternal {
                detail: "count revision_ordinal query returned zero rows".to_string(),
            })?;
        let count: i64 = row.try_get_by_index(0).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal count",
                err,
            )
        })?;
        u64::try_from(count).map_err(|_| StorageBackendError::BackendInternal {
            detail: "revision_ordinal count was negative".to_string(),
        })
    }

    async fn prune_revision_ordinals_except(&self, live_refs: &[String]) -> StorageResult<usize> {
        self.ensure_writable()?;
        for r in live_refs {
            validate_non_empty_identifier(r, "revision_ordinal live ref")?;
        }
        let live_set: BTreeSet<&str> = live_refs.iter().map(String::as_str).collect();
        let txn = begin_write_transaction(&self.conn).await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "begin prune_revision_ordinals_except transaction",
                err,
            )
        })?;
        let backend = txn.get_database_backend();
        let rows = txn
            .query_all_raw(Statement::from_string(
                backend,
                "SELECT ref_name FROM revision_ordinal_meta ORDER BY ref_name ASC".to_string(),
            ))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "list revision_ordinal_meta refs for prune",
                    err,
                )
            })?;
        let mut pruned = 0usize;
        for row in rows {
            let ref_name: String = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode revision_ordinal_meta ref_name",
                    err,
                )
            })?;
            if !live_set.contains(ref_name.as_str()) {
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM revision_ordinal WHERE ref_name = ?",
                    [ref_name.clone().into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(DatabaseRole::Repository, "prune revision_ordinal rows", err)
                })?;
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM revision_ordinal_meta WHERE ref_name = ?",
                    [ref_name.into()],
                ))
                .await
                .map_err(|err| {
                    map_sqlite_db_err(
                        DatabaseRole::Repository,
                        "prune revision_ordinal_meta row",
                        err,
                    )
                })?;
                pruned += 1;
            }
        }
        txn.commit().await.map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "commit prune_revision_ordinals_except transaction",
                err,
            )
        })?;
        Ok(pruned)
    }
}

async fn check_oids_not_obliterated_for_write_in_conn<C: ConnectionTrait>(
    conn: &C,
    distinct_oids: &BTreeSet<&str>,
) -> StorageResult<()> {
    if distinct_oids.is_empty() {
        return Ok(());
    }
    let backend = conn.get_database_backend();
    let ordered: Vec<&str> = distinct_oids.iter().copied().collect();
    for chunk in ordered.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT state FROM object_obliteration WHERE oid IN ({placeholders}) \
             ORDER BY oid ASC LIMIT 1"
        );
        let values: Vec<Value> = chunk
            .iter()
            .map(|oid| Value::from((*oid).to_string()))
            .collect();
        if let Some(row) = conn
            .query_one_raw(Statement::from_sql_and_values(backend, sql, values))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "check object_obliteration write fence",
                    err,
                )
            })?
        {
            let state_str: String = row.try_get_by_index(0).map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "decode object_obliteration state",
                    err,
                )
            })?;
            let state = ObliterationState::parse(&state_str)?;
            return Err(obliteration_fenced_write_error(state));
        }
    }
    Ok(())
}

fn decode_object_index_row(row: &sea_orm::QueryResult) -> StorageResult<ObjectIndexRecord> {
    let repo_id: String = row.try_get_by_index(0).map_err(|err| {
        map_sqlite_db_err(DatabaseRole::Repository, "decode object_index repo_id", err)
    })?;
    let o_id: String = row.try_get_by_index(1).map_err(|err| {
        map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_id", err)
    })?;
    let o_type: String = row.try_get_by_index(2).map_err(|err| {
        map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_type", err)
    })?;
    let o_size: i64 = row.try_get_by_index(3).map_err(|err| {
        map_sqlite_db_err(DatabaseRole::Repository, "decode object_index o_size", err)
    })?;
    let created_at: i64 = row.try_get_by_index(4).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_index created_at",
            err,
        )
    })?;
    let is_synced: i32 = row.try_get_by_index(5).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_index is_synced",
            err,
        )
    })?;
    Ok(ObjectIndexRecord {
        repo_id,
        o_id,
        o_type,
        o_size,
        created_at,
        is_synced: is_synced != 0,
    })
}

async fn query_obliteration_by_oid_and_kind<C: ConnectionTrait>(
    conn: &C,
    oid: &str,
    hash_kind: ObjectHashKind,
) -> StorageResult<Option<ObjectObliterationRecord>> {
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT oid, hash_kind, state, reason, actor, approval_source, \
                    requested_at, tombstone_written_at, payload_deleted_at, updated_at \
             FROM object_obliteration WHERE oid = ? AND hash_kind = ? LIMIT 1",
            [oid.into(), hash_kind.as_str().into()],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "query object_obliteration row",
                err,
            )
        })?;
    match row {
        Some(row) => decode_obliteration_row(&row).map(Some),
        None => Ok(None),
    }
}

fn decode_obliteration_row(row: &sea_orm::QueryResult) -> StorageResult<ObjectObliterationRecord> {
    let oid: String = row.try_get_by_index(0).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration oid",
            err,
        )
    })?;
    let hash_kind_str: String = row.try_get_by_index(1).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration hash_kind",
            err,
        )
    })?;
    let state_str: String = row.try_get_by_index(2).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration state",
            err,
        )
    })?;
    let reason: Option<String> = row.try_get_by_index(3).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration reason",
            err,
        )
    })?;
    let actor: Option<String> = row.try_get_by_index(4).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration actor",
            err,
        )
    })?;
    let approval_source: Option<String> = row.try_get_by_index(5).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration approval_source",
            err,
        )
    })?;
    let requested_at: String = row.try_get_by_index(6).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration requested_at",
            err,
        )
    })?;
    let tombstone_written_at: String = row.try_get_by_index(7).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration tombstone_written_at",
            err,
        )
    })?;
    let payload_deleted_at: Option<String> = row.try_get_by_index(8).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration payload_deleted_at",
            err,
        )
    })?;
    let updated_at: String = row.try_get_by_index(9).map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "decode object_obliteration updated_at",
            err,
        )
    })?;
    Ok(ObjectObliterationRecord {
        oid,
        hash_kind: ObjectHashKind::parse(&hash_kind_str)?,
        state: ObliterationState::parse(&state_str)?,
        reason,
        actor,
        approval_source,
        requested_at,
        tombstone_written_at,
        payload_deleted_at,
        updated_at,
    })
}

async fn find_note_blob_in_conn<C: ConnectionTrait>(
    conn: &C,
    notes_ref: &str,
    object: &str,
) -> StorageResult<Option<String>> {
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT blob FROM notes WHERE notes_ref = ? AND object = ? LIMIT 1",
            [notes_ref.into(), object.into()],
        ))
        .await
        .map_err(|err| map_sqlite_db_err(DatabaseRole::Repository, "query note blob", err))?;
    match row {
        Some(row) => row
            .try_get_by_index::<String>(0)
            .map(Some)
            .map_err(|err| map_sqlite_db_err(DatabaseRole::Repository, "decode note blob", err)),
        None => Ok(None),
    }
}

async fn query_revision_ordinal_meta_in_conn<C: ConnectionTrait>(
    conn: &C,
    ref_name: &str,
) -> StorageResult<Option<RevisionOrdinalMeta>> {
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT ref_name, tip_oid, replace_sig, max_ordinal, built_at \
             FROM revision_ordinal_meta WHERE ref_name = ? LIMIT 1",
            [ref_name.into()],
        ))
        .await
        .map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "query revision_ordinal_meta row",
                err,
            )
        })?;
    match row {
        Some(row) => decode_revision_ordinal_meta_row(&row).map(Some),
        None => Ok(None),
    }
}

fn decode_revision_ordinal_meta_row(
    row: &sea_orm::QueryResult,
) -> StorageResult<RevisionOrdinalMeta> {
    Ok(RevisionOrdinalMeta {
        ref_name: row.try_get_by_index(0).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal_meta ref_name",
                err,
            )
        })?,
        tip_oid: row.try_get_by_index(1).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal_meta tip_oid",
                err,
            )
        })?,
        replace_sig: row.try_get_by_index(2).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal_meta replace_sig",
                err,
            )
        })?,
        max_ordinal: row.try_get_by_index(3).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal_meta max_ordinal",
                err,
            )
        })?,
        built_at: row.try_get_by_index(4).map_err(|err| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "decode revision_ordinal_meta built_at",
                err,
            )
        })?,
    })
}

async fn insert_revision_ordinal_rows_in_conn<C: ConnectionTrait>(
    conn: &C,
    ref_name: &str,
    rows: &[(i64, String)],
) -> StorageResult<()> {
    if rows.is_empty() {
        return Ok(());
    }
    const INSERT_CHUNK: usize = 250;
    let backend = conn.get_database_backend();
    for chunk in rows.chunks(INSERT_CHUNK) {
        let mut sql = String::from("INSERT INTO revision_ordinal (ref_name, ordinal, oid) VALUES ");
        let mut values = Vec::with_capacity(chunk.len() * 3);
        for (idx, (ordinal, oid)) in chunk.iter().enumerate() {
            if idx != 0 {
                sql.push_str(", ");
            }
            sql.push_str("(?, ?, ?)");
            values.extend([
                Value::from(ref_name.to_string()),
                Value::from(*ordinal),
                Value::from(oid.clone()),
            ]);
        }
        conn.execute_raw(Statement::from_sql_and_values(backend, sql, values))
            .await
            .map_err(|err| {
                map_sqlite_db_err(
                    DatabaseRole::Repository,
                    "insert revision_ordinal rows",
                    err,
                )
            })?;
    }
    Ok(())
}

async fn upsert_revision_ordinal_meta_in_conn<C: ConnectionTrait>(
    conn: &C,
    meta: &RevisionOrdinalMeta,
) -> StorageResult<()> {
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO revision_ordinal_meta (ref_name, tip_oid, replace_sig, max_ordinal, built_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(ref_name) DO UPDATE SET \
           tip_oid = excluded.tip_oid, \
           replace_sig = excluded.replace_sig, \
           max_ordinal = excluded.max_ordinal, \
           built_at = excluded.built_at",
        [
            meta.ref_name.clone().into(),
            meta.tip_oid.clone().into(),
            meta.replace_sig.clone().into(),
            meta.max_ordinal.into(),
            meta.built_at.clone().into(),
        ],
    ))
    .await
    .map_err(|err| {
        map_sqlite_db_err(
            DatabaseRole::Repository,
            "upsert revision_ordinal_meta row",
            err,
        )
    })?;
    Ok(())
}

/// Test harness capability only. There is no repository or environment switch for production.
#[doc(hidden)]
pub const NAMESPACE_TEST_HOOKS: bool = cfg!(feature = "test-bridge-hooks");

fn namespace_predicate(name: &str, values: &mut Vec<Value>) -> String {
    let mut sql = String::from("0");
    for key in super::NamespaceKey::owners(name) {
        let (scope, inner) = key.components();
        sql.push_str(
            " OR EXISTS(SELECT 1 FROM main.namespace_reference WHERE namespace=? AND refname=?)",
        );
        values.extend([Value::from(scope), Value::from(inner)]);
    }
    sql
}

/// Conditional write for the verified current SQLite layout. A rejected first INSERT
/// must abort the statement, since INSERT SELECT with zero rows can seed sqlite_sequence.
#[doc(hidden)]
pub fn namespace_insert_statement(key: &super::NamespaceKey, oid: &str, upsert: bool) -> Statement {
    let (scope, inner) = key.components();
    let name = key.qualified();
    let mut values: Vec<Value> = vec![
        scope.into(),
        inner.into(),
        scope.into(),
        inner.into(),
        name.clone().into(),
        name.clone().into(),
    ];
    let owners = namespace_predicate(&name, &mut values);
    values.push(oid.into());
    let suffix = if upsert {
        " ON CONFLICT(namespace,refname) DO UPDATE SET target_oid=excluded.target_oid"
    } else {
        ""
    };
    Statement::from_sql_and_values(sea_orm::DbBackend::Sqlite,format!(
        "INSERT INTO main.namespace_reference(namespace,refname,target_oid)
         SELECT ?,?,CASE WHEN EXISTS(SELECT 1 FROM main.namespace_reference WHERE namespace=? AND refname=?)
         OR NOT (EXISTS(SELECT 1 FROM main.generic_reference WHERE name=?)
         OR EXISTS(SELECT 1 FROM main.symbolic_reference WHERE name=? AND worktree_id IS NULL)
         OR {owners}) THEN ? ELSE NULL END WHERE 1{suffix}"),values)
}

#[cfg(all(test, feature = "test-bridge-hooks"))]
async fn check_owner<C: ConnectionTrait>(
    conn: &C,
    name: &str,
    symbolic: bool,
) -> StorageResult<()> {
    if !name.starts_with("refs/namespaces/") {
        return Ok(());
    }
    let mut values = vec![Value::from(name)];
    let same = if symbolic {
        "main.symbolic_reference WHERE name=? AND worktree_id IS NULL"
    } else {
        "main.generic_reference WHERE name=?"
    };
    let owners = namespace_predicate(name, &mut values);
    let stmt = Statement::from_sql_and_values(
        conn.get_database_backend(),
        format!("SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM {same}) AND ({owners})"),
        values,
    );
    if conn
        .query_one_raw(stmt)
        .await
        .map_err(|e| {
            map_sqlite_db_err(
                DatabaseRole::Repository,
                "verify qualified name ownership",
                e,
            )
        })?
        .is_some()
    {
        return Err(StorageBackendError::BackendInternal {
            detail: super::NAME_OCCUPIED.into(),
        });
    }
    Ok(())
}

/// UNION ALL preserves every participant, including dangling shared symbols.
#[doc(hidden)]
pub async fn qualified_inventory<C: ConnectionTrait>(
    conn: &C,
) -> StorageResult<Vec<super::QualifiedSource>> {
    use super::QualifiedSource;
    let stmt=Statement::from_string(conn.get_database_backend(),
    "SELECT 0, namespace,refname,id,target_oid FROM main.namespace_reference
     UNION ALL SELECT 1,'',name,0,target_oid FROM main.generic_reference
     UNION ALL SELECT 2,'',name,0,target FROM main.symbolic_reference WHERE worktree_id IS NULL AND substr(name,1,5)='refs/'");
    let map = |e| map_sqlite_db_err(DatabaseRole::Repository, "read qualified name inventory", e);
    conn.query_all_raw(stmt)
        .await
        .map_err(map)?
        .into_iter()
        .map(|r| {
            let name: String = r.try_get_by_index(2).map_err(map)?;
            let target: String = r.try_get_by_index(4).map_err(map)?;
            Ok(match r.try_get_by_index::<i64>(0).map_err(map)? {
                0 => QualifiedSource::Namespace(
                    super::NamespaceKey::new(
                        &r.try_get_by_index::<String>(1).map_err(map)?,
                        &name,
                    )?,
                    r.try_get_by_index(3).map_err(map)?,
                    target,
                ),
                1 => QualifiedSource::Generic(name, target),
                _ => QualifiedSource::SharedSymbolic(name, target),
            })
        })
        .collect()
}

#[cfg(test)]
mod namespace_tests {
    use super::*;
    use crate::storage::git_store::{NamespaceKey, QualifiedSource, namespace_tests::request};
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    use crate::storage::git_store::namespace_tests::{assert_occupied, tag_create};

    async fn raw_state(
        conn: &DatabaseConnection,
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        async fn strings(conn: &DatabaseConnection, sql: String) -> Vec<String> {
            conn.query_all_raw(Statement::from_string(sea_orm::DbBackend::Sqlite, sql))
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.try_get_by_index(0).unwrap())
                .collect()
        }
        let mut out = std::collections::BTreeMap::new();
        // Include sqlite_sequence and retain types, nulls, blobs and duplicate rows.
        for name in strings(
            conn,
            "SELECT name FROM main.sqlite_schema WHERE type='table'".into(),
        )
        .await
        {
            let literal = name.replace('\'', "''");
            let table = name.replace('"', r#""""#);
            let columns = strings(
                conn,
                format!(r#"SELECT name FROM pragma_table_info('{literal}')"#),
            )
            .await;
            let fields = columns
                .iter()
                .map(|c| {
                    let c = c.replace('"', r#""""#);
                    format!(r#"typeof("{c}")||':'||hex("{c}")"#)
                })
                .collect::<Vec<_>>()
                .join("||','||");
            let rows = strings(
                conn,
                format!(r#"SELECT {fields} FROM main."{table}" ORDER BY 1"#),
            )
            .await;
            out.insert(name, rows);
        }
        out
    }

    #[cfg(feature = "test-bridge-hooks")]
    #[tokio::test]
    async fn sqr325_sqlite_effective_target() {
        if std::env::var("LIBRA_TEST").as_deref() != Ok("1") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut store = SqliteGitStore::create(dir.path().join("repo.db"))
            .await
            .unwrap();
        store.isolated = true;
        let key = NamespaceKey::new("a", "refs/heads/main").unwrap();
        store
            .conn
            .execute_raw(namespace_insert_statement(&key, A, true))
            .await
            .unwrap();
        crate::storage::git_store::namespace_tests::alias_checks(&store, &key.qualified(), Some(0))
            .await;
        store.conn.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqr325_sqlite_original_and_candidate_orders() {
        let key = NamespaceKey::new("a", "refs/heads/main").unwrap();
        let name = key.qualified();
        let controlled = NAMESPACE_TEST_HOOKS && std::env::var("LIBRA_TEST").as_deref() == Ok("1");
        for symbolic in [true, false] {
            for first_ns in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("libra.db");
                let store = SqliteGitStore::create(&path).await.unwrap();
                #[cfg(feature = "test-bridge-hooks")]
                let store = SqliteGitStore {
                    isolated: controlled,
                    ..store
                };
                let mut req = request(&name, symbolic);
                if first_ns {
                    store
                        .conn
                        .execute_raw(namespace_insert_statement(&key, A, true))
                        .await
                        .unwrap();
                }
                if first_ns && controlled {
                    req.commands.insert(0, tag_create());
                    let before = raw_state(&store.conn).await;
                    assert_occupied(&store, &req, 1, Some(1)).await;
                    store.conn.close().await.unwrap();
                    let reopened = SqliteGitStore::open(&path).await.unwrap();
                    assert_eq!(raw_state(&reopened.conn).await, before);
                    assert_eq!(
                        qualified_inventory(&reopened.conn).await.unwrap(),
                        vec![QualifiedSource::Namespace(key.clone(), 1, A.into())]
                    );
                    req.commands.truncate(1);
                    assert!(matches!(
                        reopened.apply_update_ref_batch_atomic(&req).await.unwrap(),
                        UpdateRefBatchOutcome::Applied(_)
                    ));
                    assert_eq!(reopened.list_all_reflogs().await.unwrap().len(), 1);
                    reopened.conn.close().await.unwrap();
                    continue;
                }
                let outcome = store.apply_update_ref_batch_atomic(&req).await.unwrap();
                assert!(
                    matches!(outcome, UpdateRefBatchOutcome::Applied(_)),
                    "{outcome:?}"
                );
                if !first_ns && controlled {
                    assert!(
                        store
                            .conn
                            .execute_raw(namespace_insert_statement(&key, A, true))
                            .await
                            .is_err()
                    );
                    assert!(
                        store
                            .conn
                            .query_one_raw(Statement::from_string(
                                sea_orm::DbBackend::Sqlite,
                                "SELECT seq FROM sqlite_sequence WHERE name='namespace_reference'"
                            ))
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                drop(store);
                let store = SqliteGitStore::open(&path).await.unwrap();
                let mut expected = vec![];
                if first_ns {
                    expected.push(QualifiedSource::Namespace(key.clone(), 1, A.into()));
                }
                if !first_ns || !controlled {
                    expected.push(if symbolic {
                        QualifiedSource::SharedSymbolic(name.clone(), "refs/heads/topic".into())
                    } else {
                        QualifiedSource::Generic(name.clone(), A.into())
                    });
                }
                assert_eq!(qualified_inventory(&store.conn).await.unwrap(), expected);
            }
        }
    }

    #[cfg(feature = "test-bridge-hooks")]
    #[tokio::test]
    async fn sqr325_sqlite_contenders() {
        if std::env::var("LIBRA_TEST").as_deref() != Ok("1") {
            return;
        }
        for sym in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let path = d.path().join("libra.db");
            let mut store = SqliteGitStore::create(&path).await.unwrap();
            store.isolated = true;
            let second = SqliteGitStore::open(&path).await.unwrap();
            let key = NamespaceKey::new("a/b", "refs/heads/main").unwrap();
            let name = key.qualified();
            let req = request(&name, sym);
            let gate = tokio::sync::Barrier::new(2);
            let (ns, batch) = tokio::join!(
                async {
                    gate.wait().await;
                    second
                        .conn
                        .execute_raw(namespace_insert_statement(&key, A, true))
                        .await
                },
                async {
                    gate.wait().await;
                    store.apply_update_ref_batch_atomic(&req).await.unwrap()
                }
            );
            assert_ne!(
                ns.is_ok(),
                matches!(batch, UpdateRefBatchOutcome::Applied(_))
            );
            drop(second);
            drop(store);
            let s = SqliteGitStore::open(&path).await.unwrap();
            let want = if let Err(e) = ns {
                assert!(
                    e.to_string()
                        .contains("NOT NULL constraint failed: namespace_reference.target_oid"),
                    "{e}"
                );
                if sym {
                    QualifiedSource::SharedSymbolic(name, "refs/heads/topic".into())
                } else {
                    QualifiedSource::Generic(name, A.into())
                }
            } else {
                QualifiedSource::Namespace(key, 1, A.into())
            };
            assert_eq!(qualified_inventory(&s.conn).await.unwrap(), vec![want]);
        }
    }

    #[tokio::test]
    async fn sqr07_ref_gen_sqlite_rejects_generation() {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteGitStore::create(dir.path().join("libra.db"))
            .await
            .unwrap();
        let key = RefKey::LocalBranch {
            name: "main".into(),
        };
        let result = s
            .update_ref_cas_with_reflog_ops(
                &key,
                None,
                Some(0),
                Some(&RefTarget::Direct(A.into())),
                None,
                &[],
            )
            .await;
        assert!(matches!(
            result,
            Err(StorageBackendError::UnsupportedBackend { .. })
        ));
        assert!(s.get_ref(&key).await.unwrap().is_none());
    }
}
