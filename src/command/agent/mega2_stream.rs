//! Repository source and pending epoch binding for Mega2 traces (LTR-10).
//!
//! The source is the repository `RepoIdentity` (`libra.repoid`), taken
//! verbatim. The first epoch is written to the repository config database
//! before this function returns, and this module never opens a socket.
//! A later epoch is stored only for an explicit new-stream request.
//! Linked worktrees share the common repository database, so they share
//! the same source and epoch. An independent clone has its own database
//! and therefore its own source.

use std::{fmt, path::Path};

use sea_orm::{ConnectionTrait, DatabaseConnection, TransactionSession, TransactionTrait};
use uuid::Uuid;

#[cfg(feature = "storage-sqlite")]
use crate::internal::db;
#[cfg(feature = "storage-sqlite")]
use crate::utils::util::DATABASE;
use crate::{
    internal::{config::ConfigKv, workspace::RepoIdentity},
    storage::StorageBackendKind,
    utils::util,
};

pub const SOURCE_KEY: &str = "libra.traces.mega2.source";
pub const EPOCH_KEY: &str = "libra.traces.mega2.epoch";
pub const RECEIPT_TIP_KEY: &str = "libra.traces.mega2.receipt.tip";
pub const RECEIPT_SCOPE_KEY: &str = "libra.traces.mega2.receipt.scope";
pub const RECEIPT_STATE_KEY: &str = "libra.traces.mega2.receipt.state";
/// Target path and epoch the receipt scope belongs to. A confirmed scope is
/// reused through the by-scope locator only for the same target and epoch.
pub const RECEIPT_TARGET_KEY: &str = "libra.traces.mega2.receipt.target";
pub const RECEIPT_EPOCH_KEY: &str = "libra.traces.mega2.receipt.epoch";
pub const STATE_PENDING: &str = "pending";
pub const STATE_CONFIRMED: &str = "confirmed";
pub const STATE_SCOPE_PENDING: &str = "scope_resolution_pending";

/// How the caller wants the persisted epoch to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochIntent {
    /// Keep the persisted epoch. Create the first one when none exists.
    Current,
    /// Store a new epoch. This is the only way to replace an existing one.
    NewStream,
}

/// Source and epoch that are already durable in the repository database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEpochBinding {
    pub source: String,
    pub epoch: String,
}

#[derive(Debug)]
pub enum Mega2StreamError {
    Source(String),
    Store(String),
    Epoch(String),
}

impl fmt::Display for Mega2StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(message) | Self::Store(message) | Self::Epoch(message) => {
                formatter.write_str(message)
            }
        }
    }
}

impl std::error::Error for Mega2StreamError {}

/// Read `libra.repoid` for `workdir`, following a linked worktree's common
/// storage. Does not create an identity or an epoch.
pub async fn repository_config_at(
    workdir: &Path,
    key: &str,
) -> Result<Option<String>, Mega2StreamError> {
    let storage = resolve_storage_path(workdir)?;
    match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(|error| Mega2StreamError::Store(error.to_string()))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let config = crate::storage::runtime::open_repo_config_store_read_only(&storage)
                    .await
                    .map_err(|error| Mega2StreamError::Store(error.to_string()))?;
                config_value_with_store(config.as_ref(), key).await
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = key;
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-redb`".to_string(),
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let connection = open_repository(workdir).await?;
                config_value(&connection, key).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = key;
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-sqlite`".to_string(),
                ))
            }
        }
    }
}

pub async fn read_repository_source_at(workdir: &Path) -> Result<String, Mega2StreamError> {
    let storage = resolve_storage_path(workdir)?;
    match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(|error| Mega2StreamError::Store(error.to_string()))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let config = crate::storage::runtime::open_repo_config_store_read_only(&storage)
                    .await
                    .map_err(|error| Mega2StreamError::Store(error.to_string()))?;
                let identity = RepoIdentity::resolve_with_store(config.as_ref())
                    .await
                    .map_err(|error| Mega2StreamError::Source(error.to_string()))?;
                Ok(identity.as_str().to_string())
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-redb`".to_string(),
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let connection = open_repository(workdir).await?;
                let identity = RepoIdentity::resolve(&connection)
                    .await
                    .map_err(|error| Mega2StreamError::Source(error.to_string()))?;
                Ok(identity.as_str().to_string())
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-sqlite`".to_string(),
                ))
            }
        }
    }
}

/// Persist source and epoch for the repository that owns `workdir`.
///
/// The write commits before this function returns. There is no network I/O.
pub async fn bind_source_epoch_at(
    workdir: &Path,
    intent: EpochIntent,
) -> Result<SourceEpochBinding, Mega2StreamError> {
    let storage = resolve_storage_path(workdir)?;
    match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(|error| Mega2StreamError::Store(error.to_string()))?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let config = crate::storage::runtime::open_repo_config_store_read_write(&storage)
                    .await
                    .map_err(|error| Mega2StreamError::Store(error.to_string()))?;
                bind_source_epoch_with_store(config.as_ref(), intent).await
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = intent;
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-redb`".to_string(),
                ))
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let connection = open_repository(workdir).await?;
                bind_source_epoch(&connection, intent).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = intent;
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-sqlite`".to_string(),
                ))
            }
        }
    }
}

/// Persist source and epoch using a backend-agnostic [`crate::storage::ConfigStore`].
pub async fn bind_source_epoch_with_store(
    config: &dyn crate::storage::ConfigStore,
    intent: EpochIntent,
) -> Result<SourceEpochBinding, Mega2StreamError> {
    let identity = RepoIdentity::resolve_with_store(config)
        .await
        .map_err(|error| Mega2StreamError::Source(error.to_string()))?;
    let source = identity.as_str().to_string();
    if source.trim().is_empty() || source != source.trim() {
        return Err(Mega2StreamError::Source(
            "repository identity (libra.repoid) is missing or has surrounding whitespace; \
             restore it with `libra init` in a fresh clone or rewrite the stored value \
             without padding"
                .to_string(),
        ));
    }

    let stored_source = config_value_with_store(config, SOURCE_KEY).await?;
    if let Some(stored) = stored_source.as_deref() {
        if stored != source {
            return Err(Mega2StreamError::Source(format!(
                "repository source changed from the recorded traces binding; refusing to \
                 rewrite it silently (recorded {stored:?}, repository {source:?}). Restore \
                 the original `libra.repoid` or use a separate clone"
            )));
        }
    } else {
        ConfigKv::set_with_store(config, SOURCE_KEY, &source, false)
            .await
            .map_err(|error| {
                Mega2StreamError::Store(format!(
                    "cannot record the traces source in repository config: {error}"
                ))
            })?;
    }

    let stored_epoch = config_value_with_store(config, EPOCH_KEY).await?;
    let epoch = match (stored_epoch, intent) {
        (Some(existing), EpochIntent::Current) => {
            validate_epoch(&existing)?;
            existing
        }
        (None, EpochIntent::Current) | (_, EpochIntent::NewStream) => {
            let created = Uuid::new_v4().to_string();
            ConfigKv::set_with_store(config, EPOCH_KEY, &created, false)
                .await
                .map_err(|error| {
                    Mega2StreamError::Store(format!(
                        "cannot record the traces epoch in repository config: {error}"
                    ))
                })?;
            created
        }
    };

    Ok(SourceEpochBinding { source, epoch })
}

async fn config_value_with_store(
    config: &dyn crate::storage::ConfigStore,
    key: &str,
) -> Result<Option<String>, Mega2StreamError> {
    let entry = ConfigKv::get_with_store(config, key)
        .await
        .map_err(|error| {
            Mega2StreamError::Store(format!("cannot read repository config `{key}`: {error}"))
        })?;
    Ok(entry.map(|entry| entry.value))
}

/// Persist source and epoch on an already-open repository connection.
///
/// Call this before any Mega2 network attempt. A failed identity check
/// writes nothing.
pub async fn bind_source_epoch<C>(
    connection: &C,
    intent: EpochIntent,
) -> Result<SourceEpochBinding, Mega2StreamError>
where
    C: ConnectionTrait + TransactionTrait,
{
    let identity = RepoIdentity::resolve(connection)
        .await
        .map_err(|error| Mega2StreamError::Source(error.to_string()))?;
    let source = identity.as_str().to_string();
    if source.trim().is_empty() || source != source.trim() {
        return Err(Mega2StreamError::Source(
            "repository identity (libra.repoid) is missing or has surrounding whitespace; \
             restore it with `libra init` in a fresh clone or rewrite the stored value \
             without padding"
                .to_string(),
        ));
    }

    let transaction = connection.begin().await.map_err(|error| {
        Mega2StreamError::Store(format!(
            "cannot start a repository transaction for the traces source binding: {error}"
        ))
    })?;

    let stored_source = config_value(&transaction, SOURCE_KEY).await?;
    if let Some(stored) = stored_source.as_deref() {
        if stored != source {
            return Err(Mega2StreamError::Source(format!(
                "repository source changed from the recorded traces binding; refusing to \
                 rewrite it silently (recorded {stored:?}, repository {source:?}). Restore \
                 the original `libra.repoid` or use a separate clone"
            )));
        }
    } else {
        ConfigKv::set_with_conn(&transaction, SOURCE_KEY, &source, false)
            .await
            .map_err(|error| {
                Mega2StreamError::Store(format!(
                    "cannot record the traces source in repository config: {error}"
                ))
            })?;
    }

    let stored_epoch = config_value(&transaction, EPOCH_KEY).await?;
    let epoch = match (stored_epoch, intent) {
        (Some(existing), EpochIntent::Current) => {
            validate_epoch(&existing)?;
            existing
        }
        (None, EpochIntent::Current) | (_, EpochIntent::NewStream) => {
            let created = Uuid::new_v4().to_string();
            ConfigKv::set_with_conn(&transaction, EPOCH_KEY, &created, false)
                .await
                .map_err(|error| {
                    Mega2StreamError::Store(format!(
                        "cannot record the traces epoch in repository config: {error}"
                    ))
                })?;
            created
        }
    };

    transaction.commit().await.map_err(|error| {
        Mega2StreamError::Store(format!(
            "cannot commit the traces source and epoch binding: {error}"
        ))
    })?;

    Ok(SourceEpochBinding { source, epoch })
}

fn validate_epoch(value: &str) -> Result<(), Mega2StreamError> {
    Uuid::parse_str(value).map(|_| ()).map_err(|_| {
        Mega2StreamError::Epoch(format!(
            "stored traces epoch {value:?} is not a UUID; inspect `{EPOCH_KEY}` and replace \
             it with `libra agent push --mega2 --new-stream` once that command is available"
        ))
    })
}

async fn config_value<C: ConnectionTrait>(
    connection: &C,
    key: &str,
) -> Result<Option<String>, Mega2StreamError> {
    let entry = ConfigKv::get_with_conn(connection, key)
        .await
        .map_err(|error| {
            Mega2StreamError::Store(format!("cannot read repository config `{key}`: {error}"))
        })?;
    Ok(entry.map(|entry| entry.value))
}

/// Result of recording a push that the remote already accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushReceipt {
    pub epoch: String,
    pub tip: String,
    pub state: String,
    pub scope: Option<String>,
    /// False when this call did not rotate the epoch.
    pub created_epoch: bool,
}

/// Remember a push attempt for `tip` and reuse the persisted epoch.
///
/// The repository transaction is the operation lease shared by linked
/// worktrees. A retry does not mint another epoch.
pub async fn begin_push_attempt<C>(
    connection: &C,
    intent: EpochIntent,
    tip: &str,
) -> Result<PushReceipt, Mega2StreamError>
where
    C: ConnectionTrait + TransactionTrait,
{
    if tip.is_empty() {
        return Err(Mega2StreamError::Epoch(
            "the local traces tip is empty; create a checkpoint before pushing".to_string(),
        ));
    }
    let before = config_value(connection, EPOCH_KEY).await?;
    let binding = bind_source_epoch(connection, intent).await?;
    let created_epoch = before.as_deref() != Some(binding.epoch.as_str());
    let transaction = connection.begin().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot lock the traces push receipt: {error}"))
    })?;
    ConfigKv::set_with_conn(&transaction, RECEIPT_TIP_KEY, tip, false)
        .await
        .map_err(|error| Mega2StreamError::Store(format!("cannot record the push tip: {error}")))?;
    ConfigKv::set_with_conn(&transaction, RECEIPT_STATE_KEY, STATE_PENDING, false)
        .await
        .map_err(|error| {
            Mega2StreamError::Store(format!("cannot record the pending push receipt: {error}"))
        })?;
    transaction.commit().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot commit the pending push receipt: {error}"))
    })?;
    Ok(PushReceipt {
        epoch: binding.epoch,
        tip: tip.to_string(),
        state: STATE_PENDING.to_string(),
        scope: None,
        created_epoch,
    })
}

/// Record the outcome of a push the remote has already accepted.
///
/// A repeated confirmation of the same tip is idempotent. Missing scope
/// discovery stores `scope_resolution_pending` and does not create an epoch
/// or turn the push into a failure.
pub async fn confirm_push_attempt<C>(
    connection: &C,
    tip: &str,
    discovered_scope: Option<&str>,
) -> Result<PushReceipt, Mega2StreamError>
where
    C: ConnectionTrait + TransactionTrait,
{
    let transaction = connection.begin().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot lock the traces push confirmation: {error}"))
    })?;
    let epoch = config_value(&transaction, EPOCH_KEY)
        .await?
        .ok_or_else(|| {
            Mega2StreamError::Epoch(
                "cannot confirm a traces push because no epoch is stored".to_string(),
            )
        })?;
    let stored_tip = config_value(&transaction, RECEIPT_TIP_KEY).await?;
    let stored_state = config_value(&transaction, RECEIPT_STATE_KEY).await?;
    let stored_scope = config_value(&transaction, RECEIPT_SCOPE_KEY).await?;
    if stored_tip.as_deref() == Some(tip)
        && stored_state.as_deref() == Some(STATE_CONFIRMED)
        && discovered_scope.is_none()
    {
        transaction.commit().await.map_err(|error| {
            Mega2StreamError::Store(format!(
                "cannot finish the idempotent push receipt: {error}"
            ))
        })?;
        return Ok(PushReceipt {
            epoch,
            tip: tip.to_string(),
            state: STATE_CONFIRMED.to_string(),
            scope: stored_scope,
            created_epoch: false,
        });
    }
    let (state, scope) = match discovered_scope {
        Some(scope) if !scope.is_empty() => (STATE_CONFIRMED, Some(scope.to_string())),
        _ => (STATE_SCOPE_PENDING, None),
    };
    ConfigKv::set_with_conn(&transaction, RECEIPT_TIP_KEY, tip, false)
        .await
        .map_err(|error| {
            Mega2StreamError::Store(format!("cannot record the confirmed tip: {error}"))
        })?;
    ConfigKv::set_with_conn(&transaction, RECEIPT_STATE_KEY, state, false)
        .await
        .map_err(|error| {
            Mega2StreamError::Store(format!("cannot record the push receipt state: {error}"))
        })?;
    if let Some(scope) = scope.as_deref() {
        ConfigKv::set_with_conn(&transaction, RECEIPT_SCOPE_KEY, scope, false)
            .await
            .map_err(|error| {
                Mega2StreamError::Store(format!("cannot record the traces scope: {error}"))
            })?;
    }
    let epoch_after = config_value(&transaction, EPOCH_KEY).await?;
    if epoch_after.as_deref() != Some(epoch.as_str()) {
        return Err(Mega2StreamError::Epoch(
            "confirmation changed the stored epoch; refusing to publish that receipt".to_string(),
        ));
    }
    transaction.commit().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot commit the push receipt: {error}"))
    })?;
    Ok(PushReceipt {
        epoch,
        tip: tip.to_string(),
        state: state.to_string(),
        scope,
        created_epoch: false,
    })
}

/// Open the repository database that owns `workdir` (linked worktrees share
/// the common database).
pub async fn open_repository_at(workdir: &Path) -> Result<DatabaseConnection, Mega2StreamError> {
    open_repository(workdir).await
}

/// Scope receipt that may be reused through the by-scope locator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReusableScope {
    pub scope: String,
}

/// Return the confirmed scope recorded for exactly this target and epoch.
pub async fn reusable_scope<C: ConnectionTrait>(
    connection: &C,
    target: &str,
    epoch: &str,
) -> Result<Option<ReusableScope>, Mega2StreamError> {
    let state = config_value(connection, RECEIPT_STATE_KEY).await?;
    let scope = config_value(connection, RECEIPT_SCOPE_KEY).await?;
    let recorded_target = config_value(connection, RECEIPT_TARGET_KEY).await?;
    let recorded_epoch = config_value(connection, RECEIPT_EPOCH_KEY).await?;
    match (state.as_deref(), scope) {
        (Some(STATE_CONFIRMED), Some(scope))
            if recorded_target.as_deref() == Some(target)
                && recorded_epoch.as_deref() == Some(epoch)
                && Uuid::parse_str(&scope).is_ok() =>
        {
            Ok(Some(ReusableScope { scope }))
        }
        _ => Ok(None),
    }
}

/// Record which target and epoch the latest receipt belongs to. A pending
/// scope clears the previous scope so it cannot be reused for this pair.
pub async fn record_receipt_binding<C>(
    connection: &C,
    target: &str,
    epoch: &str,
    scope: Option<&str>,
) -> Result<(), Mega2StreamError>
where
    C: ConnectionTrait + TransactionTrait,
{
    let transaction = connection.begin().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot lock the traces receipt binding: {error}"))
    })?;
    for (key, value) in [(RECEIPT_TARGET_KEY, target), (RECEIPT_EPOCH_KEY, epoch)] {
        ConfigKv::set_with_conn(&transaction, key, value, false)
            .await
            .map_err(|error| Mega2StreamError::Store(format!("cannot record `{key}`: {error}")))?;
    }
    if scope.is_none() {
        ConfigKv::unset_with_conn(&transaction, RECEIPT_SCOPE_KEY)
            .await
            .map_err(|error| {
                Mega2StreamError::Store(format!("cannot clear `{RECEIPT_SCOPE_KEY}`: {error}"))
            })?;
    }
    transaction.commit().await.map_err(|error| {
        Mega2StreamError::Store(format!("cannot commit the traces receipt binding: {error}"))
    })
}

fn resolve_storage_path(workdir: &Path) -> Result<std::path::PathBuf, Mega2StreamError> {
    util::try_get_storage_path(Some(workdir.to_path_buf())).map_err(|error| {
        Mega2StreamError::Store(format!(
            "cannot find the repository storage for {}: {error}. Run `libra init` in that \
             directory, or use the main worktree if this linked worktree is detached",
            workdir.display()
        ))
    })
}

async fn open_repository(workdir: &Path) -> Result<DatabaseConnection, Mega2StreamError> {
    let storage = resolve_storage_path(workdir)?;
    match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(|error| Mega2StreamError::Store(error.to_string()))?
    {
        StorageBackendKind::Redb => Err(Mega2StreamError::Store(
            "SQLite repository handle is not available for a redb repository; use ConfigStore helpers"
                .to_string(),
        )),
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let database = storage.join(DATABASE);
                db::open_cached_repository(&database)
                    .await
                    .map_err(|error| {
                        Mega2StreamError::Store(format!(
                            "cannot open the repository database {}: {error}",
                            database.display()
                        ))
                    })
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(Mega2StreamError::Store(
                    "this Libra binary was compiled without `storage-sqlite`".to_string(),
                ))
            }
        }
    }
}

#[cfg(all(test, feature = "storage-sqlite"))]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        internal::{config::ConfigKv, db::create_database},
        utils::util::DATABASE,
    };

    async fn repository_with_identity(root: &Path, identity: Option<&str>) {
        let gitdir = root.join(".libra");
        fs::create_dir_all(gitdir.join("objects")).expect("objects");
        fs::write(gitdir.join("HEAD"), b"ref: refs/heads/main\n").expect("HEAD");
        let database = gitdir.join(DATABASE);
        let connection = create_database(database.to_str().expect("utf8 database path"))
            .await
            .expect("schema");
        if let Some(identity) = identity {
            ConfigKv::set_with_conn(&connection, "libra.repoid", identity, false)
                .await
                .expect("identity");
        }
        connection.close().await.expect("close");
    }

    fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
        let meta = fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH)))
    }

    #[tokio::test]
    async fn source_epoch_binding_matrix() {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let global_before = home
            .as_ref()
            .map(|home| file_stamp(&home.join(".libra/config.db")));
        let system_before = file_stamp(Path::new("/etc/libra/config.db"));

        let root = tempfile::tempdir().expect("repository");
        repository_with_identity(root.path(), None).await;
        let missing = bind_source_epoch_at(root.path(), EpochIntent::Current)
            .await
            .expect_err("missing repoid");
        assert!(
            missing.to_string().contains("libra.repoid") && missing.to_string().contains("init"),
            "missing identity must be actionable: {missing}"
        );

        let padded = tempfile::tempdir().expect("padded repository");
        repository_with_identity(padded.path(), Some("  padded-repoid  ")).await;
        let padded_error = bind_source_epoch_at(padded.path(), EpochIntent::Current)
            .await
            .expect_err("padded repoid");
        let padded_text = padded_error.to_string();
        assert!(
            padded_text.contains("whitespace") || padded_text.contains("padding"),
            "padded identity must be rejected: {padded_text}"
        );
        let padded_db = open_repository(padded.path()).await.expect("reopen");
        assert!(
            config_value(&padded_db, EPOCH_KEY)
                .await
                .expect("read epoch")
                .is_none(),
            "a rejected identity must not persist an epoch"
        );

        let legacy = tempfile::tempdir().expect("legacy repository");
        let legacy_id = "opaque-legacy-value";
        repository_with_identity(legacy.path(), Some(legacy_id)).await;
        let first = bind_source_epoch_at(legacy.path(), EpochIntent::Current)
            .await
            .expect("first epoch");
        assert_eq!(first.source, legacy_id);
        Uuid::parse_str(&first.epoch).expect("epoch uuid");
        let reread = open_repository(legacy.path()).await.expect("reopen");
        assert_eq!(
            config_value(&reread, EPOCH_KEY)
                .await
                .expect("epoch")
                .as_deref(),
            Some(first.epoch.as_str()),
            "the first epoch is durable before any network attempt"
        );
        let reused = bind_source_epoch_at(legacy.path(), EpochIntent::Current)
            .await
            .expect("reuse");
        assert_eq!(reused.epoch, first.epoch);
        let rotated = bind_source_epoch_at(legacy.path(), EpochIntent::NewStream)
            .await
            .expect("explicit new stream");
        assert_ne!(rotated.epoch, first.epoch);
        assert_eq!(rotated.source, legacy_id);
        let kept = bind_source_epoch_at(legacy.path(), EpochIntent::Current)
            .await
            .expect("keep rotated epoch");
        assert_eq!(kept.epoch, rotated.epoch);

        let connection = open_repository(legacy.path()).await.expect("rewrite check");
        ConfigKv::set_with_conn(&connection, "libra.repoid", "other-source", false)
            .await
            .expect("simulate a silent rewrite");
        let refused = bind_source_epoch(&connection, EpochIntent::Current)
            .await
            .expect_err("silent source change");
        assert!(
            refused.to_string().contains("silently"),
            "a changed source must stay unchanged: {refused}"
        );
        assert_eq!(
            config_value(&connection, SOURCE_KEY)
                .await
                .expect("source")
                .as_deref(),
            Some(legacy_id)
        );

        let linked_root = tempfile::tempdir().expect("linked parent");
        repository_with_identity(linked_root.path(), Some("shared-source")).await;
        let linked = tempfile::tempdir().expect("linked worktree");
        let linked_gitdir = linked.path().join(".libra");
        fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
        fs::write(
            linked_gitdir.join("commondir"),
            format!("{}\n", linked_root.path().join(".libra").display()),
        )
        .expect("commondir");
        fs::write(linked_gitdir.join("worktree_id"), b"linked-test\n").expect("worktree id");
        let from_main = read_repository_source_at(linked_root.path())
            .await
            .expect("main source");
        let from_link = read_repository_source_at(linked.path())
            .await
            .expect("linked source");
        assert_eq!(from_main, from_link);
        let linked_binding = bind_source_epoch_at(linked.path(), EpochIntent::Current)
            .await
            .expect("bind through the linked worktree");
        let main_binding = bind_source_epoch_at(linked_root.path(), EpochIntent::Current)
            .await
            .expect("read the same epoch from the main worktree");
        assert_eq!(linked_binding, main_binding);
        assert_eq!(linked_binding.source, "shared-source");

        let other = tempfile::tempdir().expect("independent clone");
        repository_with_identity(other.path(), Some("clone-source")).await;
        let clone_binding = bind_source_epoch_at(other.path(), EpochIntent::Current)
            .await
            .expect("independent clone");
        assert_ne!(clone_binding.source, linked_binding.source);
        assert_ne!(clone_binding.epoch, linked_binding.epoch);

        let global_after = home
            .as_ref()
            .map(|home| file_stamp(&home.join(".libra/config.db")));
        assert_eq!(
            global_before, global_after,
            "global config must stay unchanged"
        );
        assert_eq!(
            system_before,
            file_stamp(Path::new("/etc/libra/config.db")),
            "system config must stay unchanged"
        );
    }

    #[tokio::test]
    async fn push_receipt_reuses_epoch_and_keeps_success_when_scope_is_missing() {
        let root = tempfile::tempdir().expect("receipt repository");
        repository_with_identity(root.path(), Some("receipt-source")).await;
        let connection = open_repository(root.path()).await.expect("open");
        let first = begin_push_attempt(&connection, EpochIntent::Current, "tip-a")
            .await
            .expect("begin");
        assert!(first.created_epoch);
        let retry = begin_push_attempt(&connection, EpochIntent::Current, "tip-a")
            .await
            .expect("retry");
        assert!(!retry.created_epoch);
        assert_eq!(retry.epoch, first.epoch);
        let pending = confirm_push_attempt(&connection, "tip-a", None)
            .await
            .expect("missing scope");
        assert_eq!(pending.state, STATE_SCOPE_PENDING);
        assert_eq!(pending.epoch, first.epoch);
        assert!(!pending.created_epoch);
        let confirmed = confirm_push_attempt(&connection, "tip-a", Some("stream-1"))
            .await
            .expect("scope");
        assert_eq!(confirmed.state, STATE_CONFIRMED);
        assert_eq!(confirmed.scope.as_deref(), Some("stream-1"));
        let again = confirm_push_attempt(&connection, "tip-a", None)
            .await
            .expect("idempotent ack");
        assert_eq!(again.state, STATE_CONFIRMED);
        assert_eq!(again.scope.as_deref(), Some("stream-1"));
        assert_eq!(again.epoch, first.epoch);
    }
}
