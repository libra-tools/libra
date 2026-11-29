//! Config command for reading and writing settings across scopes.
//!
//! Supports subcommand style (`libra config set/get/list/unset/import/path`)
//! and Git-compatible flag style (`--get`, `--list`, etc.).

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    process::Command,
};

use clap::{Parser, Subcommand};
use once_cell::sync::Lazy;
use sea_orm::{DatabaseConnection, DatabaseTransaction};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::{
    internal::{
        config::{
            ConfigKv, ConfigKvEntry, PLAINTEXT_ENCRYPTED_REPLACEMENT, is_sensitive_key,
            is_vault_internal_key,
        },
        db::{
            DatabaseRole, begin_write_transaction, get_db_conn_instance,
            schema::{
                create_configuration_database, ensure_configuration_schema_is_current,
                open_configuration_database,
            },
            write_configuration_barrier,
        },
        upgrade::settings::{
            UPGRADE_CHANNEL_KEY, UPGRADE_MODE_KEY, UpgradeChannel, UpgradeMode,
            UpgradeSettingsError, clear_channel as clear_upgrade_channel,
            read_channel as read_upgrade_channel, read_mode as read_upgrade_mode,
            read_settings as read_upgrade_settings, settings_path as upgrade_settings_path,
            write_channel as write_upgrade_channel, write_mode as write_upgrade_mode,
        },
        vault::{
            decrypt_token, describe_public_key, discover_gpg_secret_keys, encrypt_token,
            export_gpg_secret_key, generate_pgp_key, generate_ssh_key_pair, gpg_source,
            gpg_version_at_least, key_fingerprint_from_armor, lazy_init_vault_for_scope,
            load_unseal_key_for_scope, persist_imported_gpg_key, prepare_imported_key,
            remove_imported_gpg_key, select_signing_candidate,
        },
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_warning},
        output::{OutputConfig, emit_json_data},
        pager::LIBRA_TEST_ENV,
        text::levenshtein,
        util::{DATABASE, try_get_storage_path},
    },
};

mod doctor;
mod repair;

/// Cached database connection for Global scope, paired with the resolved DB path.
static GLOBAL_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

/// Cached database connection for System scope, paired with the resolved DB path.
static SYSTEM_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

/// Cached database connection for the current worktree's Worktree scope.
static WORKTREE_CONFIG_CONN: Lazy<Mutex<Option<(PathBuf, DatabaseConnection)>>> =
    Lazy::new(|| Mutex::new(None));

const EXAMPLES: &str = r#"EXAMPLES:
    libra config set user.name "John Doe"              Set local config value
    libra config get user.name                         Get value (cascade lookup)
    libra config --type int core.editorTimeout 30       Validate/canonicalize a typed value on set
    libra config list                                  List all local entries
    libra config list --show-origin                    List with scope labels
    libra config set --global user.email "j@x.com"     Set global config
    libra config set --global upgrade.mode auto        Enable auto-upgrade (reserved namespace)
    libra config set --system core.editor vim           Set system-wide config (needs privileges)
    libra config unset user.signingkey                 Remove a key
    libra config import --global                       Import from Git global config
    libra config set vault.env.GEMINI_API_KEY          Store API key (interactive)
    echo "$SECRET" | libra config set --stdin vault.env.KEY  Set from stdin (CI/CD)
    libra config set --encrypt custom.key "value"      Force-encrypt a value
    libra config list --vault                          List vault env entries
    libra config generate-ssh-key --remote origin      Generate SSH key for remote
    libra config generate-gpg-key                      Generate GPG signing key
    libra config list --name-only                      List all key names
    libra config doctor --global-schema                 Diagnose global schema without values or writes
    libra config path                                  Show config DB path"#;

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
                Some(PathBuf::from("/etc/libra/config.db"))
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

fn config_kv_entry_from_storage(entry: crate::storage::ConfigEntry) -> ConfigKvEntry {
    ConfigKvEntry {
        key: entry.key,
        value: entry.value,
        encrypted: entry.encrypted,
    }
}

enum ScopedConfigBackend {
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

    async fn begin_mutation(scope: ConfigScope) -> Result<DatabaseTransaction, String> {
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

    async fn resolve_read_backend(scope: ConfigScope) -> Result<ScopedConfigBackend, String> {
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

    async fn resolve_write_backend(scope: ConfigScope) -> Result<ScopedConfigBackend, String> {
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

    async fn get_set_replacement_entries(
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
    pub async fn replace_all(scope: ConfigScope, key: &str, value: &str) -> Result<(), String> {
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
                    .set(key, value, false)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))
            }
            ScopedConfigBackend::Sqlite(None) => {
                let txn = Self::begin_mutation(scope).await?;
                ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|e| format!("failed to replace config '{key}': {e}"))?;
                ConfigKv::set_with_conn(&txn, key, value, false)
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

// ─────────────────────────────────────────────────────────────────────────────
// CLI argument definitions
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    about = "Manage repository configurations",
    after_help = EXAMPLES
)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: Option<ConfigCommand>,

    // ── Git-compat flags (hidden, translated to subcommands) ─────────
    /// Get a configuration value
    #[clap(long, hide = true)]
    pub get: bool,
    /// Get all values for a key
    #[clap(long("get-all"), hide = true)]
    pub get_all: bool,
    /// Remove a configuration entry
    #[clap(long, hide = true)]
    pub unset: bool,
    /// Remove all entries for a key
    #[clap(long("unset-all"), hide = true)]
    pub unset_all: bool,
    /// List all entries
    #[clap(long, short, hide = true)]
    pub list: bool,
    /// Add a value (allows duplicates)
    #[clap(long, hide = true)]
    pub add: bool,
    /// Replace all values for a key with a single value (`git config --replace-all`)
    #[clap(long("replace-all"), hide = true)]
    pub replace_all: bool,
    /// Prefix each read/list record with its scope (`git config --show-scope`)
    #[clap(long("show-scope"), hide = true)]
    pub show_scope: bool,
    /// Read configuration from a Git-style INI file instead of the stores
    /// (`git config --file`). Read-only.
    #[clap(short = 'f', long = "file", value_name = "PATH", hide = true)]
    pub file: Option<String>,
    /// Read configuration from a blob (`<rev>:<path>`)
    #[clap(long = "blob", value_name = "BLOB", hide = true)]
    pub blob: Option<String>,
    /// Show only key names (`git config --name-only`)
    #[clap(long("name-only"), hide = true)]
    pub name_only: bool,
    /// Import from Git config
    #[clap(long, hide = true)]
    pub import: bool,
    /// Open config in an editor (`git config --edit`)
    #[clap(long, short = 'e', hide = true)]
    pub edit: bool,
    /// Get entries matching a regex
    #[clap(long("get-regexp"), hide = true)]
    pub get_regexp: bool,
    /// Show which scope each value comes from
    #[clap(long("show-origin"), hide = true)]
    pub show_origin: bool,
    /// Treat the value pattern as a literal byte string (`git config --fixed-value`)
    #[clap(long("fixed-value"), hide = true)]
    pub fixed_value: bool,
    /// Remove an entire section (`<name>`) and all of its keys
    #[clap(long("remove-section"), hide = true)]
    pub remove_section: bool,
    /// Rename a section: `--rename-section <old> <new>`
    #[clap(long("rename-section"), hide = true)]
    pub rename_section: bool,
    /// NUL-terminate output records (`git config -z`): values for get/get-all,
    /// and `key\nvalue\0` for `--get-regexp` / `--list`.
    #[clap(short = 'z', long = "null", global = true)]
    pub null: bool,
    /// Canonicalize the value to a type when reading (`git config --type=<t>`:
    /// `bool`, `int`, or `path`). Mutually exclusive with the shortcut flags.
    #[clap(
        long = "type",
        value_name = "TYPE",
        hide = true,
        group = "config_type_sel"
    )]
    pub value_type: Option<String>,
    /// Shortcut for `--type=bool`.
    #[clap(long = "bool", hide = true, group = "config_type_sel")]
    pub type_bool: bool,
    /// Shortcut for `--type=int`.
    #[clap(long = "int", hide = true, group = "config_type_sel")]
    pub type_int: bool,
    /// Shortcut for `--type=bool-or-str`.
    #[clap(long = "bool-or-str", hide = true, group = "config_type_sel")]
    pub type_bool_or_str: bool,
    #[clap(long = "bool-or-int", hide = true, group = "config_type_sel")]
    pub type_bool_or_int: bool,
    /// Shortcut for `--type=path`.
    #[clap(long = "path", hide = true, group = "config_type_sel")]
    pub type_path: bool,
    /// Shortcut for `--type=expiry-date`.
    #[clap(long = "expiry-date", hide = true, group = "config_type_sel")]
    pub type_expiry_date: bool,

    // ── Scope flags ──────────────────────────────────────────────────
    /// Use repository config (default)
    #[clap(long, global = true, group("scope"))]
    pub local: bool,
    /// Use global user config
    #[clap(long, global = true, group("scope"))]
    pub global: bool,
    /// Use system-wide config (`/etc/libra/config.db`, overridable via
    /// `LIBRA_CONFIG_SYSTEM_DB`). Lowest cascade precedence; writing it usually
    /// requires elevated privileges. Vault-encrypted secrets are not supported
    /// in this scope.
    #[clap(long, global = true, group("scope"))]
    pub system: bool,
    /// Use this worktree's config overlay (`<local gitdir>/config-worktree`).
    /// Highest precedence; independent for each linked worktree.
    #[clap(long, global = true, group("scope"))]
    pub worktree: bool,

    // ── Positional args (Git-compat mode) ────────────────────────────
    /// Configuration key
    #[clap(value_name = "key")]
    pub key: Option<String>,
    /// Value or value pattern
    #[clap(value_name = "value")]
    pub valuepattern: Option<String>,
    /// Value pattern for `--replace-all` (Git's third positional)
    #[clap(value_name = "value-pattern")]
    pub value_pattern: Option<String>,
    /// Default value when key not found
    #[clap(long, short = 'd')]
    pub default: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Diagnose global schema metadata without reading configuration values
    Doctor {
        /// Inspect only the global configuration schema (required)
        #[clap(long, required = true)]
        global_schema: bool,
        /// Repair an attested legacy global schema after a verified backup (Unix)
        #[clap(long, requires = "confirm")]
        repair: bool,
        /// Confirm the exact absolute canonical global database path
        #[clap(long, requires = "repair", value_name = "CANONICAL_PATH")]
        confirm: Option<PathBuf>,
    },
    /// Set a configuration value
    Set {
        /// Configuration key (dotted format, e.g. user.name)
        key: String,
        /// Value to set (interactive input for sensitive keys if omitted)
        value: Option<String>,
        /// Add as additional value (allows duplicates)
        #[clap(long, visible_alias = "append")]
        add: bool,
        /// Replace every existing value (`git config set --all`)
        #[clap(long)]
        all: bool,
        /// Only replace values matching this pattern (`git config set --value`)
        #[clap(long = "value", value_name = "PATTERN")]
        value_pattern: Option<String>,
        /// Treat the value pattern as a literal byte string (`--fixed-value`)
        #[clap(long = "fixed-value")]
        fixed_value: bool,
        /// Force vault encryption
        #[clap(long)]
        encrypt: bool,
        /// Force plaintext storage (skip auto-encryption)
        #[clap(long)]
        plaintext: bool,
        /// Read value from stdin
        #[clap(long)]
        stdin: bool,
    },
    /// Get a configuration value
    Get {
        /// Configuration key (or regex pattern with --regexp)
        key: String,
        /// Get all values for this key
        #[clap(long)]
        all: bool,
        /// Show actual value for encrypted entries
        #[clap(long)]
        reveal: bool,
        /// Treat key as regex pattern
        #[clap(long)]
        regexp: bool,
        /// Only return values matching this pattern (`git config get --value`)
        #[clap(long = "value", value_name = "PATTERN")]
        value_pattern: Option<String>,
        /// Canonicalize the returned value to this type (`--type=bool-or-str`)
        #[clap(long = "type", value_name = "TYPE")]
        value_type: Option<String>,
        /// Treat the value pattern as a literal byte string (`--fixed-value`)
        #[clap(long = "fixed-value")]
        fixed_value: bool,
        /// Prefix each record with its origin (`--show-origin`)
        #[clap(long = "show-origin")]
        show_origin: bool,
        /// Prefix each record with its scope (`--show-scope`)
        #[clap(long = "show-scope")]
        show_scope: bool,
        /// Default value if key not found
        #[clap(long, short = 'd')]
        default: Option<String>,
    },
    /// List configuration entries
    List {
        /// Show only key names
        #[clap(long("name-only"))]
        name_only: bool,
        /// Canonicalize each listed value to this type (`--type=color`)
        #[clap(long = "type", value_name = "TYPE")]
        value_type: Option<String>,
        /// Show scope origin for each entry
        #[clap(long("show-origin"))]
        show_origin: bool,
        /// Prefix each record with its scope (`--show-scope`)
        #[clap(long("show-scope"))]
        show_scope: bool,
        /// Show only vault.env.* entries
        #[clap(long)]
        vault: bool,
        /// Show SSH keys
        #[clap(long("ssh-keys"))]
        ssh_keys: bool,
        /// Show GPG keys
        #[clap(long("gpg-keys"))]
        gpg_keys: bool,
    },
    /// Remove a configuration entry
    Unset {
        /// Configuration key to remove
        key: String,
        /// Remove all values for this key
        #[clap(long)]
        all: bool,
        /// Only remove values matching this pattern (`git config unset --value`)
        #[clap(long = "value", value_name = "PATTERN")]
        value_pattern: Option<String>,
        /// Treat the value pattern as a literal byte string (`--fixed-value`)
        #[clap(long = "fixed-value")]
        fixed_value: bool,
    },
    /// Move a section's keys to another section
    RenameSection {
        /// Existing section name
        old: String,
        /// New section name
        new: String,
    },
    /// Remove an entire section
    RemoveSection {
        /// Section name to remove
        name: String,
    },
    /// Import configuration from Git
    Import,
    /// Show config database file path
    Path,
    /// Open config in editor (not supported — SQLite storage)
    Edit,
    /// Generate SSH key for a remote
    GenerateSshKey {
        /// Remote name to bind the new SSH key to
        #[clap(long, value_name = "NAME")]
        remote: String,
    },
    /// Generate GPG key for signing
    GenerateGpgKey {
        /// User name for the key (default: from `user.name` config)
        #[clap(long, value_name = "NAME")]
        name: Option<String>,
        /// User email for the key (default: from `user.email` config)
        #[clap(long, value_name = "EMAIL")]
        email: Option<String>,
        /// Key usage: `signing` (default) or `encrypt`
        #[clap(long, value_name = "KIND")]
        usage: Option<String>,
    },
    /// Import a GPG signing key from the GnuPG home or an armored file
    ImportGpgKey {
        /// Fingerprint or key id to import (required when multiple candidates)
        #[clap(long, value_name = "FPR")]
        key: Option<String>,
        /// List discoverable secret keys and exit
        #[clap(long)]
        list: bool,
        /// Import a secret key from an armored file instead of the GnuPG home
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Read the passphrase from a file
        #[clap(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
        /// Replace the active key (archive it to history first)
        #[clap(long)]
        replace: bool,
    },
    /// Export the active GPG public key
    ExportGpgKey {
        /// Write the public key to a file instead of stdout
        #[clap(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Print only the primary fingerprint
        #[clap(long)]
        fingerprint: bool,
    },
    /// Remove the active imported GPG key (falls back to the generated key)
    RemoveGpgKey {
        /// Bypass the confirmation prompt for the active key
        #[clap(long)]
        force: bool,
    },
}

// ─────────────────────────────────────────────────────────────────────────────
// Serializable output types
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct ConfigListEntry {
    key: String,
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypted: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigImportSummary {
    scope: &'static str,
    imported: usize,
    skipped_duplicates: usize,
    ignored_invalid: usize,
    /// Reserved `upgrade.*` entries skipped by the namespace router (§A.3).
    ignored_reserved: usize,
    auto_encrypted: usize,
    collapsed_multivalue_warnings: usize,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigSshKeyEntry {
    remote: String,
    #[serde(rename = "type")]
    key_type: String,
    public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigGpgKeyEntry {
    usage: String,
    #[serde(rename = "type")]
    key_type: String,
    pubkey_config_key: String,
    signing_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signing_key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    imported_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_count: Option<usize>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Entry points
// ─────────────────────────────────────────────────────────────────────────────

/// Execute the `config` command, printing any error to stderr.
pub async fn execute(args: ConfigArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point returning structured [`CliResult`].
pub async fn execute_safe(args: ConfigArgs, output: &OutputConfig) -> CliResult<()> {
    execute_inner(args, output).await
}

/// The exact diagnostic variant, including flag combinations that will be
/// refused. Refusal must not run a migration or auto-upgrade before validation.
pub fn is_schema_doctor_request(args: &ConfigArgs) -> bool {
    matches!(args.command, Some(ConfigCommand::Doctor { .. }))
}

pub fn is_schema_repair_request(args: &ConfigArgs) -> bool {
    matches!(
        args.command,
        Some(ConfigCommand::Doctor { repair: true, .. })
    )
}

fn validate_schema_doctor_args(args: &ConfigArgs) -> CliResult<()> {
    let requested = matches!(
        args.command,
        Some(ConfigCommand::Doctor {
            global_schema: true,
            ..
        })
    );
    if let Some(ConfigCommand::Doctor {
        repair, confirm, ..
    }) = &args.command
        && *repair != confirm.is_some()
    {
        return Err(CliError::command_usage(
            "schema repair requires both --repair and --confirm <canonical-global-db-path>",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if !requested
        || args.local
        || args.system
        || args.get
        || args.get_all
        || args.unset
        || args.unset_all
        || args.list
        || args.add
        || args.import
        || args.get_regexp
        || args.show_origin
        || args.remove_section
        || args.rename_section
        || args.null
        || args.value_type.is_some()
        || args.type_bool
        || args.type_int
        || args.type_path
        || args.type_expiry_date
        || args.key.is_some()
        || args.valuepattern.is_some()
        || args.default.is_some()
    {
        return Err(CliError::command_usage(
            "use libra config doctor --global-schema without value, action, type, --local or --system options",
        ).with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Dispatch logic
// ─────────────────────────────────────────────────────────────────────────────

async fn execute_inner(args: ConfigArgs, output: &OutputConfig) -> CliResult<()> {
    if is_schema_doctor_request(&args) {
        validate_schema_doctor_args(&args)?;
    }
    let scope = get_scope(&args);
    let use_cascade = !has_explicit_scope(&args);

    // Reserved `upgrade.*` namespace (plan-20260714 §A.3), step 1: preflight
    // the RAW spelling before `resolve_command` — legacy-flag resolution is
    // lossy (it picks one action by priority and silently drops the rest), so
    // a reserved operand combined with conflicting/unsupported spellings must
    // fail closed here, not after the intent has been rewritten.
    upgrade_namespace_raw_preflight(&args)?;

    // Resolve subcommand: either explicit or translated from Git-compat flags
    let cmd = resolve_command(&args)?;

    // `--file <path>` reads/writes a Git-style INI file instead of the stores
    // (Git's one-off script form). Writes never touch the SQLite store.
    if args.file.is_some() && (args.global || args.system || args.blob.is_some()) {
        return Err(CliError::command_usage("only one config file at a time")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if let Some(blob) = args.blob.as_deref() {
        if matches!(cmd, ResolvedCommand::Edit) {
            return Err(CliError::command_usage("editing blobs is not supported")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if config_file_write_mutation(&cmd)?.is_some() {
            return Err(CliError::fatal("writing config blobs is not supported")
                .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        return serve_config_file(&format!("blob:{blob}"), &cmd, &args, output).await;
    }
    if let Some(path) = args.file.as_deref() {
        return serve_config_file(path, &cmd, &args, output).await;
    }

    // Reserved `upgrade.*` namespace, step 2: route every resolved command
    // that targets it to `{LIBRA_HOME}/upgrade/settings.json`, never to the
    // SQLite store.
    if let Some(routed) = route_upgrade_namespace(&args, &cmd, output).await {
        return routed;
    }

    match cmd {
        ResolvedCommand::Doctor => {
            if let Some(ConfigCommand::Doctor {
                repair: true,
                confirm: Some(path),
                ..
            }) = &args.command
            {
                repair::execute(path, output).await
            } else {
                doctor::execute(output).await
            }
        }
        ResolvedCommand::Set {
            key,
            value,
            add,
            replace_all,
            value_pattern,
            fixed_value,
            encrypt,
            plaintext,
            stdin,
            value_type,
            explicit_set,
            null,
        } => {
            handle_set(
                &key,
                value.as_deref(),
                add,
                replace_all,
                value_pattern.as_deref(),
                fixed_value,
                encrypt,
                plaintext,
                stdin,
                value_type,
                scope,
                use_cascade,
                explicit_set,
                null,
                output,
            )
            .await
        }
        ResolvedCommand::Get {
            key,
            all,
            reveal,
            regexp,
            value_pattern,
            fixed_value,
            show_origin,
            show_scope,
            default,
            null,
            value_type,
            name_only,
        } => {
            handle_get(
                &key,
                all,
                reveal,
                regexp,
                value_pattern.as_deref(),
                fixed_value,
                show_origin,
                show_scope,
                default.as_deref(),
                scope,
                use_cascade,
                null,
                value_type,
                name_only,
                output,
            )
            .await
        }
        ResolvedCommand::List {
            name_only,
            show_origin,
            show_scope,
            vault,
            ssh_keys,
            gpg_keys,
            null,
            value_type,
        } => {
            handle_list(
                name_only,
                show_origin,
                show_scope,
                vault,
                ssh_keys,
                gpg_keys,
                scope,
                use_cascade,
                null,
                value_type,
                output,
            )
            .await
        }
        ResolvedCommand::Unset {
            key,
            all,
            value_pattern,
            fixed_value,
        } => {
            handle_unset(
                &key,
                all,
                value_pattern.as_deref(),
                fixed_value,
                scope,
                output,
            )
            .await
        }
        ResolvedCommand::RemoveSection { name } => {
            handle_remove_section(&name, scope, output).await
        }
        ResolvedCommand::RenameSection { old, new } => {
            handle_rename_section(&old, &new, scope, output).await
        }
        ResolvedCommand::Import => handle_import(scope, output).await,
        ResolvedCommand::Path => handle_path(scope, output).await,
        ResolvedCommand::Edit => handle_edit(scope, output).await,
        ResolvedCommand::GenerateSshKey { remote } => {
            handle_generate_ssh_key(&remote, scope, output).await
        }
        ResolvedCommand::GenerateGpgKey { name, email, usage } => {
            handle_generate_gpg_key(
                name.as_deref(),
                email.as_deref(),
                usage.as_deref(),
                scope,
                output,
            )
            .await
        }
        ResolvedCommand::ImportGpgKey {
            key,
            list,
            file,
            passphrase_file,
            replace,
        } => {
            handle_import_gpg_key(
                key.as_deref(),
                list,
                file.as_deref(),
                passphrase_file.as_deref(),
                replace,
                scope,
                output,
            )
            .await
        }
        ResolvedCommand::ExportGpgKey { out, fingerprint } => {
            handle_export_gpg_key(out.as_deref(), fingerprint, scope, output).await
        }
        ResolvedCommand::RemoveGpgKey { force } => {
            handle_remove_gpg_key(force, scope, output).await
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reserved `upgrade.*` namespace router (plan-20260714 §A.3)
// ─────────────────────────────────────────────────────────────────────────────

/// Local-scope writes must not change `core.objectformat` (ADR-B3-01 决议 3 /
/// B3-11). Section is exact `core`; the variable matches case-insensitively so
/// `core.ObjectFormat` cannot bypass the guard. Init/reinit write through
/// `ConfigKv` directly and are unaffected.
fn is_core_objectformat_key(key: &str) -> bool {
    let key = key.trim();
    let Some((section, variable)) = key.split_once('.') else {
        return false;
    };
    // Reject `core.foo.objectformat` style — only the two-component key.
    if variable.contains('.') {
        return false;
    }
    section == "core" && variable.eq_ignore_ascii_case("objectformat")
}

fn is_exact_core_section(name: &str) -> bool {
    name.trim() == "core"
}

fn core_objectformat_mutation_error(operation: &str) -> CliError {
    CliError::command_usage(format!(
        "{operation} cannot change core.objectformat; the object format is fixed at fresh init"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_hint(
        "recreate the repository with `libra init --object-format <sha1|sha256>` (blake3 opens in B3-01); config set/add/unset/import cannot change it",
    )
}

fn refuse_local_core_objectformat_key(
    scope: ConfigScope,
    key: &str,
    operation: &str,
) -> CliResult<()> {
    if scope == ConfigScope::Local && is_core_objectformat_key(key) {
        return Err(core_objectformat_mutation_error(operation));
    }
    Ok(())
}

/// Whether `key` (a config key or a `--remove-section`/`--rename-section`
/// section name) falls inside the reserved `upgrade.*` namespace.
fn is_upgrade_namespace_key(key: &str) -> bool {
    let key = key.trim();
    key.eq_ignore_ascii_case("upgrade")
        || key
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("upgrade."))
}

/// Usage error for config spellings outside the supported single-value
/// `--global` contract of the reserved namespace (exit 129, `LBR-CLI-002`;
/// `LBR-UPGRADE-001` is reserved for a damaged settings file).
fn upgrade_namespace_usage_error(operation: &str) -> CliError {
    CliError::command_usage(format!(
        "{operation} is not supported for the reserved upgrade.* namespace"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_hint(
        "supported operations: libra config set/get/unset --global upgrade.mode <auto|manual|off> | upgrade.channel <stable|beta>",
    )
}

/// Map a settings-store failure onto the CLI error surface. Every read-side
/// failure (unreadable, corrupt, unresolvable home) is `LBR-UPGRADE-001` per
/// docs/error-codes.md; only write failures use the generic IO write code.
fn upgrade_settings_cli_error(err: UpgradeSettingsError) -> CliError {
    let code = match &err {
        UpgradeSettingsError::WriteFailed { .. } => StableErrorCode::IoWriteFailed,
        UpgradeSettingsError::Home(_)
        | UpgradeSettingsError::Unreadable { .. }
        | UpgradeSettingsError::Invalid { .. } => StableErrorCode::UpgradeSettingsInvalid,
    };
    CliError::fatal(err.to_string()).with_stable_code(code)
}

/// Whether a `--get-regexp` pattern can reach `upgrade.mode`: the same
/// `regex::Regex::is_match` semantics as [`ConfigKv::get_regexp_with_conn`].
/// Such patterns fail closed (§A.3); patterns that match only `upgrade.channel`
/// project the file-backed channel override while suppressing stale DB rows.
/// Invalid patterns fall through to the normal invalid-regex error.
fn regexp_reaches_upgrade_mode(pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|re| re.is_match(UPGRADE_MODE_KEY))
}

/// Whether a `--get-regexp` pattern matches `upgrade.channel`.
fn regexp_reaches_upgrade_channel(pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|re| re.is_match(UPGRADE_CHANNEL_KEY))
}

/// Raw-spelling preflight, run BEFORE `resolve_command` (which is lossy: it
/// picks one action by priority and silently drops the rest). When any raw
/// operand names the reserved namespace, fail closed on:
/// - conflicting action spellings (`--list --get upgrade.mode`,
///   `--import --get upgrade.mode`, legacy flag + explicit subcommand, …);
/// - actions that take no key operand (`--list`/`--import` with a reserved
///   positional key would silently drop it);
/// - value-pattern forms of key-only legacy actions
///   (`--unset upgrade.mode <pattern>` must not become an unconditional
///   reset, `--get upgrade.mode <pattern>` must not ignore the pattern).
fn upgrade_namespace_raw_preflight(args: &ConfigArgs) -> CliResult<()> {
    let positional_reserved = args.key.as_deref().is_some_and(is_upgrade_namespace_key);
    let subcommand_reserved = matches!(
        &args.command,
        Some(
            ConfigCommand::Set { key, .. }
                | ConfigCommand::Get { key, .. }
                | ConfigCommand::Unset { key, .. }
        ) if is_upgrade_namespace_key(key)
    ) || matches!(
        &args.command,
        Some(ConfigCommand::RemoveSection { name }) if is_upgrade_namespace_key(name)
    ) || matches!(
        &args.command,
        Some(ConfigCommand::RenameSection { old, new })
            if is_upgrade_namespace_key(old) || is_upgrade_namespace_key(new)
    );
    // With `--get-regexp`, the positional operand is a PATTERN: it reaches the
    // reserved namespace when it can match a reserved key, not when it spells
    // it literally, and only when the command reaches the global scope where
    // upgrade settings live.
    let regexp_reserved = args.get_regexp
        && (args.global || !has_explicit_scope(args))
        && args.key.as_deref().is_some_and(|pattern| {
            regexp_reaches_upgrade_mode(pattern) || regexp_reaches_upgrade_channel(pattern)
        });
    // `--rename-section <old> <new>` carries its operands in the two
    // positionals; the DESTINATION (valuepattern) must be checked too, or a
    // rename INTO the reserved namespace escapes the router when combined
    // with another action flag.
    let rename_reserved = args.rename_section
        && (args.key.as_deref().is_some_and(is_upgrade_namespace_key)
            || args
                .valuepattern
                .as_deref()
                .is_some_and(is_upgrade_namespace_key));
    if !positional_reserved && !subcommand_reserved && !regexp_reserved && !rename_reserved {
        return Ok(());
    }
    if args.file.is_some() || args.blob.is_some() {
        return Err(upgrade_namespace_usage_error("--file/--blob"));
    }
    if upgrade_conflicting_action_spelling(args) {
        return Err(upgrade_namespace_usage_error(
            "combining multiple action spellings",
        ));
    }
    if positional_reserved && args.replace_all {
        return Err(upgrade_namespace_usage_error("--replace-all"));
    }
    if positional_reserved && (args.list || args.import) {
        return Err(upgrade_namespace_usage_error(
            "--list/--import with a reserved key operand",
        ));
    }
    if positional_reserved
        && args.valuepattern.is_some()
        && (args.get || args.get_all || args.unset || args.unset_all)
    {
        return Err(upgrade_namespace_usage_error(
            "a value-pattern operand on get/unset",
        ));
    }
    Ok(())
}

/// A reserved-key operation must be a single, unambiguous spelling. Git-compat
/// legacy flags are resolved by priority order, silently ignoring the rest —
/// acceptable for ordinary keys, but a dropped `--add`/`--unset-all` on the
/// reserved namespace would hide a multivalue/mutation intent, so any
/// combination of action spellings fails closed here.
fn upgrade_conflicting_action_spelling(args: &ConfigArgs) -> bool {
    let mut actions = usize::from(args.command.is_some());
    for flag in [
        args.get,
        args.get_all,
        args.unset,
        args.unset_all,
        args.add,
        args.list,
        args.get_regexp,
        args.import,
        args.remove_section,
        args.rename_section,
    ] {
        if flag {
            actions += 1;
        }
    }
    actions > 1
}

/// Intercept every resolved config command that targets the reserved
/// `upgrade.*` namespace. Returns `None` when the command does not touch the
/// namespace; `Some(result)` when it was fully handled (or rejected).
///
/// Contract (§A.3, ADR-CH-04): only single-value `set`/`get`/`unset` with an
/// explicit `--global` scope are supported for `upgrade.mode` and
/// `upgrade.channel`; `unset` resets `mode` to `off` (keeping the file) or
/// clears the explicit `channel` override while preserving `mode`; every other
/// spelling (local/system scope, `--add`, `--get-all`, type conversion,
/// encryption, sections, conflicting action-flag combos, `--get-regexp`
/// patterns matching `upgrade.mode`) fails closed. `list` and `--get-regexp`
/// patterns that do not match `upgrade.mode` are not intercepted here — they
/// suppress reserved keys read from the config DB and project file-backed
/// entries instead.
async fn route_upgrade_namespace(
    args: &ConfigArgs,
    cmd: &ResolvedCommand,
    output: &OutputConfig,
) -> Option<CliResult<()>> {
    // Reject ambiguous action spellings before dispatching any reserved-key
    // operation (a silently-dropped legacy flag must not slip through).
    let guard_conflicts = || -> CliResult<()> {
        if upgrade_conflicting_action_spelling(args) {
            return Err(upgrade_namespace_usage_error(
                "combining multiple action spellings",
            ));
        }
        Ok(())
    };
    match cmd {
        ResolvedCommand::Set {
            key,
            value,
            add,
            encrypt,
            plaintext,
            stdin,
            value_type,
            // The reserved-namespace router is fail-closed for every spelling
            // of a write, so it never needs to tell the two set forms apart
            // nor how a read would have been terminated.
            explicit_set: _,
            null: _,
            replace_all,
            value_pattern,
            fixed_value: _,
        } if is_upgrade_namespace_key(key) => Some(match guard_conflicts() {
            Err(err) => Err(err),
            Ok(()) if *replace_all || value_pattern.is_some() => {
                Err(upgrade_namespace_usage_error("--replace-all"))
            }
            Ok(()) => {
                handle_upgrade_set(
                    args,
                    key,
                    value.as_deref(),
                    *add,
                    *encrypt || *plaintext || *stdin,
                    value_type.is_some(),
                    output,
                )
                .await
            }
        }),
        ResolvedCommand::Get {
            key,
            all,
            regexp,
            value_pattern,
            default,
            null,
            value_type,
            ..
        } if !*regexp && is_upgrade_namespace_key(key) => Some(match guard_conflicts() {
            Err(err) => Err(err),
            Ok(()) if value_pattern.is_some() => Err(upgrade_namespace_usage_error(
                "a value-pattern operand on get/unset",
            )),
            Ok(()) => {
                handle_upgrade_get(
                    args,
                    key,
                    *all,
                    default.is_some(),
                    *null,
                    value_type.is_some(),
                    output,
                )
                .await
            }
        }),
        // A regexp that can match `upgrade.mode` is a spelling that reaches
        // it — fail closed instead of pretending an empty result (§A.3).
        ResolvedCommand::Get { key, regexp, .. }
            if *regexp
                && (args.global || !has_explicit_scope(args))
                && regexp_reaches_upgrade_mode(key) =>
        {
            Some(Err(upgrade_namespace_usage_error(
                "--get-regexp with a pattern matching the reserved upgrade.mode",
            )))
        }
        ResolvedCommand::Unset {
            key,
            all,
            value_pattern,
            ..
        } if is_upgrade_namespace_key(key) => Some(match guard_conflicts() {
            Err(err) => Err(err),
            Ok(()) if value_pattern.is_some() => Err(upgrade_namespace_usage_error(
                "a value-pattern operand on get/unset",
            )),
            Ok(()) => handle_upgrade_unset(args, key, *all, output).await,
        }),
        ResolvedCommand::RemoveSection { name } if is_upgrade_namespace_key(name) => {
            Some(Err(upgrade_namespace_usage_error("--remove-section")))
        }
        ResolvedCommand::RenameSection { old, new }
            if is_upgrade_namespace_key(old) || is_upgrade_namespace_key(new) =>
        {
            Some(Err(upgrade_namespace_usage_error("--rename-section")))
        }
        _ => None,
    }
}

/// Supported keys inside the reserved `upgrade.*` namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpgradeReservedKey {
    Mode,
    Channel,
}

/// Reject any scope other than an explicit `--global` for reserved keys.
fn require_upgrade_global_scope(args: &ConfigArgs, operation: &str) -> CliResult<()> {
    if args.global && !args.local && !args.system && !args.worktree {
        return Ok(());
    }
    Err(CliError::command_usage(format!(
        "the reserved upgrade.* namespace is per-user only; use: libra config {operation} --global upgrade.<mode|channel>"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_hint("upgrade settings live in {LIBRA_HOME}/upgrade/settings.json, not in a repository or system config database"))
}

/// Parse a reserved `upgrade.*` key against the strict allowlist
/// (`upgrade.mode` and `upgrade.channel`). Case-insensitive but with NO
/// whitespace normalization — a padded spelling like `" upgrade.mode"` or
/// `" upgrade.channel"` is still ROUTED here (detection trims, fail-closed)
/// but rejected as unknown.
fn parse_upgrade_reserved_key(key: &str) -> CliResult<UpgradeReservedKey> {
    if key.eq_ignore_ascii_case(UPGRADE_MODE_KEY) {
        return Ok(UpgradeReservedKey::Mode);
    }
    if key.eq_ignore_ascii_case(UPGRADE_CHANNEL_KEY) {
        return Ok(UpgradeReservedKey::Channel);
    }
    Err(CliError::command_usage(format!(
        "unsupported reserved key '{key}': only {UPGRADE_MODE_KEY} and {UPGRADE_CHANNEL_KEY} are available"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments))
}

async fn handle_upgrade_set(
    args: &ConfigArgs,
    key: &str,
    value: Option<&str>,
    add: bool,
    encrypt_or_stdin: bool,
    typed: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if add {
        return Err(upgrade_namespace_usage_error(
            "--add (multi-value operations)",
        ));
    }
    if encrypt_or_stdin {
        return Err(upgrade_namespace_usage_error(
            "--encrypt/--plaintext/--stdin",
        ));
    }
    if typed {
        return Err(upgrade_namespace_usage_error("--type conversion"));
    }
    require_upgrade_global_scope(args, "set")?;
    let reserved_key = parse_upgrade_reserved_key(key)?;
    match reserved_key {
        UpgradeReservedKey::Mode => {
            let Some(raw) = value else {
                return Err(CliError::command_usage(
                    "a value is required: libra config set --global upgrade.mode <auto|manual|off>",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "to read the current mode, use: libra config get --global upgrade.mode",
                ));
            };
            let Some(mode) = UpgradeMode::parse(raw) else {
                return Err(CliError::command_usage(format!(
                    "invalid value '{raw}' for upgrade.mode (allowed: auto, manual, off)"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            };
            write_upgrade_mode(mode).map_err(upgrade_settings_cli_error)?;
            emit_set_ack("set", ConfigScope::Global, UPGRADE_MODE_KEY, false, output)
        }
        UpgradeReservedKey::Channel => {
            let Some(raw) = value else {
                return Err(CliError::command_usage(
                    "a value is required: libra config set --global upgrade.channel <stable|beta>",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "to read the current channel, use: libra config get --global upgrade.channel",
                ));
            };
            let Some(channel) = UpgradeChannel::parse(raw) else {
                return Err(CliError::command_usage(format!(
                    "invalid value '{raw}' for upgrade.channel (allowed: stable, beta)"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            };
            write_upgrade_channel(channel).map_err(upgrade_settings_cli_error)?;
            emit_set_ack(
                "set",
                ConfigScope::Global,
                UPGRADE_CHANNEL_KEY,
                false,
                output,
            )
        }
    }
}

async fn handle_upgrade_get(
    args: &ConfigArgs,
    key: &str,
    all: bool,
    has_default: bool,
    null: bool,
    typed: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if all {
        return Err(upgrade_namespace_usage_error("--get-all"));
    }
    if typed {
        return Err(upgrade_namespace_usage_error("--type conversion"));
    }
    if has_default {
        return Err(upgrade_namespace_usage_error(
            "--default (missing upgrade settings always read as their defaults)",
        ));
    }
    require_upgrade_global_scope(args, "get")?;
    let reserved_key = parse_upgrade_reserved_key(key)?;
    let (canonical_key, value) = match reserved_key {
        UpgradeReservedKey::Mode => {
            let mode = read_upgrade_mode()
                .map_err(upgrade_settings_cli_error)?
                .unwrap_or(UpgradeMode::Off);
            (UPGRADE_MODE_KEY, mode.as_str())
        }
        UpgradeReservedKey::Channel => {
            let channel = read_upgrade_channel()
                .map_err(upgrade_settings_cli_error)?
                .unwrap_or(UpgradeChannel::Stable);
            (UPGRADE_CHANNEL_KEY, channel.as_str())
        }
    };
    if output.is_json() {
        let origin = upgrade_settings_path()
            .map(|p| format!("file:{}", p.display()))
            .ok();
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "get",
                "key": canonical_key,
                "value": value,
                "origin": origin,
                "default_applied": false,
            }),
            output,
        )?;
    } else if !output.quiet {
        if null {
            print!("{value}\0");
        } else {
            println!("{value}");
        }
    }
    Ok(())
}

async fn handle_upgrade_unset(
    args: &ConfigArgs,
    key: &str,
    all: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if all {
        return Err(upgrade_namespace_usage_error("--unset-all"));
    }
    require_upgrade_global_scope(args, "unset")?;
    let reserved_key = parse_upgrade_reserved_key(key)?;
    match reserved_key {
        UpgradeReservedKey::Mode => {
            // §A.3: unset writes `mode=off` and keeps the file.
            write_upgrade_mode(UpgradeMode::Off).map_err(upgrade_settings_cli_error)?;
            if output.is_json() {
                emit_json_data(
                    "config",
                    &serde_json::json!({
                        "action": "unset",
                        "scope": "global",
                        "key": UPGRADE_MODE_KEY,
                        "reset_to": UpgradeMode::Off.as_str(),
                    }),
                    output,
                )?;
            } else if !output.quiet {
                println!("Unset global: {UPGRADE_MODE_KEY} (mode reset to off)");
            }
        }
        UpgradeReservedKey::Channel => {
            // ADR-CH-04: unset clears the explicit `channel` override while
            // preserving `upgrade.mode`.
            clear_upgrade_channel().map_err(upgrade_settings_cli_error)?;
            if output.is_json() {
                emit_json_data(
                    "config",
                    &serde_json::json!({
                        "action": "unset",
                        "scope": "global",
                        "key": UPGRADE_CHANNEL_KEY,
                        "reset_to": UpgradeChannel::Stable.as_str(),
                    }),
                    output,
                )?;
            } else if !output.quiet {
                println!("Unset global: {UPGRADE_CHANNEL_KEY} (channel reset to stable)");
            }
        }
    }
    Ok(())
}

/// File-backed `upgrade.*` entries for `list` output, or empty when the
/// settings file does not exist. Always projects `upgrade.mode` when the file
/// exists, and additionally projects `upgrade.channel` when an explicit
/// `channel` override is stored. Corrupt files are a hard error, matching
/// `get` (§A.3, ADR-CH-04).
fn upgrade_list_entries(
    name_only: bool,
    with_origin: bool,
    with_scope: bool,
) -> CliResult<Vec<ConfigListEntry>> {
    let Some(settings) = read_upgrade_settings().map_err(upgrade_settings_cli_error)? else {
        return Ok(Vec::new());
    };
    let origin = if with_scope {
        Some("global".to_string())
    } else if with_origin {
        Some(
            upgrade_settings_path()
                .map(|p| format!("file:{}", p.display()))
                .map_err(upgrade_settings_cli_error)?,
        )
    } else {
        None
    };
    let mut entries = Vec::with_capacity(if settings.channel.is_some() { 2 } else { 1 });
    entries.push(ConfigListEntry {
        key: UPGRADE_MODE_KEY.to_string(),
        value: if name_only {
            None
        } else {
            Some(settings.mode.as_str().to_string())
        },
        scope: Some("global".to_string()),
        origin: origin.clone(),
        encrypted: Some(false),
    });
    if let Some(channel) = settings.channel {
        entries.push(ConfigListEntry {
            key: UPGRADE_CHANNEL_KEY.to_string(),
            value: if name_only {
                None
            } else {
                Some(channel.as_str().to_string())
            },
            scope: Some("global".to_string()),
            origin,
            encrypted: Some(false),
        });
    }
    Ok(entries)
}

/// File-backed `upgrade.channel` entry for `--get-regexp` output when
/// `settings.json` exists and stores an explicit `channel` override.
/// Returns `Ok(None)` when the settings file is absent or has no `channel`
/// override; corrupt files surface `LBR-UPGRADE-001`.
fn upgrade_channel_regexp_entry() -> CliResult<Option<(ConfigKvEntry, ConfigScope, Option<PathBuf>)>>
{
    let Some(settings) = read_upgrade_settings().map_err(upgrade_settings_cli_error)? else {
        return Ok(None);
    };
    let Some(channel) = settings.channel else {
        return Ok(None);
    };
    let path = upgrade_settings_path().map_err(upgrade_settings_cli_error)?;
    Ok(Some((
        ConfigKvEntry {
            key: UPGRADE_CHANNEL_KEY.to_string(),
            value: channel.as_str().to_string(),
            encrypted: false,
        },
        ConfigScope::Global,
        Some(path),
    )))
}

// ─────────────────────────────────────────────────────────────────────────────
// Command resolution (subcommand ↔ flag translation)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum ResolvedCommand {
    Doctor,
    Set {
        key: String,
        value: Option<String>,
        add: bool,
        /// Git `--replace-all`: drop every existing value first.
        replace_all: bool,
        /// Git's value-pattern operand for a bare set (`git config k v pattern`).
        value_pattern: Option<String>,
        /// Match the value pattern as a literal byte string (`--fixed-value`).
        fixed_value: bool,
        encrypt: bool,
        plaintext: bool,
        stdin: bool,
        /// Validate and canonicalize the value to this type before storing
        /// (`--type`/`--bool`/etc. on a set, matching `git config --type`).
        value_type: Option<ConfigValueType>,
        /// The caller spelled out assignment intent (`libra config set …` or
        /// `--add`). The bare `libra config <key>` form does not: for an
        /// ordinary key it is a READ, so an already-encrypted stored value
        /// must not drag it onto the protected-input path.
        explicit_set: bool,
        /// `-z`/`--null`. Only consulted when the bare form degrades to a
        /// read, where the output must match `config get` byte for byte.
        null: bool,
    },
    Get {
        key: String,
        all: bool,
        reveal: bool,
        regexp: bool,
        /// Git's value-pattern operand: keep only entries whose value matches.
        value_pattern: Option<String>,
        /// Match the value pattern as a literal byte string (`--fixed-value`).
        fixed_value: bool,
        show_origin: bool,
        show_scope: bool,
        default: Option<String>,
        /// NUL-terminate output records (`-z`/`--null`).
        null: bool,
        /// Canonicalize the read value to this type (`--type`/`--bool`/etc.).
        value_type: Option<ConfigValueType>,
        name_only: bool,
    },
    List {
        name_only: bool,
        show_origin: bool,
        show_scope: bool,
        vault: bool,
        ssh_keys: bool,
        gpg_keys: bool,
        /// NUL-terminate output records (`-z`/`--null`).
        null: bool,
        /// Canonicalize each listed value to this type (`--list --type=color`
        /// keeps only values that parse).
        value_type: Option<ConfigValueType>,
    },
    Unset {
        key: String,
        all: bool,
        /// Git's value-pattern operand: remove only matching entries.
        value_pattern: Option<String>,
        /// Match the value pattern as a literal byte string (`--fixed-value`).
        fixed_value: bool,
    },
    /// Remove an entire section and every key under it.
    RemoveSection {
        name: String,
    },
    /// Rename a section, moving all of its keys from `old.*` to `new.*`.
    RenameSection {
        old: String,
        new: String,
    },
    Import,
    Path,
    Edit,
    GenerateSshKey {
        remote: String,
    },
    GenerateGpgKey {
        name: Option<String>,
        email: Option<String>,
        usage: Option<String>,
    },
    ImportGpgKey {
        key: Option<String>,
        list: bool,
        file: Option<PathBuf>,
        passphrase_file: Option<PathBuf>,
        replace: bool,
    },
    ExportGpgKey {
        out: Option<PathBuf>,
        fingerprint: bool,
    },
    RemoveGpgKey {
        force: bool,
    },
}

fn resolve_command(args: &ConfigArgs) -> CliResult<ResolvedCommand> {
    let cmd = resolve_command_typed(args)?;

    // `--type`/`--bool`/`--int`/`--path` canonicalize a value when reading and
    // validate/canonicalize it when setting, so they apply only to get, set, and
    // list operations; any other mode is rejected up front (Git silently ignores
    // the flag there, but Libra prefers an explicit usage error).
    if resolve_value_type(args)?.is_some()
        && !matches!(
            cmd,
            ResolvedCommand::Get { .. }
                | ResolvedCommand::Set { .. }
                | ResolvedCommand::List { .. }
        )
    {
        return Err(CliError::command_usage(
            "--type/--bool/--int/--path is only valid with --get/--get-all/--get-regexp/--list or when setting a value",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(cmd)
}

fn resolve_command_typed(args: &ConfigArgs) -> CliResult<ResolvedCommand> {
    // The type flag is threaded into get (canonicalize on read) and set
    // (validate/canonicalize on write); applicability to the resolved command is
    // checked by the caller.
    let value_type = resolve_value_type(args)?;

    // If an explicit subcommand was provided, use it directly
    if let Some(ref cmd) = args.command {
        return Ok(match cmd {
            ConfigCommand::Doctor { .. } => ResolvedCommand::Doctor,
            ConfigCommand::Set {
                key,
                value,
                add,
                all,
                value_pattern,
                fixed_value,
                encrypt,
                plaintext,
                stdin,
            } => {
                if *add && *fixed_value {
                    return Err(CliError::command_usage(
                        "--fixed-value cannot be combined with --add",
                    )
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                if !key.contains('.') {
                    return Err(CliError::failure(format!(
                        "key does not contain a section: {key}"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(2));
                }
                ResolvedCommand::Set {
                    key: key.clone(),
                    value: value.clone(),
                    add: *add,
                    replace_all: *all,
                    value_pattern: value_pattern.clone(),
                    fixed_value: *fixed_value,
                    encrypt: *encrypt,
                    plaintext: *plaintext,
                    stdin: *stdin,
                    value_type,
                    explicit_set: true,
                    null: args.null,
                }
            }
            ConfigCommand::Get {
                key,
                all,
                reveal,
                regexp,
                value_pattern,
                value_type: get_type,
                fixed_value,
                show_origin,
                show_scope,
                default,
            } => {
                if !*regexp && !key.contains('.') {
                    return Err(CliError::failure(format!(
                        "key does not contain a section: {key}"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(1));
                }
                ResolvedCommand::Get {
                    key: key.clone(),
                    all: *all,
                    reveal: *reveal,
                    regexp: *regexp,
                    value_pattern: value_pattern.clone(),
                    fixed_value: *fixed_value,
                    show_origin: *show_origin,
                    show_scope: *show_scope,
                    default: default.clone(),
                    null: args.null,
                    value_type: match get_type.as_deref() {
                        Some(name) => Some(parse_value_type_name(name)?),
                        None => value_type,
                    },
                    name_only: args.name_only,
                }
            }
            ConfigCommand::List {
                name_only,
                show_origin,
                show_scope,
                vault,
                ssh_keys,
                gpg_keys,
                value_type: list_type,
            } => ResolvedCommand::List {
                name_only: *name_only,
                show_origin: *show_origin,
                show_scope: *show_scope,
                vault: *vault,
                ssh_keys: *ssh_keys,
                gpg_keys: *gpg_keys,
                null: args.null,
                value_type: match list_type.as_deref() {
                    Some(name) => Some(parse_value_type_name(name)?),
                    None => value_type,
                },
            },
            ConfigCommand::Unset {
                key,
                all,
                value_pattern,
                fixed_value,
            } => {
                if *fixed_value && value_pattern.is_none() {
                    return Err(CliError::command_usage(
                        "--fixed-value requires a value pattern for unset",
                    )
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                if !key.contains('.') {
                    return Err(CliError::failure(format!(
                        "key does not contain a section: {key}"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(2));
                }
                ResolvedCommand::Unset {
                    key: key.clone(),
                    all: *all,
                    value_pattern: value_pattern.clone(),
                    fixed_value: *fixed_value,
                }
            }
            ConfigCommand::RenameSection { old, new } => ResolvedCommand::RenameSection {
                old: old.clone(),
                new: new.clone(),
            },
            ConfigCommand::RemoveSection { name } => {
                ResolvedCommand::RemoveSection { name: name.clone() }
            }
            ConfigCommand::Import => ResolvedCommand::Import,
            ConfigCommand::Path => ResolvedCommand::Path,
            ConfigCommand::Edit => ResolvedCommand::Edit,
            ConfigCommand::GenerateSshKey { remote } => ResolvedCommand::GenerateSshKey {
                remote: remote.clone(),
            },
            ConfigCommand::GenerateGpgKey { name, email, usage } => {
                ResolvedCommand::GenerateGpgKey {
                    name: name.clone(),
                    email: email.clone(),
                    usage: usage.clone(),
                }
            }
            ConfigCommand::ImportGpgKey {
                key,
                list,
                file,
                passphrase_file,
                replace,
            } => ResolvedCommand::ImportGpgKey {
                key: key.clone(),
                list: *list,
                file: file.clone(),
                passphrase_file: passphrase_file.clone(),
                replace: *replace,
            },
            ConfigCommand::ExportGpgKey { out, fingerprint } => ResolvedCommand::ExportGpgKey {
                out: out.clone(),
                fingerprint: *fingerprint,
            },
            ConfigCommand::RemoveGpgKey { force } => {
                ResolvedCommand::RemoveGpgKey { force: *force }
            }
        });
    }

    // Git-compat flag translation

    // `--default` is a read option. Git treats `config --default <v> <key>` as
    // an implicit GET and rejects it next to any other action (129). Validate
    // before dispatching so `--list`/`--remove-section`/writes never run first.
    if let Some(default) = args.default.as_deref() {
        let explicit_get = args.get || args.get_all || args.get_regexp;
        let other_action = args.list
            || args.remove_section
            || args.rename_section
            || args.unset
            || args.unset_all
            || args.add
            || args.replace_all
            || args.import
            || args.key.as_deref() == Some("edit")
            || args.key.as_deref() == Some("path");
        if other_action {
            return Err(CliError::failure(
                "--default is only applicable to --get, --get-all, or --get-regexp",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if !explicit_get {
            let key = args
                .key
                .as_deref()
                .filter(|key| !key.is_empty())
                .ok_or_else(|| {
                    CliError::failure("--default requires a <key>")
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
            if args.valuepattern.is_some() {
                return Err(CliError::failure(
                    "--default cannot be combined with a value argument",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            return Ok(ResolvedCommand::Get {
                key: key.to_string(),
                all: false,
                reveal: false,
                regexp: false,
                value_pattern: None,
                fixed_value: args.fixed_value,
                show_origin: args.show_origin,
                show_scope: args.show_scope,
                default: Some(default.to_string()),
                null: args.null,
                value_type,
                name_only: args.name_only,
            });
        }
    }

    if args.list {
        return Ok(ResolvedCommand::List {
            name_only: args.name_only,
            show_origin: args.show_origin,
            show_scope: args.show_scope,
            vault: false,
            ssh_keys: false,
            gpg_keys: false,
            null: args.null,
            value_type,
        });
    }
    if args.remove_section {
        let name = args
            .key
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CliError::from_legacy_string("error: --remove-section requires a <name>")
                    .with_exit_code(2)
            })?;
        if args.valuepattern.is_some() {
            return Err(CliError::from_legacy_string(
                "error: --remove-section takes exactly one <name>",
            )
            .with_exit_code(2));
        }
        return Ok(ResolvedCommand::RemoveSection {
            name: name.to_string(),
        });
    }
    if args.rename_section {
        match (
            args.key.as_deref().filter(|s| !s.is_empty()),
            args.valuepattern.as_deref().filter(|s| !s.is_empty()),
        ) {
            (Some(old), Some(new)) => {
                return Ok(ResolvedCommand::RenameSection {
                    old: old.to_string(),
                    new: new.to_string(),
                });
            }
            _ => {
                return Err(CliError::from_legacy_string(
                    "error: --rename-section requires <old-name> <new-name>",
                )
                .with_exit_code(2));
            }
        }
    }
    if args.import || args.key.as_deref() == Some("import") {
        if args.import && args.key.is_some() {
            return Err(CliError::from_legacy_string(
                "error: `libra config --import` does not accept <key>",
            ));
        }
        return Ok(ResolvedCommand::Import);
    }

    // `--edit`/`-e` and the `edit` positional both open the editor.
    if args.edit || args.key.as_deref() == Some("edit") {
        return Ok(ResolvedCommand::Edit);
    }
    // Check for "path" positional
    if args.key.as_deref() == Some("path") {
        return Ok(ResolvedCommand::Path);
    }

    if args.value_pattern.is_some() && !args.replace_all {
        return Err(
            CliError::failure("value pattern is only accepted with --replace-all")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(2),
        );
    }
    if args.replace_all && (args.key.is_none() || args.valuepattern.is_none()) {
        return Err(
            CliError::command_usage("wrong number of arguments for --replace-all")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    // All remaining modes need a key
    let key = args.key.as_deref().ok_or_else(|| {
        CliError::from_legacy_string("error: missing required argument: <key>").with_exit_code(2)
    })?;

    // `--get-regexp`'s operand is a key PATTERN, not a key: a dotless regex
    // like `^user` is valid (Git accepts it), so it skips key validation.
    // Every other mode requires a section, and reports it as an ordinary
    // failure (Git exits 1) rather than an internal-error category.
    if !args.get_regexp && !key.contains('.') {
        let mut msg = format!("key does not contain a section: {key}");
        if key == "init" || key == "clone" {
            msg.push_str(&format!(
                "\n\nhint: `{key}` is a top-level command. Try `libra {key}`."
            ));
        }
        let exit_code = if args.get || args.get_all { 1 } else { 2 };
        return Err(CliError::failure(msg)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(exit_code));
    }

    // --default (-d) is only valid with --get, --get-all, or get-regexp
    if args.default.is_some() && !args.get && !args.get_all && !args.get_regexp {
        return Err(CliError::from_legacy_string(
            "error: --default (-d) can only be used with --get, --get-all, or --get-regexp",
        )
        .with_exit_code(2));
    }

    if args.get_regexp {
        return Ok(ResolvedCommand::Get {
            key: key.to_string(),
            all: false,
            reveal: false,
            regexp: true,
            value_pattern: args.valuepattern.clone(),
            fixed_value: args.fixed_value,
            show_origin: args.show_origin,
            show_scope: args.show_scope,
            default: args.default.clone(),
            null: args.null,
            value_type,
            name_only: args.name_only,
        });
    }
    if args.get {
        return Ok(ResolvedCommand::Get {
            key: key.to_string(),
            all: false,
            reveal: false,
            regexp: false,
            value_pattern: args.valuepattern.clone(),
            fixed_value: args.fixed_value,
            show_origin: args.show_origin,
            show_scope: args.show_scope,
            default: args.default.clone(),
            null: args.null,
            value_type,
            name_only: args.name_only,
        });
    }
    if args.get_all {
        return Ok(ResolvedCommand::Get {
            key: key.to_string(),
            all: true,
            reveal: false,
            regexp: false,
            value_pattern: args.valuepattern.clone(),
            fixed_value: args.fixed_value,
            show_origin: args.show_origin,
            show_scope: args.show_scope,
            default: args.default.clone(),
            null: args.null,
            value_type,
            name_only: args.name_only,
        });
    }
    if (args.unset || args.unset_all) && args.fixed_value && args.valuepattern.is_none() {
        return Err(
            CliError::command_usage("--fixed-value requires a value pattern for unset")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if args.unset {
        return Ok(ResolvedCommand::Unset {
            key: key.to_string(),
            all: false,
            value_pattern: args.valuepattern.clone(),
            fixed_value: args.fixed_value,
        });
    }
    if args.unset_all {
        return Ok(ResolvedCommand::Unset {
            key: key.to_string(),
            all: true,
            value_pattern: args.valuepattern.clone(),
            fixed_value: args.fixed_value,
        });
    }
    if args.add {
        if args.fixed_value {
            return Err(
                CliError::command_usage("--fixed-value cannot be combined with --add")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        let value = args.valuepattern.as_deref().ok_or_else(|| {
            CliError::from_legacy_string("error: missing required argument: <value>")
                .with_exit_code(2)
        })?;
        return Ok(ResolvedCommand::Set {
            key: key.to_string(),
            value: Some(value.to_string()),
            add: true,
            replace_all: false,
            value_pattern: None,
            fixed_value: args.fixed_value,
            encrypt: false,
            plaintext: false,
            stdin: false,
            value_type,
            explicit_set: true,
            null: args.null,
        });
    }

    // Default: the bare `libra config <key> [value]` form. With a value it is a
    // set; without one it is a READ for ordinary keys and the interactive
    // secure-assignment path for protected keys (see `handle_set`).
    Ok(ResolvedCommand::Set {
        key: key.to_string(),
        value: args.valuepattern.clone(),
        add: false,
        replace_all: args.replace_all,
        value_pattern: args.value_pattern.clone(),
        fixed_value: args.fixed_value,
        encrypt: false,
        plaintext: false,
        stdin: false,
        value_type,
        explicit_set: false,
        null: args.null,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Handler implementations
// ─────────────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_set(
    key: &str,
    value: Option<&str>,
    add: bool,
    replace_all: bool,
    value_pattern: Option<&str>,
    fixed_value: bool,
    encrypt: bool,
    plaintext: bool,
    stdin: bool,
    value_type: Option<ConfigValueType>,
    scope: ConfigScope,
    use_cascade: bool,
    explicit_set: bool,
    null: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    // Validate key format
    if !key.contains('.') {
        return Err(CliError::from_legacy_string(format!(
            "error: key does not contain a section: {key}"
        ))
        .with_exit_code(1));
    }
    refuse_local_core_objectformat_key(
        scope,
        key,
        if add { "config --add" } else { "config set" },
    )?;

    // `--encrypt` and `--plaintext` are mutually exclusive. config.md (line 77)
    // classifies this as a CLI usage error (exit 2 in fine mode, 129 in
    // coarse) — route through `command_usage` so the category matches.
    if encrypt && plaintext {
        return Err(CliError::command_usage(
            "--encrypt and --plaintext are mutually exclusive",
        ));
    }

    // `--plaintext` must not be used with vault internal/secret keys.
    // config.md (line 77) classifies this as a validation reject (exit 1 in
    // fine mode). We use `Failure` (coarse 128) with a stable code so the
    // error class is recoverable rather than silently falling through to
    // `InternalInvariant`.
    if plaintext && (is_vault_internal_key(key) || key.starts_with("vault.env.")) {
        return Err(CliError::failure(
            "--plaintext cannot be used with vault internal/secret keys",
        )
        .with_stable_code(StableErrorCode::RepoStateInvalid));
    }

    // System-scope vault preflight: reject any write that would touch the vault
    // BEFORE any `ScopedConfig` access, so a rejected `--system` vault write
    // never creates or touches `/etc/libra/config.db`. The system scope has no
    // vault (its unseal key would be root-owned and either unreadable to users
    // or world-readable). The post-`get_all` guard below covers the rarer
    // encryption-inheritance edge.
    // The entire `vault.*` namespace is vault-related (incl. non-sensitive
    // pubkeys like `vault.signing`/`vault.ssh.*.pubkey`/`vault.gpg.pubkey` that
    // `is_sensitive_key` does not flag), so reject the whole prefix here. Git
    // section names are case-insensitive, so match `Vault.*` too.
    if scope == ConfigScope::System
        && (encrypt
            || key.to_ascii_lowercase().starts_with("vault.")
            || (is_sensitive_key(key) && !plaintext))
    {
        return Err(CliError::command_usage(
            "vault-encrypted secrets are not supported in --system scope",
        )
        .with_hint("use --global or --local for vault.* keys and --encrypt values"));
    }

    // Check encryption state inheritance from existing entries.
    // `--replace-all` and a value-pattern assignment deliberately target a
    // multi-valued key, so they skip the single-value replacement pre-check
    // (Git accepts them there).
    let assignment_selection = !add
        && !replace_all
        && value_pattern.is_none()
        && (value.is_some() || stdin || encrypt || (!plaintext && is_sensitive_key(key)));
    let existing_entries = if assignment_selection {
        ScopedConfig::get_set_replacement_entries(scope, key).await
    } else {
        ScopedConfig::get_all(scope, key).await
    }
    .map_err(|e| {
        if assignment_selection
            && (e.contains("values exist") || e.contains("multi-valued config key"))
        {
            // Git refuses a single-value overwrite of a multi-valued key and
            // names the escapes; the stable code stays CLI-class (the failure
            // is user-correctable), with Git's exit 5.
            return CliError::failure(format!(
                "warning: {key} has multiple values\ncannot overwrite multiple values with a single value"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(if explicit_set {
                format!("Use --value=<pattern>, --append or --all to change {key}.")
            } else {
                format!("Use a regexp, --add or --replace-all to change {key}.")
            })
            .with_exit_code(5);
        }
        config_read_cli_error(format!(
            "failed to read {} config while checking existing values for key '{}': {e}",
            scope_name(scope),
            key
        ))
    })?;
    // A missing-value explicit set may require protected input for an older
    // differently-cased encrypted key. Bare reads and add retain exact lookup.
    let existing_entries = if !assignment_selection
        && !add
        && explicit_set
        && !plaintext
        && existing_entries.is_empty()
    {
        ScopedConfig::get_set_replacement_entries(scope, key)
            .await
            .map_err(config_read_cli_error)?
    } else {
        existing_entries
    };
    let mut has_encrypted = existing_entries.iter().any(|e| e.encrypted);
    let has_plaintext = existing_entries.iter().any(|e| !e.encrypted);

    // The system scope holds no vault, so an existing encrypted row should never
    // be there. If one is (e.g. a hand-crafted DB), refuse to write the key at
    // all — even with `--plaintext`, since `set_with_conn` would preserve the
    // row's `encrypted=1` flag while storing a new plaintext value. This catches
    // the edge the encrypt-time preflight above cannot (it runs regardless of
    // `--encrypt`/`--plaintext`).
    if scope == ConfigScope::System && has_encrypted {
        return Err(CliError::command_usage(
            "vault-encrypted secrets are not supported in --system scope",
        )
        .with_hint("this key already has an encrypted value; use --global or --local"));
    }

    if assignment_selection && plaintext && has_encrypted {
        return Err(config_plaintext_replacement_error_for(
            key,
            scope_name(scope),
        ));
    }

    // Resolve the value
    let resolved_value = if stdin {
        // `--stdin` and a positional value are mutually exclusive (config.md
        // line 144 — usage error, exit 2 fine / 129 coarse).
        if value.is_some() {
            return Err(CliError::command_usage(
                "cannot use both value argument and --stdin",
            ));
        }
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).map_err(|e| {
            CliError::from_legacy_string(format!("error: failed to read from stdin: {e}"))
        })?;
        // Strip trailing newline (like Git)
        if buf.ends_with('\n') {
            buf.pop();
            if buf.ends_with('\r') {
                buf.pop();
            }
        }
        buf
    } else if let Some(v) = value {
        v.to_string()
    } else {
        // No value provided
        // `has_encrypted` only expresses assignment intent when the caller
        // asked to assign (`config set <key>` / `--add`). On the bare
        // `libra config <key>` form an ordinary key stays a READ even when its
        // stored value happens to be encrypted — otherwise reading it would
        // report "missing value for protected key" instead of `<REDACTED>`.
        let needs_protected_input =
            !plaintext && (encrypt || is_sensitive_key(key) || (has_encrypted && explicit_set));

        if needs_protected_input {
            // Check if interactive mode is available.
            // Also treat the test harness (`LIBRA_TEST=1`) as non-interactive
            // so that `rpassword::read_password()` never blocks a test run.
            let in_test = std::env::var_os(LIBRA_TEST_ENV).is_some();
            if output.is_json() || in_test || !std::io::stdin().is_terminal() {
                return Err(CliError::from_legacy_string(format!(
                    "error: missing value for protected key '{key}' (non-interactive environment)"
                ))
                .with_exit_code(2));
            }
            // Interactive secure input (no echo)
            eprint!("Enter value for {key}: ");
            rpassword::read_password().map_err(|e| {
                CliError::from_legacy_string(format!("error: failed to read input: {e}"))
            })?
        } else {
            // `libra config <key>` with no value is a READ for ordinary keys, matching
            // `git config <key>` (and `libra config get <key>`). Protected keys are
            // handled above: they keep Libra's interactive secure-assignment path, which
            // is an intentional divergence from Git recorded in `COMPATIBILITY.md`.
            return handle_get(
                key,
                false,
                false,
                false,
                None,
                false,
                false,
                false,
                None,
                scope,
                use_cascade,
                null,
                value_type,
                false,
                output,
            )
            .await;
        }
    };

    // `--type`/`--bool`/`--int`/`--path` on a set validate and canonicalize the
    // value before it is stored (matching `git config --type`: `yes` -> `true`,
    // `1k` -> `1024`, `~/x` -> the expanded path), erroring on a value that is
    // not valid for the type. Canonicalize the logical value before any
    // encryption so the stored secret round-trips to the canonical form.
    let resolved_value = match value_type {
        Some(value_type) => canonicalize_typed_value_for_store(&resolved_value, value_type)?,
        None => resolved_value,
    };

    // A protected-input assignment has now resolved a value; perform the same
    // multi-value/scope checks before accessing the vault. Ordinary bare reads
    // returned above and never enter this assignment path.
    if !add && !assignment_selection && !replace_all && value_pattern.is_none() {
        let replacements = ScopedConfig::get_set_replacement_entries(scope, key)
            .await
            .map_err(|error| {
                if error.contains("values exist") {
                    CliError::from_legacy_string(error).with_exit_code(5)
                } else {
                    config_read_cli_error(error)
                }
            })?;
        has_encrypted = replacements.iter().any(|entry| entry.encrypted);
        if scope == ConfigScope::System && has_encrypted {
            return Err(CliError::command_usage(
                "vault-encrypted secrets are not supported in --system scope",
            )
            .with_hint("this key already has an encrypted value; use --global or --local"));
        }
        if plaintext && has_encrypted {
            return Err(config_plaintext_replacement_error_for(
                key,
                scope_name(scope),
            ));
        }
    }

    // Determine encryption
    let should_encrypt = if encrypt {
        true
    } else if plaintext {
        false
    } else if has_encrypted {
        true // Inherit encryption from existing entries
    } else {
        is_sensitive_key(key)
    };

    // Same-key-same-state constraint for --add.
    if add && ((should_encrypt && has_plaintext) || (!should_encrypt && has_encrypted)) {
        return Err(CliError::from_legacy_string(
            "error: cannot mix encrypted and plaintext values for the same key",
        ));
    }

    // Encrypt the value if needed
    let store_value = if should_encrypt {
        // Vault-encrypted secrets are not supported in the system scope: its
        // unseal key would live under a root-owned `/etc/libra` path readable by
        // every user, defeating the encryption, and writing it needs root.
        if scope == ConfigScope::System {
            return Err(CliError::command_usage(
                "vault-encrypted secrets are not supported in --system scope",
            )
            .with_hint("use --global or --local for vault.* keys and --encrypt values"));
        }
        let sn = scope_name(scope);
        let unseal_key = match load_unseal_key_for_scope(sn).await {
            Some(key) => key,
            None => {
                // Lazy init
                let key = lazy_init_vault_for_scope(sn).await.map_err(|e| {
                    CliError::from_legacy_string(format!(
                        "error: failed to initialize vault for {sn} scope: {e}"
                    ))
                })?;
                if !output.quiet && !output.is_json() {
                    println!("Initialized vault for {sn} scope");
                }
                key
            }
        };
        let ciphertext = encrypt_token(&unseal_key, resolved_value.as_bytes())
            .map_err(|e| CliError::from_legacy_string(format!("error: encryption failed: {e}")))?;
        hex::encode(ciphertext)
    } else {
        resolved_value.clone()
    };

    if add {
        ScopedConfig::add(scope, key, &store_value, should_encrypt)
            .await
            .map_err(|e| {
                if e.contains("core.objectformat cannot be changed") {
                    core_objectformat_mutation_error("config --add")
                } else {
                    CliError::from_legacy_string(e)
                }
            })?;
        emit_set_ack("add", scope, key, should_encrypt, output)?;
    } else if replace_all && value_pattern.is_none() {
        // Git `--replace-all`: every existing value is replaced by this one.
        ScopedConfig::replace_all(scope, key, &store_value)
            .await
            .map_err(|e| {
                if e.contains("core.objectformat cannot be changed") {
                    core_objectformat_mutation_error("config --replace-all")
                } else {
                    CliError::from_legacy_string(e)
                }
            })?;
        emit_set_ack("set", scope, key, should_encrypt, output)?;
    } else if let Some(pattern) = value_pattern {
        // Git `config <key> <value> <value-pattern>`: replace only the entries
        // whose value matches, leaving the others alone.
        let matcher = compile_value_matcher(pattern, fixed_value)?;
        ScopedConfig::replace_matching(
            scope,
            key,
            |value| matcher.matches(value),
            &store_value,
            should_encrypt,
        )
        .await
        .map_err(|e| {
            if e.contains("core.objectformat cannot be changed") {
                core_objectformat_mutation_error("config set")
            } else {
                CliError::from_legacy_string(e)
            }
        })?;
        emit_set_ack("set", scope, key, should_encrypt, output)?;
    } else {
        ScopedConfig::set(scope, key, &store_value, should_encrypt)
            .await
            .map_err(|e| {
                if e.contains("core.objectformat cannot be changed") {
                    return core_objectformat_mutation_error("config set");
                }
                if let Some(err) = map_scoped_set_guard_error(&e, scope_name(scope), Some(key)) {
                    return err;
                }
                let err = CliError::from_legacy_string(&e);
                if e.contains("values exist") || e.contains("multi-valued config key") {
                    CliError::failure(format!(
                        "warning: {key} has multiple values\ncannot overwrite multiple values with a single value"
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint(if explicit_set {
                        format!("Use --value=<pattern>, --append or --all to change {key}.")
                    } else {
                        format!("Use a regexp, --add or --replace-all to change {key}.")
                    })
                    .with_exit_code(5)
                } else {
                    err
                }
            })?;
        emit_set_ack("set", scope, key, should_encrypt, output)?;
    }
    Ok(())
}

fn config_plaintext_replacement_error() -> CliError {
    CliError::failure(PLAINTEXT_ENCRYPTED_REPLACEMENT)
        .with_stable_code(StableErrorCode::RepoStateInvalid)
        .with_hint("use config list in the same scope to find each stored spelling, then use config unset --all (or --unset-all) for each spelling of this ordinary key before setting the new value explicitly; retry a concurrent update after checking its encryption state")
}

/// Same refusal as [`config_plaintext_replacement_error`], naming the affected
/// ordinary key and scope (never the value) so that a multi-entry operation
/// such as `config import` tells the user which stored spellings to clear.
fn config_plaintext_replacement_error_for(key: &str, scope: &str) -> CliError {
    CliError::failure(format!(
        "{PLAINTEXT_ENCRYPTED_REPLACEMENT} (key '{key}' in {scope} scope)"
    ))
    .with_stable_code(StableErrorCode::RepoStateInvalid)
    .with_hint(format!(
        "use config list {scope_flag} to find each stored spelling of '{key}', then use config unset --all {scope_flag} <spelling> (or --unset-all) for each one before setting or importing the new value; retry a concurrent update after checking its encryption state",
        scope_flag = scope_cli_flag(scope)
    ))
}

fn scope_cli_flag(scope: &str) -> &'static str {
    match scope {
        "global" => "--global",
        "system" => "--system",
        _ => "--local",
    }
}

/// Classify the error string returned by [`ScopedConfig::set`] for the CLI.
///
/// Returns `Some` for the two outcomes of the shared writer guard that need a
/// stable, actionable presentation: a plaintext-over-encrypted refusal (mapped
/// to `LBR-REPO-003` with the affected key) and a *failed rollback* of such a
/// refusal, which must stay visible as a transaction-cleanup failure instead of
/// being presented as a routine refusal. Any other error returns `None` so the
/// caller keeps its existing mapping.
fn map_scoped_set_guard_error(error: &str, scope: &str, key: Option<&str>) -> Option<CliError> {
    if error.starts_with("failed to roll back rejected configuration update") {
        return Some(
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(format!(
                    "the refused configuration update could not be rolled back cleanly; run config list {flag} and config get {flag} <key> to inspect the stored row before retrying, and report the rollback error if the row looks inconsistent",
                    flag = scope_cli_flag(scope)
                )),
        );
    }
    if error.contains(PLAINTEXT_ENCRYPTED_REPLACEMENT) {
        // The guard reports `failed to set config '<key>': <reason>`; keys may
        // contain apostrophes (subsections), so strip the known prefix and the
        // known `': <reason>` suffix instead of splitting inside the key.
        let key = key.map(str::to_string).or_else(|| {
            error
                .split_once("failed to set config '")
                .and_then(|(_, rest)| rest.rsplit_once("': "))
                .map(|(k, _)| k.to_string())
        });
        return Some(match key {
            Some(key) => config_plaintext_replacement_error_for(&key, scope),
            None => config_plaintext_replacement_error(),
        });
    }
    None
}

/// Decrypt a hex-encoded ciphertext from a config value using the vault unseal key.
/// The `scope` parameter determines which unseal key to load (local or global).
async fn decrypt_config_value(hex_value: &str, scope: &str) -> Result<String, String> {
    let unseal_key = load_unseal_key_for_scope(scope)
        .await
        .ok_or_else(|| format!("vault not initialized for {scope} scope — cannot decrypt"))?;
    let ciphertext =
        hex::decode(hex_value).map_err(|e| format!("failed to decode encrypted value: {e}"))?;
    decrypt_token(&unseal_key, &ciphertext).map_err(|e| format!("decryption failed: {e}"))
}

fn config_read_cli_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128)
}

fn config_decrypt_cli_error(key: &str, scope_label: &str, error: impl Into<String>) -> CliError {
    CliError::fatal(format!(
        "failed to decrypt value for key '{key}' from {scope_label} config: {}",
        error.into()
    ))
    .with_stable_code(StableErrorCode::RepoStateInvalid)
    .with_exit_code(128)
}

async fn render_get_value(
    entry: &ConfigKvEntry,
    reveal: bool,
    scope: ConfigScope,
    _use_cascade: bool,
) -> CliResult<String> {
    // predicate-first: an internal key must be redacted even when it was
    // (incorrectly) stored as plaintext — the encrypted early-return below
    // must never win over this check.
    if is_vault_internal_key(&entry.key) {
        return Ok("<REDACTED>".to_string());
    }

    if !entry.encrypted {
        return Ok(entry.value.clone());
    }

    if !reveal {
        return Ok("<REDACTED>".to_string());
    }

    let scope_label = scope_name(scope);
    let decrypted = decrypt_config_value(&entry.value, scope_label)
        .await
        .map_err(|e| config_decrypt_cli_error(&entry.key, scope_label, e))?;

    Ok(decrypted)
}

/// Match a value-pattern against an entry. Encrypted values match by their
/// plaintext even though normal rendering keeps them redacted.
async fn entry_matches_value_pattern(
    entry: &ConfigKvEntry,
    scope: ConfigScope,
    matcher: &ValueMatcher,
    use_cascade: bool,
) -> CliResult<bool> {
    let value = if entry.encrypted {
        render_get_value(entry, true, scope, use_cascade).await?
    } else {
        entry.value.clone()
    };
    Ok(matcher.matches(&value))
}

/// Value type for `--type`/`--bool`/`--int`/`--path` canonicalization on read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigValueType {
    Bool,
    Int,
    Path,
    /// `--type=bool-or-str`: canonicalize a boolean spelling, else keep the string.
    BoolOrStr,
    /// `--type=bool-or-int`: canonicalize an integer, else a boolean.
    BoolOrInt,
    /// `--type=color`: render the Git ANSI escape sequence.
    Color,
    /// `--type=expiry-date`: render a Unix timestamp.
    ExpiryDate,
}

/// Resolve the requested read type from `--type=<t>` or a `--bool`/`--int`/
/// `--path` shortcut. Returns `None` when none was requested; errors on an
/// unknown `--type`.
fn resolve_value_type(args: &ConfigArgs) -> CliResult<Option<ConfigValueType>> {
    if args.type_bool {
        return Ok(Some(ConfigValueType::Bool));
    }
    if args.type_int {
        return Ok(Some(ConfigValueType::Int));
    }
    if args.type_bool_or_str {
        return Ok(Some(ConfigValueType::BoolOrStr));
    }
    if args.type_bool_or_int {
        return Ok(Some(ConfigValueType::BoolOrInt));
    }
    if args.type_path {
        return Ok(Some(ConfigValueType::Path));
    }
    if args.type_expiry_date {
        return Ok(Some(ConfigValueType::ExpiryDate));
    }
    match args.value_type.as_deref() {
        None => Ok(None),
        Some(name) => parse_value_type_name(name).map(Some),
    }
}

fn parse_value_type_name(name: &str) -> CliResult<ConfigValueType> {
    match name {
        "bool" => Ok(ConfigValueType::Bool),
        "int" => Ok(ConfigValueType::Int),
        "path" => Ok(ConfigValueType::Path),
        "bool-or-str" => Ok(ConfigValueType::BoolOrStr),
        "bool-or-int" => Ok(ConfigValueType::BoolOrInt),
        "color" => Ok(ConfigValueType::Color),
        "expiry-date" => Ok(ConfigValueType::ExpiryDate),
        other => Err(
            CliError::fatal(format!("unrecognized --type argument: {other}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        ),
    }
}

/// Canonicalize a stored value to the requested type when reading, mirroring
/// `git config --type`. Errors on values that are not valid for the type.
fn canonicalize_typed_value(value: &str, ty: ConfigValueType) -> CliResult<String> {
    match ty {
        ConfigValueType::Bool => {
            // git `git_parse_maybe_bool_text`: true/yes/on/1 → true; an explicit
            // empty value and false/no/off/0 → false (`if (!*value) return 0`).
            // Only a *valueless* key (NULL) is true, but Libra always stores an
            // explicit string, so empty → false. The comparison is on the raw
            // value (no trimming), so a padded " true " is not a valid bool →
            // error, matching Git.
            match value.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Ok("true".to_string()),
                "false" | "no" | "off" | "0" | "" => Ok("false".to_string()),
                _ => Err(CliError::command_usage(format!(
                    "error: cannot convert value '{value}' to bool"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)),
            }
        }
        ConfigValueType::Int => {
            // git: optional k/m/g (case-insensitive) 1024-based multiplier. The
            // value is parsed without trimming, so surrounding whitespace makes
            // it invalid (the numeric parse rejects it).
            let v = value;
            let (num, mult) = match v.chars().last() {
                Some('k') | Some('K') => (&v[..v.len() - 1], 1024_i64),
                Some('m') | Some('M') => (&v[..v.len() - 1], 1024 * 1024),
                Some('g') | Some('G') => (&v[..v.len() - 1], 1024 * 1024 * 1024),
                _ => (v, 1),
            };
            let base: i64 = num.parse().map_err(|_| {
                CliError::command_usage(format!("error: cannot convert value '{value}' to int"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            let scaled = base.checked_mul(mult).ok_or_else(|| {
                CliError::command_usage(format!("error: integer value '{value}' overflows"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            Ok(scaled.to_string())
        }
        ConfigValueType::BoolOrStr => {
            match canonicalize_typed_value(value, ConfigValueType::Bool) {
                Ok(canonical) => Ok(canonical),
                Err(_) => Ok(value.to_string()),
            }
        }
        ConfigValueType::BoolOrInt => match canonicalize_typed_value(value, ConfigValueType::Int) {
            Ok(canonical) => Ok(canonical),
            Err(_) => canonicalize_typed_value(value, ConfigValueType::Bool),
        },
        ConfigValueType::Path => {
            // git --path: expand a leading `~`/`~/` to the home directory.
            // `~user` expansion is not supported (returned unchanged).
            if value == "~"
                && let Some(home) = dirs::home_dir()
            {
                return Ok(home.to_string_lossy().into_owned());
            }
            if let Some(rest) = value.strip_prefix("~/")
                && let Some(home) = dirs::home_dir()
            {
                return Ok(home.join(rest).to_string_lossy().into_owned());
            }
            Ok(value.to_string())
        }
        ConfigValueType::Color => {
            crate::utils::config_color::parse_color_value(value).map_err(|error| {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })
        }
        ConfigValueType::ExpiryDate => crate::utils::approxidate::parse_expiry_date(value)
            .map(|ts| {
                if ts == crate::utils::approxidate::TIME_MAX {
                    u64::MAX.to_string()
                } else {
                    ts.to_string()
                }
            })
            .map_err(|error| {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            }),
    }
}

/// Validate a `--type` value before storing it. Color stores the original
/// spelling (Git keeps `red`, not the escape sequence), so it only validates;
/// the other types store their canonical form.
fn canonicalize_typed_value_for_store(value: &str, ty: ConfigValueType) -> CliResult<String> {
    match ty {
        ConfigValueType::Color => {
            crate::utils::config_color::parse_color_value(value).map_err(|error| {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(format!("cannot parse color '{value}'"))
            })?;
            Ok(value.to_string())
        }
        ConfigValueType::ExpiryDate => {
            crate::utils::approxidate::parse_expiry_date(value).map_err(|error| {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            Ok(value.to_string())
        }
        other => canonicalize_typed_value(value, other),
    }
}

/// Apply an optional `--type` canonicalization to a read value.
fn apply_value_type(value: String, ty: Option<ConfigValueType>) -> CliResult<String> {
    match ty {
        Some(t) => canonicalize_typed_value(&value, t),
        None => Ok(value),
    }
}

fn handle_explicit_read_error(
    err: String,
    default: Option<&str>,
    value_type: Option<ConfigValueType>,
    null: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if err.starts_with("NOT_FOUND:") {
        if let Some(d) = default {
            let d = apply_value_type(d.to_string(), value_type)?;
            if !output.quiet {
                if null {
                    print!("{d}\0");
                } else {
                    println!("{d}");
                }
            }
            return Ok(());
        }
        return Err(CliError::silent_exit(1));
    }
    if err.starts_with("UNREADABLE:") {
        let parts: Vec<&str> = err.splitn(3, ':').collect();
        let path = parts.get(1).unwrap_or(&"");
        let reason = parts.get(2).unwrap_or(&"Permission denied");
        crate::utils::error::emit_warning(format!("unable to access '{path}': {reason}"));
        if let Some(d) = default {
            let d = apply_value_type(d.to_string(), value_type)?;
            if !output.quiet {
                if null {
                    print!("{d}\0");
                } else {
                    println!("{d}");
                }
            }
            return Ok(());
        }
        return Err(CliError::silent_exit(1));
    }
    Err(config_read_cli_error(err))
}

#[allow(clippy::too_many_arguments)]
async fn handle_get(
    key: &str,
    all: bool,
    reveal: bool,
    regexp: bool,
    value_pattern: Option<&str>,
    fixed_value: bool,
    show_origin: bool,
    show_scope: bool,
    default: Option<&str>,
    scope: ConfigScope,
    use_cascade: bool,
    null: bool,
    value_type: Option<ConfigValueType>,
    name_only: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    // Block --reveal for vault internal keys on exact-key queries
    if reveal && !regexp && !all && is_vault_internal_key(key) {
        return Err(CliError::from_legacy_string(format!(
            "error: key '{}' is a vault internal credential and cannot be revealed",
            key
        )));
    }

    if !use_cascade
        && scope != ConfigScope::Local
        && let Some(path) = scope.get_config_path()
        && path.exists()
        && let Err(error) = std::fs::File::open(&path)
    {
        emit_warning(format!("unable to access '{}': {error}", path.display()));
        if let Some(d) = default {
            let d = apply_value_type(d.to_string(), value_type)?;
            if !output.quiet {
                if null {
                    print!("{d}\0");
                } else {
                    println!("{d}");
                }
            }
            return Ok(());
        }
        return Err(CliError::silent_exit(1));
    }
    if regexp {
        let key_regex = regex::Regex::new(key).map_err(|error| {
            CliError::failure(format!("invalid key pattern '{key}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(6)
        })?;
        let matches_upgrade_channel = key_regex.is_match(UPGRADE_CHANNEL_KEY);
        // Regex search across all keys. The third tuple element carries an
        // optional file origin override for projected `upgrade.channel` entries
        // backed by `{LIBRA_HOME}/upgrade/settings.json`.
        let mut entries: Vec<(ConfigKvEntry, ConfigScope, Option<PathBuf>)> = if use_cascade {
            let mut all_entries = Vec::new();
            for s in ConfigScope::SYSTEM_TO_LOCAL_ORDER {
                let has_db = if s != ConfigScope::Local {
                    s.get_config_path().is_some_and(|path| path.exists())
                } else {
                    true
                };
                if has_db {
                    let scope_entries = match ScopedConfig::get_regexp(s, key).await {
                        Ok(entries) => entries,
                        Err(e) if should_skip_config_scope_read_error(s, &e) => Vec::new(),
                        Err(e) => {
                            return Err(config_read_cli_error(format!(
                                "failed to read {} config: {e}",
                                scope_name(s)
                            )));
                        }
                    };
                    for e in scope_entries {
                        // Reserved namespace: `upgrade.*` never legitimately lives
                        // in the config DB, so suppress any stale DB rows (§A.3).
                        if is_upgrade_namespace_key(&e.key) {
                            continue;
                        }
                        all_entries.push((e, s, None));
                    }
                }
                if s == ConfigScope::Global
                    && matches_upgrade_channel
                    && let Some(projected) = upgrade_channel_regexp_entry()?
                {
                    all_entries.push(projected);
                }
            }
            all_entries
        } else {
            let mut explicit_not_found: Option<String> = None;
            let mut explicit_entries: Vec<(ConfigKvEntry, ConfigScope, Option<PathBuf>)> =
                match ScopedConfig::get_regexp(scope, key).await {
                    Ok(entries) => entries
                        .into_iter()
                        // Reserved namespace: suppress stale DB `upgrade.*` rows.
                        .filter(|e| !is_upgrade_namespace_key(&e.key))
                        .map(|e| (e, scope, None))
                        .collect(),
                    Err(err)
                        if scope == ConfigScope::Global
                            && err.starts_with("NOT_FOUND:")
                            && matches_upgrade_channel =>
                    {
                        explicit_not_found = Some(err);
                        Vec::new()
                    }
                    Err(err) => {
                        return handle_explicit_read_error(err, default, value_type, null, output);
                    }
                };
            if scope == ConfigScope::Global && matches_upgrade_channel {
                if let Some(projected) = upgrade_channel_regexp_entry()? {
                    explicit_entries.push(projected);
                } else if let Some(err) = explicit_not_found {
                    return handle_explicit_read_error(err, default, value_type, null, output);
                }
            }
            explicit_entries
        };
        // Git's value-pattern operand filters matches by VALUE as well.
        let value_matcher = match value_pattern {
            Some(pattern) => Some(compile_value_matcher(pattern, fixed_value)?),
            None => None,
        };
        if let Some(matcher) = &value_matcher {
            let mut filtered = Vec::with_capacity(entries.len());
            for (entry, scope, custom_origin) in entries {
                if entry_matches_value_pattern(&entry, scope, matcher, use_cascade).await? {
                    filtered.push((entry, scope, custom_origin));
                }
            }
            entries = filtered;
        }

        // Git exits 1 when a `--get-regexp` pattern matches nothing.
        if entries.is_empty() {
            if let Some(d) = default {
                let d = apply_value_type(d.to_string(), value_type)?;
                if !output.quiet {
                    if null {
                        print!("{d}\0");
                    } else {
                        println!("{d}");
                    }
                }
                return Ok(());
            }
            return Err(CliError::silent_exit(1));
        }

        // Build display values with decryption support
        let mut display_entries = Vec::new();
        for (e, s, custom_origin) in &entries {
            let val = apply_value_type(
                render_get_value(e, reveal, *s, use_cascade).await?,
                value_type,
            )?;
            display_entries.push((e, s, custom_origin.as_deref(), val));
        }

        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "get-regexp",
                    "pattern": key,
                    "scope": if use_cascade { "all" } else { scope_name(scope) },
                    "entries": display_entries.iter().map(|(e, s, custom_origin, val)| {
                        let fallback_origin = if custom_origin.is_none() {
                            scope_origin_path(**s)
                        } else {
                            None
                        };
                        let origin_path = (*custom_origin).or(fallback_origin.as_deref());
                        serde_json::json!({
                            "key": e.key,
                            "value": val,
                            "scope": scope_name(**s),
                            "origin": read_record_prefix_with_path(**s, origin_path, true, false),
                            "encrypted": e.encrypted,
                        })
                    }).collect::<Vec<_>>(),
                }),
                output,
            )?;
        } else if !output.quiet {
            for (e, s, custom_origin, val) in &display_entries {
                let fallback_origin = if custom_origin.is_none() {
                    scope_origin_path(**s)
                } else {
                    None
                };
                let origin_path = (*custom_origin).or(fallback_origin.as_deref());
                let prefix =
                    read_record_prefix_with_path(**s, origin_path, show_origin, show_scope);
                if null {
                    // `git config -z --get-regexp`: [origin\0]key\nvalue\0.
                    // If name_only: [origin\0]key\0
                    if !prefix.is_empty() {
                        print!("{prefix}\0");
                    }
                    if name_only {
                        print!("{}\0", e.key);
                    } else {
                        print!("{}\n{val}\0", e.key);
                    }
                } else if name_only {
                    if !prefix.is_empty() {
                        println!("{prefix}\t{}", e.key);
                    } else {
                        println!("{}", e.key);
                    }
                } else if !prefix.is_empty() {
                    println!("{prefix}\t{} {val}", e.key);
                } else {
                    println!("{} {val}", e.key);
                }
            }
        }
        return Ok(());
    }

    if all {
        // Get all values for a specific key
        let entries: Vec<(ConfigKvEntry, ConfigScope)> = if use_cascade {
            get_all_cascaded(key).await.map_err(config_read_cli_error)?
        } else {
            match ScopedConfig::get_all(scope, key).await {
                Ok(entries) => entries.into_iter().map(|e| (e, scope)).collect(),
                Err(err) => {
                    return handle_explicit_read_error(err, default, value_type, null, output);
                }
            }
        };

        let value_matcher = match value_pattern {
            Some(pattern) => Some(compile_value_matcher(pattern, fixed_value)?),
            None => None,
        };
        let entries: Vec<(ConfigKvEntry, ConfigScope)> = match &value_matcher {
            Some(matcher) => {
                let mut filtered = Vec::with_capacity(entries.len());
                for (entry, scope) in entries {
                    if entry_matches_value_pattern(&entry, scope, matcher, use_cascade).await? {
                        filtered.push((entry, scope));
                    }
                }
                filtered
            }
            _ => entries,
        };

        if entries.is_empty() {
            if let Some(d) = default {
                // Canonicalize the default through `--type` like a stored value.
                let d = apply_value_type(d.to_string(), value_type)?;
                if output.is_json() {
                    emit_json_data(
                        "config",
                        &serde_json::json!({
                            "action": "get-all",
                            "key": key,
                            "entries": [{"value": d, "origin": serde_json::Value::Null}],
                            "default_applied": true,
                        }),
                        output,
                    )?;
                } else if !output.quiet {
                    if null {
                        print!("{d}\0");
                    } else {
                        println!("{d}");
                    }
                }
                return Ok(());
            }
            return Err(
                CliError::failure(format!("key '{key}' not found in any scope"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_exit_code(1),
            );
        }

        // Build display values with decryption support
        let mut display_entries = Vec::new();
        for (e, s) in &entries {
            let val = apply_value_type(
                render_get_value(e, reveal, *s, use_cascade).await?,
                value_type,
            )?;
            display_entries.push((e, s, val));
        }

        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "get-all",
                    "key": key,
                    "entries": display_entries.iter().map(|(e, s, val)| serde_json::json!({
                        "value": val,
                        "origin": read_record_prefix(**s, true, false),
                        "encrypted": e.encrypted,
                    })).collect::<Vec<_>>(),
                    "default_applied": false,
                }),
                output,
            )?;
        } else if !output.quiet {
            for (e, s, val) in &display_entries {
                let prefix = read_record_prefix(**s, show_origin, show_scope);
                if null {
                    if !prefix.is_empty() && show_origin {
                        print!("{prefix}\0");
                    }
                    print!("{val}\0");
                } else if !prefix.is_empty() {
                    println!("{prefix}\t{val}");
                } else {
                    let _ = e;
                    println!("{val}");
                }
            }
        }
    } else {
        // Get single value (last-one-wins). With a value-pattern operand the
        // pattern selects among the stored values, like Git.
        let entry: Option<(ConfigKvEntry, ConfigScope)> = if let Some(pattern) = value_pattern {
            let matcher = compile_value_matcher(pattern, fixed_value)?;
            let candidates: Vec<(ConfigKvEntry, ConfigScope)> = if use_cascade {
                get_all_cascaded(key).await.map_err(config_read_cli_error)?
            } else {
                match ScopedConfig::get_all(scope, key).await {
                    Ok(entries) => entries.into_iter().map(|e| (e, scope)).collect(),
                    Err(err) => {
                        return handle_explicit_read_error(err, default, value_type, null, output);
                    }
                }
            };
            let mut selected = None;
            for (entry, entry_scope) in candidates.into_iter().rev() {
                if entry_matches_value_pattern(&entry, entry_scope, &matcher, use_cascade).await? {
                    selected = Some((entry, entry_scope));
                    break;
                }
            }
            selected
        } else if use_cascade {
            get_cascaded(key).await.map_err(config_read_cli_error)?
        } else {
            match ScopedConfig::get(scope, key).await {
                Ok(opt) => opt.map(|e| (e, scope)),
                Err(err) => {
                    return handle_explicit_read_error(err, default, value_type, null, output);
                }
            }
        };

        let (display_value, default_applied, origin_scope) = match entry {
            Some((ref e, s)) => {
                let val = apply_value_type(
                    render_get_value(e, reveal, s, use_cascade).await?,
                    value_type,
                )?;
                (val, false, Some(s))
            }
            None => {
                if let Some(d) = default {
                    (apply_value_type(d.to_string(), value_type)?, true, None)
                } else if !use_cascade {
                    return Err(CliError::silent_exit(1));
                } else {
                    // Spell correction: find closest matching key
                    let all_keys = if use_cascade {
                        let mut keys = Vec::new();
                        for s in ConfigScope::CASCADE_ORDER {
                            if s != ConfigScope::Local {
                                let Some(path) = s.get_config_path() else {
                                    continue;
                                };
                                if !path.exists() {
                                    continue;
                                }
                            }
                            if let Ok(entries) = ScopedConfig::list_all(s).await {
                                for e in entries {
                                    if !keys.contains(&e.key) {
                                        keys.push(e.key);
                                    }
                                }
                            }
                        }
                        keys
                    } else {
                        ScopedConfig::list_all(scope)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|e| e.key)
                            .collect()
                    };

                    let mut best_match = None;
                    let mut best_dist = usize::MAX;
                    for k in &all_keys {
                        let dist = levenshtein(key, k);
                        if dist < best_dist && dist <= 3 {
                            best_dist = dist;
                            best_match = Some(k.clone());
                        }
                    }

                    let mut msg = format!("key '{key}' not found in any scope");
                    if let Some(suggestion) = best_match {
                        msg.push_str(&format!("\n\nhint: did you mean '{suggestion}'?"));
                    }
                    msg.push_str("\nhint: use libra config list to see all configured keys");
                    return Err(CliError::failure(msg)
                        .with_stable_code(StableErrorCode::CliInvalidTarget)
                        .with_exit_code(1));
                }
            }
        };

        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "get",
                    "key": key,
                    "value": display_value,
                    "origin": origin_scope
                        .map(|scope| read_record_prefix(scope, true, false))
                        .or_else(|| default_applied.then(|| "command line:".to_string())),
                    "scope": origin_scope.map(scope_name),
                    "default_applied": default_applied,
                }),
                output,
            )?;
        } else if !output.quiet {
            let prefix = origin_scope
                .map(|s| read_record_prefix(s, show_origin, show_scope))
                .unwrap_or_else(|| {
                    if default_applied {
                        if show_scope {
                            "command".to_string()
                        } else if show_origin {
                            "command line:".to_string()
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    }
                });
            if null {
                if !prefix.is_empty() && show_origin {
                    print!("{prefix}\0");
                }
                print!("{display_value}\0");
            } else if !prefix.is_empty() {
                println!("{prefix}\t{display_value}");
            } else {
                println!("{display_value}");
            }
        }
    }
    Ok(())
}

/// Read-only `--file <path>` support: parse a Git-style INI file and answer
/// get/get-all/get-regexp/list from it. Writes are refused so a file target can
/// never be silently redirected to the SQLite store.
/// Translate a write-shaped `ResolvedCommand` into a config-file mutation.
///
/// Returns `Ok(None)` for read commands. Vault/encryption options are refused
/// because a Git-style file has no place to store ciphertext.
fn config_file_write_mutation(
    cmd: &ResolvedCommand,
) -> CliResult<Option<crate::internal::config_file::write::Mutation>> {
    use crate::internal::config_file::write::Mutation;

    let mutation = match cmd {
        ResolvedCommand::Set {
            key,
            value,
            add,
            replace_all,
            value_pattern,
            fixed_value,
            encrypt,
            plaintext,
            stdin,
            ..
        } => {
            if *encrypt || *plaintext {
                return Err(CliError::command_usage(
                    "--encrypt/--plaintext cannot be used with --file",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            if *stdin {
                return Err(CliError::command_usage("writing to stdin is not supported")
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            let Some(value) = value else {
                return Err(
                    CliError::command_usage("missing required argument: <value>")
                        .with_stable_code(StableErrorCode::CliInvalidArguments),
                );
            };
            Mutation::Set {
                key: key.clone(),
                value: value.clone(),
                value_pattern: value_pattern.clone(),
                fixed_value: *fixed_value,
                replace_all: *replace_all,
                add: *add,
            }
        }
        ResolvedCommand::Unset {
            key,
            all,
            value_pattern,
            fixed_value,
        } => Mutation::Unset {
            key: key.clone(),
            value_pattern: value_pattern.clone(),
            fixed_value: *fixed_value,
            all: *all,
        },
        ResolvedCommand::RemoveSection { name } => Mutation::RemoveSection { name: name.clone() },
        ResolvedCommand::RenameSection { old, new } => Mutation::RenameSection {
            old: old.clone(),
            new: new.clone(),
        },
        _ => return Ok(None),
    };
    Ok(Some(mutation))
}

/// Apply a mutation to `--file <path>` and replace the file atomically through
/// `<path>.lock` + rename, preserving the original permissions.
fn write_config_file(
    path: &str,
    mutation: &crate::internal::config_file::write::Mutation,
    _args: &ConfigArgs,
    _output: &OutputConfig,
) -> CliResult<()> {
    use std::io::Write;

    if path == "-" {
        return Err(CliError::command_usage("writing to stdin is not supported")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if matches!(
        _args.command,
        Some(ConfigCommand::Set { encrypt: true, .. })
            | Some(ConfigCommand::Set {
                plaintext: true,
                ..
            })
    ) {
        return Err(CliError::command_usage(
            "vault encryption options are not supported with --file",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let vault_key = match mutation {
        crate::internal::config_file::write::Mutation::Set { key, .. }
        | crate::internal::config_file::write::Mutation::Unset { key, .. } => Some(key.as_str()),
        crate::internal::config_file::write::Mutation::RemoveSection { name } => {
            Some(name.as_str())
        }
        crate::internal::config_file::write::Mutation::RenameSection { old, new } => {
            if new.starts_with("vault.") {
                Some(new.as_str())
            } else {
                Some(old.as_str())
            }
        }
    };
    if vault_key.is_some_and(|key| key.starts_with("vault.")) {
        return Err(
            CliError::command_usage("vault entries are not supported with --file")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    let target = Path::new(path);
    let existing = match std::fs::read_to_string(target) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Creating a new file is only meaningful for an assignment.
            let is_set = matches!(
                mutation,
                crate::internal::config_file::write::Mutation::Set { .. }
            );
            if !is_set {
                return Err(CliError::fatal(format!(
                    "unable to read config file '{}': No such file or directory",
                    target.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
            String::new()
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read config file '{}': {error}",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    let updated =
        crate::internal::config_file::write::apply(&existing, mutation).map_err(|error| {
            CliError::failure(error.message().to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(error.exit_code())
        })?;

    // `<file>.lock` + rename keeps concurrent writers from interleaving.
    let lock_path = PathBuf::from(format!("{}.lock", target.display()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut lock = options.open(&lock_path).map_err(|error| {
        CliError::fatal(format!(
            "could not lock config file '{}': {error}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let write_result = (|| -> std::io::Result<()> {
        if let Ok(metadata) = std::fs::metadata(target) {
            let _ = lock.set_permissions(metadata.permissions());
        }
        lock.write_all(updated.as_bytes())?;
        lock.sync_all()?;
        drop(lock);
        std::fs::rename(&lock_path, target)
    })();

    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&lock_path);
        return Err(CliError::fatal(format!(
            "failed to write config file '{}': {error}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(())
}

async fn read_config_blob(spec: &str) -> CliResult<String> {
    use git_internal::internal::object::{
        blob::Blob,
        commit::Commit,
        tree::{Tree, TreeItemMode},
    };

    let (rev, path) = spec.split_once(':').ok_or_else(|| {
        CliError::fatal(format!(
            "unable to resolve config blob '{spec}': expected <rev>:<path>"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let commit_id = crate::utils::util::get_commit_base_typed(rev)
        .await
        .map_err(|error| {
            CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let commit: Commit = crate::command::load_object(&commit_id).map_err(|error| {
        CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut tree: Tree = crate::command::load_object(&commit.tree_id).map_err(|error| {
        CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut components = path.split('/').filter(|part| !part.is_empty()).peekable();
    if components.peek().is_none() {
        return Err(CliError::fatal(format!(
            "unable to resolve config blob '{spec}': path is empty"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    while let Some(component) = components.next() {
        let Some(item) = tree
            .tree_items
            .iter()
            .find(|candidate| candidate.name == component)
        else {
            return Err(CliError::fatal(format!(
                "unable to resolve config blob '{spec}': path not found"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        };
        if components.peek().is_none() {
            if item.mode != TreeItemMode::Blob && item.mode != TreeItemMode::BlobExecutable {
                return Err(CliError::fatal(format!(
                    "unable to resolve config blob '{spec}': not a blob"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
            let blob: Blob = crate::command::load_object(&item.id).map_err(|error| {
                CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            return String::from_utf8(blob.data).map_err(|error| {
                CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            });
        }
        if item.mode != TreeItemMode::Tree {
            return Err(CliError::fatal(format!(
                "unable to resolve config blob '{spec}': path not found"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        tree = crate::command::load_object(&item.id).map_err(|error| {
            CliError::fatal(format!("unable to resolve config blob '{spec}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    }
    Err(CliError::fatal(format!(
        "unable to resolve config blob '{spec}': path not found"
    ))
    .with_stable_code(StableErrorCode::IoReadFailed))
}

async fn serve_config_file(
    path: &str,
    cmd: &ResolvedCommand,
    args: &ConfigArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if matches!(cmd, ResolvedCommand::Edit) {
        if path == "-" {
            return Err(CliError::command_usage("editing stdin is not supported")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        let editor = std::env::var("GIT_EDITOR")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("VISUAL").ok().filter(|v| !v.is_empty()))
            .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "vi".to_string());
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!("{} {}", editor, shell_quote(path)))
            .status()
            .map_err(|error| {
                CliError::fatal(format!("failed to launch editor '{editor}': {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        if !status.success() {
            return Err(
                CliError::fatal(format!("editor '{editor}' exited with status {status}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        return Ok(());
    }
    if let Some(mutation) = config_file_write_mutation(cmd)? {
        if path == "-" {
            return Err(CliError::fatal("writing to stdin is not supported")
                .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        return write_config_file(path, &mutation, args, output);
    }
    let blob_spec = path.strip_prefix("blob:");
    if blob_spec.is_none() && path != "-" && !Path::new(path).exists() {
        if matches!(cmd, ResolvedCommand::List { .. }) {
            return Err(CliError::fatal(format!(
                "unable to read config file '{}': No such file or directory",
                path
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        return Err(CliError::silent_exit(1));
    }
    let show_origin = args.show_origin;
    let show_scope = args.show_scope;
    let entries = if let Some(spec) = blob_spec {
        parse_git_config_text(&read_config_blob(spec).await?)
    } else if path == "-" {
        let mut text = String::new();
        use std::io::Read as _;
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to read config from standard input: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        parse_git_config_text(&text)
    } else {
        read_git_config_file(Path::new(path))?
    };
    let origin = if blob_spec.is_some() {
        path.to_string()
    } else if path == "-" {
        "standard input:".to_string()
    } else {
        format!("file:{}", quote_origin_path(Path::new(path)))
    };
    let prefix = if show_scope {
        "command".to_string()
    } else if show_origin {
        origin.clone()
    } else {
        String::new()
    };

    let (key, all, regexp, value_pattern, default, value_type, list, name_only, null) = match cmd {
        ResolvedCommand::Get {
            key,
            all,
            regexp,
            value_pattern,
            default,
            value_type,
            name_only,
            null,
            ..
        } => (
            key.as_str(),
            *all,
            *regexp,
            value_pattern.as_deref(),
            default.as_deref(),
            *value_type,
            false,
            *name_only,
            *null,
        ),
        ResolvedCommand::List {
            name_only, null, ..
        } => ("", false, false, None, None, None, true, *name_only, *null),
        _ => {
            return Err(CliError::command_usage(
                "--file supports read operations only (--get/--get-all/--get-regexp/--list)",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    };

    let value_re = value_pattern.map(compile_config_regexp).transpose()?;
    let mut matches: Vec<(String, String)> = if list {
        entries
    } else if regexp {
        let re = compile_config_regexp(key)?;
        entries
            .into_iter()
            .filter(|(k, _)| re.is_match(k))
            .collect()
    } else {
        let lower = key.to_ascii_lowercase();
        entries
            .into_iter()
            .filter(|(k, _)| k.to_ascii_lowercase() == lower)
            .collect()
    };
    if let Some(re) = &value_re {
        matches.retain(|(_, v)| re.is_match(v));
    }

    if matches.is_empty() {
        if let Some(d) = default {
            let d = apply_value_type(d.to_string(), value_type)?;
            if output.is_json() {
                return emit_json_data(
                    "config",
                    &serde_json::json!({
                        "action": if list { "list" } else { "get" },
                        "key": key,
                        "value": d,
                        "default_applied": true,
                    }),
                    output,
                );
            }
            if !output.quiet {
                println!("{d}");
            }
            return Ok(());
        }
        if list {
            return Ok(());
        }
        return Err(CliError::failure(format!("key '{key}' not found"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(1));
    }

    if output.is_json() {
        return emit_json_data(
            "config",
            &serde_json::json!({
                "action": if list { "list" } else if regexp { "get-regexp" } else { "get" },
                "file": path,
                "entries": matches.iter().map(|(k, v)| serde_json::json!({
                    "key": k,
                    "value": v,
                    "origin": origin,
                })).collect::<Vec<_>>(),
            }),
            output,
        );
    }
    if output.quiet {
        return Ok(());
    }
    if list {
        for (k, v) in &matches {
            if null {
                if name_only {
                    print!("{k}\0");
                } else if prefix.is_empty() {
                    print!("{k}\n{v}\0");
                } else {
                    print!("{prefix}\0{k}\n{v}\0");
                }
            } else if name_only {
                if prefix.is_empty() {
                    println!("{k}");
                } else {
                    println!("{prefix}\t{k}");
                }
            } else if prefix.is_empty() {
                println!("{k}={v}");
            } else {
                println!("{prefix}\t{k}={v}");
            }
        }
    } else if regexp {
        for (k, v) in &matches {
            if null {
                if name_only {
                    print!("{k}\0");
                } else if prefix.is_empty() {
                    print!("{k}\n{v}\0");
                } else {
                    print!("{prefix}\0{k}\n{v}\0");
                }
            } else if name_only {
                if prefix.is_empty() {
                    println!("{k}");
                } else {
                    println!("{prefix}\t{k}");
                }
            } else if prefix.is_empty() {
                println!("{k} {v}");
            } else {
                println!("{prefix}\t{k} {v}");
            }
        }
    } else {
        let value = if all {
            matches
                .iter()
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            matches.last().map(|(_, v)| v.clone()).unwrap_or_default()
        };
        if prefix.is_empty() {
            println!("{value}");
        } else {
            println!("{prefix}\t{value}");
        }
    }
    Ok(())
}

/// Minimal Git-config INI reader: `[section]`, `[section "sub"]`,
/// `[section.sub]`, `key = value`, `#`/`;` comments, and simple quoting.
fn read_git_config_file(path: &Path) -> CliResult<Vec<(String, String)>> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        CliError::fatal(format!(
            "failed to read config file '{}': {error}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    Ok(parse_git_config_text(&text))
}

fn parse_git_config_text(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut section = String::new();
    let mut logical_lines = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        let trimmed_end = raw.trim_end();
        if let Some(prefix) = trimmed_end.strip_suffix('\\') {
            pending.push_str(prefix);
            continue;
        }
        if pending.is_empty() {
            logical_lines.push(raw.to_string());
        } else {
            pending.push_str(raw.trim_start());
            logical_lines.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        logical_lines.push(pending);
    }
    for raw in logical_lines {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(inner) = rest.split(']').next() else {
                continue;
            };
            section = parse_ini_section(inner);
            continue;
        }
        if section.is_empty() {
            continue;
        }
        let (name, value) = match line.split_once('=') {
            Some((name, value)) => (name.trim(), value.trim()),
            None => (line, "true"),
        };
        if name.is_empty() {
            continue;
        }
        entries.push((
            format!("{}.{}", section, name.to_ascii_lowercase()),
            unquote_ini_value(value),
        ));
    }
    entries
}

fn parse_ini_section(inner: &str) -> String {
    let inner = inner.trim();
    if let Some((head, rest)) = inner.split_once(char::is_whitespace) {
        let sub = rest.trim().trim_matches('"');
        if !sub.is_empty() {
            return format!("{}.{}", head.trim().to_ascii_lowercase(), sub);
        }
        return head.trim().to_ascii_lowercase();
    }
    // `[section.sub]` keeps the subsection verbatim after the first dot.
    match inner.split_once('.') {
        Some((head, tail)) => format!("{}.{}", head.to_ascii_lowercase(), tail),
        None => inner.to_ascii_lowercase(),
    }
}

fn unquote_ini_value(value: &str) -> String {
    let value = value.trim();
    if let Some(stripped) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in stripped.chars() {
            if escaped {
                out.push(match ch {
                    'n' => '\n',
                    't' => '\t',
                    'b' => '\u{8}',
                    other => other,
                });
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return out;
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    let mut out = String::new();
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if (ch == '#' || ch == ';') && out.ends_with(' ') {
            break;
        } else {
            out.push(ch);
        }
    }
    out.trim_end().to_string()
}

/// `git config --show-origin`/`--show-scope` record prefix.
///
/// `origin` renders `file:<database path>` (Libra stores config in SQLite, and
/// the `upgrade.*` reserved entry already used this form); `scope` renders the
/// bare scope name. Both are omitted when neither flag is set.
fn quote_origin_path(path: &Path) -> String {
    let value = path.display().to_string();
    if !value
        .chars()
        .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '"' | '\\'))
    {
        return value;
    }
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn read_record_prefix_with_path(
    scope: ConfigScope,
    origin_path: Option<&Path>,
    show_origin: bool,
    show_scope: bool,
) -> String {
    if show_scope {
        let name = scope_name(scope);
        if show_origin && let Some(path) = origin_path {
            return format!("{name}\tfile:{}", quote_origin_path(path));
        }
        return name.to_string();
    }
    if show_origin && let Some(path) = origin_path {
        return format!("file:{}", quote_origin_path(path));
    }
    String::new()
}

fn read_record_prefix(scope: ConfigScope, show_origin: bool, show_scope: bool) -> String {
    let path = if show_origin {
        scope_origin_path(scope)
    } else {
        None
    };
    read_record_prefix_with_path(scope, path.as_deref(), show_origin, show_scope)
}

/// Database path backing `scope`, for `--show-origin` display only.
///
/// The local scope stores configuration in the repository database, which is
/// resolved from the working directory (and is absent outside a repository),
/// so this never panics and never influences store selection.
fn scope_origin_path(scope: ConfigScope) -> Option<PathBuf> {
    match scope {
        ConfigScope::Local => crate::utils::util::try_get_storage_path(None)
            .ok()
            .map(|storage| {
                #[cfg(feature = "storage-redb")]
                if matches!(
                    crate::storage::runtime::detect_repo_backend(&storage),
                    Ok(crate::storage::StorageBackendKind::Redb)
                ) && let Ok(path) = crate::storage::runtime::resolve_repo_git_redb_path(&storage)
                {
                    return path;
                }
                storage.join(crate::utils::util::DATABASE)
            }),
        other => {
            let path = other.get_config_path()?;
            if let Some(scope_dir) = path.parent()
                && let Ok(crate::storage::config_store::ConfigScopeAuthority::Manifest {
                    db_path,
                    ..
                }) = crate::storage::config_store::inspect_config_scope_authority(
                    scope_dir,
                    other.database_role(),
                )
            {
                return Some(db_path);
            }
            Some(path)
        }
    }
}

/// Compile a value-pattern / key-pattern operand with Git's POSIX-extended
/// regexp semantics (the `regex` crate is the closest available engine).
/// A value-pattern matcher: Git's regexp form, or `--fixed-value` byte equality.
enum ValueMatcher {
    Regex(regex::Regex),
    Negated(regex::Regex),
    Fixed(String),
}

impl ValueMatcher {
    fn matches(&self, value: &str) -> bool {
        match self {
            Self::Regex(re) => re.is_match(value),
            Self::Negated(re) => !re.is_match(value),
            Self::Fixed(expected) => expected == value,
        }
    }
}

fn compile_value_matcher(pattern: &str, fixed: bool) -> CliResult<ValueMatcher> {
    if fixed {
        Ok(ValueMatcher::Fixed(pattern.to_string()))
    } else if let Some(rest) = pattern.strip_prefix('!') {
        Ok(ValueMatcher::Negated(compile_config_regexp(rest)?))
    } else {
        Ok(ValueMatcher::Regex(compile_config_regexp(pattern)?))
    }
}

fn compile_config_regexp(pattern: &str) -> CliResult<regex::Regex> {
    regex::Regex::new(pattern).map_err(|error| {
        CliError::failure(format!("invalid pattern '{pattern}': {error}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(6)
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_list(
    name_only: bool,
    show_origin: bool,
    show_scope: bool,
    vault: bool,
    ssh_keys: bool,
    gpg_keys: bool,
    scope: ConfigScope,
    use_cascade: bool,
    null: bool,
    value_type: Option<ConfigValueType>,
    output: &OutputConfig,
) -> CliResult<()> {
    if !use_cascade
        && scope != ConfigScope::Local
        && let Some(path) = scope.get_config_path()
        && path.exists()
        && let Err(error) = std::fs::File::open(&path)
    {
        emit_warning(format!("unable to access '{}': {error}", path.display()));
        return Err(CliError::fatal(format!(
            "unable to read config file '{}': {error}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    // `-z` defines NUL records for standard config key/value output only. The
    // `--ssh-keys` / `--gpg-keys` / `--vault` views are Libra-only formatted
    // summaries with no `key\nvalue\0` mapping, so reject the combination rather
    // than silently ignore `-z`.
    if null && (ssh_keys || gpg_keys || vault) {
        return Err(CliError::command_usage(
            "-z/--null applies to standard config output only, not --ssh-keys/--gpg-keys/--vault",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if ssh_keys {
        let entries = list_ssh_key_entries(scope).await?;
        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "list-ssh-keys",
                    "keys": entries,
                    "count": entries.len(),
                }),
                output,
            )?;
        } else if !output.quiet {
            if entries.is_empty() {
                println!("No SSH keys configured.");
            } else {
                println!("SSH keys:");
                for entry in &entries {
                    println!("  {:<10} {}", entry.remote, entry.public_key);
                }
                println!();
                println!("{} keys configured", entries.len());
                println!();
                println!("Tip: use libra config generate-ssh-key --remote <name> to add more");
            }
        }
        return Ok(());
    }

    if gpg_keys {
        let entries = list_gpg_key_entries(scope).await?;
        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "list-gpg-keys",
                    "keys": entries,
                    "count": entries.len(),
                }),
                output,
            )?;
        } else if !output.quiet {
            if entries.is_empty() {
                println!("No GPG keys configured.");
            } else {
                println!("GPG keys:");
                for entry in &entries {
                    let signing_suffix = if entry.usage == "signing" && entry.signing_enabled {
                        "  (vault.signing = true)"
                    } else {
                        ""
                    };
                    println!(
                        "  {:<10} {} ({}){}",
                        entry.usage, entry.pubkey_config_key, entry.key_type, signing_suffix
                    );
                    if let Some(source) = &entry.source {
                        println!("    source:       {source}");
                    }
                    if let Some(fp) = &entry.fingerprint {
                        println!("    fingerprint:  {fp}");
                    }
                    if let Some(skid) = &entry.signing_key_id {
                        println!("    signing key:  {skid}");
                    }
                    if let Some(uid) = &entry.uid
                        && !uid.is_empty()
                    {
                        println!("    uid:          {uid}");
                    }
                    if let Some(imported_at) = &entry.imported_at {
                        println!("    imported_at:  {imported_at}");
                    }
                    if let Some(history) = entry.history_count {
                        println!("    history:      {history} archived key(s)");
                    }
                }
                println!();
                println!("{} keys configured", entries.len());
            }
        }
        return Ok(());
    }

    if vault {
        // List vault.env.* entries across scopes
        let mut entries = Vec::new();
        for s in ConfigScope::CASCADE_ORDER {
            if s != ConfigScope::Local {
                let Some(path) = s.get_config_path() else {
                    continue;
                };
                if !path.exists() {
                    continue;
                }
            }
            if let Ok(scope_entries) = ScopedConfig::get_by_prefix(s, "vault.env.").await {
                for e in scope_entries {
                    let plaintext_warning = if !e.encrypted && is_sensitive_key(&e.key) {
                        " [PLAINTEXT]"
                    } else {
                        ""
                    };
                    entries.push(ConfigListEntry {
                        key: e.key,
                        value: Some(if e.encrypted {
                            "<REDACTED>".to_string()
                        } else {
                            format!("{}{plaintext_warning}", e.value)
                        }),
                        scope: Some(scope_name(s).to_string()),
                        origin: Some(scope_name(s).to_string()),
                        encrypted: Some(e.encrypted),
                    });
                }
            }
        }

        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({
                    "action": "list-vault",
                    "entries": entries,
                    "encrypted_count": entries.len(),
                }),
                output,
            )?;
        } else if !output.quiet {
            if entries.is_empty() {
                println!("No vault environment variables configured.");
            } else {
                println!("Vault environment variables (cascade):");
                for e in &entries {
                    let origin = e.origin.as_deref().unwrap_or("?");
                    let val = e.value.as_deref().unwrap_or("");
                    println!("  {:<8} {} = {}  (encrypted)", origin, e.key, val);
                }
                println!("\n{} encrypted entries", entries.len());
                println!("\nNext steps:");
                println!("  - add:     libra config set vault.env.<ENV_VAR_NAME>");
                println!("  - remove:  libra config unset vault.env.<name>");
            }
        }
        return Ok(());
    }

    let scopes: &[ConfigScope] = if use_cascade {
        &ConfigScope::SYSTEM_TO_LOCAL_ORDER
    } else {
        std::slice::from_ref(&scope)
    };

    let mut entries = Vec::new();
    for &s in scopes {
        let mut global_not_found_path: Option<String> = None;
        let has_db = match s {
            ConfigScope::Local => !(use_cascade && try_get_storage_path(None).is_err()),
            ConfigScope::Global | ConfigScope::System | ConfigScope::Worktree => {
                if use_cascade {
                    s.get_config_path().is_some_and(|path| path.exists())
                } else {
                    true
                }
            }
        };

        if has_db {
            let scope_entries = match ScopedConfig::list_all(s).await {
                Ok(entries) => entries,
                Err(e) if use_cascade && should_skip_config_scope_read_error(s, &e) => Vec::new(),
                Err(_e) if use_cascade && s == ConfigScope::Local => Vec::new(),
                Err(e) if !use_cascade && e.starts_with("NOT_FOUND:") => {
                    let path = e.strip_prefix("NOT_FOUND:").unwrap_or(&e).to_string();
                    if s == ConfigScope::Global {
                        global_not_found_path = Some(path);
                        Vec::new()
                    } else {
                        return Err(CliError::fatal(format!(
                            "unable to read config file '{path}': No such file or directory"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
                Err(e) if !use_cascade && e.starts_with("UNREADABLE:") => {
                    let parts: Vec<&str> = e.splitn(3, ':').collect();
                    let path = parts.get(1).unwrap_or(&"");
                    let reason = parts.get(2).unwrap_or(&"Permission denied");
                    return Err(
                        CliError::fatal(format!("unable to access '{path}': {reason}"))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                    );
                }
                Err(e) => return Err(CliError::from_legacy_string(e)),
            };
            for e in scope_entries {
                // Reserved namespace: never render `upgrade.*` rows from
                // SQLite/Redb — the file-backed entries below are the only
                // source of truth (§A.3 "不得再从 SQLite 输出第二份").
                if is_upgrade_namespace_key(&e.key) {
                    continue;
                }
                // `--list --type=<t>` keeps only entries whose value parses
                // (`git config --list --type=color`). Encrypted values cannot
                // be canonicalized, so a typed listing omits them.
                let typed_value = match value_type {
                    Some(ty) => {
                        if e.encrypted {
                            continue;
                        }
                        match canonicalize_typed_value(&e.value, ty) {
                            Ok(v) => Some(v),
                            Err(_) => continue,
                        }
                    }
                    None => None,
                };
                let plaintext_warning = if !e.encrypted && is_sensitive_key(&e.key) {
                    " [PLAINTEXT]"
                } else {
                    ""
                };
                let origin = if show_scope {
                    Some(scope_name(s).to_string())
                } else if show_origin {
                    scope_origin_path(s).map(|path| format!("file:{}", path.display()))
                } else {
                    None
                };
                entries.push(ConfigListEntry {
                    key: e.key.clone(),
                    value: if name_only {
                        None
                    } else if let Some(v) = typed_value {
                        Some(v)
                    } else if e.encrypted {
                        Some("<REDACTED>".to_string())
                    } else {
                        Some(format!("{}{plaintext_warning}", e.value))
                    },
                    scope: Some(scope_name(s).to_string()),
                    origin,
                    encrypted: Some(e.encrypted),
                });
            }
        }

        // File-backed reserved entries (origin `file:{path}`, §A.3 / ADR-CH-04).
        // They belong to the global (per-user) scope, so an explicit
        // `--local`/`--system` list must not render them.
        // ADR-CF-04 item 4: 保留条目：文件承载的 `upgrade.*` 条目放在 global 作用域条目之后。
        if s == ConfigScope::Global && (use_cascade || scope == ConfigScope::Global) {
            let upgrade_entries = upgrade_list_entries(name_only, show_origin, show_scope)?;
            if upgrade_entries.is_empty()
                && let Some(path) = global_not_found_path
            {
                return Err(CliError::fatal(format!(
                    "unable to read config file '{path}': No such file or directory"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
            entries.extend(upgrade_entries);
        }
    }

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "list",
                "scope": if use_cascade { "all" } else { scope_name(scope) },
                "cascade": use_cascade,
                "entries": entries,
                "count": entries.len(),
            }),
            output,
        )?;
    } else if !output.quiet {
        for e in &entries {
            let prefix = match (&e.origin, show_scope || show_origin) {
                (Some(origin), true) => Some(origin.as_str()),
                _ => None,
            };
            match (&e.value, prefix) {
                // `git config -z`: origin\0key\nvalue\0 (origin omitted when
                // not requested; value omitted with --name-only).
                (Some(val), Some(prefix)) if null => {
                    print!("{prefix}\0{}\n{val}\0", e.key)
                }
                (None, Some(prefix)) if null => print!("{prefix}\0{}\0", e.key),
                (Some(val), None) if null => print!("{}\n{val}\0", e.key),
                (None, None) if null => print!("{}\0", e.key),
                // `--show-origin`/`--show-scope`: prefix<TAB>key=value.
                (Some(val), Some(prefix)) => println!("{prefix}\t{}={val}", e.key),
                (None, Some(prefix)) => println!("{prefix}\t{}", e.key),
                (Some(val), None) => println!("{}={val}", e.key),
                (None, None) => println!("{}", e.key),
            }
        }
    }
    Ok(())
}

async fn list_ssh_key_entries(scope: ConfigScope) -> CliResult<Vec<ConfigSshKeyEntry>> {
    let mut entries = ScopedConfig::get_by_prefix(scope, "vault.ssh.")
        .await
        .map_err(CliError::from_legacy_string)?
        .into_iter()
        .filter_map(|entry| {
            let remote = entry
                .key
                .strip_prefix("vault.ssh.")?
                .strip_suffix(".pubkey")?;
            let mut parts = entry.value.split_whitespace();
            let key_type = parts.next().unwrap_or("ssh").to_string();
            let _material = parts.next()?;
            let key_id = parts.collect::<Vec<_>>().join(" ");
            Some(ConfigSshKeyEntry {
                remote: remote.to_string(),
                key_type,
                public_key: entry.value,
                key_id: (!key_id.is_empty()).then_some(key_id),
            })
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.remote.cmp(&right.remote));
    Ok(entries)
}

async fn list_gpg_key_entries(scope: ConfigScope) -> CliResult<Vec<ConfigGpgKeyEntry>> {
    reject_non_local_scope(scope, "list --gpg-keys")?;

    async fn get_meta_value(scope: ConfigScope, key: &str) -> Option<String> {
        ScopedConfig::get(scope, key)
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
    }

    let mut entries = ScopedConfig::list_all(scope)
        .await
        .map_err(CliError::from_legacy_string)?
        .into_iter()
        .filter_map(|entry| {
            let usage = match entry.key.as_str() {
                "vault.gpg.pubkey" | "vault.gpg_pubkey" => "signing".to_string(),
                key if key.starts_with("vault.gpg.") && key.ends_with(".pubkey") => key
                    .strip_prefix("vault.gpg.")?
                    .strip_suffix(".pubkey")?
                    .to_string(),
                _ => return None,
            };
            Some((usage, entry.key, entry.value))
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);

    let signing_enabled = ScopedConfig::get(scope, "vault.signing")
        .await
        .map_err(CliError::from_legacy_string)?
        .map(|entry| entry.value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    // Imported-key metadata (ADR-VG-02 keyspace). These are attacker-visible
    // metadata only — no secret material.
    let source = get_meta_value(scope, "vault.gpg.source").await;
    let fingerprint = get_meta_value(scope, "vault.gpg.fingerprint").await;
    let signing_key_id = get_meta_value(scope, "vault.gpg.signing_key_id").await;
    let uid = get_meta_value(scope, "vault.gpg.uid").await;
    let imported_at = get_meta_value(scope, "vault.gpg.imported_at").await;
    let history_count = ScopedConfig::get_by_prefix(scope, "vault.gpg.history.")
        .await
        .map_err(CliError::from_legacy_string)?
        .len();

    let describe_key_type = |pubkey_armor: &str| {
        describe_public_key(pubkey_armor).unwrap_or_else(|_| "PGP".to_string())
    };

    Ok(entries
        .into_iter()
        .map(
            |(usage, pubkey_config_key, pubkey_armor)| ConfigGpgKeyEntry {
                signing_enabled: usage == "signing" && signing_enabled,
                key_type: describe_key_type(&pubkey_armor),
                usage,
                pubkey_config_key,
                source: if source.as_deref().is_some() {
                    source.clone()
                } else {
                    None
                },
                fingerprint: fingerprint.clone(),
                signing_key_id: signing_key_id.clone(),
                uid: uid.clone(),
                imported_at: imported_at.clone(),
                history_count: (history_count > 0).then_some(history_count),
            },
        )
        .collect())
}

async fn handle_unset(
    key: &str,
    all: bool,
    value_pattern: Option<&str>,
    fixed_value: bool,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    refuse_local_core_objectformat_key(
        scope,
        key,
        if all {
            "config --unset-all"
        } else {
            "config --unset"
        },
    )?;
    let count = if let Some(pattern) = value_pattern {
        // Git `--unset <key> <value-pattern>`: remove only the matching values.
        let matcher = compile_value_matcher(pattern, fixed_value)?;
        if !all {
            // A single unset must be unambiguous: more than one matching value
            // is refused before any mutation (Git exits 5).
            let existing = ScopedConfig::get_all(scope, key)
                .await
                .map_err(CliError::from_legacy_string)?;
            let matches = existing
                .iter()
                .filter(|entry| matcher.matches(&entry.value))
                .count();
            if matches > 1 {
                return Err(CliError::failure(format!("{key} has multiple values"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(5));
            }
        }
        ScopedConfig::unset_matching(scope, key, |value| matcher.matches(value))
            .await
            .map_err(CliError::from_legacy_string)?
    } else if all {
        ScopedConfig::unset_all(scope, key)
            .await
            .map_err(CliError::from_legacy_string)?
    } else {
        ScopedConfig::unset(scope, key).await.map_err(|e| {
            let err = CliError::from_legacy_string(&e);
            if e.contains("values exist") {
                err.with_exit_code(5)
            } else {
                err
            }
        })?
    };

    // Git reports "no such key" (exit 5) when a value-pattern matches nothing
    // and when a plain unset finds no entry; Libra keeps its existing lenient
    // unset for the plain form but must not claim a patterned removal happened.
    if count == 0 {
        if let Some(pattern) = value_pattern {
            return Err(
                CliError::failure(format!("no value of '{key}' matches '{pattern}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(5),
            );
        }
        return Err(CliError::failure(format!("no such key: {key}"))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(5));
    }

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": if all { "unset-all" } else { "unset" },
                "scope": scope_name(scope),
                "key": key,
                "removed_count": count,
            }),
            output,
        )?;
    } else if !output.quiet {
        if all && count > 1 {
            println!(
                "Unset {}: {} (removed {} values)",
                scope_name(scope),
                key,
                count
            );
        } else {
            println!("Unset {}: {}", scope_name(scope), key);
        }
    }
    Ok(())
}

/// Map a transactional write failure to a user-facing error (exit 128).
fn config_write_cli_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
}

/// Whether `key` belongs to git section `section`, using Git's section /
/// subsection identity rather than a raw prefix. A fully-qualified key splits
/// as `section.[subsection.]name` (section = before the FIRST dot, name = after
/// the LAST dot, subsection = anything between). `<section>` is likewise
/// `section` (bare) or `section.subsection`. So `--remove-section branch`
/// matches `branch.autosetup` but NOT `branch.feature.remote` (that key is in
/// subsection `feature`, addressed as `branch.feature`) — matching Git, and
/// avoiding deleting unrelated subsections.
fn key_in_section(key: &str, section: &str) -> bool {
    let Some((key_sec, key_rest)) = key.split_once('.') else {
        return false;
    };
    let (target_sec, target_sub) = match section.split_once('.') {
        Some((s, sub)) => (s, Some(sub)),
        None => (section, None),
    };
    if key_sec != target_sec {
        return false;
    }
    match key_rest.rsplit_once('.') {
        // key = section.subsection.name → belongs only if the subsection matches.
        Some((key_sub, _name)) => target_sub == Some(key_sub),
        // key = section.name (no subsection) → belongs only to the bare section.
        None => target_sub.is_none(),
    }
}

/// Distinct keys belonging to `section`, read transactionally. Candidates are
/// narrowed by the `<section>.` SQL prefix, then filtered to exact members with
/// [`key_in_section`].
async fn section_member_keys<C: sea_orm::ConnectionTrait>(
    txn: &C,
    section: &str,
) -> CliResult<Vec<String>> {
    let prefix = format!("{section}.");
    let entries = ConfigKv::get_by_prefix_with_conn(txn, &prefix)
        .await
        .map_err(|e| config_read_cli_error(format!("failed to read config: {e}")))?;
    let mut keys: Vec<String> = entries
        .into_iter()
        .filter(|e| key_in_section(&e.key, section))
        .map(|e| e.key)
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// `--remove-section <name>`: delete every key in section `<name>` (Git
/// section semantics — see [`key_in_section`]) in one transaction. A section
/// with no keys is "No such section" (exit 128), matching
/// `git config --remove-section`.
async fn handle_remove_section(
    name: &str,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    if scope == ConfigScope::Local && is_exact_core_section(name) {
        return Err(core_objectformat_mutation_error("config --remove-section"));
    }
    let removed = match ScopedConfig::resolve_write_backend(scope)
        .await
        .map_err(|e| config_write_cli_error(format!("failed to start config transaction: {e}")))?
    {
        ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
            let prefix = format!("{name}.");
            let entries = store
                .get_by_prefix(&prefix)
                .await
                .map_err(|e| config_read_cli_error(format!("failed to read config: {e}")))?;
            let mut keys: Vec<String> = entries
                .into_iter()
                .filter(|e| key_in_section(&e.key, name))
                .map(|e| e.key)
                .collect();
            keys.sort();
            keys.dedup();
            if keys.is_empty() {
                return Err(CliError::from_legacy_string(format!(
                    "error: No such section: {name}"
                ))
                .with_exit_code(128));
            }
            let mut removed = 0usize;
            for key in &keys {
                removed += store.unset_all(key).await.map_err(|e| {
                    config_write_cli_error(format!("failed to remove '{key}': {e}"))
                })?;
            }
            removed
        }
        ScopedConfigBackend::Sqlite(None) => {
            // Lock before reading; the compatibility marker rolls back with deletes.
            let txn = ScopedConfig::begin_mutation(scope).await.map_err(|e| {
                config_write_cli_error(format!("failed to start config transaction: {e}"))
            })?;

            let keys = section_member_keys(&txn, name).await?;
            if keys.is_empty() {
                return Err(CliError::from_legacy_string(format!(
                    "error: No such section: {name}"
                ))
                .with_exit_code(128));
            }

            let mut removed = 0usize;
            for key in &keys {
                removed += ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|e| {
                        config_write_cli_error(format!("failed to remove '{key}': {e}"))
                    })?;
            }
            txn.commit().await.map_err(|e| {
                config_write_cli_error(format!("failed to commit config transaction: {e}"))
            })?;
            removed
        }
    };

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "remove-section",
                "scope": scope_name(scope),
                "section": name,
                "removed_count": removed,
            }),
            output,
        )?;
    } else if !output.quiet {
        println!("Removed section {}: {name}", scope_name(scope));
    }
    Ok(())
}

/// `--rename-section <old> <new>`: move every key in section `<old>` to the
/// matching key in section `<new>` (value and encryption flag preserved) in one
/// transaction. A missing source is "No such section" (exit 128). Renaming onto
/// the same name, or onto a destination section that already has keys, is
/// rejected — the latter avoids ambiguous merges and encrypted/plaintext
/// flag inheritance, so every destination write lands on a fresh key.
async fn handle_rename_section(
    old: &str,
    new: &str,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    if scope == ConfigScope::Local && (is_exact_core_section(old) || is_exact_core_section(new)) {
        return Err(core_objectformat_mutation_error("config --rename-section"));
    }
    if old == new {
        return Err(CliError::from_legacy_string(format!(
            "error: source and destination sections are identical: {old}"
        ))
        .with_exit_code(2));
    }

    let old_keys: Vec<String> = match ScopedConfig::resolve_write_backend(scope)
        .await
        .map_err(|e| config_write_cli_error(format!("failed to start config transaction: {e}")))?
    {
        ScopedConfigBackend::Redb(store) | ScopedConfigBackend::Sqlite(Some(store)) => {
            let old_prefix = format!("{old}.");
            let source: Vec<ConfigKvEntry> = store
                .get_by_prefix(&old_prefix)
                .await
                .map_err(|e| config_read_cli_error(format!("failed to read config: {e}")))?
                .into_iter()
                .map(config_kv_entry_from_storage)
                .filter(|e| key_in_section(&e.key, old))
                .collect();
            if source.is_empty() {
                return Err(
                    CliError::from_legacy_string(format!("error: No such section: {old}"))
                        .with_exit_code(128),
                );
            }
            let new_prefix = format!("{new}.");
            let dest_exists = store
                .get_by_prefix(&new_prefix)
                .await
                .map_err(|e| config_read_cli_error(format!("failed to read config: {e}")))?
                .into_iter()
                .any(|e| key_in_section(&e.key, new));
            if dest_exists {
                return Err(CliError::from_legacy_string(format!(
                    "error: destination section already exists: {new}"
                ))
                .with_exit_code(128));
            }
            if scope == ConfigScope::System {
                for e in &source {
                    let name = e.key.strip_prefix(&old_prefix).unwrap_or(&e.key);
                    let new_key = format!("{new}.{name}");
                    if e.encrypted
                        || new_key.to_ascii_lowercase().starts_with("vault.")
                        || is_sensitive_key(&new_key)
                    {
                        return Err(CliError::command_usage(
                            "vault-encrypted secrets are not supported in --system scope",
                        )
                        .with_hint(
                            "rename into a vault/secret namespace is rejected in --system; use --global or --local",
                        ));
                    }
                }
            }
            for e in &source {
                let name = e.key.strip_prefix(&old_prefix).unwrap_or(&e.key);
                let new_key = format!("{new}.{name}");
                store
                    .add(&new_key, &e.value, e.encrypted)
                    .await
                    .map_err(|err| {
                        config_write_cli_error(format!("failed to write '{new_key}': {err}"))
                    })?;
            }
            let mut old_keys: Vec<String> = source.iter().map(|e| e.key.clone()).collect();
            old_keys.sort();
            old_keys.dedup();
            for key in &old_keys {
                store.unset_all(key).await.map_err(|err| {
                    config_write_cli_error(format!("failed to remove '{key}': {err}"))
                })?;
            }
            old_keys
        }
        ScopedConfigBackend::Sqlite(None) => {
            let txn = ScopedConfig::begin_mutation(scope).await.map_err(|e| {
                config_write_cli_error(format!("failed to start config transaction: {e}"))
            })?;

            // Read source members transactionally (exact section semantics). Use the
            // full entries (value + encrypted) in insertion order for the re-add.
            let old_prefix = format!("{old}.");
            let source: Vec<ConfigKvEntry> = ConfigKv::get_by_prefix_with_conn(&txn, &old_prefix)
                .await
                .map_err(|e| config_read_cli_error(format!("failed to read config: {e}")))?
                .into_iter()
                .filter(|e| key_in_section(&e.key, old))
                .collect();
            if source.is_empty() {
                return Err(
                    CliError::from_legacy_string(format!("error: No such section: {old}"))
                        .with_exit_code(128),
                );
            }

            // Refuse to write into a destination section that already exists, so every
            // re-added key is fresh (preserving the source's exact value + encrypted
            // flag, and avoiding silent multi-value merges).
            if !section_member_keys(&txn, new).await?.is_empty() {
                return Err(CliError::from_legacy_string(format!(
                    "error: destination section already exists: {new}"
                ))
                .with_exit_code(128));
            }

            // System scope holds no vault: refuse a rename that would either carry an
            // encrypted source row into it or land a key under a vault/secret namespace
            // (which direct `set --system` also rejects).
            if scope == ConfigScope::System {
                for e in &source {
                    let name = e.key.strip_prefix(&old_prefix).unwrap_or(&e.key);
                    let new_key = format!("{new}.{name}");
                    if e.encrypted
                        || new_key.to_ascii_lowercase().starts_with("vault.")
                        || is_sensitive_key(&new_key)
                    {
                        return Err(CliError::command_usage(
                            "vault-encrypted secrets are not supported in --system scope",
                        )
                        .with_hint(
                            "rename into a vault/secret namespace is rejected in --system; use --global or --local",
                        ));
                    }
                }
            }

            for e in &source {
                // Exact members all begin with `{old}.`; the remainder is the key name
                // under the section (which itself may contain dots for nested names).
                let name = e.key.strip_prefix(&old_prefix).unwrap_or(&e.key);
                let new_key = format!("{new}.{name}");
                ConfigKv::add_with_conn(&txn, &new_key, &e.value, e.encrypted)
                    .await
                    .map_err(|err| {
                        config_write_cli_error(format!("failed to write '{new_key}': {err}"))
                    })?;
            }
            let mut old_keys: Vec<String> = source.iter().map(|e| e.key.clone()).collect();
            old_keys.sort();
            old_keys.dedup();
            for key in &old_keys {
                ConfigKv::unset_all_with_conn(&txn, key)
                    .await
                    .map_err(|err| {
                        config_write_cli_error(format!("failed to remove '{key}': {err}"))
                    })?;
            }
            txn.commit().await.map_err(|e| {
                config_write_cli_error(format!("failed to commit config transaction: {e}"))
            })?;
            old_keys
        }
    };

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "rename-section",
                "scope": scope_name(scope),
                "old": old,
                "new": new,
                "moved_count": old_keys.len(),
            }),
            output,
        )?;
    } else if !output.quiet {
        println!("Renamed section {}: {old} -> {new}", scope_name(scope));
    }
    Ok(())
}

async fn handle_import(scope: ConfigScope, output: &OutputConfig) -> CliResult<()> {
    // Import auto-encrypts sensitive keys (`is_sensitive_key`), but the system
    // scope does not support the vault, so importing into it could silently
    // store a plaintext value flagged as encrypted. Reject it up front for the
    // same reason `--encrypt`/`vault.*` writes are rejected in this scope.
    if scope == ConfigScope::System {
        return Err(CliError::command_usage(
            "config import is not supported in --system scope",
        )
        .with_hint(
            "import would encrypt sensitive keys, which the system scope does not support; import into --global or --local",
        ));
    }

    let summary = import_git_config(scope).await.map_err(|e| {
        if e.contains("core.objectformat cannot be changed") {
            core_objectformat_mutation_error("config import")
        } else if let Some(err) = map_scoped_set_guard_error(&e, scope_name(scope), None) {
            // The shared writer guard refused to replace an existing encrypted
            // ordinary value with plaintext (or could not roll that refusal
            // back); surface the same stable code, the affected key and the
            // recovery hint as `config set` instead of the raw guard message.
            err
        } else {
            CliError::from_legacy_string(e)
        }
    })?;

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "import",
                "source": format!("git-{}", summary.scope),
                "target_scope": summary.scope,
                "imported": summary.imported,
                "skipped_duplicates": summary.skipped_duplicates,
                "auto_encrypted": summary.auto_encrypted,
                "collapsed_multivalue_warnings": summary.collapsed_multivalue_warnings,
                "ignored_invalid": summary.ignored_invalid,
                "ignored_reserved": summary.ignored_reserved,
            }),
            output,
        )?;
    } else if !output.quiet {
        print_import_summary(&summary);
    }
    Ok(())
}

/// Render, edit, validate, and apply a scope's config through `$GIT_EDITOR`
/// (falling back to `core.editor`, `$VISUAL`, `$EDITOR`, then `vi`).
async fn handle_edit(scope: ConfigScope, _output: &OutputConfig) -> CliResult<()> {
    use std::{io::Write as _, process::Command};

    let entries = match ScopedConfig::list_all(scope).await {
        Ok(entries) => entries,
        // Git treats an absent global config file as empty for `--edit`.
        Err(error) if error.contains("NOT_FOUND") || error.contains("No such file") => Vec::new(),
        Err(error) => return Err(CliError::from_legacy_string(error)),
    };
    let entries: Vec<ConfigKvEntry> = entries
        .into_iter()
        .filter(|entry| !is_upgrade_namespace_key(&entry.key))
        .collect();
    let original_text = render_edit_text(&entries);

    let mut temp = tempfile::Builder::new()
        .prefix("libra-config-edit-")
        .suffix(".cfg")
        .tempfile()
        .map_err(|error| {
            CliError::fatal(format!("failed to create temporary config file: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to set temporary config file permissions: {error}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
    }
    temp.write_all(original_text.as_bytes()).map_err(|error| {
        CliError::fatal(format!("failed to write temporary config file: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    temp.flush().map_err(|error| {
        CliError::fatal(format!("failed to write temporary config file: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let path = temp.path().to_path_buf();
    let editor = ScopedConfig::get(scope, "core.editor")
        .await
        .ok()
        .flatten()
        .map(|entry| entry.value)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("GIT_EDITOR").ok().filter(|v| !v.is_empty()))
        .or_else(|| std::env::var("VISUAL").ok().filter(|v| !v.is_empty()))
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "vi".to_string());
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "{} {}",
            editor,
            shell_quote(&path.to_string_lossy())
        ))
        .status()
        .map_err(|error| {
            CliError::fatal(format!("failed to launch editor '{editor}': {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    if !status.success() {
        return Err(
            CliError::fatal(format!("editor '{editor}' exited with status {status}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        );
    }

    let edited = std::fs::read_to_string(&path).map_err(|error| {
        CliError::fatal(format!("failed to read edited config: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let parsed = match parse_strict_git_config_text(&edited).and_then(|parsed| {
        if let Some((key, _)) = parsed.iter().find(|(key, _)| is_upgrade_namespace_key(key)) {
            return Err(format!(
                "upgrade.* entries are reserved and cannot be edited: {key}"
            ));
        }
        Ok(parsed)
    }) {
        Ok(parsed) => parsed,
        Err(error) => {
            // Keep the temp file so the user's edits are not lost.
            let (_file, kept_path) = temp.keep().map_err(|keep_error| {
                CliError::fatal(format!(
                    "failed to preserve temporary config file: {}",
                    keep_error.error
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            return Err(CliError::failure(format!(
                "failed to parse edited config: {error}; edits kept at {}",
                kept_path.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(1));
        }
    };

    apply_edited_config(scope, &entries, &parsed).await?;
    drop(temp);
    Ok(())
}

fn render_edit_text(entries: &[ConfigKvEntry]) -> String {
    use crate::internal::config_file::write::quote_value;
    let mut out = String::new();
    let mut current_section: Option<String> = None;
    for entry in entries {
        let (section, variable) = match entry.key.rsplit_once('.') {
            Some((section, variable)) => (section, variable),
            None => (entry.key.as_str(), entry.key.as_str()),
        };
        if current_section.as_deref() != Some(section) {
            if !out.is_empty() {
                out.push('\n');
            }
            match section.split_once('.') {
                Some((head, sub)) => out.push_str(&format!("[{head} \"{sub}\"]\n")),
                None => out.push_str(&format!("[{section}]\n")),
            }
            current_section = Some(section.to_string());
        }
        if entry.encrypted {
            out.push_str(&format!("\t# {variable} = <REDACTED> (read-only)\n"));
        } else {
            out.push_str(&format!("\t{variable} = {}\n", quote_value(&entry.value)));
        }
    }
    out
}

fn parse_strict_git_config_text(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut entries = Vec::new();
    let mut section = String::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(inner) = rest.split_once(']').map(|(inner, _)| inner) else {
                return Err(format!("line {}: unterminated section header", index + 1));
            };
            if inner.trim().is_empty() {
                return Err(format!("line {}: empty section header", index + 1));
            }
            section = parse_ini_section(inner);
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(format!("line {}: expected 'key = value'", index + 1));
        };
        if section.is_empty() {
            return Err(format!(
                "line {}: key outside a section: {}",
                index + 1,
                name.trim()
            ));
        }
        if name.trim().is_empty() {
            return Err(format!("line {}: empty key", index + 1));
        }
        entries.push((
            format!("{}.{}", section, name.trim().to_ascii_lowercase()),
            unquote_ini_value(value.trim()),
        ));
    }
    Ok(entries)
}

async fn apply_edited_config(
    scope: ConfigScope,
    original: &[ConfigKvEntry],
    edited: &[(String, String)],
) -> CliResult<()> {
    use std::collections::BTreeMap;

    let mut old_values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut old_encrypted: BTreeMap<String, bool> = BTreeMap::new();
    for entry in original {
        old_values
            .entry(entry.key.clone())
            .or_default()
            .push(entry.value.clone());
        old_encrypted.insert(entry.key.clone(), entry.encrypted);
    }
    let mut new_values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, value) in edited {
        new_values
            .entry(key.clone())
            .or_default()
            .push(value.clone());
    }
    for key in old_values.keys() {
        if old_encrypted.get(key) == Some(&true) {
            continue;
        }
        if !new_values.contains_key(key) {
            ScopedConfig::unset_all(scope, key)
                .await
                .map_err(CliError::from_legacy_string)?;
        }
    }
    for (key, values) in new_values {
        if old_values.get(&key) == Some(&values) {
            continue;
        }
        if old_encrypted.get(&key) == Some(&true) {
            return Err(CliError::command_usage(format!(
                "encrypted config entry '{key}' is read-only in config edit"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        ScopedConfig::unset_all(scope, &key)
            .await
            .map_err(CliError::from_legacy_string)?;
        for value in values {
            ScopedConfig::add(scope, &key, &value, false)
                .await
                .map_err(CliError::from_legacy_string)?;
        }
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn handle_path(scope: ConfigScope, output: &OutputConfig) -> CliResult<()> {
    let path = match scope {
        ConfigScope::Local => {
            let storage = try_get_storage_path(None).map_err(|_| {
                CliError::from_legacy_string(
                    "error: not a libra repository (or any parent up to /)\n\nhint: use --global to read/write user-level config without a repository\nhint: use libra init to create a repository here",
                )
            })?;
            match crate::storage::runtime::detect_repo_backend(&storage) {
                Ok(crate::storage::StorageBackendKind::Redb) => {
                    #[cfg(feature = "storage-redb")]
                    {
                        crate::storage::runtime::resolve_repo_git_redb_path(&storage)
                            .unwrap_or_else(|_| storage.join(DATABASE))
                    }
                    #[cfg(not(feature = "storage-redb"))]
                    {
                        storage.join(DATABASE)
                    }
                }
                Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => storage.join(DATABASE),
            }
        }
        ConfigScope::Global | ConfigScope::System | ConfigScope::Worktree => {
            let configured = scope.get_config_path().ok_or_else(|| {
                CliError::from_legacy_string(format!(
                    "error: could not determine {} config path",
                    scope_name(scope)
                ))
            })?;
            if let Some(scope_dir) = configured.parent()
                && let Ok(crate::storage::config_store::ConfigScopeAuthority::Manifest {
                    db_path,
                    ..
                }) = crate::storage::config_store::inspect_config_scope_authority(
                    scope_dir,
                    scope.database_role(),
                )
            {
                db_path
            } else {
                configured
            }
        }
    };

    let exists = path.exists();
    let resolution = if scope == ConfigScope::Global {
        crate::internal::config::global_config_resolution()
    } else {
        None
    };

    if output.is_json() {
        let mut data = serde_json::json!({
            "action": "path",
            "scope": scope_name(scope),
            "path": path.to_string_lossy(),
            "exists": exists,
        });
        if let Some(resolution) = resolution.as_ref() {
            data["source"] = serde_json::json!(resolution.source.as_str());
            data["legacy_path"] = match resolution.legacy_path.as_ref() {
                Some(legacy) => serde_json::json!(legacy.to_string_lossy()),
                None => serde_json::Value::Null,
            };
            data["legacy_exists"] = serde_json::json!(resolution.legacy_exists);
            data["migration_pending"] = serde_json::json!(resolution.migration_pending);
        }
        emit_json_data("config", &data, output)?;
    } else if !output.quiet {
        println!("{}", path.display());
        if let Some(resolution) = resolution.as_ref()
            && let Some(notice) = crate::internal::config::legacy_global_config_notice(resolution)
        {
            eprintln!("warning: {notice}");
        }
    }
    Ok(())
}

async fn handle_generate_ssh_key(
    remote: &str,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    reject_global_key_generation(scope, "generate-ssh-key")?;

    // Validate remote name. config.md "generate-ssh-key" spec classifies
    // this as a CLI usage error (`error: invalid remote name '<name>': only
    // [a-zA-Z0-9_-] allowed`), so we must surface it via
    // `CliError::command_usage` (which maps to the `Cli` category → exit
    // 129 in coarse mode, 2 in fine mode) rather than the generic
    // `from_legacy_string` path that collapses to `Failure` / exit 128.
    if !remote
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        || remote.is_empty()
        || remote.len() > 64
    {
        return Err(CliError::command_usage(format!(
            "invalid remote name '{remote}': only [a-zA-Z0-9_-] allowed, 1-64 chars"
        )));
    }

    // Verify remote exists. Missing remote is a Fatal failure (the user's
    // input is well-formed but the resource does not exist at execution
    // time), classified under the Repo category — exit 128 in coarse mode
    // matches the pre-existing behaviour from the legacy `from_legacy_string`
    // routing this branch used to follow.
    let remote_exists = ConfigKv::remote_config(remote)
        .await
        .map_err(|e| CliError::from_legacy_string(e.to_string()))?;
    if remote_exists.is_none() {
        return Err(CliError::failure(format!(
            "remote '{remote}' not found, add it first with libra remote add"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid));
    }

    // Get vault root dir and unseal key
    let storage = try_get_storage_path(None)
        .map_err(|_| CliError::from_legacy_string("error: not a libra repository"))?;

    let unseal_key = match load_unseal_key_for_scope("local").await {
        Some(key) => key,
        None => {
            let key = lazy_init_vault_for_scope("local").await.map_err(|e| {
                CliError::from_legacy_string(format!(
                    "error: failed to initialize vault for local scope: {e}"
                ))
            })?;
            if !output.quiet {
                println!("Initialized vault for local scope");
            }
            key
        }
    };

    // Get user name for key ID
    let user_name = ConfigKv::get("user.name")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .unwrap_or_else(|| "Libra User".to_string());

    // Generate key pair via vault (returns both pub and priv)
    let (public_key, private_key) = generate_ssh_key_pair(&storage, &unseal_key, &user_name)
        .await
        .map_err(|e| {
            CliError::from_legacy_string(format!("error: SSH key generation failed: {e}"))
        })?;

    // Store public key plaintext in config_kv
    let pubkey_key = format!("vault.ssh.{remote}.pubkey");
    let _ = ConfigKv::set(&pubkey_key, &public_key, false).await;

    // Store private key encrypted in config_kv (vault-backed, no persistent file)
    let privkey_key = format!("vault.ssh.{remote}.privkey");
    let encrypted_privkey = encrypt_token(&unseal_key, private_key.as_bytes()).map_err(|e| {
        CliError::from_legacy_string(format!("error: failed to encrypt SSH private key: {e}"))
    })?;
    let _ = ConfigKv::set(&privkey_key, &hex::encode(encrypted_privkey), true).await;

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "generate-ssh-key",
                "remote": remote,
                "type": "RSA",
                "bits": 3072,
                "public_key": public_key,
                "pubkey_config_key": pubkey_key,
                "privkey_config_key": privkey_key,
                "storage": "vault-encrypted",
            }),
            output,
        )?;
    } else if !output.quiet {
        println!("Generated SSH key for remote '{remote}':");
        println!("  Type:       RSA 3072");
        println!("  Public key: {public_key}");
        println!();
        println!("Stored:");
        println!("  public key:  {pubkey_key} (in config)");
        println!("  private key: {privkey_key} (vault-encrypted, temp file on use)");
        println!();
        println!("Next steps:");
        println!("  - add to GitHub:  copy the public key above to your GitHub SSH settings");
        println!("  - push:           libra push {remote} main");
    }
    Ok(())
}

async fn handle_generate_gpg_key(
    name: Option<&str>,
    email: Option<&str>,
    usage: Option<&str>,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    reject_global_key_generation(scope, "generate-gpg-key")?;

    let usage = match usage.unwrap_or("signing") {
        "signing" => "signing",
        "encrypt" => "encrypt",
        other => {
            return Err(CliError::from_legacy_string(format!(
                "error: invalid value '{other}' for '--usage <KIND>' (expected 'signing' or 'encrypt')"
            )));
        }
    };
    let is_signing = usage == "signing";

    let storage = try_get_storage_path(None)
        .map_err(|_| CliError::from_legacy_string("error: not a libra repository"))?;

    let unseal_key = match load_unseal_key_for_scope("local").await {
        Some(key) => key,
        None => {
            let key = lazy_init_vault_for_scope("local").await.map_err(|e| {
                CliError::from_legacy_string(format!(
                    "error: failed to initialize vault for local scope: {e}"
                ))
            })?;
            if !output.quiet {
                println!("Initialized vault for local scope");
            }
            key
        }
    };

    let user_name = name
        .map(String::from)
        .unwrap_or_else(|| "Libra User".to_string());

    let user_email = email
        .map(String::from)
        .unwrap_or_else(|| "user@libra.local".to_string());

    let (public_key, _key_name) = generate_pgp_key(&storage, &unseal_key, &user_name, &user_email)
        .await
        .map_err(|e| {
            CliError::from_legacy_string(format!("error: GPG key generation failed: {e}"))
        })?;

    // generate_pgp_key already persisted vault.gpg.generated_key_name,
    // vault.gpg.pubkey and vault.gpg.source for the signing key. The encrypt
    // usage keeps a separate namespace slot.
    let pubkey_config_key = if is_signing {
        "vault.gpg.pubkey".to_string()
    } else {
        format!("vault.gpg.{usage}.pubkey")
    };
    if !is_signing {
        ConfigKv::set(&pubkey_config_key, &public_key, false)
            .await
            .map_err(|e| {
                config_write_cli_error(format!("failed to persist GPG public key: {e}"))
            })?;
    }

    // Enable commit signing (signing usage only). No `let _ =` swallowing.
    if is_signing {
        ConfigKv::set("vault.signing", "true", false)
            .await
            .map_err(|e| config_write_cli_error(format!("failed to enable commit signing: {e}")))?;
    }

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": "generate-gpg-key",
                "usage": usage,
                "type": "PGP",
                "bits": 2048,
                "user": format!("{user_name} <{user_email}>"),
                "pubkey_config_key": pubkey_config_key,
                "signing_enabled": is_signing,
            }),
            output,
        )?;
    } else if !output.quiet {
        if is_signing {
            println!("Generated GPG key:");
        } else {
            println!("Generated GPG key (usage: {usage}):");
        }
        println!("  Type:    PGP 2048-bit");
        println!("  User:    {user_name} <{user_email}>");
        println!("  Valid:   10 years");
        println!();
        println!("Stored:");
        println!("  public key: {pubkey_config_key} (in config)");
        if is_signing {
            println!();
            println!("Tip: commit signing is now enabled (vault.signing = true)");
        }
    }
    Ok(())
}

fn reject_global_key_generation(scope: ConfigScope, command: &str) -> CliResult<()> {
    if scope == ConfigScope::Local {
        return Ok(());
    }

    Err(CliError::command_usage(format!(
        "{command} only supports local scope; --global key generation is not supported yet"
    ))
    .with_hint("run without --global to generate a repository-local key"))
}

fn reject_non_local_scope(scope: ConfigScope, command: &str) -> CliResult<()> {
    if scope == ConfigScope::Local {
        return Ok(());
    }
    Err(CliError::command_usage(format!(
        "{command} only supports the local scope; --global/--system are not supported"
    )))
}

fn not_a_repo_error() -> CliError {
    CliError::from_legacy_string("error: not a libra repository")
}

fn usage_error(message: impl Into<String>) -> CliError {
    CliError::command_usage(message).with_stable_code(StableErrorCode::CliInvalidArguments)
}

fn gpg_io_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128)
}

fn gpg_unsupported_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::Unsupported)
        .with_exit_code(128)
}

fn gpg_conflict_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_exit_code(128)
}

fn unix_timestamp_secs() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

async fn resolve_gpg_program(scope: ConfigScope) -> String {
    ScopedConfig::get(scope, "gpg.program")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "gpg".to_string())
}

fn resolve_gnupghome() -> CliResult<Option<std::path::PathBuf>> {
    let Some(raw) = std::env::var_os("GNUPGHOME") else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(usage_error(
            "GNUPGHOME must be an absolute path (refusing a relative GnuPG home)",
        ));
    }
    Ok(Some(path))
}

async fn load_or_init_local_unseal_key(output: &OutputConfig) -> CliResult<Vec<u8>> {
    match load_unseal_key_for_scope("local").await {
        Some(key) => Ok(key),
        None => {
            let key = lazy_init_vault_for_scope("local").await.map_err(|e| {
                CliError::from_legacy_string(format!(
                    "error: failed to initialize vault for local scope: {e}"
                ))
            })?;
            if !output.quiet {
                println!("Initialized vault for local scope");
            }
            Ok(key)
        }
    }
}

/// Acquire the passphrase (file > hidden TTY prompt > `None` when non-interactive
/// and no `--passphrase-file`). Zero-ing is the caller's responsibility; the
/// plaintext string is dropped as soon as `prepare_imported_key` returns.
/// Read the GPG passphrase for an import.
///
/// The returned buffer and the intermediate file contents are wrapped in
/// `Zeroizing` so the passphrase never survives in a freed heap block
/// (plan-20260921 GC-VG-01).
fn acquire_passphrase(
    passphrase_file: Option<&std::path::Path>,
) -> CliResult<Option<zeroize::Zeroizing<String>>> {
    if let Some(path) = passphrase_file {
        use std::io::Read;

        // Read straight into a pre-sized, self-wiping buffer: neither a
        // helper-allocated intermediate String nor a `to_string()` copy is
        // created, so no un-wiped copy of the passphrase can be released when
        // a buffer grows (plan-20260921 GC-VG-01).
        let mut file = std::fs::File::open(path).map_err(|e| {
            gpg_io_error(format!(
                "failed to read passphrase file '{}': {e}",
                path.display()
            ))
        })?;
        // Pre-size to the file length so `read_to_string` does not realloc: a
        // realloc would free the OLD buffer without wiping, leaking a copy of
        // the passphrase into the allocator (plan-20260921 GC-VG-01).
        let capacity = std::fs::metadata(path)
            .map(|meta| meta.len() as usize)
            .unwrap_or(64)
            .max(1);
        let mut text = zeroize::Zeroizing::new(String::with_capacity(capacity));
        file.read_to_string(&mut text).map_err(|e| {
            gpg_io_error(format!(
                "failed to read passphrase file '{}': {e}",
                path.display()
            ))
        })?;
        let trimmed = text.trim_end_matches(['\n', '\r']).len();
        text.truncate(trimmed);
        return Ok(Some(text));
    }

    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        let pw = rpassword::prompt_password("Enter passphrase for GPG key: ")
            .map_err(|e| gpg_io_error(format!("failed to read passphrase: {e}")))?;
        return Ok(Some(zeroize::Zeroizing::new(pw)));
    }

    Ok(None)
}

async fn handle_import_gpg_key_list(scope: ConfigScope, output: &OutputConfig) -> CliResult<()> {
    reject_non_local_scope(scope, "import-gpg-key")?;
    let gpg_program = resolve_gpg_program(scope).await;
    let gnupghome = resolve_gnupghome()?;
    let (version, candidates) = discover_gpg_secret_keys(&gpg_program, gnupghome.as_deref())
        .await
        .map_err(|e| {
            gpg_unsupported_error(format!(
                "gpg is unavailable or failed: {e}\nhint: use --file to import a raw armored secret key, or install gpg >= 2.2"
            ))
        })?;
    if !gpg_version_at_least(version, 2, 2) {
        return Err(gpg_unsupported_error(
            "gpg must be >= 2.2 for HOME-based import; use --file to import a raw key",
        ));
    }

    if output.is_json() {
        let rows: Vec<serde_json::Value> = candidates
            .iter()
            .map(|c| {
                serde_json::json!({
                    "fingerprint": c.fingerprint,
                    "key_id": c.key_id,
                    "uid": c.uid,
                    "algorithm_bits": c.algorithm_bits,
                    "capabilities": c.capabilities,
                })
            })
            .collect();
        emit_json_data("config", &serde_json::json!({ "gpg_keys": rows }), output)?;
    } else {
        for c in &candidates {
            println!(
                "{}  {}  {}  {}  {}",
                c.fingerprint, c.key_id, c.uid, c.algorithm_bits, c.capabilities
            );
        }
    }
    Ok(())
}

async fn handle_import_gpg_key(
    key: Option<&str>,
    list: bool,
    file: Option<&std::path::Path>,
    passphrase_file: Option<&std::path::Path>,
    replace: bool,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    if list {
        return handle_import_gpg_key_list(scope, output).await;
    }
    reject_non_local_scope(scope, "import-gpg-key")?;

    let _ = try_get_storage_path(None).map_err(|_| not_a_repo_error())?;
    let unseal_key = load_or_init_local_unseal_key(output).await?;

    let armor_plain = match file {
        Some(path) => std::fs::read_to_string(path).map_err(|e| {
            gpg_io_error(format!(
                "failed to read secret key file '{}': {e}",
                path.display()
            ))
        })?,
        None => {
            let gpg_program = resolve_gpg_program(scope).await;
            let gnupghome = resolve_gnupghome()?;
            let (version, candidates) = discover_gpg_secret_keys(&gpg_program, gnupghome.as_deref())
                .await
                .map_err(|e| {
                    gpg_unsupported_error(format!(
                        "gpg is unavailable for HOME-based import: {e}\nhint: use --file to import a raw armored secret key"
                    ))
                })?;
            if !gpg_version_at_least(version, 2, 2) {
                return Err(gpg_unsupported_error(
                    "gpg must be >= 2.2 for HOME-based import; use --file to import a raw key",
                ));
            }
            let idx = select_signing_candidate(&candidates, key)
                .map_err(|msg| usage_error(format!("cannot select a key to import: {msg}")))?;
            let fpr = candidates[idx].fingerprint.clone();
            export_gpg_secret_key(&gpg_program, gnupghome.as_deref(), &fpr)
                .await
                .map_err(|e| gpg_unsupported_error(format!("failed to export secret key: {e}")))?
        }
    };
    // The armored secret key is plaintext key material (plan GC-VG-01).
    let armor = zeroize::Zeroizing::new(armor_plain);

    let passphrase = acquire_passphrase(passphrase_file)?;
    let provided_passphrase = passphrase.is_some();
    let material = prepare_imported_key(
        armor.as_str(),
        passphrase.as_ref().map(|p| p.as_str()).unwrap_or(""),
    )
        .map_err(|e| {
            if provided_passphrase {
                gpg_io_error(format!(
                    "failed to unlock the imported key (wrong passphrase or corrupt key): {e}"
                ))
            } else {
                usage_error(format!(
                    "imported key is protected but no --passphrase-file given and stdin is not a terminal; supply --passphrase-file: {e}"
                ))
            }
        })?;

    // Idempotent duplicate import (ADR-VG-06 §2 / VG-03 G7): same fingerprint
    // refreshes the timestamp and signing key id without a new history row.
    let existing_fp = ScopedConfig::get(scope, "vault.gpg.fingerprint")
        .await
        .ok()
        .flatten()
        .map(|e| e.value);
    if existing_fp.as_deref() == Some(material.fingerprint.as_str()) {
        let now = unix_timestamp_secs();
        ConfigKv::set("vault.gpg.imported_at", &now, false)
            .await
            .map_err(|e| gpg_io_error(format!("failed to refresh imported_at: {e}")))?;
        ConfigKv::set("vault.gpg.signing_key_id", &material.signing_key_id, false)
            .await
            .map_err(|e| gpg_io_error(format!("failed to refresh signing_key_id: {e}")))?;
        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({ "action": "import-gpg-key", "idempotent": true, "fingerprint": material.fingerprint }),
                output,
            )?;
        } else if !output.quiet {
            println!(
                "GPG key {} already imported (refreshed)",
                material.fingerprint
            );
        }
        return Ok(());
    }

    // Overwriting an active imported/generated key requires --replace.
    let active_source = gpg_source().await;
    if matches!(
        active_source.as_deref(),
        Some("imported") | Some("generated")
    ) && !replace
    {
        return Err(gpg_conflict_error(
            "an active GPG key already exists; pass --replace to import a different key",
        ));
    }

    persist_imported_gpg_key(&unseal_key, &material)
        .await
        .map_err(|e| gpg_io_error(format!("failed to persist imported GPG key: {e}")))?;

    let signing = ScopedConfig::get(scope, "vault.signing")
        .await
        .ok()
        .flatten()
        .map(|e| e.value);

    // ADR-VG-12 §1: a first import enables commit signing when the policy is
    // unset, so an imported signing key is never silently unused. §2: an
    // explicit value (true or false) is always respected, and the false branch
    // keeps the actionable hint below.
    let signing_off = match signing.as_deref() {
        None => {
            ConfigKv::set("vault.signing", "true", false)
                .await
                .map_err(|e| {
                    config_write_cli_error(format!("failed to enable commit signing: {e}"))
                })?;
            false
        }
        Some(value) => value.eq_ignore_ascii_case("false"),
    };

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({ "action": "import-gpg-key", "fingerprint": material.fingerprint, "signing_key_id": material.signing_key_id, "uid": material.uid }),
            output,
        )?;
    } else if !output.quiet {
        println!("Imported GPG key:");
        println!("  fingerprint: {}", material.fingerprint);
        println!("  signing key: {}", material.signing_key_id);
        if !material.uid.is_empty() {
            println!("  uid:         {}", material.uid);
        }
        if signing_off {
            println!(
                "note: vault.signing is false, so commit signing stays disabled (set vault.signing true to enable)"
            );
        }
    }
    Ok(())
}

async fn handle_export_gpg_key(
    out: Option<&std::path::Path>,
    fingerprint: bool,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    reject_non_local_scope(scope, "export-gpg-key")?;
    if output.is_json() || output.quiet {
        return Err(usage_error(
            "export-gpg-key does not support --json/--machine/--quiet",
        ));
    }
    if out.is_some() && fingerprint {
        return Err(usage_error(
            "--out and --fingerprint are mutually exclusive",
        ));
    }

    let pubkey = ScopedConfig::get(scope, "vault.gpg.pubkey")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .filter(|v| !v.is_empty());
    let Some(pubkey) = pubkey else {
        return Err(gpg_conflict_error(
            "no active GPG public key to export (import or generate one first)",
        ));
    };

    if fingerprint {
        let fp = key_fingerprint_from_armor(&pubkey)
            .map_err(|e| gpg_io_error(format!("failed to parse stored public key: {e}")))?;
        println!("{fp}");
        return Ok(());
    }

    match out {
        None => print!("{pubkey}"),
        Some(path) => {
            let parent = path
                .parent()
                .ok_or_else(|| gpg_io_error(format!("invalid --out path '{}'", path.display())))?;
            if !parent.exists() {
                return Err(gpg_io_error(format!(
                    "parent directory '{}' does not exist",
                    parent.display()
                )));
            }
            let tmp = path.with_extension(format!(
                "{}.tmp{}",
                path.extension().and_then(|e| e.to_str()).unwrap_or("asc"),
                std::process::id()
            ));
            std::fs::write(&tmp, pubkey.as_bytes())
                .map_err(|e| gpg_io_error(format!("failed to write '{}': {e}", tmp.display())))?;
            std::fs::rename(&tmp, path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                gpg_io_error(format!("failed to replace '{}': {e}", path.display()))
            })?;
            if !output.quiet {
                eprintln!("wrote public key to {}", path.display());
            }
        }
    }
    Ok(())
}

async fn handle_remove_gpg_key(
    force: bool,
    scope: ConfigScope,
    output: &OutputConfig,
) -> CliResult<()> {
    reject_non_local_scope(scope, "remove-gpg-key")?;

    if gpg_source().await.as_deref() != Some("imported") {
        if output.is_json() {
            emit_json_data(
                "config",
                &serde_json::json!({ "action": "remove-gpg-key", "idempotent": true }),
                output,
            )?;
        } else if !output.quiet {
            println!("No imported GPG key to remove");
        }
        return Ok(());
    }

    if !force {
        return Err(gpg_conflict_error(
            "an imported GPG key is active; pass --force to remove it",
        ));
    }

    remove_imported_gpg_key()
        .await
        .map_err(|e| gpg_io_error(format!("failed to remove imported GPG key: {e}")))?;

    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({ "action": "remove-gpg-key", "removed": true }),
            output,
        )?;
    } else if !output.quiet {
        println!("Removed imported GPG key; signing fell back to the generated key");
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Import from Git
// ─────────────────────────────────────────────────────────────────────────────

/// Known multi-value keys that should use --add semantics during import.
const KNOWN_MULTI_VALUE_PREFIXES: &[&str] = &[
    "remote.", // remote.*.fetch, remote.*.push, remote.*.pushurl
    "branch.", // branch.*.merge
    "url.",    // url.*.insteadOf, url.*.pushInsteadOf
    "http.",   // http.*.extraHeader
];

const KNOWN_MULTI_VALUE_KEYS: &[&str] = &["credential.helper"];

fn is_known_multi_value_key(key: &str) -> bool {
    if KNOWN_MULTI_VALUE_KEYS.contains(&key) {
        return true;
    }
    for prefix in KNOWN_MULTI_VALUE_PREFIXES {
        if let Some(suffix) = key.strip_prefix(prefix)
            && let Some((_name, leaf)) = suffix.rsplit_once('.')
            && matches!(
                leaf,
                "fetch"
                    | "push"
                    | "pushurl"
                    | "merge"
                    | "insteadOf"
                    | "pushInsteadOf"
                    | "extraHeader"
            )
        {
            return true;
        }
    }
    false
}

async fn import_git_config(scope: ConfigScope) -> Result<ConfigImportSummary, String> {
    let git_flag = match scope {
        ConfigScope::Local => "--local",
        ConfigScope::Global => "--global",
        ConfigScope::System => "--system",
        ConfigScope::Worktree => "--worktree",
    };

    let mut git_args = vec!["config", git_flag, "--list", "-z"];
    if matches!(scope, ConfigScope::Global | ConfigScope::System) {
        git_args.push("--no-includes");
    }

    let output = Command::new("git")
        .args(&git_args)
        .output()
        .map_err(|e| format!("failed to run `git config`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let scope_label = scope_name(scope);
        let mut msg = format!("error: failed to import Git {scope_label} config");
        if !stderr.is_empty() {
            let detail = stderr.strip_prefix("fatal: ").unwrap_or(&stderr);
            msg.push_str(&format!("\n  {detail}"));
        }
        if scope == ConfigScope::Local {
            msg.push_str("\n\nhint: Run this command inside a Git repository, or use `--global`.");
        }
        return Err(msg);
    }

    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut ignored_invalid = 0usize;
    let mut ignored_reserved = 0usize;
    let mut auto_encrypted = 0usize;
    let mut collapsed_warnings = 0usize;

    // Track multi-value collapse for non-known keys
    let mut last_value_wins: std::collections::HashMap<String, (String, usize)> =
        std::collections::HashMap::new();

    // First pass: collect all entries
    let mut all_entries: Vec<(String, String)> = Vec::new();
    for entry in output
        .stdout
        .split(|b| *b == 0)
        .filter(|chunk| !chunk.is_empty())
    {
        let raw = String::from_utf8_lossy(entry);
        let (key_raw, value) = match raw.split_once('\n') {
            Some((k, v)) => (k.trim().to_string(), v.to_string()),
            None => {
                // Implicit boolean value
                let trimmed = raw.trim().to_string();
                if trimmed.contains('.') {
                    (trimmed, "true".to_string())
                } else {
                    ignored_invalid += 1;
                    continue;
                }
            }
        };

        // Validate key format
        if !key_raw.contains('.') {
            ignored_invalid += 1;
            continue;
        }
        // Reserved namespace (§A.3): never import `upgrade.*` into SQLite —
        // upgrade settings are managed only via `{LIBRA_HOME}/upgrade/settings.json`.
        if is_upgrade_namespace_key(&key_raw) {
            ignored_reserved += 1;
            continue;
        }
        all_entries.push((key_raw, value));
    }

    // B3-11: refuse the whole import when any entry would write core.objectformat
    // (case-insensitive variable) into the local scope. Scan before any write.
    if scope == ConfigScope::Local
        && all_entries
            .iter()
            .any(|(key, _)| is_core_objectformat_key(key))
    {
        return Err(
            "core.objectformat cannot be changed after init; refuse importing a Git config that sets it"
                .to_string(),
        );
    }

    // Process entries
    for (key, value) in &all_entries {
        if is_known_multi_value_key(key) {
            // Multi-value: use add semantics, skip exact duplicates
            let existing = match ScopedConfig::get_all(scope, key).await {
                Ok(entries) => entries,
                // A missing config DB means no existing values; import then
                // creates the store on its first write.
                Err(e) if e.starts_with("NOT_FOUND:") => Vec::new(),
                Err(e) => return Err(e),
            };
            if existing.iter().any(|e| &e.value == value) {
                skipped += 1;
                continue;
            }
            let should_encrypt = is_sensitive_key(key);
            let store_value = if should_encrypt {
                if let Some(unseal_key) = load_unseal_key_for_scope(scope_name(scope)).await {
                    if let Ok(ct) = encrypt_token(&unseal_key, value.as_bytes()) {
                        hex::encode(ct)
                    } else {
                        value.clone()
                    }
                } else {
                    value.clone()
                }
            } else {
                value.clone()
            };
            ScopedConfig::add(scope, key, &store_value, should_encrypt).await?;
            imported += 1;
            if should_encrypt {
                auto_encrypted += 1;
            }
        } else {
            // Single-value: track for last-one-wins
            let count = last_value_wins
                .entry(key.clone())
                .or_insert_with(|| (String::new(), 0));
            count.0 = value.clone();
            count.1 += 1;
        }
    }

    // Apply last-one-wins entries
    for (key, (value, count)) in &last_value_wins {
        if *count > 1 {
            collapsed_warnings += 1;
            emit_warning(format!(
                "key '{key}' has {count} values in Git config, only last value kept (not in known multi-value list)"
            ));
        }

        let existing = match ScopedConfig::get(scope, key).await {
            Ok(entry) => entry,
            Err(e) if e.starts_with("NOT_FOUND:") => None,
            Err(e) => return Err(e),
        };
        if existing.as_ref().map(|e| &e.value) == Some(value) {
            skipped += 1;
            continue;
        }
        let should_encrypt = is_sensitive_key(key);
        let store_value = if should_encrypt {
            if let Some(unseal_key) = load_unseal_key_for_scope(scope_name(scope)).await {
                if let Ok(ct) = encrypt_token(&unseal_key, value.as_bytes()) {
                    hex::encode(ct)
                } else {
                    value.clone()
                }
            } else {
                value.clone()
            }
        } else {
            value.clone()
        };
        ScopedConfig::set(scope, key, &store_value, should_encrypt).await?;
        imported += 1;
        if should_encrypt {
            auto_encrypted += 1;
        }
    }

    if ignored_invalid > 0 {
        emit_warning(format!(
            "ignored {ignored_invalid} unsupported Git config entries"
        ));
    }
    if ignored_reserved > 0 {
        emit_warning(format!(
            "ignored {ignored_reserved} reserved upgrade.* entries (manage upgrade settings with: libra config set --global upgrade.mode <auto|manual|off> | upgrade.channel <stable|beta>)"
        ));
    }

    Ok(ConfigImportSummary {
        scope: scope_name(scope),
        imported,
        skipped_duplicates: skipped,
        ignored_invalid,
        ignored_reserved,
        auto_encrypted,
        collapsed_multivalue_warnings: collapsed_warnings,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Cascade helpers
// ─────────────────────────────────────────────────────────────────────────────

async fn get_cascaded(key: &str) -> Result<Option<(ConfigKvEntry, ConfigScope)>, String> {
    for scope in ConfigScope::CASCADE_ORDER {
        if scope != ConfigScope::Local {
            let Some(path) = scope.get_config_path() else {
                continue;
            };
            if !path.exists() {
                continue;
            }
        }
        match ScopedConfig::get(scope, key).await {
            Ok(Some(v)) => return Ok(Some((v, scope))),
            Ok(None) => continue,
            Err(e) if should_skip_config_scope_read_error(scope, &e) => continue,
            Err(e) => {
                return Err(format!("failed to read {} config: {e}", scope_name(scope)));
            }
        }
    }
    Ok(None)
}

async fn get_all_cascaded(key: &str) -> Result<Vec<(ConfigKvEntry, ConfigScope)>, String> {
    let mut out = Vec::new();
    for scope in ConfigScope::CASCADE_ORDER {
        if scope != ConfigScope::Local {
            let Some(path) = scope.get_config_path() else {
                continue;
            };
            if !path.exists() {
                continue;
            }
        }
        match ScopedConfig::get_all(scope, key).await {
            Ok(values) => {
                for v in values {
                    out.push((v, scope));
                }
            }
            Err(e) if should_skip_config_scope_read_error(scope, &e) => continue,
            Err(e) => return Err(format!("failed to read {} config: {e}", scope_name(scope))),
        }
    }
    Ok(out)
}

fn should_skip_config_scope_read_error(scope: ConfigScope, error: &str) -> bool {
    // Out-of-date schemas are now upgraded automatically on connect; the only
    // surviving incompatibility is a global/system config DB whose schema is
    // newer than this binary supports — skip that scope rather than failing the
    // read. A system config that is present but unreadable (e.g. permissions) is
    // also skipped so a stray `/etc/libra/config.db` cannot break every read.
    match scope {
        ConfigScope::Global => {
            error.contains("is newer than this Libra binary supports")
                || error.starts_with("NOT_FOUND:")
        }
        ConfigScope::System => true,
        ConfigScope::Worktree => {
            error.contains("is newer than this Libra binary supports")
                || error.starts_with("NOT_FOUND:")
        }
        ConfigScope::Local => false,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Output helpers
// ─────────────────────────────────────────────────────────────────────────────

fn scope_name(scope: ConfigScope) -> &'static str {
    match scope {
        ConfigScope::Local => "local",
        ConfigScope::Global => "global",
        ConfigScope::System => "system",
        ConfigScope::Worktree => "worktree",
    }
}

fn get_scope(args: &ConfigArgs) -> ConfigScope {
    if args.worktree {
        ConfigScope::Worktree
    } else if args.system {
        ConfigScope::System
    } else if args.global {
        ConfigScope::Global
    } else {
        ConfigScope::Local
    }
}

fn has_explicit_scope(args: &ConfigArgs) -> bool {
    args.local || args.global || args.system || args.worktree
}

fn emit_set_ack(
    action: &str,
    scope: ConfigScope,
    key: &str,
    encrypted: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        emit_json_data(
            "config",
            &serde_json::json!({
                "action": action,
                "scope": scope_name(scope),
                "key": key,
                "encrypted": encrypted,
            }),
            output,
        )?;
    } else if !output.quiet {
        let scope_label = scope_name(scope);
        let enc_label = if encrypted { " (encrypted)" } else { "" };
        let action_label = if action == "add" { "Added" } else { "Set" };
        println!("{action_label} {scope_label}{enc_label}: {key}");
    }
    Ok(())
}

fn print_import_summary(summary: &ConfigImportSummary) {
    if summary.imported > 0 {
        println!(
            "Imported {} entries from Git {} config → libra {} config",
            summary.imported, summary.scope, summary.scope
        );
    } else {
        println!(
            "No new entries to import from Git {} config.",
            summary.scope
        );
    }
    let mut details = Vec::new();
    if summary.skipped_duplicates > 0 {
        details.push(format!("{} duplicates", summary.skipped_duplicates));
    }
    if summary.ignored_invalid > 0 {
        details.push(format!("{} invalid keys", summary.ignored_invalid));
    }
    if !details.is_empty() {
        println!("  skipped: {}", details.join(", "));
    }
    if summary.auto_encrypted > 0 {
        println!(
            "  encrypted: {} sensitive key{} auto-encrypted",
            summary.auto_encrypted,
            if summary.auto_encrypted == 1 { "" } else { "s" }
        );
    }
    if summary.collapsed_multivalue_warnings > 0 {
        println!(
            "  warnings: {} multi-value keys collapsed",
            summary.collapsed_multivalue_warnings
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod args_tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn scope_flags_are_mutually_exclusive() {
        let args = ConfigArgs::try_parse_from([
            "config",
            "--global",
            "--local",
            "set",
            "user.name",
            "test",
        ]);
        assert!(args.is_err());
    }

    #[test]
    fn subcommand_set_parses() {
        let args = ConfigArgs::try_parse_from(["config", "set", "user.name", "John"]).unwrap();
        assert!(matches!(args.command, Some(ConfigCommand::Set { .. })));
    }

    #[test]
    fn subcommand_get_parses() {
        let args = ConfigArgs::try_parse_from(["config", "get", "user.name"]).unwrap();
        assert!(matches!(args.command, Some(ConfigCommand::Get { .. })));
    }

    #[test]
    fn subcommand_list_parses() {
        let args = ConfigArgs::try_parse_from(["config", "list"]).unwrap();
        assert!(matches!(args.command, Some(ConfigCommand::List { .. })));
    }

    #[test]
    fn git_compat_list_flag() {
        let args = ConfigArgs::try_parse_from(["config", "-l"]).unwrap();
        assert!(args.list);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "storage-redb")]
    use clap::Parser;

    #[cfg(feature = "storage-redb")]
    use super::*;

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_repo_global_system_config_doctor_and_repair() {
        use crate::{
            command::init,
            storage::{
                StorageBackendKind,
                config_store::{
                    CONFIG_FORMAT_MANIFEST_FILE, CONFIG_REDB_FILE_NAME, CONFIG_SQLITE_FILE_NAME,
                    is_config_sqlite_tombstone_sentinel, read_config_format_manifest,
                },
            },
            utils::test::ChangeDirGuard,
        };

        struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl EnvGuard {
            fn set(pairs: &[(&'static str, Option<&Path>)]) -> Self {
                let mut prev = Vec::new();
                for &(k, v) in pairs {
                    prev.push((k, std::env::var_os(k)));
                    // SAFETY: serialized via #[serial_test::serial(cwd, env)].
                    unsafe {
                        match v {
                            Some(p) => std::env::set_var(k, p),
                            None => std::env::remove_var(k),
                        }
                    }
                }
                Self(prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..).rev() {
                    // SAFETY: serialized via #[serial_test::serial(cwd, env)].
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let output = OutputConfig {
            pager: false,
            quiet: true,
            ..OutputConfig::default()
        };

        // 1. AC1: Repo config read/write/remove-section/rename-section on pure-redb repo.
        let repo_dir = tmp.path().join("cfg-repo-redb");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse init"),
            &output,
        )
        .await
        .expect("init redb repo");

        let global_dir = tmp.path().join("global-redb");
        let system_dir = tmp.path().join("system-redb");
        let global_db = global_dir.join(CONFIG_SQLITE_FILE_NAME);
        let system_db = system_dir.join(CONFIG_SQLITE_FILE_NAME);
        let _env = EnvGuard::set(&[
            ("LIBRA_CONFIG_GLOBAL_DB", Some(&global_db)),
            ("LIBRA_CONFIG_SYSTEM_DB", Some(&system_db)),
        ]);
        let _cwd = ChangeDirGuard::new(&repo_dir);

        execute_safe(
            ConfigArgs::try_parse_from(["config", "set", "custom.alpha", "v1"])
                .expect("parse local set"),
            &output,
        )
        .await
        .expect("local set on redb");
        let got_local = ScopedConfig::get(ConfigScope::Local, "custom.alpha")
            .await
            .expect("local get")
            .expect("local entry");
        assert_eq!(got_local.value, "v1");

        execute_safe(
            ConfigArgs::try_parse_from(["config", "rename-section", "custom", "renamed"])
                .expect("parse rename-section"),
            &output,
        )
        .await
        .expect("rename-section on redb");
        assert_eq!(
            ScopedConfig::get(ConfigScope::Local, "renamed.alpha")
                .await
                .expect("get renamed")
                .expect("renamed entry")
                .value,
            "v1"
        );
        execute_safe(
            ConfigArgs::try_parse_from(["config", "remove-section", "renamed"])
                .expect("parse remove-section"),
            &output,
        )
        .await
        .expect("remove-section on redb");
        assert!(
            ScopedConfig::get(ConfigScope::Local, "renamed.alpha")
                .await
                .expect("get after remove")
                .is_none()
        );
        assert!(
            !repo_dir.join(".libra/libra.db").exists(),
            "repo config on Redb must never create .libra/libra.db"
        );

        // 2. AC2: Global config on Redb runtime (ADR-RB-02 #2 branch B) + doctor + repair refusal.
        execute_safe(
            ConfigArgs::try_parse_from(["config", "set", "--global", "user.name", "Redb Global"])
                .expect("parse global set"),
            &output,
        )
        .await
        .expect("global set on redb");
        assert!(global_dir.join(CONFIG_REDB_FILE_NAME).is_file());
        assert!(global_dir.join(CONFIG_FORMAT_MANIFEST_FILE).is_file());
        assert!(
            is_config_sqlite_tombstone_sentinel(&global_db)
                .expect("check global tombstone sentinel")
        );
        let g_manifest = read_config_format_manifest(&global_dir, DatabaseRole::GlobalConfig)
            .expect("read global manifest")
            .expect("global manifest present");
        assert_eq!(g_manifest.backend, StorageBackendKind::Redb);
        assert!(g_manifest.finalized);
        assert!(g_manifest.legacy_sqlite_tombstone);
        assert_eq!(
            ScopedConfig::get(ConfigScope::Global, "user.name")
                .await
                .expect("global get")
                .expect("global entry")
                .value,
            "Redb Global"
        );

        // `config doctor --global-schema` succeeds on finalized Redb global config.
        execute_safe(
            ConfigArgs::try_parse_from(["config", "doctor", "--global-schema"])
                .expect("parse config doctor"),
            &output,
        )
        .await
        .expect("config doctor on redb global scope");

        // `config repair --global-schema --confirm <path>` refuses Redb global scope cleanly.
        let canonical_global = std::fs::canonicalize(&global_db).expect("canonical global");
        let repair_err = repair::execute(&canonical_global, &output).await;
        assert!(
            repair_err.is_err(),
            "SQLite schema repair must refuse finalized redb global scope"
        );

        // Unmigrated legacy SQLite global `config.db` must be rejected fail-closed on Redb runtime.
        let legacy_global_dir = tmp.path().join("legacy-global");
        std::fs::create_dir_all(&legacy_global_dir).expect("mkdir legacy global");
        let legacy_global_db = legacy_global_dir.join(CONFIG_SQLITE_FILE_NAME);
        std::fs::write(&legacy_global_db, b"SQLite format 3\0legacy-bytes")
            .expect("write synthetic legacy sqlite");
        {
            let _legacy_env = EnvGuard::set(&[("LIBRA_CONFIG_GLOBAL_DB", Some(&legacy_global_db))]);
            let set_res = execute_safe(
                ConfigArgs::try_parse_from(["config", "set", "--global", "user.name", "Denied"])
                    .expect("parse legacy global set"),
                &output,
            )
            .await;
            assert!(
                set_res.is_err(),
                "Redb runtime must refuse writing over unmigrated legacy global config.db"
            );
            assert!(
                !legacy_global_dir.join(CONFIG_REDB_FILE_NAME).exists(),
                "must never create competing config.redb alongside legacy global config.db"
            );
        }

        // 3. AC3: System config on Redb runtime (ADR-RB-02 #2 branch B).
        execute_safe(
            ConfigArgs::try_parse_from(["config", "set", "--system", "core.editor", "vim"])
                .expect("parse system set"),
            &output,
        )
        .await
        .expect("system set on redb");
        assert!(system_dir.join(CONFIG_REDB_FILE_NAME).is_file());
        assert!(
            is_config_sqlite_tombstone_sentinel(&system_db)
                .expect("check system tombstone sentinel")
        );
        let s_manifest = read_config_format_manifest(&system_dir, DatabaseRole::SystemConfig)
            .expect("read system manifest")
            .expect("system manifest present");
        assert_eq!(s_manifest.backend, StorageBackendKind::Redb);
        assert!(s_manifest.finalized);
        assert!(s_manifest.legacy_sqlite_tombstone);
        assert_eq!(
            ScopedConfig::get(ConfigScope::System, "core.editor")
                .await
                .expect("system get")
                .expect("system entry")
                .value,
            "vim"
        );

        let legacy_system_dir = tmp.path().join("legacy-system");
        std::fs::create_dir_all(&legacy_system_dir).expect("mkdir legacy system");
        let legacy_system_db = legacy_system_dir.join(CONFIG_SQLITE_FILE_NAME);
        std::fs::write(&legacy_system_db, b"SQLite format 3\0legacy-bytes")
            .expect("write synthetic legacy system sqlite");
        {
            let _legacy_env = EnvGuard::set(&[("LIBRA_CONFIG_SYSTEM_DB", Some(&legacy_system_db))]);
            let set_res = execute_safe(
                ConfigArgs::try_parse_from(["config", "set", "--system", "core.editor", "nano"])
                    .expect("parse legacy system set"),
                &output,
            )
            .await;
            assert!(
                set_res.is_err(),
                "Redb runtime must refuse writing over unmigrated legacy system config.db"
            );
            assert!(
                !legacy_system_dir.join(CONFIG_REDB_FILE_NAME).exists(),
                "must never create competing config.redb alongside legacy system config.db"
            );
        }
    }

    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn dual_feature_global_system_config_cli_runtime_dispatch() {
        use crate::storage::{
            StorageBackendKind,
            config_store::{
                CONFIG_FORMAT_MANIFEST_FILE, CONFIG_MIGRATION_LOCK_FILE, CONFIG_REDB_FILE_NAME,
                CONFIG_SQLITE_FILE_NAME, read_config_format_manifest,
            },
            sqlite::SqliteConfigStore,
        };

        struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl EnvGuard {
            fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
                let mut prev = Vec::new();
                for &(k, v) in pairs {
                    prev.push((k, std::env::var_os(k)));
                    // SAFETY: serialized via #[serial_test::serial(cwd, env)].
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
                Self(prev)
            }
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..).rev() {
                    // SAFETY: serialized via #[serial_test::serial(cwd, env)].
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let output = OutputConfig {
            pager: false,
            quiet: true,
            ..OutputConfig::default()
        };

        // Ensure Sqlite runtime is active even after RB-33 switches compiled_default().
        let backend_override = if crate::storage::backend::REDB_RUNTIME_UNLOCKED {
            Some("sqlite")
        } else {
            None
        };

        // AC1: Existing Global SQLite config.db read/write via config-migration.lock, never creates config.redb.
        let g_existing_dir = tmp.path().join("global-existing");
        std::fs::create_dir_all(&g_existing_dir).expect("mkdir g_existing");
        let g_existing_db = g_existing_dir.join(CONFIG_SQLITE_FILE_NAME);
        {
            let store = SqliteConfigStore::create(&g_existing_db, DatabaseRole::GlobalConfig)
                .await
                .expect("seed existing global config.db");
            crate::storage::ConfigStore::set(&store, "user.initial", "g0", false)
                .await
                .expect("seed g0");
        }

        // AC2: Existing System SQLite config.db read/write via config-migration.lock, never creates config.redb.
        let s_existing_dir = tmp.path().join("system-existing");
        std::fs::create_dir_all(&s_existing_dir).expect("mkdir s_existing");
        let s_existing_db = s_existing_dir.join(CONFIG_SQLITE_FILE_NAME);
        {
            let store = SqliteConfigStore::create(&s_existing_db, DatabaseRole::SystemConfig)
                .await
                .expect("seed existing system config.db");
            crate::storage::ConfigStore::set(&store, "core.initial", "s0", false)
                .await
                .expect("seed s0");
        }

        {
            let g_str = g_existing_db.to_string_lossy().into_owned();
            let s_str = s_existing_db.to_string_lossy().into_owned();
            let _env = EnvGuard::set(&[
                ("LIBRA_STORAGE_BACKEND", backend_override),
                ("LIBRA_CONFIG_GLOBAL_DB", Some(&g_str)),
                ("LIBRA_CONFIG_SYSTEM_DB", Some(&s_str)),
            ]);

            execute_safe(
                ConfigArgs::try_parse_from([
                    "config",
                    "set",
                    "--global",
                    "user.name",
                    "Sqlite Global",
                ])
                .expect("parse set --global"),
                &output,
            )
            .await
            .expect("AC1: set --global on existing config.db");
            assert_eq!(
                ScopedConfig::get(ConfigScope::Global, "user.initial")
                    .await
                    .expect("read g0")
                    .expect("g0 present")
                    .value,
                "g0"
            );
            assert_eq!(
                ScopedConfig::get(ConfigScope::Global, "user.name")
                    .await
                    .expect("read global user.name")
                    .expect("user.name present")
                    .value,
                "Sqlite Global"
            );
            assert!(g_existing_dir.join(CONFIG_MIGRATION_LOCK_FILE).is_file());
            assert!(
                !g_existing_dir.join(CONFIG_REDB_FILE_NAME).exists(),
                "AC1: must never create config.redb"
            );

            execute_safe(
                ConfigArgs::try_parse_from([
                    "config",
                    "set",
                    "--system",
                    "core.editor",
                    "sqlite-vim",
                ])
                .expect("parse set --system"),
                &output,
            )
            .await
            .expect("AC2: set --system on existing config.db");
            assert_eq!(
                ScopedConfig::get(ConfigScope::System, "core.initial")
                    .await
                    .expect("read s0")
                    .expect("s0 present")
                    .value,
                "s0"
            );
            assert_eq!(
                ScopedConfig::get(ConfigScope::System, "core.editor")
                    .await
                    .expect("read system core.editor")
                    .expect("core.editor present")
                    .value,
                "sqlite-vim"
            );
            assert!(s_existing_dir.join(CONFIG_MIGRATION_LOCK_FILE).is_file());
            assert!(
                !s_existing_dir.join(CONFIG_REDB_FILE_NAME).exists(),
                "AC2: must never create config.redb"
            );
        }

        // AC3 & AC4: Empty global and system directories create config.db + config-format.json(backend="sqlite", finalized=true), never config.redb.
        let g_empty_dir = tmp.path().join("global-empty");
        let s_empty_dir = tmp.path().join("system-empty");
        let g_empty_db = g_empty_dir.join(CONFIG_SQLITE_FILE_NAME);
        let s_empty_db = s_empty_dir.join(CONFIG_SQLITE_FILE_NAME);
        {
            let g_str = g_empty_db.to_string_lossy().into_owned();
            let s_str = s_empty_db.to_string_lossy().into_owned();
            let _env = EnvGuard::set(&[
                ("LIBRA_STORAGE_BACKEND", backend_override),
                ("LIBRA_CONFIG_GLOBAL_DB", Some(&g_str)),
                ("LIBRA_CONFIG_SYSTEM_DB", Some(&s_str)),
            ]);

            execute_safe(
                ConfigArgs::try_parse_from([
                    "config",
                    "set",
                    "--global",
                    "user.email",
                    "g@example.com",
                ])
                .expect("parse set --global empty"),
                &output,
            )
            .await
            .expect("AC3: set --global in empty dir");
            assert!(g_empty_db.is_file());
            assert!(g_empty_dir.join(CONFIG_FORMAT_MANIFEST_FILE).is_file());
            assert!(g_empty_dir.join(CONFIG_MIGRATION_LOCK_FILE).is_file());
            assert!(!g_empty_dir.join(CONFIG_REDB_FILE_NAME).exists());
            let gm = read_config_format_manifest(&g_empty_dir, DatabaseRole::GlobalConfig)
                .expect("read empty global manifest")
                .expect("global manifest created");
            assert_eq!(gm.backend, StorageBackendKind::Sqlite);
            assert!(gm.finalized);

            execute_safe(
                ConfigArgs::try_parse_from(["config", "set", "--system", "core.autocrlf", "false"])
                    .expect("parse set --system empty"),
                &output,
            )
            .await
            .expect("AC4: set --system in empty dir");
            assert!(s_empty_db.is_file());
            assert!(s_empty_dir.join(CONFIG_FORMAT_MANIFEST_FILE).is_file());
            assert!(s_empty_dir.join(CONFIG_MIGRATION_LOCK_FILE).is_file());
            assert!(!s_empty_dir.join(CONFIG_REDB_FILE_NAME).exists());
            let sm = read_config_format_manifest(&s_empty_dir, DatabaseRole::SystemConfig)
                .expect("read empty system manifest")
                .expect("system manifest created");
            assert_eq!(sm.backend, StorageBackendKind::Sqlite);
            assert!(sm.finalized);
        }
    }
}

#[cfg(test)]
mod render_get_value_tests {
    use super::*;

    fn entry(key: &str, value: &str, encrypted: bool) -> ConfigKvEntry {
        ConfigKvEntry {
            key: key.to_string(),
            value: value.to_string(),
            encrypted,
        }
    }

    /// plan-20260921 ADR-VG-02: redaction is predicate-first, so an internal
    /// key is masked even when it was stored as plaintext (the encrypted
    /// early-return must never win over the internal-key check).
    #[tokio::test]
    async fn render_get_value_redacts_internal_key_before_encrypted_check() {
        let ciphertext = entry("vault.gpg.seckey_enc", "deadbeef", true);
        assert_eq!(
            render_get_value(&ciphertext, true, ConfigScope::Local, false)
                .await
                .unwrap(),
            "<REDACTED>"
        );

        let plaintext_internal =
            entry("vault.gpg.seckey_enc", "BEGIN PGP PRIVATE KEY BLOCK", false);
        assert_eq!(
            render_get_value(&plaintext_internal, true, ConfigScope::Local, false)
                .await
                .unwrap(),
            "<REDACTED>"
        );

        let readable = entry("user.name", "Test User", false);
        assert_eq!(
            render_get_value(&readable, false, ConfigScope::Local, false)
                .await
                .unwrap(),
            "Test User"
        );

        let encrypted_env = entry("vault.env.FOO", "deadbeef", true);
        assert_eq!(
            render_get_value(&encrypted_env, false, ConfigScope::Local, false)
                .await
                .unwrap(),
            "<REDACTED>"
        );
    }
}

#[cfg(test)]
mod render_internal_key_tests {
    use super::*;

    /// plan-20260921 ADR-VG-02: even a plaintext-stored value under an internal
    /// key is redacted by the list/get rendering path.
    #[tokio::test]
    async fn list_rendering_redacts_internal_key_even_when_plaintext_stored() {
        let entry = ConfigKvEntry {
            key: "vault.gpg.seckey_enc".to_string(),
            value: "BEGIN PGP PRIVATE KEY BLOCK".to_string(),
            encrypted: false,
        };
        assert_eq!(
            render_get_value(&entry, false, ConfigScope::Local, false)
                .await
                .unwrap(),
            "<REDACTED>"
        );
    }
}

#[cfg(test)]
mod acquire_passphrase_tests {
    use super::*;

    /// plan-20260921 GC-VG-01 / VG-03 G8: the passphrase buffer must be
    /// self-wiping.
    ///
    /// The integration probe in `tests/zeroize_buffers_test.rs` can only replay
    /// the *shape* of this function (it is private), so it would stay green if
    /// the return type regressed to a plain `String`. Binding the real call's
    /// result to `Zeroizing<String>` is a compile-time assertion that the
    /// production reader hands the caller a buffer that wipes itself on drop.
    #[test]
    fn acquire_passphrase_returns_a_self_wiping_buffer() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("passphrase.txt");
        std::fs::write(&path, "s3cret-passphrase\n").expect("write passphrase file");

        let acquired: zeroize::Zeroizing<String> = acquire_passphrase(Some(&path))
            .expect("read passphrase")
            .expect("passphrase file yields a value");

        assert_eq!(
            &*acquired, "s3cret-passphrase",
            "the trailing newline is trimmed from the passphrase buffer"
        );
    }

    /// A missing passphrase file is a user-facing error, not a panic.
    #[test]
    fn acquire_passphrase_reports_a_missing_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let missing = dir.path().join("absent.txt");
        let error = acquire_passphrase(Some(&missing)).expect_err("missing file must fail");
        let message = error.to_string();
        assert!(
            message.contains("failed to read passphrase file"),
            "actionable message names the failed read: {message}"
        );
        assert!(
            !message.contains("s3cret"),
            "the error must never echo passphrase material: {message}"
        );
    }
}

#[cfg(test)]
mod guard_error_mapping_tests {
    use super::*;

    #[test]
    fn rollback_failure_stays_visible_and_keeps_the_refusal_reason() {
        let raw = format!(
            "failed to roll back rejected configuration update ({PLAINTEXT_ENCRYPTED_REPLACEMENT}): database is locked"
        );
        let err = map_scoped_set_guard_error(&raw, "local", Some("probe.value"))
            .expect("rollback failure is classified");
        assert!(
            err.message()
                .starts_with("failed to roll back rejected configuration update")
        );
        assert!(err.message().contains(PLAINTEXT_ENCRYPTED_REPLACEMENT));
        assert!(err.message().contains("database is locked"));
        assert!(matches!(
            err.stable_code(),
            StableErrorCode::RepoStateInvalid
        ));
        assert!(!err.hints().is_empty());
    }

    #[test]
    fn plaintext_refusal_names_key_and_scope_without_the_value() {
        let raw = format!("failed to set config 'probe.value': {PLAINTEXT_ENCRYPTED_REPLACEMENT}");
        let err = map_scoped_set_guard_error(&raw, "global", None).expect("refusal is classified");
        assert!(err.message().contains(PLAINTEXT_ENCRYPTED_REPLACEMENT));
        assert!(err.message().contains("key 'probe.value' in global scope"));
        assert!(matches!(
            err.stable_code(),
            StableErrorCode::RepoStateInvalid
        ));
        let hints = format!("{:?}", err.hints());
        assert!(hints.contains("--global") && hints.contains("unset --all"));
        assert!(!err.message().contains("synthetic"));
    }

    #[test]
    fn parsed_key_keeps_apostrophes_in_subsections() {
        let raw = format!(
            "failed to set config 'custom.o'connor.value': {PLAINTEXT_ENCRYPTED_REPLACEMENT}"
        );
        let err = map_scoped_set_guard_error(&raw, "local", None).expect("refusal is classified");
        assert!(
            err.message()
                .contains("key 'custom.o'connor.value' in local scope")
        );
    }

    #[test]
    fn explicit_key_takes_precedence_over_parsing_and_other_errors_pass_through() {
        let raw = format!("failed to set config 'other.key': {PLAINTEXT_ENCRYPTED_REPLACEMENT}");
        let err = map_scoped_set_guard_error(&raw, "local", Some("explicit.key")).unwrap();
        assert!(err.message().contains("key 'explicit.key' in local scope"));
        assert!(
            map_scoped_set_guard_error("failed to set config 'x': values exist", "local", None)
                .is_none()
        );
    }
}
