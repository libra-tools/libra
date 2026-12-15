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
        branch::BranchStoreError,
        config::ConfigKv,
        db::{begin_write_transaction, get_db_conn_instance},
        head::Head,
        model::{reference, reflog},
        object_io::load_object,
        reflog::{Reflog, ReflogAction, ReflogContext},
    },
    utils::{client_storage::ClientStorage, path, util},
};

// Constants for tag references
const TAG_REF_PREFIX: &str = "refs/tags/";
const DEFAULT_USER: &str = "user";
const DEFAULT_EMAIL: &str = "user@example.com";
const UNKNOWN_TAG: &str = "<unknown>";

/// Maximum allowed raw payload size for a single annotated tag object during
/// bounded validation (1 MiB, issues/541 URT-01).
pub const MAX_TAG_OBJECT_BYTES: u64 = 1024 * 1024;
/// Maximum allowed cumulative payload bytes across an annotated tag chain
/// (4 MiB, issues/541 URT-01).
pub const MAX_TAG_CHAIN_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum peel depth when recursively validating nested annotated tags
/// (issues/541 URT-01).
pub const MAX_TAG_PEEL_DEPTH: usize = 64;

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
    #[error(
        "cannot lock ref 'refs/tags/{name}': '{conflicting}' exists; cannot create 'refs/tags/{name}'"
    )]
    NamespaceConflict { name: String, conflicting: String },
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
    create_with_target_and_reflog(name, message, force, sign, target, false).await
}

/// Format the reflog message (without the leading `tag: ` action prefix) for a
/// tag pointing at `target` (unpeeled), matching Git's `create_reflog_msg` in
/// `builtin/tag.c` (ADR-TG-10):
/// - commit target: `tagging <7-char> (<subject>, <UTC YYYY-MM-DD>)`
/// - tag target: `tagging <7-char> (other tag object)`
/// - tree target: `tagging <7-char> (tree object)`
/// - blob target: `tagging <7-char> (blob object)`
fn format_tag_reflog_message(target: TagTarget) -> Result<String, CreateTagError> {
    let id_str = target.id.to_string();
    let abbrev = id_str.get(..7).unwrap_or(id_str.as_str());
    match target.kind {
        ObjectType::Commit => {
            let commit: Commit = load_object(&target.id).map_err(|e| {
                CreateTagError::PersistReference(DbErr::Custom(format!(
                    "failed to load target commit {id_str} for tag reflog: {e}"
                )))
            })?;
            let (body, _) = crate::utils::commit_msg::parse_commit_msg(&commit.message);
            let subject = body.lines().next().unwrap_or("").trim_end();
            let date = chrono::DateTime::from_timestamp(commit.committer.timestamp as i64, 0)
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "1970-01-01".to_string());
            Ok(format!("tagging {abbrev} ({subject}, {date})"))
        }
        ObjectType::Tag => Ok(format!("tagging {abbrev} (other tag object)")),
        ObjectType::Tree => Ok(format!("tagging {abbrev} (tree object)")),
        ObjectType::Blob => Ok(format!("tagging {abbrev} (blob object)")),
        other => Ok(format!("tagging {abbrev} ({other} object)")),
    }
}

/// Pre-built (e.g. externally GPG/SSH signed) annotated tag object passed into
/// [`create_with_target_and_reflog_prebuilt`] so `src/command/tag.rs` can handle
/// external signing while reusing atomic dual-backend persistence and reflog
/// recording.
#[derive(Debug, Clone)]
pub struct PrebuiltAnnotatedTag {
    pub tag: git_internalTag,
    pub display_message: String,
}

/// Normalize an annotated tag message before signing/appending an armored
/// signature block, matching Git's `builtin/tag.c` layout:
/// - Empty messages stay empty (signature immediately follows the blank header separator).
/// - Non-empty messages end with a single `\n` before the signature header line.
pub fn normalize_signed_tag_message(message: &str) -> String {
    if message.is_empty() || message.ends_with('\n') {
        message.to_string()
    } else {
        format!("{message}\n")
    }
}

/// Serialize the exact unsigned tag object bytes that Git signs for `tag -s`/`-u`.
pub fn build_unsigned_tag_payload(
    target: TagTarget,
    name: &str,
    tagger: &Signature,
    normalized_message: &str,
) -> Result<Vec<u8>, CreateTagError> {
    let unsigned_tag = git_internalTag::new(
        target.id,
        target.kind,
        name.to_string(),
        tagger.clone(),
        normalized_message.to_string(),
    );
    unsigned_tag.to_data().map_err(CreateTagError::SerializeTag)
}

fn normalize_tag_ref_name(stored: &str) -> String {
    if stored.starts_with(TAG_REF_PREFIX) {
        stored.to_string()
    } else {
        format!("{TAG_REF_PREFIX}{stored}")
    }
}

/// Detect whether `refs/tags/<name>` collides hierarchically (D/F conflict)
/// with any existing `refs/tags/*` row on an existing SQLite connection/txn.
pub async fn find_df_conflict_tag_with_conn<C: sea_orm::ConnectionTrait>(
    db: &C,
    full_ref_name: &str,
) -> Result<Option<String>, DbErr> {
    let rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .all(db)
        .await?;
    let existing: Vec<String> = rows
        .into_iter()
        .filter_map(|row| row.name)
        .map(|n| normalize_tag_ref_name(&n))
        .collect();
    Ok(crate::internal::branch::find_df_conflict_branch(
        full_ref_name,
        existing.iter().map(String::as_str),
        Some(full_ref_name),
    ))
}

/// Like [`create_with_target`], additionally controlling whether a new reflog
/// should be created for `refs/tags/<name>` (`--create-reflog` or
/// `core.logAllRefUpdates=always`, ADR-TG-10 / TG-15). When the tag already has
/// reflog entries, updates that change the ref value always append a new entry
/// regardless of `create_reflog`. Same-value overwrites write neither the ref
/// nor a reflog entry.
pub async fn create_with_target_and_reflog(
    name: &str,
    message: Option<String>,
    force: bool,
    sign: bool,
    target: Option<TagTarget>,
    create_reflog: bool,
) -> Result<CreateTagResult, CreateTagError> {
    create_with_target_and_reflog_prebuilt(name, message, force, sign, target, create_reflog, None)
        .await
}

/// Like [`create_with_target_and_reflog`], optionally accepting a pre-built
/// annotated tag object (used for external GPG / SSH signing).
pub async fn create_with_target_and_reflog_prebuilt(
    name: &str,
    message: Option<String>,
    force: bool,
    sign: bool,
    target: Option<TagTarget>,
    create_reflog: bool,
    prebuilt_tag: Option<PrebuiltAnnotatedTag>,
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
    let full_ref_name = format!("{TAG_REF_PREFIX}{name}");

    // Fast-fail before creating/signing an annotated tag object when `!force`
    // and the tag already exists. The authoritative existence / D/F /
    // same-target / old_oid checks still run atomically at persistence time
    // below.
    if !force {
        match backend {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;
                let key = crate::storage::RefKey::Tag {
                    name: full_ref_name.clone(),
                };
                if store
                    .get_ref(&key)
                    .await
                    .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?
                    .is_some()
                {
                    return Err(CreateTagError::AlreadyExists(name.to_string()));
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let exists = reference::Entity::find()
                    .filter(reference::Column::Name.eq(&full_ref_name))
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .one(&db)
                    .await
                    .map_err(CreateTagError::CheckExisting)?;

                if exists.is_some() {
                    return Err(CreateTagError::AlreadyExists(name.to_string()));
                }
            }
        }
    }

    let ref_target_id: ObjectHash;
    let create_message: Option<String>;
    if let Some(prebuilt) = prebuilt_tag {
        create_message = Some(prebuilt.display_message);
        let tag_data = prebuilt
            .tag
            .to_data()
            .map_err(CreateTagError::SerializeTag)?;
        let storage = ClientStorage::try_init(path::objects())?;
        storage
            .put(&prebuilt.tag.id, &tag_data, prebuilt.tag.get_type())
            .map_err(CreateTagError::StoreObject)?;
        ref_target_id = prebuilt.tag.id;
    } else if let Some(msg) = message {
        create_message = Some(msg.clone());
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
            let normalized_msg = normalize_signed_tag_message(&msg);
            let unsigned_payload =
                build_unsigned_tag_payload(target, name, &tagger_signature, &normalized_msg)?;
            let root_dir = util::storage_path();
            let sig_hex =
                crate::internal::vault::pgp_sign(&root_dir, &unseal_key, &unsigned_payload)
                    .await
                    .map_err(|e| {
                        CreateTagError::VaultSign(format!("vault PGP signing failed: {e}"))
                    })?;
            let armored = crate::internal::vault::signature_to_armored(&sig_hex).map_err(|e| {
                CreateTagError::VaultSign(format!("failed to format PGP signature: {e}"))
            })?;
            let armored = if armored.ends_with('\n') {
                armored
            } else {
                format!("{armored}\n")
            };
            format!("{normalized_msg}{armored}")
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
        create_message = None;
        // A lightweight tag's ref stores the target object itself.
        ref_target_id = target.id;
    };

    // Save the reference (and reflog entry, when applicable) atomically against
    // the LIVE stored tag value. Same-value overwrites (`-f` pointing at the
    // exact same live object) write neither the ref nor a reflog entry
    // (ADR-TG-10).
    let ref_target = ref_target_id.to_string();
    let previous_target = match backend {
        crate::storage::StorageBackendKind::Redb => {
            const MAX_TAG_CAS_RETRIES: usize = 8;
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|err| CreateTagError::PersistReference(DbErr::Custom(err.to_string())))?;
            let key = crate::storage::RefKey::Tag {
                name: full_ref_name.clone(),
            };
            let new_target = crate::storage::RefTarget::Direct(ref_target.clone());
            let mut attempts = 0usize;
            loop {
                let live_existing = store
                    .get_ref(&key)
                    .await
                    .map_err(|err| CreateTagError::CheckExisting(DbErr::Custom(err.to_string())))?;
                if !force && live_existing.is_some() {
                    return Err(CreateTagError::AlreadyExists(name.to_string()));
                }
                let live_previous = live_existing.as_ref().map(|t| match t {
                    crate::storage::RefTarget::Direct(s)
                    | crate::storage::RefTarget::Symbolic(s) => s.clone(),
                });
                if live_previous.as_deref() == Some(ref_target.as_str()) {
                    break live_previous;
                }

                let has_existing_reflog = Reflog::find_one_with_store(&*store, &full_ref_name)
                    .await
                    .map_err(|err| {
                        CreateTagError::PersistReference(DbErr::Custom(err.to_string()))
                    })?
                    .is_some();
                let mut reflog_writes = Vec::new();
                if create_reflog || has_existing_reflog {
                    #[cfg(debug_assertions)]
                    if reflog_write_failpoint_enabled() {
                        return Err(CreateTagError::PersistReference(DbErr::Custom(
                            "LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint".to_string(),
                        )));
                    }
                    let old_oid = live_previous.clone().unwrap_or_else(|| {
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                    });
                    let reflog_msg = format_tag_reflog_message(target)?;
                    let context = ReflogContext {
                        old_oid,
                        new_oid: ref_target.clone(),
                        action: ReflogAction::Tag {
                            message: reflog_msg,
                        },
                    };
                    let cfg_store =
                        crate::storage::runtime::open_current_repo_config_store_read_only()
                            .await
                            .map_err(|err| {
                                CreateTagError::PersistReference(DbErr::Custom(err.to_string()))
                            })?;
                    let write = Reflog::build_reflog_write_with_store(
                        &*cfg_store,
                        &context,
                        &full_ref_name,
                    )
                    .await
                    .map_err(|err| {
                        CreateTagError::PersistReference(DbErr::Custom(err.to_string()))
                    })?;
                    reflog_writes.push(write);
                }

                match store
                    .update_ref_cas(
                        &key,
                        live_existing.as_ref(),
                        Some(&new_target),
                        &reflog_writes,
                    )
                    .await
                    .map_err(|err| match err {
                        crate::storage::StorageBackendError::RefNamespaceConflict {
                            conflicting,
                            ..
                        } => CreateTagError::NamespaceConflict {
                            name: name.to_string(),
                            conflicting,
                        },
                        other => CreateTagError::PersistReference(DbErr::Custom(other.to_string())),
                    })? {
                    crate::storage::git_store::RefCasOutcome::Applied { .. } => {
                        break live_previous;
                    }
                    crate::storage::git_store::RefCasOutcome::CasConflict { .. } => {
                        attempts += 1;
                        if attempts >= MAX_TAG_CAS_RETRIES {
                            return Err(CreateTagError::PersistReference(DbErr::Custom(
                                "concurrent modification detected while persisting tag reference"
                                    .to_string(),
                            )));
                        }
                    }
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let txn = begin_write_transaction(&db)
                .await
                .map_err(CreateTagError::PersistReference)?;
            let write_res: Result<(Option<String>, bool), CreateTagError> = async {
                let live_existing = reference::Entity::find()
                    .filter(reference::Column::Name.eq(&full_ref_name))
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .one(&txn)
                    .await
                    .map_err(CreateTagError::CheckExisting)?;
                if !force && live_existing.is_some() {
                    return Err(CreateTagError::AlreadyExists(name.to_string()));
                }
                if let Some(conflicting) = find_df_conflict_tag_with_conn(&txn, &full_ref_name)
                    .await
                    .map_err(CreateTagError::CheckExisting)?
                {
                    return Err(CreateTagError::NamespaceConflict {
                        name: name.to_string(),
                        conflicting,
                    });
                }
                let live_previous = live_existing.as_ref().and_then(|m| m.commit.clone());
                if live_previous.as_deref() == Some(ref_target.as_str()) {
                    return Ok((live_previous, false));
                }

                match live_existing {
                    Some(existing_ref) => {
                        let mut existing_ref: reference::ActiveModel = existing_ref.into();
                        existing_ref.commit = Set(Some(ref_target.clone()));
                        existing_ref
                            .update(&txn)
                            .await
                            .map_err(CreateTagError::PersistReference)?;
                    }
                    None => {
                        let new_ref = reference::ActiveModel {
                            name: Set(Some(full_ref_name.clone())),
                            kind: Set(reference::ConfigKind::Tag),
                            commit: Set(Some(ref_target.clone())),
                            ..Default::default()
                        };
                        new_ref
                            .insert(&txn)
                            .await
                            .map_err(CreateTagError::PersistReference)?;
                    }
                }

                let has_existing_reflog = Reflog::find_one(&txn, &full_ref_name)
                    .await
                    .map_err(|err| {
                        CreateTagError::PersistReference(DbErr::Custom(err.to_string()))
                    })?
                    .is_some();
                if create_reflog || has_existing_reflog {
                    #[cfg(debug_assertions)]
                    if reflog_write_failpoint_enabled() {
                        return Err(CreateTagError::PersistReference(DbErr::Custom(
                            "LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint".to_string(),
                        )));
                    }
                    let old_oid = live_previous.clone().unwrap_or_else(|| {
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                    });
                    let reflog_msg = format_tag_reflog_message(target)?;
                    let context = ReflogContext {
                        old_oid,
                        new_oid: ref_target.clone(),
                        action: ReflogAction::Tag {
                            message: reflog_msg,
                        },
                    };
                    Reflog::insert_single_entry(&txn, &context, &full_ref_name)
                        .await
                        .map_err(|err| {
                            CreateTagError::PersistReference(DbErr::Custom(err.to_string()))
                        })?;
                }
                Ok((live_previous, true))
            }
            .await;
            match write_res {
                Ok((live_previous, true)) => {
                    txn.commit()
                        .await
                        .map_err(CreateTagError::PersistReference)?;
                    live_previous
                }
                Ok((live_previous, false)) => {
                    let _ = txn.rollback().await;
                    live_previous
                }
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(err);
                }
            }
        }
    };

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

/// Split raw decompressed annotated tag object bytes into
/// `(unsigned_payload_bytes, armored_signature_str)` at the **last**
/// line-anchored recognized signature marker (`-----BEGIN PGP SIGNATURE-----`,
/// `-----BEGIN PGP MESSAGE-----`, `-----BEGIN SSH SIGNATURE-----`, or
/// `-----BEGIN SIGNED MESSAGE-----`), matching Git's `tag.c::verify_tag`.
pub fn split_raw_tag_signature(raw: &[u8]) -> Option<(&[u8], &str)> {
    // Signature blocks live in the message section (after the `\n\n` header
    // separator). Locate the header/body boundary first so header lines can
    // never be mistaken for a signature marker.
    let body_start = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|pos| pos + 2)?;
    let mut cut_at: Option<usize> = None;
    let mut offset = body_start;
    while offset < raw.len() {
        let rest = &raw[offset..];
        let line_len = rest
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(rest.len());
        let line = &rest[..line_len];
        if TAG_SIGNATURE_LINE_MARKERS
            .iter()
            .any(|marker| line.starts_with(marker.as_bytes()))
        {
            cut_at = Some(offset);
        }
        offset += line_len;
    }
    let pos = cut_at?;
    let armored = std::str::from_utf8(&raw[pos..]).ok()?;
    Some((&raw[..pos], armored))
}

/// Verify the PGP signature embedded in an annotated tag (`tag -v`). Extracts
/// the exact unsigned tag bytes before the appended signature block and checks
/// them against the armored signature via the vault PGP key. Returns `Ok(true)`
/// for a good signature and `Ok(false)` for a bad one.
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

    let storage = ClientStorage::try_init(path::objects())
        .map_err(|e| VerifyTagError::LoadObject(e.to_string()))?;
    let resolved_id = crate::internal::replace::resolve(object_id);
    let raw = storage
        .get(&resolved_id)
        .map_err(|e| VerifyTagError::LoadObject(e.to_string()))?;
    let Some((unsigned_payload, armored)) = split_raw_tag_signature(&raw) else {
        return Err(VerifyTagError::NotSigned(name.to_string()));
    };
    if !armored.starts_with(TAG_SIGNATURE_MARKER) {
        return Err(VerifyTagError::NotSigned(name.to_string()));
    }
    let sig_hex = crate::internal::vault::armored_to_signature_hex(armored.trim_end())
        .map_err(|e| VerifyTagError::Vault(e.to_string()))?;
    let unseal_key = crate::internal::vault::load_unseal_key()
        .await
        .ok_or(VerifyTagError::NoVaultKey)?;
    let root_dir = util::storage_path();
    let valid =
        crate::internal::vault::pgp_verify(&root_dir, &unseal_key, unsigned_payload, &sig_hex)
            .await
            .map_err(|e| VerifyTagError::Vault(e.to_string()))?;
    if valid {
        return Ok(true);
    }
    // Compatibility fallback for legacy vault-signed tags whose signed payload
    // omitted the separator newline before the PGP armor block.
    if let Some(pos) = tag.message.find(TAG_SIGNATURE_MARKER) {
        let original_message = tag.message[..pos]
            .strip_suffix('\n')
            .unwrap_or(&tag.message[..pos]);
        let legacy_unsigned = format!(
            "object {}\ntype {}\ntag {}\ntagger {}\n\n{}",
            tag.object_hash, tag.object_type, tag.tag_name, tag.tagger, original_message
        );
        if legacy_unsigned.as_bytes() != unsigned_payload {
            return crate::internal::vault::pgp_verify(
                &root_dir,
                &unseal_key,
                legacy_unsigned.as_bytes(),
                &sig_hex,
            )
            .await
            .map_err(|e| VerifyTagError::Vault(e.to_string()));
        }
    }
    Ok(false)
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
        .map_err(|err| match err {
            crate::storage::StorageBackendError::RefNamespaceConflict { conflicting, .. } => {
                CreateTagError::NamespaceConflict {
                    name: name.to_string(),
                    conflicting,
                }
            }
            other => CreateTagError::PersistReference(DbErr::Custom(other.to_string())),
        })? {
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

#[cfg(debug_assertions)]
fn reflog_write_failpoint_enabled() -> bool {
    std::env::var("LIBRA_TEST").is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE").is_ok_and(|value| value == "1")
}

/// Deletes multiple tag references (and any associated reflog entries) atomically.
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
            #[cfg(debug_assertions)]
            let failpoint: Option<&str> = if reflog_write_failpoint_enabled() {
                Some("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint")
            } else if delete_failpoint_enabled() {
                Some("LIBRA_TEST_TAG_FAIL_DELETE failpoint")
            } else {
                None
            };
            #[cfg(not(debug_assertions))]
            let failpoint: Option<&str> = None;

            let items: Vec<(crate::storage::RefKey, Option<String>)> = names
                .iter()
                .map(|name| {
                    let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
                    (
                        crate::storage::RefKey::Tag {
                            name: full_ref_name.clone(),
                        },
                        Some(full_ref_name),
                    )
                })
                .collect();
            store
                .delete_refs_with_reflogs_batch_atomic(&items, failpoint)
                .await
                .map_err(|err| anyhow::anyhow!(err.to_string()))?;
            Ok(())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = get_db_conn_instance().await;
            let txn = db_conn.begin().await?;
            for (_idx, name) in names.iter().enumerate() {
                let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
                let result = reference::Entity::delete_many()
                    .filter(reference::Column::Name.eq(&full_ref_name))
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .exec(&txn)
                    .await?;
                if result.rows_affected == 0 {
                    let _ = txn.rollback().await;
                    return Err(anyhow::anyhow!("tag '{}' not found", name));
                }
                #[cfg(debug_assertions)]
                if reflog_write_failpoint_enabled() {
                    let _ = txn.rollback().await;
                    return Err(anyhow::anyhow!(
                        "LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint"
                    ));
                }
                reflog::Entity::delete_many()
                    .filter(reflog::Column::RefName.eq(&full_ref_name))
                    .exec(&txn)
                    .await?;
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

/// Deletes a tag reference (and any associated reflog entries) from the repository.
pub async fn delete(name: &str) -> Result<(), anyhow::Error> {
    delete_many(&[name.to_string()]).await
}

/// Find a tag reference row on an existing SQLite connection/transaction
/// without dereferencing the target object. Fails closed on duplicate rows.
pub async fn find_tag_ref_with_conn<C: sea_orm::ConnectionTrait>(
    db: &C,
    name: &str,
) -> Result<Option<TagReference>, DbErr> {
    let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
    let mut rows = reference::Entity::find()
        .filter(reference::Column::Name.eq(&full_ref_name))
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .all(db)
        .await?;
    if rows.len() > 1 {
        return Err(DbErr::Custom(format!(
            "duplicate tag reference rows found for '{full_ref_name}'"
        )));
    }
    Ok(rows.pop().map(|model| TagReference {
        target: model.commit,
    }))
}

/// Insert or update a tag reference row on an existing SQLite
/// connection/transaction, preserving `target_oid` verbatim (no implicit peel).
/// Fails closed on duplicate rows.
pub async fn upsert_tag_ref_with_conn<C: sea_orm::ConnectionTrait>(
    db: &C,
    name: &str,
    target_oid: &str,
) -> Result<(), DbErr> {
    let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
    let mut rows = reference::Entity::find()
        .filter(reference::Column::Name.eq(&full_ref_name))
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .all(db)
        .await?;
    if rows.len() > 1 {
        return Err(DbErr::Custom(format!(
            "duplicate tag reference rows found for '{full_ref_name}'"
        )));
    }
    match rows.pop() {
        Some(existing) => {
            let mut active: reference::ActiveModel = existing.into();
            active.commit = Set(Some(target_oid.to_string()));
            active.update(db).await?;
        }
        None => {
            let new_row = reference::ActiveModel {
                name: Set(Some(full_ref_name)),
                kind: Set(reference::ConfigKind::Tag),
                commit: Set(Some(target_oid.to_string())),
                ..Default::default()
            };
            new_row.insert(db).await?;
        }
    }
    Ok(())
}

/// Delete a tag reference row on an existing SQLite connection/transaction.
/// Returns `Ok(true)` if a row was deleted, `Ok(false)` if absent, and fails
/// closed on duplicate rows.
pub async fn delete_tag_ref_with_conn<C: sea_orm::ConnectionTrait>(
    db: &C,
    name: &str,
) -> Result<bool, DbErr> {
    let full_ref_name = format!("{TAG_REF_PREFIX}{name}");
    let mut rows = reference::Entity::find()
        .filter(reference::Column::Name.eq(&full_ref_name))
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .all(db)
        .await?;
    if rows.len() > 1 {
        return Err(DbErr::Custom(format!(
            "duplicate tag reference rows found for '{full_ref_name}'"
        )));
    }
    let Some(existing) = rows.pop() else {
        return Ok(false);
    };
    let active: reference::ActiveModel = existing.into();
    active.delete(db).await?;
    Ok(true)
}

/// Structured failure returned by [`validate_target_object_for_tag`].
#[derive(Debug, thiserror::Error)]
pub enum TagObjectValidationError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidTag(String),
    #[error("{0}")]
    Storage(String),
}

fn parse_strict_tagger_line(tagger_rest: &str) -> Result<(), String> {
    if tagger_rest.contains('\r') || tagger_rest.contains('\0') {
        return Err("tagger line contains invalid control character".to_string());
    }
    let Some(lt) = tagger_rest.find('<') else {
        return Err("tagger line is missing '<email>'".to_string());
    };
    if lt < 2 || tagger_rest.as_bytes()[lt - 1] != b' ' {
        return Err("tagger line must have a non-empty name followed by ' <email>'".to_string());
    }
    let name = &tagger_rest[..lt - 1];
    if name.trim().is_empty() || name.contains('<') || name.contains('>') {
        return Err("tagger name is empty or contains angle brackets".to_string());
    }
    let Some(gt_rel) = tagger_rest[lt + 1..].find('>') else {
        return Err("tagger email is missing closing '>'".to_string());
    };
    let gt = lt + 1 + gt_rel;
    let email = &tagger_rest[lt + 1..gt];
    if email.is_empty()
        || email
            .bytes()
            .any(|byte| matches!(byte, b'<' | b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'\0'))
    {
        return Err("tagger email is empty or contains invalid characters".to_string());
    }
    let Some(ts_and_tz) = tagger_rest[gt + 1..].strip_prefix(' ') else {
        return Err(
            "tagger line must separate email and timestamp with a single space".to_string(),
        );
    };
    let Some((ts_str, tz_str)) = ts_and_tz.split_once(' ') else {
        return Err("tagger line is missing timestamp or timezone".to_string());
    };
    if ts_str.is_empty()
        || !ts_str.bytes().all(|byte| byte.is_ascii_digit())
        || (ts_str.len() > 1 && ts_str.starts_with('0'))
        || ts_str.parse::<u64>().is_err()
    {
        return Err(format!("invalid tagger timestamp '{ts_str}'"));
    }
    let tz_bytes = tz_str.as_bytes();
    if tz_bytes.len() != 5
        || !matches!(tz_bytes[0], b'+' | b'-')
        || !tz_bytes[1..].iter().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid tagger timezone '{tz_str}'"));
    }
    let hours = tz_str[1..3].parse::<u8>().unwrap_or(99);
    let minutes = tz_str[3..5].parse::<u8>().unwrap_or(99);
    if hours > 23 || minutes > 59 {
        return Err(format!("out-of-range tagger timezone '{tz_str}'"));
    }
    Ok(())
}

fn parse_strict_tag_headers(
    data: &[u8],
    tag_oid: ObjectHash,
) -> Result<(ObjectHash, ObjectType), TagObjectValidationError> {
    let header_bytes = if let Some(pos) = data.windows(2).position(|window| window == b"\n\n") {
        if pos == 0 {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object {tag_oid} has an empty header"
            )));
        }
        &data[..pos]
    } else {
        data.strip_suffix(b"\n").unwrap_or(data)
    };

    if header_bytes.contains(&0u8) {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} header contains a NUL byte"
        )));
    }
    let header_str = std::str::from_utf8(header_bytes).map_err(|_| {
        TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} header is not valid UTF-8"
        ))
    })?;
    let lines: Vec<&str> = header_str.split('\n').collect();
    if lines.len() != 4 {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} must contain exactly 'object', 'type', 'tag', and 'tagger' \
             headers in order (found {} header lines)",
            lines.len()
        )));
    }

    let Some(oid_hex) = lines[0].strip_prefix("object ") else {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} is missing or misordered 'object' header"
        )));
    };
    let expected_hex_len = tag_oid.kind().hex_len();
    if oid_hex.len() != expected_hex_len
        || !oid_hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} has invalid 'object' hash '{oid_hex}'"
        )));
    }
    let target_oid = crate::internal::object_format::parse_hex_for_kind(tag_oid.kind(), oid_hex)
        .map_err(|err| {
            TagObjectValidationError::InvalidTag(format!(
                "tag object {tag_oid} has invalid 'object' hash: {err}"
            ))
        })?;

    let Some(type_str) = lines[1].strip_prefix("type ") else {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} is missing or misordered 'type' header"
        )));
    };
    let declared_type = match type_str {
        "commit" => ObjectType::Commit,
        "tree" => ObjectType::Tree,
        "blob" => ObjectType::Blob,
        "tag" => ObjectType::Tag,
        other => {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object {tag_oid} has invalid 'type' header '{other}'"
            )));
        }
    };

    let Some(tag_name) = lines[2].strip_prefix("tag ") else {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} is missing or misordered 'tag' header"
        )));
    };
    if tag_name.is_empty()
        || tag_name.contains('\r')
        || !util::is_valid_refname(&format!("{TAG_REF_PREFIX}{tag_name}"))
    {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} has invalid 'tag' name '{tag_name}'"
        )));
    }

    let Some(tagger_rest) = lines[3].strip_prefix("tagger ") else {
        return Err(TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} is missing or misordered 'tagger' header"
        )));
    };
    parse_strict_tagger_line(tagger_rest).map_err(|detail| {
        TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} has invalid 'tagger' header: {detail}"
        ))
    })?;

    git_internalTag::from_bytes(data, tag_oid).map_err(|err| {
        TagObjectValidationError::InvalidTag(format!(
            "tag object {tag_oid} failed tag parsing: {err}"
        ))
    })?;

    Ok((target_oid, declared_type))
}

/// Validate that `root_oid` names an existing, valid Git object suitable as a
/// `refs/tags/*` target (issues/541 URT-01 / URT-02).
///
/// - Uses the tag-aware streaming probe so arbitrarily large valid remote-only
///   blobs/trees (`> 4 MiB`) are accepted without full-body materialization,
///   while oversized remote tags (`> 1 MiB`) abort immediately after the header.
/// - For annotated tags (`ObjectType::Tag`), enforces single-tag (`1 MiB`),
///   cumulative-chain (`4 MiB`), strict ordered header syntax, cycle detection
///   (`visited`), max peel depth (`64`), and target existence/type agreement
///   through the non-tag leaf. Returns the top-level object's [`ObjectType`].
pub fn validate_target_object_for_tag(
    storage: &ClientStorage,
    root_oid: &ObjectHash,
) -> Result<ObjectType, TagObjectValidationError> {
    let root_type = storage
        .get_object_type_streaming(root_oid, MAX_TAG_OBJECT_BYTES)
        .map_err(|error| match error {
            GitError::ObjectNotFound(detail) => TagObjectValidationError::NotFound(detail),
            GitError::InvalidObjectInfo(detail) => TagObjectValidationError::InvalidTag(detail),
            other => TagObjectValidationError::Storage(other.to_string()),
        })?;
    if root_type != ObjectType::Tag {
        return Ok(root_type);
    }

    let mut visited = std::collections::HashSet::new();
    let mut current_oid = *root_oid;
    let mut depth = 0usize;
    let mut total_chain_bytes = 0u64;

    loop {
        if !visited.insert(current_oid) {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object cycle detected at {current_oid}"
            )));
        }
        if depth >= MAX_TAG_PEEL_DEPTH {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object chain exceeds maximum peel depth of {MAX_TAG_PEEL_DEPTH}"
            )));
        }
        let remaining_budget = MAX_TAG_CHAIN_BYTES.saturating_sub(total_chain_bytes);
        if remaining_budget == 0 {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object chain exceeds cumulative {MAX_TAG_CHAIN_BYTES}-byte limit"
            )));
        }
        let single_limit = MAX_TAG_OBJECT_BYTES.min(remaining_budget);
        let (data, actual_type) = storage
            .get_typed_with_limit(&current_oid, single_limit)
            .map_err(|error| match error {
                GitError::ObjectNotFound(detail) if depth == 0 => {
                    TagObjectValidationError::NotFound(detail)
                }
                GitError::ObjectNotFound(detail) => TagObjectValidationError::InvalidTag(format!(
                    "dangling tag object target {current_oid}: {detail}"
                )),
                GitError::InvalidObjectInfo(detail) => TagObjectValidationError::InvalidTag(detail),
                other => TagObjectValidationError::Storage(other.to_string()),
            })?;
        if actual_type != ObjectType::Tag {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "expected tag object at {current_oid}, found {actual_type}"
            )));
        }
        let obj_bytes = u64::try_from(data.len()).map_err(|_| {
            TagObjectValidationError::InvalidTag(format!(
                "tag object {current_oid} size overflows u64"
            ))
        })?;
        if obj_bytes > MAX_TAG_OBJECT_BYTES {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object {current_oid} exceeds {MAX_TAG_OBJECT_BYTES} bytes"
            )));
        }
        total_chain_bytes = total_chain_bytes.checked_add(obj_bytes).ok_or_else(|| {
            TagObjectValidationError::InvalidTag("tag chain byte total overflows u64".to_string())
        })?;
        if total_chain_bytes > MAX_TAG_CHAIN_BYTES {
            return Err(TagObjectValidationError::InvalidTag(format!(
                "tag object chain exceeds cumulative {MAX_TAG_CHAIN_BYTES}-byte limit"
            )));
        }

        let (target_oid, declared_type) = parse_strict_tag_headers(&data, current_oid)?;
        if declared_type == ObjectType::Tag {
            if visited.contains(&target_oid) {
                return Err(TagObjectValidationError::InvalidTag(format!(
                    "tag object cycle detected at {target_oid}"
                )));
            }
            if depth + 1 >= MAX_TAG_PEEL_DEPTH {
                return Err(TagObjectValidationError::InvalidTag(format!(
                    "tag object chain exceeds maximum peel depth of {MAX_TAG_PEEL_DEPTH}"
                )));
            }
            let next_remaining = MAX_TAG_CHAIN_BYTES.saturating_sub(total_chain_bytes);
            if next_remaining == 0 {
                return Err(TagObjectValidationError::InvalidTag(format!(
                    "tag object chain exceeds cumulative {MAX_TAG_CHAIN_BYTES}-byte limit"
                )));
            }
            let next_limit = MAX_TAG_OBJECT_BYTES.min(next_remaining);
            let target_type = storage
                .get_object_type_streaming(&target_oid, next_limit)
                .map_err(|error| match error {
                    GitError::ObjectNotFound(_) => TagObjectValidationError::InvalidTag(format!(
                        "tag object {current_oid} points to missing tag object {target_oid}"
                    )),
                    GitError::InvalidObjectInfo(detail) => {
                        TagObjectValidationError::InvalidTag(detail)
                    }
                    other => TagObjectValidationError::Storage(other.to_string()),
                })?;
            if target_type != ObjectType::Tag {
                return Err(TagObjectValidationError::InvalidTag(format!(
                    "tag object {current_oid} declares type tag, but target {target_oid} is \
                     {target_type}"
                )));
            }
            current_oid = target_oid;
            depth += 1;
        } else {
            let leaf_type = storage
                .get_object_type_streaming(&target_oid, MAX_TAG_OBJECT_BYTES)
                .map_err(|error| match error {
                    GitError::ObjectNotFound(_) => TagObjectValidationError::InvalidTag(format!(
                        "tag object {current_oid} points to missing {declared_type} object \
                         {target_oid}"
                    )),
                    GitError::InvalidObjectInfo(detail) => {
                        TagObjectValidationError::InvalidTag(detail)
                    }
                    other => TagObjectValidationError::Storage(other.to_string()),
                })?;
            if leaf_type != declared_type {
                return Err(TagObjectValidationError::InvalidTag(format!(
                    "tag object {current_oid} declares type {declared_type}, but target \
                     {target_oid} is {leaf_type}"
                )));
            }
            return Ok(ObjectType::Tag);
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
            find_tag_ref_with_conn(&db_conn, name).await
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

/// Failures from cycle-detecting commit ancestry traversal
/// ([`collect_reachable_commits_checked`]).
#[derive(Debug, thiserror::Error)]
pub enum CommitAncestryError {
    #[error("commit ancestry contains a cycle")]
    Cycle,
    #[error("{0}")]
    Shallow(#[from] crate::internal::shallow::ShallowError),
    #[error("object {oid} is a {kind}, not a commit")]
    NotACommit { oid: ObjectHash, kind: ObjectType },
    #[error("storage broken, object not found: {0}")]
    LoadCommit(#[source] GitError),
}

fn load_commit_for_ancestry(commit_id: &ObjectHash) -> Result<Commit, CommitAncestryError> {
    match crate::utils::i18n::load_commit_decoded(commit_id) {
        Ok(mut commit) => {
            // Preserve the logical commit OID when `refs/replace/*` substituted
            // the underlying commit object content (e.g. `replace --graft`).
            if commit.id != *commit_id {
                commit.id = *commit_id;
            }
            Ok(commit)
        }
        Err(err) => {
            const MAX_TYPE_PROBE_BYTES: u64 = 64 * 1024 * 1024;
            if let Ok(storage) = util::try_objects_storage() {
                let resolved = crate::internal::replace::resolve(*commit_id);
                if let Ok(actual) =
                    storage.get_object_type_streaming(&resolved, MAX_TYPE_PROBE_BYTES)
                    && actual != ObjectType::Commit
                {
                    return Err(CommitAncestryError::NotACommit {
                        oid: *commit_id,
                        kind: actual,
                    });
                }
            }
            Err(CommitAncestryError::LoadCommit(err))
        }
    }
}

/// Collect commits reachable from `start` (optionally capped at `depth` edges,
/// where `depth = Some(0)` returns empty after validating `start`), using an
/// iterative active-path (three-color) DFS over commits that:
/// - honors `refs/replace/*` (including `replace --graft`) and `.libra/shallow`
///   boundaries,
/// - avoids stack overflow on arbitrarily deep histories, and
/// - fails closed with [`CommitAncestryError::Cycle`] on any back-edge cycle
///   without false positives on merge-diamond DAGs.
pub fn collect_reachable_commits_checked(
    start: ObjectHash,
    depth: Option<usize>,
) -> Result<Vec<Commit>, CommitAncestryError> {
    use std::collections::{HashMap, HashSet};

    struct Frame {
        id: ObjectHash,
        depth: usize,
        parents: Vec<ObjectHash>,
        next_idx: usize,
    }

    let shallow = crate::internal::shallow::ShallowSet::load()?;
    let root = load_commit_for_ancestry(&start)?;
    if depth == Some(0) {
        return Ok(Vec::new());
    }

    let root_parents = shallow
        .parents_for_walk(&start, &root.parent_commit_ids)
        .to_vec();
    let mut active: HashSet<ObjectHash> = HashSet::new();
    let mut best_depth: HashMap<ObjectHash, usize> = HashMap::new();
    let mut emitted: HashSet<ObjectHash> = HashSet::new();
    let mut reachable: Vec<Commit> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();

    active.insert(start);
    best_depth.insert(start, 0);
    emitted.insert(start);
    reachable.push(root);
    stack.push(Frame {
        id: start,
        depth: 0,
        parents: root_parents,
        next_idx: 0,
    });

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx < frame.parents.len() {
            let parent_id = frame.parents[frame.next_idx];
            let next_depth = frame.depth + 1;
            frame.next_idx += 1;

            if active.contains(&parent_id) {
                return Err(CommitAncestryError::Cycle);
            }
            if depth.is_some_and(|max_depth| next_depth >= max_depth) {
                continue;
            }
            match depth {
                None => {
                    if best_depth.contains_key(&parent_id) {
                        continue;
                    }
                }
                Some(_) => {
                    if best_depth
                        .get(&parent_id)
                        .is_some_and(|&prev| prev <= next_depth)
                    {
                        continue;
                    }
                }
            }

            let parent_commit = load_commit_for_ancestry(&parent_id)?;
            let parents = shallow
                .parents_for_walk(&parent_id, &parent_commit.parent_commit_ids)
                .to_vec();
            active.insert(parent_id);
            best_depth.insert(parent_id, next_depth);
            if emitted.insert(parent_id) {
                reachable.push(parent_commit);
            }
            stack.push(Frame {
                id: parent_id,
                depth: next_depth,
                parents,
                next_idx: 0,
            });
        } else if let Some(done) = stack.pop() {
            active.remove(&done.id);
        }
    }

    Ok(reachable)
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
        assert_eq!(
            CreateTagError::NamespaceConflict {
                name: "foo/bar".to_string(),
                conflicting: "refs/tags/foo".to_string(),
            }
            .to_string(),
            "cannot lock ref 'refs/tags/foo/bar': 'refs/tags/foo' exists; cannot create 'refs/tags/foo/bar'",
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
