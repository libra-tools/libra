//! Scoped configuration database resolution and read/write primitives.

use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use sea_orm::{DatabaseConnection, DatabaseTransaction};
use tokio::sync::Mutex;

use crate::{
    internal::{
        config::{ConfigKv, ConfigKvEntry, PLAINTEXT_ENCRYPTED_REPLACEMENT},
        db::{
            DatabaseRole, begin_write_transaction, get_db_conn_instance,
            schema::{
                create_configuration_database, ensure_configuration_schema_is_current,
                open_configuration_database,
            },
            write_configuration_barrier,
        },
        vault::{decrypt_token, load_unseal_key_for_scope},
    },
    utils::util::{DATABASE, try_get_storage_path},
};

pub fn scope_name(scope: ConfigScope) -> &'static str {
    match scope {
        ConfigScope::Local => "local",
        ConfigScope::Global => "global",
        ConfigScope::System => "system",
        ConfigScope::Worktree => "worktree",
    }
}

pub fn is_core_objectformat_key(key: &str) -> bool {
    let key = key.trim();
    let Some((section, variable)) = key.split_once('.') else {
        return false;
    };
    if variable.contains('.') {
        return false;
    }
    section == "core" && variable.eq_ignore_ascii_case("objectformat")
}

pub async fn decrypt_config_value(hex_value: &str, scope: &str) -> Result<String, String> {
    let unseal_key = load_unseal_key_for_scope(scope)
        .await
        .ok_or_else(|| format!("vault not initialized for {scope} scope — cannot decrypt"))?;
    let ciphertext =
        hex::decode(hex_value).map_err(|e| format!("failed to decode encrypted value: {e}"))?;
    decrypt_token(&unseal_key, &ciphertext).map_err(|e| format!("decryption failed: {e}"))
}

/// Cached database connection for Global scope, paired with the resolved DB path.
static GLOBAL_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

/// Cached database connection for System scope, paired with the resolved DB path.
static SYSTEM_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

/// Cached database connection for the current worktree's Worktree scope.
static WORKTREE_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

/// Configuration scope that determines where values are stored and retrieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    /// Repository-specific (`.libra/libra.db`). Default for writes.
    Local,
    /// User-level (`<config dir>/libra/config.db`, falling back to the legacy
    /// `~/.libra/config.db` until the migration lands).
    Global,
    /// System-wide (`/etc/libra/config.db`, overridable via
    /// `LIBRA_CONFIG_SYSTEM_DB`). Lowest precedence; writing it usually needs
    /// elevated privileges, like Git's `/etc/gitconfig`.
    System,
    /// This worktree only, stored in `<local gitdir>/config-worktree/`.
    /// Highest precedence; independent from the shared local scope.
    Worktree,
}

impl ConfigScope {
    pub fn database_role(self) -> DatabaseRole {
        match self {
            Self::Local => DatabaseRole::Repository,
            Self::Global => DatabaseRole::GlobalConfig,
            Self::System => DatabaseRole::SystemConfig,
            Self::Worktree => DatabaseRole::GlobalConfig,
        }
    }

    /// Cascade order for reads (highest to lowest precedence): local overrides
    /// global, which overrides system — matching Git.
    pub const CASCADE_ORDER: [ConfigScope; 4] = [
        ConfigScope::Worktree,
        ConfigScope::Local,
        ConfigScope::Global,
        ConfigScope::System,
    ];

    /// Read/list order (lowest to highest precedence, outer scopes before inner scopes):
    /// system -> global -> local. Matching Git's listing order.
    pub const SYSTEM_TO_LOCAL_ORDER: [ConfigScope; 4] = [
        ConfigScope::System,
        ConfigScope::Global,
        ConfigScope::Local,
        ConfigScope::Worktree,
    ];

    /// Get the config database path for this scope.
    pub fn get_config_path(&self) -> Option<PathBuf> {
        match self {
            ConfigScope::Local => None,
            ConfigScope::Global => crate::internal::config::global_config_path(),
            ConfigScope::System => {
                if let Some(p) = std::env::var_os("LIBRA_CONFIG_SYSTEM_DB") {
                    return Some(PathBuf::from(p));
                }
                Some(crate::storage::config_store::default_system_config_db_path())
            }
            ConfigScope::Worktree => {
                let gitdir = crate::utils::util::request_worktree_gitdir().ok()?;
                Some(
                    gitdir
                        .join("config-worktree")
                        .join(crate::storage::config_store::CONFIG_SQLITE_FILE_NAME),
                )
            }
        }
    }

    pub async fn ensure_config_exists(&self) -> Result<(), String> {
        if *self != ConfigScope::Local {
            if ScopedConfig::open_storage_for_write(*self).await?.is_some() {
                return Ok(());
            }
            ScopedConfig::get_connection(*self).await?;
        }
        Ok(())
    }
}

fn config_scope_runtime_backend() -> Result<crate::storage::StorageBackendKind, String> {
    if crate::storage::backend::REDB_RUNTIME_UNLOCKED {
        crate::storage::StorageBackendKind::resolve_without_repo().map_err(|e| e.to_string())
    } else {
        Ok(crate::storage::StorageBackendKind::compiled_default())
    }
}

fn is_standard_config_scope_filename(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name == crate::storage::config_store::CONFIG_SQLITE_FILE_NAME
            || name == crate::storage::config_store::CONFIG_REDB_FILE_NAME
    })
}

pub fn config_kv_entry_from_storage(entry: crate::storage::ConfigEntry) -> ConfigKvEntry {
    ConfigKvEntry {
        key: entry.key,
        value: entry.value,
        encrypted: entry.encrypted,
    }
}

pub enum ScopedConfigBackend {
    Redb(std::sync::Arc<dyn crate::storage::ConfigStore>),
    Sqlite(Option<std::sync::Arc<dyn crate::storage::ConfigStore>>),
}

/// Scoped config access layer — resolves the correct database for each scope.
pub struct ScopedConfig;

impl ScopedConfig {
    /// Get a database connection for the specified scope.
    pub async fn get_connection(scope: ConfigScope) -> Result<DatabaseConnection, String> {
        Self::get_connection_internal(scope, true).await
    }

    /// Get a database connection for read-only access (does not create the database file if missing).
    pub async fn get_connection_for_read(scope: ConfigScope) -> Result<DatabaseConnection, String> {
        Self::get_connection_internal(scope, false).await
    }

    async fn get_connection_internal(
        scope: ConfigScope,
        create_if_missing: bool,
    ) -> Result<DatabaseConnection, String> {
        match scope {
            ConfigScope::Local => {
                let storage = try_get_storage_path(None).map_err(|_| {
                    "fatal: not a libra repository (or any of the parent directories): .libra"
                        .to_string()
                })?;
                match crate::storage::runtime::detect_repo_backend(&storage)
                    .map_err(|err| err.to_string())?
                {
                    crate::storage::StorageBackendKind::Redb => Err(
                        "fatal: local repository uses redb storage; SQLite connection is unavailable"
                            .to_string(),
                    ),
                    crate::storage::StorageBackendKind::Sqlite => {
                        let db_path = storage.join(DATABASE);
                        if !db_path.exists() {
                            return Err(format!(
                                "fatal: libra database not found at '{}'",
                                db_path.display()
                            ));
                        }
                        Ok(get_db_conn_instance().await.clone())
                    }
                }
            }
            ConfigScope::Global => {
                Self::get_or_create_cached_connection(
                    &GLOBAL_CONFIG_CONN,
                    scope,
                    "global",
                    create_if_missing,
                )
                .await
            }
            ConfigScope::System => {
                Self::get_or_create_cached_connection(
                    &SYSTEM_CONFIG_CONN,
                    scope,
                    "system",
                    create_if_missing,
                )
                .await
            }
            ConfigScope::Worktree => {
                Self::get_or_create_cached_connection(
                    &WORKTREE_CONFIG_CONN,
                    scope,
                    "worktree",
                    create_if_missing,
                )
                .await
            }
        }
    }

    async fn get_or_create_cached_connection(
        cache: &Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>>,
        scope: ConfigScope,
        scope_name: &str,
        create_if_missing: bool,
    ) -> Result<DatabaseConnection, String> {
        // plan-20260919 GCX-02: acquiring a global connection is the trigger
        // for the one-time legacy migration, so the path is resolved through
        // the migrating resolver rather than the pure path query.
        let config_path = match scope {
            ConfigScope::Global => crate::internal::config::global_config_path_for_read().await,
            _ => scope.get_config_path(),
        };
        let Some(config_path) = config_path else {
            return Err(format!(
                "Could not determine config path for {scope_name} scope"
            ));
        };
        let mut guard = cache.lock().await;
        let role = scope.database_role();
        if let Some((cached_path, cached_conn)) = guard.as_ref() {
            if cached_path == &config_path {
                if !config_path.exists() {
                    *guard = None;
                } else {
                    ensure_configuration_schema_is_current(cached_conn, role)
                        .await
                        .map_err(|error| {
                            format!("Failed to validate {scope_name} config database: {error}")
                        })?;
                    return Ok(cached_conn.clone());
                }
            } else {
                *guard = None;
            }
        }

        let exists = match std::fs::File::open(&config_path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(format!(
                    "UNREADABLE:{}:Permission denied",
                    config_path.display()
                ));
            }
            Err(e) => match config_path.try_exists() {
                Ok(true) => {
                    return Err(format!("UNREADABLE:{}:{e}", config_path.display()));
                }
                Ok(false) => false,
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(format!(
                        "UNREADABLE:{}:Permission denied",
                        config_path.display()
                    ));
                }
                Err(err) => {
                    return Err(format!("UNREADABLE:{}:{err}", config_path.display()));
                }
            },
        };

        if !exists && !create_if_missing {
            return Err(format!("NOT_FOUND:{}", config_path.display()));
        }

        let conn = if exists {
            match open_configuration_database(&config_path, role).await {
                Ok(conn) => conn,
                Err(error) => {
                    if error.kind() == std::io::ErrorKind::PermissionDenied {
                        return Err(format!(
                            "UNREADABLE:{}:Permission denied",
                            config_path.display()
                        ));
                    }
                    return Err(format!(
                        "Failed to connect to {scope_name} config database: {error}"
                    ));
                }
            }
        } else {
            if let Some(parent) = config_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "Failed to create {scope_name} config directory '{}': {error}{}",
                        parent.display(),
                        if scope == ConfigScope::System {
                            " (writing system config usually requires elevated privileges)"
                        } else {
                            ""
                        }
                    )
                })?;
            }
            match create_configuration_database(&config_path, role).await {
                // Another process may have created the file since the probe.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_configuration_database(&config_path, role).await
                }
                result => result,
            }
            .map_err(|error| {
                format!("Failed to connect to {scope_name} config database: {error}")
            })?
        };
        *guard = Some((config_path, conn.clone()));
        Ok(conn)
    }

    async fn open_storage_for_read(
        scope: ConfigScope,
    ) -> Result<Option<std::sync::Arc<dyn crate::storage::ConfigStore>>, String> {
        use crate::storage::{
            StorageBackendKind,
            config_store::{config_scope_dir_from_db_path, open_config_scope_for_read},
            error::StorageBackendError,
        };

        match scope {
            ConfigScope::Local => {
                let storage = try_get_storage_path(None).map_err(|_| {
                    "fatal: not a libra repository (or any of the parent directories): .libra"
                        .to_string()
                })?;
                match crate::storage::runtime::detect_repo_backend(&storage) {
                    Ok(StorageBackendKind::Redb) => {
                        let store =
                            crate::storage::runtime::open_repo_config_store_read_only(&storage)
                                .await
                                .map_err(|e| e.to_string())?;
                        Ok(Some(store))
                    }
                    Ok(StorageBackendKind::Sqlite) => Ok(None),
                    Err(err) => Err(err.to_string()),
                }
            }
            ConfigScope::Global | ConfigScope::System | ConfigScope::Worktree => {
                let config_path = match scope {
                    ConfigScope::Global => {
                        crate::internal::config::global_config_path_for_read().await
                    }
                    _ => scope.get_config_path(),
                };
                let Some(config_path) = config_path else {
                    return Err(format!(
                        "Could not determine config path for {} scope",
                        scope_name(scope)
                    ));
                };
                let runtime_backend = config_scope_runtime_backend()?;
                // The storage layer owns a scope DIRECTORY with its manifest
                // and canonical `config.db`/`config.redb`. An explicit custom
                // filename (for example `LIBRA_CONFIG_GLOBAL_DB=foo.db`) stays
                // on the legacy single-file SQLite path so two scopes sharing a
                // parent directory cannot collide on one manifest.
                let use_storage_layer = is_standard_config_scope_filename(&config_path)
                    && match runtime_backend {
                        StorageBackendKind::Redb => true,
                        StorageBackendKind::Sqlite => cfg!(feature = "storage-redb"),
                    };
                if !use_storage_layer {
                    return Ok(None);
                }
                let scope_dir =
                    config_scope_dir_from_db_path(&config_path).map_err(|e| e.to_string())?;
                match open_config_scope_for_read(&scope_dir, scope.database_role(), runtime_backend)
                    .await
                {
                    Ok(store) => Ok(Some(store)),
                    Err(StorageBackendError::NotFound { .. }) => {
                        Err(format!("NOT_FOUND:{}", config_path.display()))
                    }
                    Err(err) if err.io_kind() == Some(std::io::ErrorKind::PermissionDenied) => Err(
                        format!("UNREADABLE:{}:Permission denied", config_path.display()),
                    ),
                    Err(err) => Err(err.to_string()),
                }
            }
        }
    }

    async fn open_storage_for_write(
        scope: ConfigScope,
    ) -> Result<Option<std::sync::Arc<dyn crate::storage::ConfigStore>>, String> {
        use crate::storage::{
            StorageBackendKind,
            config_store::{
                DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT, config_scope_dir_from_db_path,
                open_or_create_locked_config_scope_for_write,
            },
        };

        match scope {
            ConfigScope::Local => {
                let storage = try_get_storage_path(None).map_err(|_| {
                    "fatal: not a libra repository (or any of the parent directories): .libra"
                        .to_string()
                })?;
                match crate::storage::runtime::detect_repo_backend(&storage) {
                    Ok(StorageBackendKind::Redb) => {
                        let store =
                            crate::storage::runtime::open_repo_config_store_read_write(&storage)
                                .await
                                .map_err(|e| e.to_string())?;
                        Ok(Some(store))
                    }
                    Ok(StorageBackendKind::Sqlite) => Ok(None),
                    Err(err) => Err(err.to_string()),
                }
            }
            ConfigScope::Global | ConfigScope::System | ConfigScope::Worktree => {
                let config_path = match scope {
                    ConfigScope::Global => {
                        crate::internal::config::global_config_path_for_write().await?
                    }
                    _ => scope.get_config_path(),
                };
                let Some(config_path) = config_path else {
                    return Err(format!(
                        "Could not determine config path for {} scope",
                        scope_name(scope)
                    ));
                };
                let runtime_backend = config_scope_runtime_backend()?;
                // The storage layer owns a scope DIRECTORY with its manifest
                // and canonical `config.db`/`config.redb`. An explicit custom
                // filename (for example `LIBRA_CONFIG_GLOBAL_DB=foo.db`) stays
                // on the legacy single-file SQLite path so two scopes sharing a
                // parent directory cannot collide on one manifest.
                let use_storage_layer = is_standard_config_scope_filename(&config_path)
                    && match runtime_backend {
                        StorageBackendKind::Redb => true,
                        StorageBackendKind::Sqlite => cfg!(feature = "storage-redb"),
                    };
                if !use_storage_layer {
                    return Ok(None);
                }
                let scope_dir =
                    config_scope_dir_from_db_path(&config_path).map_err(|e| e.to_string())?;
                let locked = open_or_create_locked_config_scope_for_write(
                    &scope_dir,
                    scope.database_role(),
                    runtime_backend,
                    DEFAULT_CONFIG_SCOPE_LOCK_TIMEOUT,
                )
                .await
                .map_err(|err| {
                    format!(
                        "Failed to connect to {} config database: {err}",
                        scope_name(scope)
                    )
                })?;
                Ok(Some(locked.store_arc()))
            }
        }
    }

    // ── ConfigKv wrappers with scope ─────────────────────────────────

    pub async fn begin_mutation(scope: ConfigScope) -> Result<DatabaseTransaction, String> {
        // A write must never land while the legacy and XDG databases could
        // both be live, so a failed migration fails the write closed
        // (ADR-GCX-02 §6) instead of silently writing to the legacy file.
        if scope == ConfigScope::Global {
            crate::internal::config::global_config_path_for_write().await?;
        }
        let conn = Self::get_connection(scope).await?;
        let txn = begin_write_transaction(&conn).await.map_err(|error| {
            format!(
                "failed to start {} config transaction: {error}",
                scope_name(scope)
            )
        })?;
        if scope != ConfigScope::Local {
            write_configuration_barrier(&txn, scope.database_role())
                .await
                .map_err(|error| {
                    format!(
                        "failed to protect {} config before writing: {error}",
                        scope_name(scope)
                    )
                })?;
        }
        Ok(txn)
    }

    pub async fn resolve_read_backend(scope: ConfigScope) -> Result<ScopedConfigBackend, String> {
        match Self::open_storage_for_read(scope).await? {
            Some(store) => match store.backend() {
                crate::storage::StorageBackendKind::Redb => Ok(ScopedConfigBackend::Redb(store)),
                crate::storage::StorageBackendKind::Sqlite => {
                    Ok(ScopedConfigBackend::Sqlite(Some(store)))
                }
            },
            None => Ok(ScopedConfigBackend::Sqlite(None)),
        }
    }

    pub async fn resolve_write_backend(scope: ConfigScope) -> Result<ScopedConfigBackend, String> {
        match Self::open_storage_for_write(scope).await? {
            Some(store) => match store.backend() {
                crate::storage::StorageBackendKind::Redb => Ok(ScopedConfigBackend::Redb(store)),
                crate::storage::StorageBackendKind::Sqlite => {
                    Ok(ScopedConfigBackend::Sqlite(Some(store)))
                }
            },
            None => Ok(ScopedConfigBackend::Sqlite(None)),
        }
    }

    pub async fn get(scope: ConfigScope, key: &str) -> Result<Option<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .get(key)
                .await
                .map(|opt| opt.map(config_kv_entry_from_storage))
                .map_err(|e| e.to_string()),
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::get_with_conn(&conn, key)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub async fn get_var_case_insensitive(
        scope: ConfigScope,
        prefix: &str,
        variable: &str,
    ) -> Result<Option<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                ConfigKv::get_var_case_insensitive_with_store(store.as_ref(), prefix, variable)
                    .await
                    .map_err(|e| e.to_string())
            }
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::get_var_case_insensitive_with_conn(&conn, prefix, variable)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub async fn get_all(scope: ConfigScope, key: &str) -> Result<Vec<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .get_all(key)
                .await
                .map(|rows| rows.into_iter().map(config_kv_entry_from_storage).collect())
                .map_err(|e| e.to_string()),
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::get_all_with_conn(&conn, key)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub async fn get_set_replacement_entries(
        scope: ConfigScope,
        key: &str,
    ) -> Result<Vec<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await {
            Ok(ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store))) => {
                store
                    .get_all(key)
                    .await
                    .map(|rows| rows.into_iter().map(config_kv_entry_from_storage).collect())
                    .map_err(|error| error.to_string())
            }
            Ok(ScopedConfigBackend::Sqlite(None)) => {
                let conn = Self::get_connection(scope).await?;
                ConfigKv::select_set_replacement_with_conn(&conn, key)
                    .await
                    .map(|replacement| replacement.entries())
                    .map_err(|error| error.to_string())
            }
            // If a global/system config store does not exist yet on disk, there
            // are no existing entries to inherit encryption from; the subsequent
            // write call will create and initialize the store.
            Err(err) if err.starts_with("NOT_FOUND:") => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    pub async fn set(
        scope: ConfigScope,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<(), String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                if !encrypted {
                    let existing = store
                        .get_all(key)
                        .await
                        .map_err(|e| format!("failed to set config '{key}': {e}"))?;
                    if existing.iter().any(|entry| entry.encrypted) {
                        return Err(format!(
                            "failed to set config '{key}': {PLAINTEXT_ENCRYPTED_REPLACEMENT}"
                        ));
                    }
                }
                store
                    .set(key, value, encrypted)
                    .await
                    .map_err(|e| format!("failed to set config '{key}': {e}"))
            }
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                if let Err(error) =
                    ConfigKv::set_prepared_with_conn(&txn, key, value, encrypted).await
                {
                    txn.rollback().await.map_err(|rollback| {
                        format!(
                            "failed to roll back rejected configuration update ({error}): {rollback}"
                        )
                    })?;
                    return Err(format!("failed to set config '{key}': {error}"));
                }
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))
            }
        }
    }

    pub async fn add(
        scope: ConfigScope,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<(), String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .add(key, value, encrypted)
                .await
                .map_err(|e| format!("failed to add config '{key}': {e}")),
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                ConfigKv::add_with_conn(&txn, key, value, encrypted)
                    .await
                    .map_err(|e| format!("failed to add config '{key}': {e}"))?;
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))
            }
        }
    }

    pub async fn unset(scope: ConfigScope, key: &str) -> Result<usize, String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .unset(key)
                .await
                .map_err(|e| format!("failed to unset config '{key}': {e}")),
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                let removed = ConfigKv::unset_with_conn(&txn, key)
                    .await
                    .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))?;
                Ok(removed)
            }
        }
    }

    /// Remove only the values matching `matcher` (Git `--unset <key> <pattern>`).
    pub async fn unset_matching(
        scope: ConfigScope,
        key: &str,
        matcher: impl Fn(&str) -> bool,
    ) -> Result<usize, String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        // Decrypt before opening a write transaction: loading the unseal key
        // reads the same store and would otherwise contend with the write lock.
        let entries = Self::get_all(scope, key).await?;
        let mut matched_values = Vec::new();
        for entry in entries {
            let matches = if entry.encrypted {
                let plaintext = decrypt_config_value(&entry.value, scope_name(scope)).await?;
                matcher(&plaintext)
            } else {
                matcher(&entry.value)
            };
            if matches {
                matched_values.push(entry.value);
            }
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                let entries = store
                    .get_all(key)
                    .await
                    .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                let mut kept = Vec::with_capacity(entries.len());
                let mut removed = 0usize;
                for entry in entries {
                    if matched_values.iter().any(|value| value == &entry.value) {
                        removed += 1;
                    } else {
                        kept.push(entry);
                    }
                }
                if removed > 0 {
                    store
                        .unset_all(key)
                        .await
                        .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                    for entry in kept {
                        store
                            .add(key, &entry.value, entry.encrypted)
                            .await
                            .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                    }
                }
                Ok(removed)
            }
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                let removed = ConfigKv::unset_matching_with_conn(&txn, key, |value| {
                    matched_values.iter().any(|matched| matched == value)
                })
                .await
                .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))?;
                Ok(removed)
            }
        }
    }

    /// Git `--replace-all`: drop every existing value for `key`, then store one.
    pub async fn replace_all(
        scope: ConfigScope,
        key: &str,
        value: &str,
        encrypted: bool,
    ) -> Result<(), String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                store
                    .unset_all(key)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                store
                    .set(key, value, encrypted)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))
            }
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                ConfigKv::set_with_conn(&txn, key, value, encrypted)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))
            }
        }
    }

    /// Git `--replace-all <key> <value> <pattern>`: replace the first matching
    /// value in place and drop any later matches, leaving other values in order.
    pub async fn replace_matching(
        scope: ConfigScope,
        key: &str,
        matcher: impl Fn(&str) -> bool,
        value: &str,
        encrypted: bool,
    ) -> Result<usize, String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        // Decrypt before opening the write transaction: loading the unseal key
        // reads the same database and would block on the transaction's lock.
        let entries = Self::get_all(scope, key).await?;
        let mut matched_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            let matches = if entry.encrypted {
                let plaintext = decrypt_config_value(&entry.value, scope_name(scope)).await?;
                matcher(&plaintext)
            } else {
                matcher(&entry.value)
            };
            matched_entries.push((entry, matches));
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                store
                    .unset_all(key)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                let mut replaced = 0usize;
                for (entry, matches) in matched_entries {
                    if matches {
                        if replaced == 0 {
                            store
                                .add(key, value, encrypted)
                                .await
                                .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                        }
                        replaced += 1;
                    } else {
                        store
                            .add(key, &entry.value, entry.encrypted)
                            .await
                            .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                    }
                }
                if replaced == 0 {
                    store
                        .add(key, value, encrypted)
                        .await
                        .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                }
                Ok(replaced)
            }
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                let mut replaced = 0;
                for (entry, matches) in matched_entries {
                    if matches {
                        if replaced == 0 {
                            ConfigKv::add_with_conn(&txn, key, value, encrypted)
                                .await
                                .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                        }
                        replaced += 1;
                    } else {
                        ConfigKv::add_with_conn(&txn, key, &entry.value, entry.encrypted)
                            .await
                            .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                    }
                }
                if replaced == 0 {
                    ConfigKv::add_with_conn(&txn, key, value, encrypted)
                        .await
                        .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                }
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))?;
                Ok(replaced)
            }
        }
    }

    pub async fn unset_all(scope: ConfigScope, key: &str) -> Result<usize, String> {
        if scope == ConfigScope::Local && is_core_objectformat_key(key) {
            return Err(
                "core.objectformat cannot be changed after init; the object format is fixed at fresh init"
                    .to_string(),
            );
        }
        match Self::resolve_write_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .unset_all(key)
                .await
                .map_err(|e| format!("failed to unset config '{key}': {e}")),
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                let removed = ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|e| format!("failed to unset config '{key}': {e}"))?;
                txn.commit()
                    .await
                    .map_err(|e| format!("failed to commit config update: {e}"))?;
                Ok(removed)
            }
        }
    }

    pub async fn list_all(scope: ConfigScope) -> Result<Vec<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .list_all()
                .await
                .map(|rows| rows.into_iter().map(config_kv_entry_from_storage).collect())
                .map_err(|e| e.to_string()),
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::list_all_with_conn(&conn)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub async fn get_by_prefix(
        scope: ConfigScope,
        prefix: &str,
    ) -> Result<Vec<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => store
                .get_by_prefix(prefix)
                .await
                .map(|rows| rows.into_iter().map(config_kv_entry_from_storage).collect())
                .map_err(|e| e.to_string()),
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::get_by_prefix_with_conn(&conn, prefix)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    pub async fn get_regexp(
        scope: ConfigScope,
        pattern: &str,
    ) -> Result<Vec<ConfigKvEntry>, String> {
        match Self::resolve_read_backend(scope).await? {
            ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
                let re = regex::Regex::new(pattern)
                    .map_err(|e| format!("invalid regex pattern '{pattern}': {e}"))?;
                let rows = store.list_all().await.map_err(|e| e.to_string())?;
                Ok(rows
                    .into_iter()
                    .filter(|r| re.is_match(&r.key))
                    .map(config_kv_entry_from_storage)
                    .collect())
            }
            ScopedConfigBackend::Sqlite(None) => {
                let conn = Self::get_connection_for_read(scope).await?;
                ConfigKv::get_regexp_with_conn(&conn, pattern)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }
}
