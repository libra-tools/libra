//! Local push target for `push` to a local Libra repository (issues/480 HP-07).
//!
//! Unlike the network transports, the target is opened BY PATH (no process cwd
//! switch, per GC-HP-03), objects are written to the target's own object store,
//! and each ref update is compare-and-swap guarded inside a single metadata
//! transaction. A rejected update (checked-out branch, non-fast-forward without
//! force) leaves the target untouched.

use std::{collections::HashSet, path::Path};

use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::pack::entry::Entry,
};
#[allow(unused_imports)]
use sea_orm::ConnectionTrait;
#[allow(unused_imports)]
use sea_orm::entity::prelude::*;

use crate::{
    command::push::{PushRefUpdate, PushRefUpdateKind},
    internal::{
        branch::Branch,
        config::ConfigKv,
        db::write_transaction,
        model::reference,
        reflog::{Reflog, ReflogAction, ReflogContext},
    },
    utils::{client_storage::ClientStorage, util::try_get_storage_path},
};

/// Apply a local push update to a Libra target repository at `target_path`.
/// Writes any missing objects first, then updates each ref with compare-and-swap
/// inside one transaction (all-or-nothing). No cwd switch.
pub(crate) async fn apply_local_push_to_libra(
    target_path: &Path,
    hash_kind: HashKind,
    updates: &[PushRefUpdate],
    objs: &HashSet<Entry>,
    dry_run: bool,
    force_override: bool,
) -> Result<Vec<String>, String> {
    let storage_dir = try_get_storage_path(Some(target_path.to_path_buf())).map_err(|e| {
        format!(
            "failed to open target repository '{}': {e}",
            target_path.display()
        )
    })?;
    let objects_dir = storage_dir.join("objects");

    // Object store for the target (path-addressed, never the caller's cwd).
    git_internal::hash::set_hash_kind(hash_kind);
    let storage = ClientStorage::try_init_local(objects_dir).map_err(|error| error.to_string())?;
    if !dry_run {
        for entry in objs {
            storage
                .put(&entry.hash, &entry.data, entry.obj_type)
                .map_err(|e| format!("failed to write object {} to target: {e}", entry.hash))?;
        }
    }

    let backend = crate::storage::runtime::detect_repo_backend(&storage_dir).map_err(|e| {
        format!(
            "failed to detect target repository backend '{}': {e}",
            storage_dir.display()
        )
    })?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(&storage_dir)
                    .await
                    .map_err(|e| {
                        format!(
                            "failed to open target config store '{}': {e}",
                            storage_dir.display()
                        )
                    })?;
            let git_store = crate::storage::runtime::open_git_store_read_write(&storage_dir)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target git store '{}': {e}",
                        storage_dir.display()
                    )
                })?;
            let checked_out =
                target_checked_out_branch_with_store(&*config_store, &*git_store).await?;
            let deny = match ConfigKv::get_with_store(&*config_store, "receive.denyCurrentBranch")
                .await
                .ok()
                .flatten()
                .map(|entry| entry.value.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("warn") => DenyCurrentBranch::Warn,
                Some("ignore") => DenyCurrentBranch::Ignore,
                _ => DenyCurrentBranch::Refuse,
            };
            let mut warnings = Vec::new();
            let mut batch_ops = Vec::with_capacity(updates.len());
            let mut batch_refs = Vec::with_capacity(updates.len());
            for update in updates {
                let (warned, op) = prepare_one_update_with_store(
                    &*config_store,
                    &*git_store,
                    update,
                    &checked_out,
                    hash_kind,
                    force_override,
                    deny,
                    dry_run,
                )
                .await?;
                if warned {
                    warnings.push("updating the current branch".to_string());
                }
                if let Some(op) = op {
                    batch_refs.push(update.remote_ref.clone());
                    batch_ops.push(op);
                }
            }
            if !dry_run && !batch_ops.is_empty() {
                let outcome = git_store
                    .update_refs_cas_batch_atomic(&batch_ops)
                    .await
                    .map_err(|e| format!("failed to apply atomic local push batch: {e}"))?;
                if let crate::storage::git_store::RefBatchCasOutcome::CasConflict {
                    index,
                    actual,
                } = outcome
                {
                    let failed_ref = batch_refs
                        .get(index)
                        .map(String::as_str)
                        .unwrap_or("<unknown>");
                    return Err(format!(
                        "concurrent ref modification while updating '{failed_ref}': found {actual:?}"
                    ));
                }
            }
            Ok(warnings)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let db = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    format!(
                        "failed to open target database '{}': {e}",
                        db_path.display()
                    )
                })?;
            let checked_out = target_checked_out_branch(&db).await?;
            // Git's `receive.denyCurrentBranch`: `warn` updates the checked-out branch
            // and tells the pusher, `ignore` does it silently, anything else refuses.
            let deny = match ConfigKv::get_with_conn(&db, "receive.denyCurrentBranch")
                .await
                .ok()
                .flatten()
                .map(|entry| entry.value.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("warn") => DenyCurrentBranch::Warn,
                Some("ignore") => DenyCurrentBranch::Ignore,
                _ => DenyCurrentBranch::Refuse,
            };
            let updates_owned = updates.to_vec();
            let checked_out_owned = checked_out.clone();
            write_transaction::<_, _, Vec<String>, String>(&db, |txn| {
                let updates = updates_owned.clone();
                let checked_out = checked_out_owned.clone();
                Box::pin(async move {
                    let mut warnings = Vec::new();
                    for update in &updates {
                        if apply_one_update(
                            txn,
                            update,
                            &checked_out,
                            hash_kind,
                            force_override,
                            deny,
                        )
                        .await?
                        {
                            // The renderer prefixes `warning: `.
                            warnings.push("updating the current branch".to_string());
                        }
                    }
                    Ok::<_, String>(warnings)
                })
            })
            .await
            .map_err(|err| match err {
                sea_orm::TransactionError::Connection(e) => {
                    format!("target DB connection error: {e}")
                }
                sea_orm::TransactionError::Transaction(e) => e,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_one_update_with_store(
    config_store: &dyn crate::storage::config_store::ConfigStore,
    store: &dyn crate::storage::git_store::GitStore,
    update: &PushRefUpdate,
    checked_out: &Option<String>,
    hash_kind: HashKind,
    force_override: bool,
    deny: DenyCurrentBranch,
    dry_run: bool,
) -> Result<(bool, Option<crate::storage::git_store::RefCasBatchOp>), String> {
    let remote_ref = &update.remote_ref;
    let is_tag = remote_ref.starts_with("refs/tags/");
    let (storage_name, remote_scope) = target_branch_storage(remote_ref);

    let ref_key = if is_tag {
        crate::storage::git_store::RefKey::Tag {
            name: remote_ref.to_string(),
        }
    } else {
        match remote_scope {
            Some(ref remote) => crate::storage::git_store::RefKey::RemoteBranch {
                remote: remote.clone(),
                name: storage_name.clone(),
            },
            None => crate::storage::git_store::RefKey::LocalBranch {
                name: storage_name.clone(),
            },
        }
    };

    let current = if is_tag {
        match store
            .get_ref(&ref_key)
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
        {
            Some(crate::storage::git_store::RefTarget::Direct(oid)) => Some(oid),
            _ => None,
        }
    } else {
        Branch::find_branch_result_with_store(store, &storage_name, remote_scope.as_deref())
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
            .map(|b| b.commit.to_string())
    };

    let mut warned_checked_out = false;
    if !is_tag && checked_out.as_deref().is_some_and(|b| b == storage_name) {
        match deny {
            DenyCurrentBranch::Refuse => {
                return Err(format!(
                    "refusing to update checked-out branch '{storage_name}' (target ref \
                     {remote_ref})"
                ));
            }
            DenyCurrentBranch::Warn => warned_checked_out = true,
            DenyCurrentBranch::Ignore => {}
        }
    }

    let op = match update.kind {
        PushRefUpdateKind::Delete => {
            if let Some(expected) = update.old_oid.as_deref()
                && current.as_deref() != Some(expected)
            {
                return Err(format!(
                    "failed to delete '{remote_ref}': expected {expected} but found {current:?}"
                ));
            }
            if !dry_run && let Some(found) = current.as_deref() {
                let zero = ObjectHash::zero_str(hash_kind).to_string();
                let reflog_write = Reflog::build_reflog_write_with_store(
                    config_store,
                    &ReflogContext {
                        old_oid: found.to_string(),
                        new_oid: zero,
                        action: ReflogAction::Push,
                    },
                    &storage_name,
                )
                .await
                .map_err(|e| format!("failed to build reflog for '{remote_ref}': {e}"))?;
                Some(crate::storage::git_store::RefCasBatchOp {
                    key: ref_key,
                    expected: Some(crate::storage::git_store::RefTarget::Direct(
                        found.to_string(),
                    )),
                    new_target: None,
                    reflogs: vec![reflog_write],
                })
            } else {
                None
            }
        }
        PushRefUpdateKind::Update => {
            let is_new = current.is_none();
            if current.as_deref() != update.old_oid.as_deref() {
                return Err(format!(
                    "CAS mismatch on '{remote_ref}': expected {:?} but found {:?}",
                    update.old_oid, current
                ));
            }
            if update.forced && !force_override && !is_new {
                return Err(format!(
                    "non-fast-forward update to '{remote_ref}' requires '+' in the refspec or --force"
                ));
            }
            if !dry_run {
                let old = current
                    .clone()
                    .unwrap_or_else(|| ObjectHash::zero_str(hash_kind).to_string());
                let reflog_write = Reflog::build_reflog_write_with_store(
                    config_store,
                    &ReflogContext {
                        old_oid: old,
                        new_oid: update.new_oid.clone(),
                        action: ReflogAction::Push,
                    },
                    &storage_name,
                )
                .await
                .map_err(|e| format!("failed to build reflog for '{remote_ref}': {e}"))?;
                Some(crate::storage::git_store::RefCasBatchOp {
                    key: ref_key,
                    expected: update
                        .old_oid
                        .as_ref()
                        .map(|oid| crate::storage::git_store::RefTarget::Direct(oid.clone())),
                    new_target: Some(crate::storage::git_store::RefTarget::Direct(
                        update.new_oid.clone(),
                    )),
                    reflogs: vec![reflog_write],
                })
            } else {
                None
            }
        }
    };
    Ok((warned_checked_out, op))
}

async fn target_checked_out_branch_with_store(
    config_store: &dyn crate::storage::config_store::ConfigStore,
    git_store: &dyn crate::storage::git_store::GitStore,
) -> Result<Option<String>, String> {
    let bare = ConfigKv::get_with_store(config_store, "core.bare")
        .await
        .map_err(|e| format!("failed to read target core.bare: {e}"))?
        .map(|e| {
            matches!(
                e.value.to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "1"
            )
        })
        .unwrap_or(false);
    if bare {
        return Ok(None);
    }
    let head = git_store
        .get_ref(&crate::storage::git_store::RefKey::LocalHead { worktree_id: None })
        .await
        .map_err(|e| format!("failed to read target HEAD: {e}"))?;
    Ok(match head {
        Some(crate::storage::git_store::RefTarget::Symbolic(name)) => Some(name),
        _ => None,
    })
}

/// Git's `receive.denyCurrentBranch` policy for the target repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DenyCurrentBranch {
    Refuse,
    Warn,
    Ignore,
}

async fn apply_one_update<C: ConnectionTrait>(
    txn: &C,
    update: &PushRefUpdate,
    checked_out: &Option<String>,
    hash_kind: HashKind,
    force_override: bool,
    deny: DenyCurrentBranch,
) -> Result<bool, String> {
    let remote_ref = &update.remote_ref;
    let is_tag = remote_ref.starts_with("refs/tags/");
    let (storage_name, remote_scope) = target_branch_storage(remote_ref);

    let existing_tag = if is_tag {
        reference::Entity::find()
            .filter(reference::Column::Name.eq(Some(remote_ref.clone())))
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
            .one(txn)
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
    } else {
        None
    };

    let current = if is_tag {
        existing_tag.as_ref().and_then(|row| row.commit.clone())
    } else {
        Branch::find_branch_result_with_conn(txn, &storage_name, remote_scope.as_deref())
            .await
            .map_err(|e| format!("failed to inspect target ref '{remote_ref}': {e}"))?
            .map(|b| b.commit.to_string())
    };

    // Checked-out branch protection, following the target's policy: `warn`
    // allows the update and reports it, `ignore` allows it silently.
    let mut warned_checked_out = false;
    if !is_tag && checked_out.as_deref().is_some_and(|b| b == storage_name) {
        match deny {
            DenyCurrentBranch::Refuse => {
                return Err(format!(
                    "refusing to update checked-out branch '{storage_name}' (target ref \
                     {remote_ref})"
                ));
            }
            DenyCurrentBranch::Warn => warned_checked_out = true,
            DenyCurrentBranch::Ignore => {}
        }
    }

    match update.kind {
        PushRefUpdateKind::Delete => {
            if let Some(expected) = update.old_oid.as_deref()
                && current.as_deref() != Some(expected)
            {
                return Err(format!(
                    "failed to delete '{remote_ref}': expected {expected} but found {current:?}"
                ));
            }
            if let Some(found) = current.as_deref() {
                let zero = ObjectHash::zero_str(hash_kind).to_string();
                reflog_entry(txn, remote_ref, found, &zero, &storage_name).await?;
                if is_tag {
                    if let Some(tag_row) = existing_tag {
                        let active: reference::ActiveModel = tag_row.into();
                        active
                            .delete(txn)
                            .await
                            .map_err(|e| format!("failed to delete '{remote_ref}': {e}"))?;
                    }
                } else {
                    Branch::delete_branch_result_with_conn(txn, &storage_name, None)
                        .await
                        .map_err(|e| format!("failed to delete '{remote_ref}': {e}"))?;
                }
            }
        }
        PushRefUpdateKind::Update => {
            let is_new = current.is_none();
            if current.as_deref() != update.old_oid.as_deref() {
                return Err(format!(
                    "CAS mismatch on '{remote_ref}': expected {:?} but found {:?}",
                    update.old_oid, current
                ));
            }
            if update.forced && !force_override && !is_new {
                return Err(format!(
                    "non-fast-forward update to '{remote_ref}' requires '+' in the refspec or --force"
                ));
            }
            let old = current
                .clone()
                .unwrap_or_else(|| ObjectHash::zero_str(hash_kind).to_string());
            reflog_entry(txn, remote_ref, &old, &update.new_oid, &storage_name).await?;
            if is_tag {
                match existing_tag {
                    Some(tag_row) => {
                        let mut active: reference::ActiveModel = tag_row.into();
                        active.commit = sea_orm::Set(Some(update.new_oid.clone()));
                        active
                            .update(txn)
                            .await
                            .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
                    }
                    None => {
                        let new_row = reference::ActiveModel {
                            name: sea_orm::Set(Some(remote_ref.clone())),
                            kind: sea_orm::Set(reference::ConfigKind::Tag),
                            commit: sea_orm::Set(Some(update.new_oid.clone())),
                            ..Default::default()
                        };
                        new_row
                            .insert(txn)
                            .await
                            .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
                    }
                }
            } else {
                Branch::update_branch_with_conn(
                    txn,
                    &storage_name,
                    &update.new_oid,
                    remote_scope.as_deref(),
                )
                .await
                .map_err(|e| format!("failed to update '{remote_ref}': {e}"))?;
            }
        }
    }
    Ok(warned_checked_out)
}

async fn reflog_entry<C: ConnectionTrait>(
    txn: &C,
    remote_ref: &str,
    old_oid: &str,
    new_oid: &str,
    storage_name: &str,
) -> Result<(), String> {
    Reflog::insert_single_entry(
        txn,
        &ReflogContext {
            old_oid: old_oid.to_string(),
            new_oid: new_oid.to_string(),
            action: ReflogAction::Push,
        },
        storage_name,
    )
    .await
    .map_err(|e| format!("failed to record reflog for '{remote_ref}': {e}"))
}

/// Read the target's checked-out branch name (HEAD). We open the target DB by
/// path; the HEAD row carries the branch name (or a hash when detached).
async fn target_checked_out_branch(
    db: &sea_orm::DatabaseConnection,
) -> Result<Option<String>, String> {
    // A bare target has no checked-out branch to protect (Git parity).
    let bare = ConfigKv::get_with_conn(db, "core.bare")
        .await
        .map_err(|e| format!("failed to read target core.bare: {e}"))?
        .map(|e| {
            matches!(
                e.value.to_ascii_lowercase().as_str(),
                "true" | "yes" | "on" | "1"
            )
        })
        .unwrap_or(false);
    if bare {
        return Ok(None);
    }
    let head = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
        .one(db)
        .await
        .map_err(|e| format!("failed to read target HEAD: {e}"))?;
    Ok(head.and_then(|row| row.name))
}

fn target_branch_storage(remote_ref: &str) -> (String, Option<String>) {
    if let Some(branch) = remote_ref.strip_prefix("refs/heads/") {
        (branch.to_string(), None)
    } else {
        (remote_ref.to_string(), None)
    }
}

#[cfg(all(test, feature = "storage-redb"))]
mod tests {
    use git_internal::internal::object::types::ObjectType;

    use super::*;
    use crate::{
        git_protocol::ServiceType,
        internal::{
            config::ConfigKv, head::Head, protocol::local_client::LocalClient,
            worktree_scope::WorktreeScope,
        },
        storage::runtime::{
            init_redb_repository_storage, open_git_store_read_only, open_git_store_read_write,
            open_repo_config_store_read_write,
        },
        utils::path_case::effective_ignore_case_for_dir_sync,
    };

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_local_client_push_object_index_and_path_case() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-redb");
        let dot_libra = target_dir.join(".libra");
        let objects_dir = dot_libra.join("objects");
        std::fs::create_dir_all(&objects_dir).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb target");
        assert!(!dot_libra.join("libra.db").exists());

        let repo_id = "repo-rb16b-local";
        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open config store");
        ConfigKv::set_with_store(&*config_store, "libra.repoid", repo_id, false)
            .await
            .expect("set repoid");
        ConfigKv::set_with_store(&*config_store, "core.bare", "false", false)
            .await
            .expect("set core.bare");
        ConfigKv::set_with_store(&*config_store, "core.ignorecase", "true", false)
            .await
            .expect("set core.ignorecase");
        drop(config_store);

        let git_store = open_git_store_read_write(&dot_libra)
            .await
            .expect("open git store");
        Head::update_for_scope_result_with_store(
            &*git_store,
            Head::Branch("main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("set HEAD");
        drop(git_store);

        // AC4: path_case.rs reads core.ignorecase from ConfigStore on Redb.
        assert!(
            effective_ignore_case_for_dir_sync(&target_dir).expect("effective_ignore_case"),
            "core.ignorecase=true must be read from redb ConfigStore"
        );

        // AC2 + AC3: local_push.rs pushes to redb target without libra.db, and
        // ClientStorage indexes pushed objects into GitStore object_index.
        let blob_bytes = b"hello rb16b redb local push\n".to_vec();
        let blob_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &blob_bytes);
        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit_bytes = format!(
            "tree {empty_tree_oid}\nauthor Test <t@example.com> 1700000000 +0000\ncommitter Test <t@example.com> 1700000000 +0000\n\nrb16b push\n"
        )
        .into_bytes();
        let commit_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit_bytes);

        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: blob_oid,
            data: blob_bytes,
            obj_type: ObjectType::Blob,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit_oid,
            data: commit_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        let updates = vec![PushRefUpdate {
            local_ref: "refs/heads/feature".to_string(),
            remote_ref: "refs/heads/feature".to_string(),
            old_oid: None,
            new_oid: commit_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        let warnings =
            apply_local_push_to_libra(&target_dir, HashKind::Sha1, &updates, &objs, false, false)
                .await
                .expect("local push to redb target");
        assert!(warnings.is_empty());
        ClientStorage::wait_for_background_tasks();

        // Verify object_index populated in redb GitStore!
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store");
        let indexed = ro_git
            .list_object_index_by_repo(repo_id, None)
            .await
            .expect("list object_index");
        assert!(
            indexed.iter().any(|r| r.o_id == commit_oid.to_string()),
            "pushed commit must be indexed in redb object_index: {indexed:?}"
        );
        drop(ro_git);

        // AC1: LocalClient discovers the redb repo and its refs without libra.db!
        let client = LocalClient::from_path(&target_dir).expect("LocalClient::from_path redb");
        assert!(client.is_libra_source());
        let disc = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("discover refs from redb target");
        assert!(
            disc.refs
                .iter()
                .any(|r| r._ref == "refs/heads/feature" && r._hash == commit_oid.to_string()),
            "LocalClient must discover pushed branch on redb repo: {:?}",
            disc.refs
        );
        assert!(
            !dot_libra.join("libra.db").exists(),
            "pure redb RB-16b must never create libra.db"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn redb_local_push_tags_cas_and_atomic_batch_rollback() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-redb-tags");
        let dot_libra = target_dir.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let _paths = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb target");

        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open config store");
        ConfigKv::set_with_store(&*config_store, "libra.repoid", "repo-redb-tags", false)
            .await
            .expect("set repoid");
        ConfigKv::set_with_store(&*config_store, "core.bare", "false", false)
            .await
            .expect("set core.bare");
        drop(config_store);

        let git_store = open_git_store_read_write(&dot_libra)
            .await
            .expect("open git store");
        Head::update_for_scope_result_with_store(
            &*git_store,
            Head::Branch("main".to_string()),
            None,
            &WorktreeScope::Main,
        )
        .await
        .expect("set HEAD");
        drop(git_store);

        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit1_bytes = format!(
            "tree {empty_tree_oid}\nauthor T <t@example.com> 1700000000 +0000\ncommitter T <t@example.com> 1700000000 +0000\n\nc1\n"
        )
        .into_bytes();
        let commit1_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit1_bytes);
        let commit2_bytes = format!(
            "tree {empty_tree_oid}\nparent {commit1_oid}\nauthor T <t@example.com> 1700000001 +0000\ncommitter T <t@example.com> 1700000001 +0000\n\nc2\n"
        )
        .into_bytes();
        let commit2_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit2_bytes);
        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit1_oid,
            data: commit1_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit2_oid,
            data: commit2_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        // 1. Create tag `refs/tags/v1` and verify it is stored as `RefKey::Tag` (NOT `LocalBranch`) with reflog.
        let create_updates = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: None,
            new_oid: commit1_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_updates,
            &objs,
            false,
            false,
        )
        .await
        .expect("create tag on redb target");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store");
        assert_eq!(
            ro_git
                .get_ref(&crate::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v1".to_string(),
                })
                .await
                .expect("read tag ref"),
            Some(crate::storage::git_store::RefTarget::Direct(
                commit1_oid.to_string()
            ))
        );
        assert!(
            ro_git
                .list_refs(None)
                .await
                .expect("list redb refs")
                .iter()
                .all(|rec| !matches!(
                    rec.key,
                    crate::storage::git_store::RefKey::LocalBranch { .. }
                )),
            "tag must not be stored as LocalBranch"
        );
        assert_eq!(
            ro_git
                .list_reflog("refs/tags/v1", None, None)
                .await
                .expect("tag reflog")
                .len(),
            1
        );
        drop(ro_git);

        // 2. Creating with `old_oid: None` when tag already exists must fail CAS.
        let create_again_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_updates,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("old_oid=None must fail CAS when tag exists");
        assert!(
            create_again_err.contains("CAS mismatch"),
            "{create_again_err}"
        );

        // 3. Atomic multi-ref batch rollback: valid new tag `refs/tags/v_rolled_back`
        //    paired with a failing stale-CAS update on `refs/tags/v1` must leave
        //    ZERO mutations on Redb!
        let bad_batch = vec![
            PushRefUpdate {
                local_ref: "refs/tags/v_rolled_back".to_string(),
                remote_ref: "refs/tags/v_rolled_back".to_string(),
                old_oid: None,
                new_oid: commit1_oid.to_string(),
                kind: PushRefUpdateKind::Update,
                forced: false,
            },
            PushRefUpdate {
                local_ref: "refs/tags/v1".to_string(),
                remote_ref: "refs/tags/v1".to_string(),
                old_oid: Some(commit2_oid.to_string()),
                new_oid: commit2_oid.to_string(),
                kind: PushRefUpdateKind::Update,
                forced: false,
            },
        ];
        let batch_err =
            apply_local_push_to_libra(&target_dir, HashKind::Sha1, &bad_batch, &objs, false, false)
                .await
                .expect_err("multi-ref batch with stale CAS must fail");
        assert!(batch_err.contains("CAS mismatch"), "{batch_err}");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store after failed batch");
        assert_eq!(
            ro_git
                .get_ref(&crate::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v_rolled_back".to_string(),
                })
                .await
                .expect("rolled back tag must not exist"),
            None
        );
        assert!(
            ro_git
                .list_reflog("refs/tags/v_rolled_back", None, None)
                .await
                .expect("rolled back tag reflog")
                .is_empty()
        );
        drop(ro_git);

        // 4. Update tag with matching `old_oid`, then delete it, then verify stale
        //    `old_oid: Some(...)` fails on BOTH Update and Delete when absent!
        let update_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit1_oid.to_string()),
            new_oid: commit2_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("update tag v1");
        let delete_tag = vec![PushRefUpdate {
            local_ref: String::new(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit2_oid.to_string()),
            new_oid: ObjectHash::zero_str(HashKind::Sha1),
            kind: PushRefUpdateKind::Delete,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("delete tag v1");
        let ro_git = open_git_store_read_only(&dot_libra)
            .await
            .expect("open ro git store after delete");
        assert_eq!(
            ro_git
                .get_ref(&crate::storage::git_store::RefKey::Tag {
                    name: "refs/tags/v1".to_string(),
                })
                .await
                .expect("deleted tag absent"),
            None
        );
        assert_eq!(
            ro_git
                .list_reflog("refs/tags/v1", None, None)
                .await
                .expect("tag reflog after create+update+delete")
                .len(),
            3
        );
        drop(ro_git);

        let stale_update_on_deleted = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Update with stale old_oid on deleted tag must fail CAS");
        assert!(
            stale_update_on_deleted.contains("CAS mismatch"),
            "{stale_update_on_deleted}"
        );

        let stale_delete_on_deleted = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Delete with stale old_oid on deleted tag must fail CAS");
        assert!(
            stale_delete_on_deleted.contains("expected"),
            "{stale_delete_on_deleted}"
        );
    }
}

#[cfg(all(test, feature = "storage-sqlite"))]
mod sqlite_tests {
    use git_internal::internal::object::types::ObjectType;

    use super::*;

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn sqlite_local_push_tags_storage_kind_reflogs_and_cas_preservation() {
        let _backend = crate::utils::test::ScopedEnvVar::set("LIBRA_STORAGE_BACKEND", "sqlite");
        let tmp = tempfile::tempdir().expect("tmp");
        let target_dir = tmp.path().join("target-sqlite-tags");
        std::fs::create_dir_all(&target_dir).expect("mkdir target");
        crate::utils::test::setup_with_new_libra_in(&target_dir).await;
        let db_path = target_dir.join(".libra").join("libra.db");

        let empty_tree_oid = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let commit1_bytes = format!(
            "tree {empty_tree_oid}\nauthor T <t@example.com> 1700000000 +0000\ncommitter T <t@example.com> 1700000000 +0000\n\nc1\n"
        )
        .into_bytes();
        let commit1_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit1_bytes);
        let commit2_bytes = format!(
            "tree {empty_tree_oid}\nparent {commit1_oid}\nauthor T <t@example.com> 1700000001 +0000\ncommitter T <t@example.com> 1700000001 +0000\n\nc2\n"
        )
        .into_bytes();
        let commit2_oid = ObjectHash::from_type_and_data(ObjectType::Commit, &commit2_bytes);
        let mut objs = HashSet::new();
        objs.insert(Entry {
            hash: empty_tree_oid,
            data: Vec::new(),
            obj_type: ObjectType::Tree,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit1_oid,
            data: commit1_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });
        objs.insert(Entry {
            hash: commit2_oid,
            data: commit2_bytes,
            obj_type: ObjectType::Commit,
            chain_len: 0,
        });

        // 1. Create tag `refs/tags/v1` and verify `ConfigKind::Tag` (NOT `ConfigKind::Branch`) + reflog.
        let create_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: None,
            new_oid: commit1_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("create tag on sqlite target");
        let db = crate::internal::db::get_db_conn_instance_for_path(&db_path)
            .await
            .expect("open target sqlite db");
        let tag_row = reference::Entity::find()
            .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
            .one(&db)
            .await
            .expect("query tag row")
            .expect("tag row must exist as ConfigKind::Tag");
        assert_eq!(
            tag_row.commit.as_deref(),
            Some(commit1_oid.to_string().as_str())
        );
        assert!(
            reference::Entity::find()
                .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                .one(&db)
                .await
                .expect("query branch row")
                .is_none(),
            "tag must never be stored as ConfigKind::Branch"
        );
        assert_eq!(
            crate::internal::model::reflog::Entity::find()
                .filter(crate::internal::model::reflog::Column::RefName.eq("refs/tags/v1"))
                .all(&db)
                .await
                .expect("query tag reflogs")
                .len(),
            1
        );

        // 2. Duplicate create (`old_oid: None`) must fail CAS.
        let dup_err = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &create_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("old_oid=None must fail when tag exists");
        assert!(dup_err.contains("CAS mismatch"), "{dup_err}");

        // 3. Update with matching `old_oid`, then delete, then verify stale `old_oid`
        //    on absent tag fails BOTH Update and Delete!
        let update_tag = vec![PushRefUpdate {
            local_ref: "refs/tags/v1".to_string(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit1_oid.to_string()),
            new_oid: commit2_oid.to_string(),
            kind: PushRefUpdateKind::Update,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("update tag v1");
        let delete_tag = vec![PushRefUpdate {
            local_ref: String::new(),
            remote_ref: "refs/tags/v1".to_string(),
            old_oid: Some(commit2_oid.to_string()),
            new_oid: ObjectHash::zero_str(HashKind::Sha1),
            kind: PushRefUpdateKind::Delete,
            forced: false,
        }];
        apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect("delete tag v1");
        assert!(
            reference::Entity::find()
                .filter(reference::Column::Name.eq(Some("refs/tags/v1".to_string())))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .one(&db)
                .await
                .expect("query deleted tag")
                .is_none()
        );
        assert_eq!(
            crate::internal::model::reflog::Entity::find()
                .filter(crate::internal::model::reflog::Column::RefName.eq("refs/tags/v1"))
                .all(&db)
                .await
                .expect("query tag reflogs after create+update+delete")
                .len(),
            3
        );

        let stale_update = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &update_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Update with stale old_oid on deleted tag must fail CAS");
        assert!(stale_update.contains("CAS mismatch"), "{stale_update}");
        let stale_delete = apply_local_push_to_libra(
            &target_dir,
            HashKind::Sha1,
            &delete_tag,
            &objs,
            false,
            false,
        )
        .await
        .expect_err("Delete with stale old_oid on deleted tag must fail CAS");
        assert!(stale_delete.contains("expected"), "{stale_delete}");

        crate::internal::db::reset_db_conn_instance_for_path(&db_path).await;
    }
}
