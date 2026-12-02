//! Tag operations that resolve target objects, build annotated or lightweight tags, persist refs in the database, and write tag objects to storage.

use std::io;

use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        blob::Blob,
        commit::Commit,
        signature::{Signature, SignatureType},
        tag::Tag as git_internalTag,
        tree::Tree,
        types::ObjectType,
    },
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, Set, TransactionTrait,
};

use crate::{
    internal::{
        branch::BranchStoreError, config::ConfigKv, db::get_db_conn_instance, head::Head,
        model::reference, object_io::load_object,
    },
    utils::{client_storage::ClientStorage, path, util},
};

// Constants for tag references
const TAG_REF_PREFIX: &str = "refs/tags/";
const DEFAULT_USER: &str = "user";
const DEFAULT_EMAIL: &str = "user@example.com";
const UNKNOWN_TAG: &str = "<unknown>";

/// Enum representing the possible object types a tag can point to.
#[derive(Debug)]
pub enum TagObject {
    Commit(Commit),
    Tag(git_internalTag),
    Tree(Tree),
    Blob(Blob),
}

impl TagObject {
    pub fn get_type(&self) -> ObjectType {
        match self {
            TagObject::Commit(_) => ObjectType::Commit,
            TagObject::Tag(_) => ObjectType::Tag,
            TagObject::Tree(_) => ObjectType::Tree,
            TagObject::Blob(_) => ObjectType::Blob,
        }
    }

    pub fn to_data(&self) -> Result<Vec<u8>, GitError> {
        match self {
            TagObject::Commit(c) => c.to_data(),
            TagObject::Tag(t) => t.to_data(),
            TagObject::Tree(t) => t.to_data(),
            TagObject::Blob(b) => b.to_data(),
        }
    }
}

/// Represents a tag in the context of Libra, containing its name and the object it points to.
pub struct Tag {
    pub name: String,
    pub object: TagObject,
}

/// Lightweight snapshot of a tag reference row.
///
/// This intentionally preserves the raw ref target string so recovery paths
/// such as `tag -d` can operate even when the target object is missing or the
/// stored hash is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagReference {
    pub target: Option<String>,
}

/// Semantic failures that can occur while creating a tag.
#[derive(Debug, thiserror::Error)]
pub enum CreateTagError {
    #[error("Cannot create tag: HEAD does not point to a commit")]
    HeadUnborn,
    #[error("failed to resolve HEAD commit: {0}")]
    ResolveHead(#[source] BranchStoreError),
    #[error("Tag '{0}' already exists")]
    AlreadyExists(String),
    #[error("failed to query existing tag refs: {0}")]
    CheckExisting(#[source] DbErr),
    #[error("failed to serialize annotated tag object: {0}")]
    SerializeTag(#[source] GitError),
    #[error("failed to store annotated tag object: {0}")]
    StoreObject(#[source] io::Error),
    #[error("failed to persist tag reference: {0}")]
    PersistReference(#[source] DbErr),
    #[error("failed to sign annotated tag: {0}")]
    VaultSign(String),
}

impl From<std::io::Error> for CreateTagError {
    fn from(error: std::io::Error) -> Self {
        CreateTagError::StoreObject(error)
    }
}

/// The object a new tag points at, unpeeled, together with its actual type:
/// a commit, or an annotated tag whose chain peels to a commit (the new tag is
/// then a nested tag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagTarget {
    pub id: ObjectHash,
    pub kind: ObjectType,
}

#[derive(Debug, Clone)]
pub struct CreateTagResult {
    pub name: String,
    pub target: ObjectHash,
    pub previous_target: Option<String>,
    pub annotated: bool,
    pub message: Option<String>,
}

/// Creates a new tag, either lightweight or annotated, pointing to the current HEAD commit.
///
/// * `name` - The name of the tag.
/// * `message` - If `Some`, creates an annotated tag with the given message. If `None`, creates a lightweight tag.
pub async fn create(
    name: &str,
    message: Option<String>,
    force: bool,
    sign: bool,
) -> Result<CreateTagResult, CreateTagError> {
    create_with_target(name, message, force, sign, None).await
}

/// Like [`create`], but points the tag at `target` instead of HEAD when one is
/// given (`libra tag <name> <commit>`). A lightweight tag's ref stores
/// `target.id`; an annotated or signed tag object records `object <target.id>`
/// and `type <target.kind>`, and a signature covers exactly those header
/// values, so `tag -v` verifies what is stored. HEAD is not read at all when a
/// target is given, so tagging works on an unborn branch.
pub async fn create_with_target(
    name: &str,
    message: Option<String>,
    force: bool,
    sign: bool,
    target: Option<TagTarget>,
) -> Result<CreateTagResult, CreateTagError> {
    let target = match target {
        Some(target) => target,
        None => match Head::current_commit_result().await {
            Ok(Some(head_commit_id)) => TagTarget {
                id: head_commit_id,
                kind: ObjectType::Commit,
            },
            Ok(None) => return Err(CreateTagError::HeadUnborn),
            Err(source) => return Err(CreateTagError::ResolveHead(source)),
        },
    };

    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;

    let mut redb_expected: Option<crate::storage::RefTarget> = None;
    let mut sqlite_existing: Option<reference::Model> = None;
    let mut sqlite_db: Option<sea_orm::DatabaseConnection> = None;

    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;
            let key = crate::storage::RefKey::Tag {
                name: format!("{TAG_REF_PREFIX}{name}"),
            };
            let current = store
                .get_ref(&key)
                .await
                .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;
            if current.is_some() && !force {
                return Err(CreateTagError::AlreadyExists(name.to_string()));
            }
            redb_expected = current;
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let exists = reference::Entity::find()
                .filter(reference::Column::Name.eq(format!("{}{}", TAG_REF_PREFIX, name)))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .one(&db)
                .await
                .map_err(CreateTagError::CheckExisting)?;

            if exists.is_some() && !force {
                return Err(CreateTagError::AlreadyExists(name.to_string()));
            }
            sqlite_existing = exists;
            sqlite_db = Some(db);
        }
    }

    let ref_target_id: ObjectHash;
    let create_message = message.clone();
    if let Some(msg) = message {
        // Create an annotated tag object
        let user_name = ConfigKv::get("user.name")
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
            .unwrap_or_else(|| DEFAULT_USER.to_string());
        let user_email = ConfigKv::get("user.email")
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
            .unwrap_or_else(|| DEFAULT_EMAIL.to_string());
        let tagger_signature = Signature::new(SignatureType::Tagger, user_name, user_email);

        // `tag -s`: sign the canonical (unsigned) tag content with the vault PGP
        // key and append the armored signature block to the message, matching
        // Git's signed-tag layout. The tagger is built exactly once so the
        // signed bytes match the stored object.
        let msg = if sign {
            let unseal_key = crate::internal::vault::load_unseal_key()
                .await
                .ok_or_else(|| {
                    CreateTagError::VaultSign(
                        "tag signing requested but no vault unseal key was found".to_string(),
                    )
                })?;
            let unsigned_content = format!(
                "object {}\ntype {}\ntag {}\ntagger {}\n\n{}",
                target.id, target.kind, name, tagger_signature, msg
            );
            let root_dir = util::storage_path();
            let sig_hex = crate::internal::vault::pgp_sign(
                &root_dir,
                &unseal_key,
                unsigned_content.as_bytes(),
            )
            .await
            .map_err(|e| CreateTagError::VaultSign(format!("vault PGP signing failed: {e}")))?;
            let armored = crate::internal::vault::signature_to_armored(&sig_hex).map_err(|e| {
                CreateTagError::VaultSign(format!("failed to format PGP signature: {e}"))
            })?;
            format!("{msg}\n{armored}")
        } else {
            msg
        };

        let git_internal_tag = git_internalTag::new(
            target.id,
            target.kind,
            name.to_string(),
            tagger_signature,
            msg,
        );

        // The ID is now calculated inside git_internalTag::new, so we can use it directly.
        let tag_data = git_internal_tag
            .to_data()
            .map_err(CreateTagError::SerializeTag)?;
        let storage = ClientStorage::try_init(path::objects())?;
        storage
            .put(&git_internal_tag.id, &tag_data, git_internal_tag.get_type())
            .map_err(CreateTagError::StoreObject)?;

        ref_target_id = git_internal_tag.id;
    } else {
        // A lightweight tag's ref stores the target object itself.
        ref_target_id = target.id;
    };

    let previous_target = match backend {
        crate::storage::StorageBackendKind::Redb => redb_expected.as_ref().map(|t| match t {
            crate::storage::RefTarget::Direct(s) | crate::storage::RefTarget::Symbolic(s) => {
                s.clone()
            }
        }),
        crate::storage::StorageBackendKind::Sqlite => {
            sqlite_existing.as_ref().and_then(|m| m.commit.clone())
        }
    };

    // Save the reference in the database
    let ref_target = ref_target_id.to_string();
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|err| CreateTagError::PersistReference(DbErr::Custom(err.to_string())))?;
            let key = crate::storage::RefKey::Tag {
                name: format!("{TAG_REF_PREFIX}{name}"),
            };
            let new_target = crate::storage::RefTarget::Direct(ref_target);
            match store
                .update_ref_cas(&key, redb_expected.as_ref(), Some(&new_target), &[])
                .await
                .map_err(|err| CreateTagError::PersistReference(DbErr::Custom(err.to_string())))?
            {
                crate::storage::git_store::RefCasOutcome::Applied { .. } => {}
                crate::storage::git_store::RefCasOutcome::CasConflict { .. } => {
                    return Err(CreateTagError::PersistReference(DbErr::Custom(
                        "concurrent modification detected while persisting tag reference"
                            .to_string(),
                    )));
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = match sqlite_db {
                Some(db) => db,
                None => get_db_conn_instance().await,
            };
            match sqlite_existing {
                Some(existing_ref) => {
                    let mut existing_ref: reference::ActiveModel = existing_ref.into();
                    existing_ref.commit = Set(Some(ref_target));
                    existing_ref
                        .update(&db)
                        .await
                        .map_err(CreateTagError::PersistReference)?;
                }
                None => {
                    let new_ref = reference::ActiveModel {
                        name: Set(Some(format!("{}{}", TAG_REF_PREFIX, name))),
                        kind: Set(reference::ConfigKind::Tag),
                        commit: Set(Some(ref_target)),
                        ..Default::default()
                    };
                    new_ref
                        .insert(&db)
                        .await
                        .map_err(CreateTagError::PersistReference)?;
                }
            }
        }
    }

    Ok(CreateTagResult {
        name: name.to_string(),
        target: ref_target_id,
        previous_target,
        annotated: create_message.is_some(),
        message: create_message,
    })
}

/// Marker that introduces the armored PGP signature appended to a signed tag's
/// message (see [`create`] with `sign = true`).
const TAG_SIGNATURE_MARKER: &str = "-----BEGIN PGP SIGNATURE-----";

/// Line-anchored signature headers recognized when stripping trailing armored
/// signatures from an annotated tag message for display (matches Git's
/// `gpg-interface.c` line-start matching).
const TAG_SIGNATURE_LINE_MARKERS: [&str; 4] = [
    "-----BEGIN PGP SIGNATURE-----",
    "-----BEGIN PGP MESSAGE-----",
    "-----BEGIN SSH SIGNATURE-----",
    "-----BEGIN SIGNED MESSAGE-----",
];

/// Return the unsigned portion of an annotated tag message by cutting at the
/// **last** line that begins with a recognized armored signature header.
/// Markers appearing mid-line inside the message body are preserved.
pub fn tag_message_without_signature(message: &str) -> &str {
    let mut cut_at: Option<usize> = None;
    let mut offset = 0usize;
    for line in message.split_inclusive('\n') {
        if TAG_SIGNATURE_LINE_MARKERS
            .iter()
            .any(|marker| line.starts_with(marker))
        {
            cut_at = Some(offset);
        }
        offset += line.len();
    }
    match cut_at {
        Some(pos) => &message[..pos],
        None => message,
    }
}

/// Semantic failures while verifying a signed tag (`tag -v`).
#[derive(Debug, thiserror::Error)]
pub enum VerifyTagError {
    #[error("tag '{0}' not found")]
    NotFound(String),
    #[error("tag '{0}' is not an annotated tag")]
    NotAnnotated(String),
    #[error("tag '{0}' is not signed")]
    NotSigned(String),
    #[error("no vault unseal key found")]
    NoVaultKey,
    #[error("failed to load tag object: {0}")]
    LoadObject(String),
    #[error("vault verification failed: {0}")]
    Vault(String),
}

/// Verify the PGP signature embedded in an annotated tag (`tag -v`). Reconstructs
/// the canonical unsigned tag content (everything before the appended signature)
/// and checks it against the armored signature via the vault PGP key. Returns
/// `Ok(true)` for a good signature and `Ok(false)` for a bad one.
pub async fn verify(name: &str) -> Result<bool, VerifyTagError> {
    let tag_ref = find_tag_ref(name)
        .await
        .map_err(|e| VerifyTagError::LoadObject(e.to_string()))?
        .ok_or_else(|| VerifyTagError::NotFound(name.to_string()))?;
    let target = tag_ref
        .target
        .ok_or_else(|| VerifyTagError::NotFound(name.to_string()))?;
    let object_id = crate::internal::object_format::parse_repo_oid(&target)
        .map_err(|e| VerifyTagError::LoadObject(e.to_string()))?;
    let tag = load_object::<git_internalTag>(&object_id)
        .map_err(|_| VerifyTagError::NotAnnotated(name.to_string()))?;

    let Some(pos) = tag.message.find(TAG_SIGNATURE_MARKER) else {
        return Err(VerifyTagError::NotSigned(name.to_string()));
    };
    let armored = &tag.message[pos..];
    let original_message = tag.message[..pos]
        .strip_suffix('\n')
        .unwrap_or(&tag.message[..pos]);

    // Reconstruct the exact bytes that were signed (the tag object content minus
    // the appended signature block), matching `create`'s serialization.
    let unsigned_content = format!(
        "object {}\ntype {}\ntag {}\ntagger {}\n\n{}",
        tag.object_hash, tag.object_type, tag.tag_name, tag.tagger, original_message
    );
    let sig_hex = crate::internal::vault::armored_to_signature_hex(armored)
        .map_err(|e| VerifyTagError::Vault(e.to_string()))?;
    let unseal_key = crate::internal::vault::load_unseal_key()
        .await
        .ok_or(VerifyTagError::NoVaultKey)?;
    let root_dir = util::storage_path();
    crate::internal::vault::pgp_verify(
        &root_dir,
        &unseal_key,
        unsigned_content.as_bytes(),
        &sig_hex,
    )
    .await
    .map_err(|e| VerifyTagError::Vault(e.to_string()))
}

/// Typed failures from [`list`]. Lets callers distinguish a transient SQLite
/// read failure (mapped to `IoReadFailed`) from a genuinely corrupt tag row
/// (`RepoCorrupt`) without parsing the underlying error string.
#[derive(Debug, thiserror::Error)]
pub enum ListTagError {
    #[error("failed to query tag references: {0}")]
    Query(#[from] DbErr),

    #[error("tag '{name}' is missing the commit field")]
    MissingCommit { name: String },

    #[error("tag '{name}' has invalid object hash: {detail}")]
    InvalidObjectHash { name: String, detail: String },

    #[error("tag reference row is missing the name field")]
    MissingName,

    #[error("failed to load object for tag '{name}': {detail}")]
    LoadObject { name: String, detail: String },
}

/// Create or overwrite a tag reference directly against a [`crate::storage::GitStore`].
pub async fn create_lightweight_with_store(
    store: &dyn crate::storage::GitStore,
    name: &str,
    target_oid: ObjectHash,
    force: bool,
) -> Result<CreateTagResult, CreateTagError> {
    let key = crate::storage::RefKey::Tag {
        name: format!("{TAG_REF_PREFIX}{name}"),
    };
    let existing = store
        .get_ref(&key)
        .await
        .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;
    if existing.is_some() && !force {
        return Err(CreateTagError::AlreadyExists(name.to_string()));
    }
    let previous_target = existing.as_ref().map(|t| match t {
        crate::storage::RefTarget::Direct(s) | crate::storage::RefTarget::Symbolic(s) => s.clone(),
    });
    let target = crate::storage::RefTarget::Direct(target_oid.to_string());
    match store
        .update_ref_cas(&key, existing.as_ref(), Some(&target), &[])
        .await
        .map_err(|err| CreateTagError::PersistReference(DbErr::Custom(err.to_string())))?
    {
        crate::storage::RefCasOutcome::Applied { .. } => Ok(CreateTagResult {
            name: name.to_string(),
            target: target_oid,
            previous_target,
            annotated: false,
            message: None,
        }),
        crate::storage::RefCasOutcome::CasConflict { .. } => {
            Err(CreateTagError::AlreadyExists(name.to_string()))
        }
    }
}

/// Find a tag reference row directly against a [`crate::storage::GitStore`].
pub async fn find_tag_ref_with_store(
    store: &dyn crate::storage::GitStore,
    name: &str,
) -> Result<Option<TagReference>, DbErr> {
    let key = crate::storage::RefKey::Tag {
        name: format!("{TAG_REF_PREFIX}{name}"),
    };
    let target = store
        .get_ref(&key)
        .await
        .map_err(|err| DbErr::Custom(err.to_string()))?;
    Ok(target.map(|t| match t {
        crate::storage::RefTarget::Direct(oid) | crate::storage::RefTarget::Symbolic(oid) => {
            TagReference { target: Some(oid) }
        }
    }))
}

/// Delete a tag reference directly against a [`crate::storage::GitStore`].
pub async fn delete_with_store(
    store: &dyn crate::storage::GitStore,
    name: &str,
) -> Result<(), anyhow::Error> {
    let key = crate::storage::RefKey::Tag {
        name: format!("{TAG_REF_PREFIX}{name}"),
    };
    let Some(existing) = store
        .get_ref(&key)
        .await
        .map_err(|err| anyhow::anyhow!(err.to_string()))?
    else {
        return Err(anyhow::anyhow!("tag '{}' not found", name));
    };
    match store
        .update_ref_cas(&key, Some(&existing), None, &[])
        .await
        .map_err(|err| anyhow::anyhow!(err.to_string()))?
    {
        crate::storage::RefCasOutcome::Applied { .. } => Ok(()),
        crate::storage::RefCasOutcome::CasConflict { .. } => {
            Err(anyhow::anyhow!("tag '{}' modified concurrently", name))
        }
    }
}

/// Lists all tags available in the repository.
pub async fn list() -> Result<Vec<Tag>, ListTagError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| ListTagError::Query(DbErr::Custom(err.to_string())))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| ListTagError::Query(DbErr::Custom(err.to_string())))?;
            let records = store
                .list_refs(None)
                .await
                .map_err(|err| ListTagError::Query(DbErr::Custom(err.to_string())))?;
            let mut tags = Vec::new();
            for rec in records {
                let crate::storage::RefKey::Tag { name: stored_name } = rec.key else {
                    continue;
                };
                let commit_str = match rec.target {
                    crate::storage::RefTarget::Direct(s)
                    | crate::storage::RefTarget::Symbolic(s) => s,
                };
                let object_id = crate::internal::object_format::parse_repo_oid(&commit_str)
                    .map_err(|e| ListTagError::InvalidObjectHash {
                        name: stored_name.clone(),
                        detail: e.to_string(),
                    })?;
                let object =
                    load_object_trait(&object_id)
                        .await
                        .map_err(|e| ListTagError::LoadObject {
                            name: stored_name.clone(),
                            detail: e.to_string(),
                        })?;
                let tag_name = stored_name
                    .strip_prefix(TAG_REF_PREFIX)
                    .unwrap_or(stored_name.as_str())
                    .to_string();
                tags.push(Tag {
                    name: tag_name,
                    object,
                });
            }
            Ok(tags)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = get_db_conn_instance().await;
            let models = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .all(&db_conn)
                .await?;

            let mut tags = Vec::new();
            for m in models {
                let display_name = m.name.as_deref().unwrap_or(UNKNOWN_TAG).to_string();
                let commit_str = m
                    .commit
                    .as_ref()
                    .ok_or_else(|| ListTagError::MissingCommit {
                        name: display_name.clone(),
                    })?;
                let object_id = crate::internal::object_format::parse_repo_oid(commit_str)
                    .map_err(|e| ListTagError::InvalidObjectHash {
                        name: display_name.clone(),
                        detail: e.to_string(),
                    })?;
                let object =
                    load_object_trait(&object_id)
                        .await
                        .map_err(|e| ListTagError::LoadObject {
                            name: display_name.clone(),
                            detail: e.to_string(),
                        })?;
                let stored_name = m.name.as_ref().ok_or(ListTagError::MissingName)?;
                let tag_name = stored_name
                    .strip_prefix(TAG_REF_PREFIX)
                    .unwrap_or(stored_name.as_str())
                    .to_string();
                tags.push(Tag {
                    name: tag_name,
                    object,
                });
            }
            Ok(tags)
        }
    }
}

#[cfg(debug_assertions)]
fn delete_failpoint_enabled() -> bool {
    std::env::var("LIBRA_TEST").is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_TAG_FAIL_DELETE").is_ok_and(|value| value == "1")
}

/// Deletes multiple tag references atomically.
///
/// Both SQLite and Redb execute all deletions inside a single database write
/// transaction so any missing tag or mid-batch failure aborts the entire batch
/// with zero tags deleted.
pub async fn delete_many(names: &[String]) -> Result<(), anyhow::Error> {
    if names.is_empty() {
        return Ok(());
    }
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| anyhow::anyhow!(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|err| anyhow::anyhow!(err.to_string()))?;
            let keys: Vec<crate::storage::RefKey> = names
                .iter()
                .map(|name| crate::storage::RefKey::Tag {
                    name: format!("{TAG_REF_PREFIX}{name}"),
                })
                .collect();
            #[cfg(debug_assertions)]
            let failpoint = delete_failpoint_enabled();
            #[cfg(not(debug_assertions))]
            let failpoint = false;
            store
                .delete_refs_batch_atomic(&keys, failpoint)
                .await
                .map_err(|err| anyhow::anyhow!(err.to_string()))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = get_db_conn_instance().await;
            let txn = db_conn.begin().await?;
            for (_idx, name) in names.iter().enumerate() {
                let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
                let result = reference::Entity::delete_many()
                    .filter(reference::Column::Name.eq(full_ref_name))
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .exec(&txn)
                    .await?;
                if result.rows_affected == 0 {
                    let _ = txn.rollback().await;
                    return Err(anyhow::anyhow!("tag '{}' not found", name));
                }
                #[cfg(debug_assertions)]
                if _idx == 0 && delete_failpoint_enabled() {
                    let _ = txn.rollback().await;
                    return Err(anyhow::anyhow!("LIBRA_TEST_TAG_FAIL_DELETE failpoint"));
                }
            }
            txn.commit().await?;
            Ok(())
        }
    }
}

/// Deletes a tag reference from the repository.
pub async fn delete(name: &str) -> Result<(), anyhow::Error> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| anyhow::anyhow!(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|err| anyhow::anyhow!(err.to_string()))?;
            delete_with_store(store.as_ref(), name).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = get_db_conn_instance().await;
            let full_ref_name = format!("{}{}", TAG_REF_PREFIX, name);

            let result = reference::Entity::delete_many()
                .filter(reference::Column::Name.eq(full_ref_name))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .exec(&db_conn)
                .await?;

            if result.rows_affected == 0 {
                Err(anyhow::anyhow!("tag '{}' not found", name))
            } else {
                Ok(())
            }
        }
    }
}

/// Finds the raw tag reference row without dereferencing the target object.
pub async fn find_tag_ref(name: &str) -> Result<Option<TagReference>, DbErr> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| DbErr::Custom(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| DbErr::Custom(err.to_string()))?;
            find_tag_ref_with_store(store.as_ref(), name).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = get_db_conn_instance().await;
            let full_ref_name = format!("{}{}", TAG_REF_PREFIX, name);

            let model = reference::Entity::find()
                .filter(reference::Column::Name.eq(full_ref_name))
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .one(&db_conn)
                .await?;

            Ok(model.map(|m| TagReference { target: m.commit }))
        }
    }
}

/// Finds a tag by name and returns the tag object and the final commit
pub async fn find_tag_and_commit(name: &str) -> Result<Option<(TagObject, Commit)>, GitError> {
    let commit_str = match find_tag_ref(name)
        .await
        .map_err(|e| GitError::CustomError(e.to_string()))?
    {
        Some(tag_ref) => tag_ref
            .target
            .ok_or_else(|| GitError::CustomError("Tag is missing commit field".to_string()))?,
        None => return Ok(None),
    };

    let target_id = crate::internal::object_format::parse_repo_oid(&commit_str)
        .map_err(|_| GitError::InvalidHashValue(commit_str.to_string()))?;
    let ref_object = load_object_trait(&target_id).await?;

    // If the ref points to a tag object, dereference it to get the commit
    let commit_id = if let TagObject::Tag(tag_object) = &ref_object {
        tag_object.object_hash
    } else {
        target_id
    };

    let commit: Commit = load_object(&commit_id)?;
    Ok(Some((ref_object, commit)))
}

/// Load a Git object and return it as a `TagObject`.
pub async fn load_object_trait(hash: &ObjectHash) -> Result<TagObject, GitError> {
    // Use ClientStorage to get the object type first
    let storage = ClientStorage::try_init(path::objects())?;
    let obj_type = storage
        .get_object_type(hash)
        .map_err(|e| GitError::ObjectNotFound(format!("{}: {}", hash, e)))?;
    match obj_type {
        ObjectType::Commit => {
            let commit = load_object::<Commit>(hash)
                .map_err(|e| GitError::ObjectNotFound(format!("{}: {}", hash, e)))?;
            Ok(TagObject::Commit(commit))
        }
        ObjectType::Tag => {
            let tag = load_object::<git_internalTag>(hash)
                .map_err(|e| GitError::ObjectNotFound(format!("{}: {}", hash, e)))?;
            Ok(TagObject::Tag(tag))
        }
        ObjectType::Tree => {
            let tree = load_object::<Tree>(hash)
                .map_err(|e| GitError::ObjectNotFound(format!("{}: {}", hash, e)))?;
            Ok(TagObject::Tree(tree))
        }
        ObjectType::Blob => {
            let blob = load_object::<Blob>(hash)
                .map_err(|e| GitError::ObjectNotFound(format!("{}: {}", hash, e)))?;
            Ok(TagObject::Blob(blob))
        }
        _ => Err(GitError::ObjectNotFound(hash.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the `Display` format contract for [`CreateTagError`]. The
    /// strings are produced via `thiserror` `#[error(...)]` attributes
    /// and surface in the `tag` CLI command's human + `--json` output
    /// envelope. Future refactors that touch the `#[error(...)]`
    /// attributes will trip this test.
    #[test]
    fn create_tag_error_display_pins_each_variant() {
        // Static-message variants (the source-chained ones below cover
        // the `{0}` interpolation slot).
        assert_eq!(
            CreateTagError::HeadUnborn.to_string(),
            "Cannot create tag: HEAD does not point to a commit",
        );
        assert_eq!(
            CreateTagError::AlreadyExists("v1.0.0".to_string()).to_string(),
            "Tag 'v1.0.0' already exists",
        );

        // Source-chained variants: only assert the surface prefix; the
        // `{0}` portion forwards to the source error's Display, which
        // is owned by the upstream crate or by another pinned test
        // (BranchStoreError in v0.17.272). Pin every source-chained
        // variant so the test honours the "each variant" name — a
        // future patch that drops the trailing space or rewrites the
        // prefix on any variant trips this guard regardless of which
        // source error variant the caller happened to construct.
        let resolve = CreateTagError::ResolveHead(BranchStoreError::NotFound("main".to_string()));
        assert!(
            resolve
                .to_string()
                .starts_with("failed to resolve HEAD commit: "),
            "unexpected: {resolve}",
        );
        let check_existing = CreateTagError::CheckExisting(DbErr::Custom("ignored".to_string()));
        assert!(
            check_existing
                .to_string()
                .starts_with("failed to query existing tag refs: "),
            "unexpected: {check_existing}",
        );
        let serialize =
            CreateTagError::SerializeTag(GitError::ConversionError("ignored".to_string()));
        assert!(
            serialize
                .to_string()
                .starts_with("failed to serialize annotated tag object: "),
            "unexpected: {serialize}",
        );
        let store =
            CreateTagError::StoreObject(io::Error::new(io::ErrorKind::PermissionDenied, "ignored"));
        assert!(
            store
                .to_string()
                .starts_with("failed to store annotated tag object: "),
            "unexpected: {store}",
        );
        let persist = CreateTagError::PersistReference(DbErr::Custom("ignored".to_string()));
        assert!(
            persist
                .to_string()
                .starts_with("failed to persist tag reference: "),
            "unexpected: {persist}",
        );
    }

    #[test]
    fn tag_message_without_signature_is_line_aware() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "embedded mid-line marker is kept verbatim",
                "The marker -----BEGIN PGP SIGNATURE----- starts an armored signature.\nKeep this release note.\n",
                "The marker -----BEGIN PGP SIGNATURE----- starts an armored signature.\nKeep this release note.\n",
            ),
            (
                "line-anchored PGP SIGNATURE block is stripped",
                "release notes\n-----BEGIN PGP SIGNATURE-----\nAAAA\n-----END PGP SIGNATURE-----\n",
                "release notes\n",
            ),
            (
                "line-anchored PGP MESSAGE block is stripped",
                "release notes\n-----BEGIN PGP MESSAGE-----\nBBBB\n-----END PGP MESSAGE-----\n",
                "release notes\n",
            ),
            (
                "line-anchored SSH SIGNATURE block is stripped",
                "ssh msg\n-----BEGIN SSH SIGNATURE-----\nCCCC\n-----END SSH SIGNATURE-----\n",
                "ssh msg\n",
            ),
            (
                "line-anchored SIGNED MESSAGE (X.509) block is stripped",
                "x509 msg\n-----BEGIN SIGNED MESSAGE-----\nDDDD\n-----END SIGNED MESSAGE-----\n",
                "x509 msg\n",
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                tag_message_without_signature(input),
                *expected,
                "case failed: {label}"
            );
        }
    }
}
