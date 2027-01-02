//! One-time migration of the legacy global configuration database.
//!
//! plan-20260919 GCX-02 (ADR-GCX-02 / ADR-GCX-03): when the XDG-based
//! `<config dir>/libra/config.db` is missing while the legacy
//! `<home>/.libra/config.db` exists, the first global-configuration access
//! copies the legacy file into the new layout exactly once.
//!
//! Invariants the rest of the code base relies on:
//! - **GC-GCX-02** — the legacy file is opened read-only and is never renamed,
//!   truncated, deleted or written to, on the success path or on any failure
//!   path. The copy is produced by `VACUUM INTO`, which SQLite documents as
//!   read-only with respect to the source database.
//! - The new path is published by a single same-directory `rename`, so an
//!   interrupted migration can only leave a `config.db.migrate.*.tmp` behind —
//!   never a half-written `config.db`.
//! - The whole sequence is idempotent and serialized across processes by an
//!   advisory lock inside the target directory; a waiter that observes the
//!   published file simply adopts it instead of migrating a second time.
//! - No schema migration happens here (GC-13): the snapshot carries the legacy
//!   receipts verbatim, and no Repository-owned table is created or touched.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

use crate::internal::db::{DatabaseRole, schema, sqlite_schema_contains};

const ROLE: DatabaseRole = DatabaseRole::GlobalConfig;

/// Advisory lock serializing concurrent first-use migrations.
const LOCK_FILE_NAME: &str = ".config.db.migrate.lock";
/// Prefix of the staging snapshot. The suffix carries the pid plus a clock
/// nonce so two processes can never stage into the same file.
const TEMP_PREFIX: &str = "config.db.migrate.";
const TEMP_SUFFIX: &str = ".tmp";
/// `VACUUM INTO` was added in SQLite 3.27.0 (ADR-GCX-03 step 2).
const MIN_SQLITE_VERSION: (u32, u32, u32) = (3, 27, 0);
/// How long a non-holder waits for the lock holder before giving up. The
/// migration itself is a single file copy, so this is generous.
const LOCK_WAIT_BUDGET: Duration = Duration::from_secs(10);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// Busy timeout for the two short-lived inspection connections.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// ADR-RB-02 classification of a global configuration directory (`config.redb`
/// vs unmigrated SQLite `config.db`), preserving `GC-13` isolation (never
/// creates or touches any Repository-owned table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GlobalConfigBackendState {
    /// `config.redb` is present and authoritative for this global config dir.
    RedbActive { redb_path: PathBuf },
    /// Only an unmigrated SQLite `config.db` exists (neither sentinel nor
    /// fenced tombstone).
    UnmigratedSqlite { sqlite_path: PathBuf },
    /// Neither an active `config.redb` nor an active SQLite `config.db` exists.
    FreshEmpty,
}

/// Classify a global configuration directory per `ADR-RB-02` without opening
/// or mutating any database.
pub(crate) fn classify_global_config_dir(dir: &Path) -> Result<GlobalConfigBackendState, String> {
    let redb_path = dir.join(crate::storage::config_store::CONFIG_REDB_FILE_NAME);
    if redb_path.exists() {
        return Ok(GlobalConfigBackendState::RedbActive { redb_path });
    }
    let sqlite_path = dir.join("config.db");
    if sqlite_path.exists() {
        let is_tombstone =
            crate::storage::config_store::is_config_sqlite_tombstone_sentinel(&sqlite_path)
                .map_err(|err| {
                    format!(
                        "cannot inspect '{}' for tombstone sentinel: {err}",
                        sqlite_path.display()
                    )
                })?
                || crate::storage::config_store::is_config_sqlite_fenced_tombstone(&sqlite_path)
                    .map_err(|err| {
                        format!(
                            "cannot inspect '{}' for fenced tombstone: {err}",
                            sqlite_path.display()
                        )
                    })?;
        if !is_tombstone {
            return Ok(GlobalConfigBackendState::UnmigratedSqlite { sqlite_path });
        }
    }
    Ok(GlobalConfigBackendState::FreshEmpty)
}

fn is_tombstone_config_db(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    Ok(
        crate::storage::config_store::is_config_sqlite_tombstone_sentinel(path).map_err(|err| {
            format!(
                "cannot inspect '{}' for tombstone sentinel: {err}",
                path.display()
            )
        })? || crate::storage::config_store::is_config_sqlite_fenced_tombstone(path).map_err(
            |err| {
                format!(
                    "cannot inspect '{}' for fenced tombstone: {err}",
                    path.display()
                )
            },
        )?,
    )
}

/// What the one-time migration did for this call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GlobalConfigMigration {
    /// Nothing was pending (no legacy file, or the new path already exists).
    NotNeeded,
    /// This call published `<config dir>/libra/config.db`.
    Migrated,
    /// Another process published the new path while this one waited.
    AlreadyPresent,
    /// The migration could not run. The legacy database stays authoritative;
    /// the caller decides whether that is tolerable (reads) or not (writes).
    Failed(String),
}

/// Copy `legacy` to `target` exactly once.
///
/// Never returns an error type: a migration failure is a *state*, because a
/// read may legitimately continue against the untouched legacy database.
pub(crate) async fn migrate_legacy_global_config(
    legacy: &Path,
    target: &Path,
) -> GlobalConfigMigration {
    match migrate(legacy, target).await {
        Ok(outcome) => outcome,
        Err(reason) => GlobalConfigMigration::Failed(reason),
    }
}

async fn migrate(legacy: &Path, target: &Path) -> Result<GlobalConfigMigration, String> {
    let Some(dir) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Err(format!(
            "'{}' has no parent directory to migrate into",
            target.display()
        ));
    };

    // ADR-RB-02: if `config.redb` is already active in `dir`, never overwrite
    // or run SQLite legacy copy alongside it (GC-13 isolation).
    if matches!(
        classify_global_config_dir(dir)?,
        GlobalConfigBackendState::RedbActive { .. }
    ) {
        return Ok(GlobalConfigMigration::AlreadyPresent);
    }
    // Never migrate a SQLite tombstone sentinel or fenced tombstone.
    if is_tombstone_config_db(legacy)? {
        return Ok(GlobalConfigMigration::NotNeeded);
    }

    create_config_dir(dir)?;

    let lock = match acquire_migration_lock(dir, target).await? {
        Some(lock) => lock,
        None if target.exists() => return Ok(GlobalConfigMigration::AlreadyPresent),
        None => {
            return Err(format!(
                "another process is still migrating into '{}'",
                dir.display()
            ));
        }
    };

    // Re-probe under the lock: a holder that finished while we waited has
    // already published the file, and re-copying would overwrite it.
    if matches!(
        classify_global_config_dir(dir)?,
        GlobalConfigBackendState::RedbActive { .. }
    ) || target.exists()
    {
        drop(lock);
        return Ok(GlobalConfigMigration::AlreadyPresent);
    }
    if !legacy.exists() || is_tombstone_config_db(legacy)? {
        drop(lock);
        return Ok(GlobalConfigMigration::NotNeeded);
    }

    let backend = crate::storage::StorageBackendKind::Sqlite;
    match backend {
        crate::storage::StorageBackendKind::Redb => Ok(GlobalConfigMigration::AlreadyPresent),
        crate::storage::StorageBackendKind::Sqlite => {
            let staging = Staging::create(dir)?;
            let mut active = snapshot_legacy(legacy, staging, lock).await?;
            active.staging.publish(target).map_err(|error| {
                format!(
                    "cannot publish the migrated database at '{}': {error}",
                    target.display()
                )
            })?;
            // Publication disarms staging before its owner and migration lock
            // are released. On error, Drop performs terminal verified cleanup
            // while the lock is still held.
            drop(active);
            Ok(GlobalConfigMigration::Migrated)
        }
    }
}

/// Create the configuration directory, restricting it to the owner on Unix.
fn create_config_dir(dir: &Path) -> Result<(), String> {
    let existed = dir.is_dir();
    fs::create_dir_all(dir).map_err(|error| {
        format!(
            "cannot create the configuration directory '{}': {error}",
            dir.display()
        )
    })?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        // Best effort: an inherited directory keeps whatever mode the user
        // chose, and a failure here must not abort a migration that is
        // otherwise sound.
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

// ---------------------------------------------------------------------------
// Snapshot, validation and publication
// ---------------------------------------------------------------------------

/// The properties of a configuration database that the copy must reproduce.
///
/// `None` means the table (or view) is absent, which is itself part of the
/// fingerprint: a pre-ledger legacy file must stay pre-ledger after the copy.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    ledger: Option<Vec<(i64, String)>>,
    kv_rows: Option<i64>,
}

impl Fingerprint {
    /// A file with neither the configuration ledger nor `config_kv` is not a
    /// Libra configuration database and must not be adopted as one.
    fn is_configuration_database(&self) -> bool {
        self.ledger.is_some() || self.kv_rows.is_some()
    }
}

fn detect_config_path_backend(path: &Path) -> Result<crate::storage::StorageBackendKind, String> {
    use crate::storage::{
        StorageBackendKind,
        config_store::{
            CONFIG_REDB_FILE_NAME, ConfigScopeAuthority, inspect_config_scope_authority,
        },
    };
    if path
        .file_name()
        .is_some_and(|name| name == CONFIG_REDB_FILE_NAME)
    {
        return Ok(StorageBackendKind::Redb);
    }
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match inspect_config_scope_authority(dir, ROLE) {
            Ok(ConfigScopeAuthority::Manifest { manifest, .. }) => return Ok(manifest.backend),
            Ok(ConfigScopeAuthority::UnmanifestedRedb { .. }) => {
                return Ok(StorageBackendKind::Redb);
            }
            Ok(ConfigScopeAuthority::LegacySqlite { .. } | ConfigScopeAuthority::Empty)
            | Err(_) => {}
        }
    }
    Ok(StorageBackendKind::Sqlite)
}

/// `VACUUM INTO` and validate the read-only legacy database, returning the
/// task-owned staging and migration lock only when the caller survives both.
async fn snapshot_legacy(
    legacy: &Path,
    staging: Staging,
    lock: MigrationLock,
) -> Result<ActiveMigration, String> {
    let active = ActiveMigration {
        staging,
        _lock: lock,
    };
    match detect_config_path_backend(legacy)? {
        crate::storage::StorageBackendKind::Redb => Err(format!(
            "'{}' is backed by redb storage and does not use legacy SQLite global migration",
            legacy.display()
        )),
        crate::storage::StorageBackendKind::Sqlite => {
            let conn = schema::open_readonly_connection_for_role(legacy, BUSY_TIMEOUT, ROLE)
                .await
                .map_err(|error| {
                    format!(
                        "cannot read the legacy global configuration database '{}': {error}",
                        legacy.display()
                    )
                })?;
            let ActiveMigration {
                staging,
                _lock: lock,
            } = active;
            snapshot_legacy_with_conn(conn, legacy, staging, lock).await
        }
    }
}

/// Normal-path publication retains the same drop order as cancellation.
struct ActiveMigration {
    staging: Staging,
    _lock: MigrationLock,
}

#[cfg(test)]
#[derive(Debug)]
struct CleanupFailureRecord {
    path: PathBuf,
    error: String,
    lock_held: bool,
}

#[cfg(test)]
static CLEANUP_FAILURES: std::sync::Mutex<Vec<CleanupFailureRecord>> =
    std::sync::Mutex::new(Vec::new());

/// Preserve the only diagnostic when a caller has abandoned its result channel.
/// The caller invokes this before releasing the migration lock.
fn report_cleanup_failure(path: &Path, error: &io::Error, operation: &'static str) {
    tracing::error!(
        path = %path.display(),
        %error,
        operation,
        "configuration migration staging cleanup failed"
    );
    #[cfg(test)]
    {
        let lock_held = path.parent().is_some_and(|dir| {
            matches!(
                try_acquire_migration_lock(&dir.join(LOCK_FILE_NAME)),
                Ok(None)
            )
        });
        CLEANUP_FAILURES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(CleanupFailureRecord {
                path: path.to_path_buf(),
                error: error.to_string(),
                lock_held,
            });
    }
}

#[cfg(test)]
fn cleanup_failure_path(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(real) = parent.canonicalize()
    {
        return real.join(name);
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
fn take_cleanup_failures(path: &Path) -> Vec<CleanupFailureRecord> {
    let path = cleanup_failure_path(path);
    let mut records = CLEANUP_FAILURES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut owned = Vec::new();
    let mut remaining = Vec::with_capacity(records.len());
    for record in records.drain(..) {
        if cleanup_failure_path(&record.path) == path {
            owned.push(record);
        } else {
            remaining.push(record);
        }
    }
    *records = remaining;
    owned
}

async fn snapshot_legacy_with_conn(
    conn: DatabaseConnection,
    legacy: &Path,
    staging: Staging,
    lock: MigrationLock,
) -> Result<ActiveMigration, String> {
    let active = ActiveMigration {
        staging,
        _lock: lock,
    };
    let version = sqlite_version(&conn).await?;
    if version < MIN_SQLITE_VERSION {
        return Err(format!(
            "SQLite {}.{}.{} cannot copy a database consistently; Libra needs {}.{}.{} or newer",
            version.0,
            version.1,
            version.2,
            MIN_SQLITE_VERSION.0,
            MIN_SQLITE_VERSION.1,
            MIN_SQLITE_VERSION.2
        ));
    }

    let fingerprint = fingerprint(&conn).await?;
    if !fingerprint.is_configuration_database() {
        return Err(format!(
            "'{}' is not a Libra configuration database",
            legacy.display()
        ));
    }

    let staging_path = active.staging.path().to_path_buf();
    let literal = sql_string_literal(&staging_path)?;
    use crate::storage::capture_origin::{ConfigSnapshotMode, authorize_config_snapshot};
    let snapshot_guard = authorize_config_snapshot(
        &conn,
        &staging_path,
        ConfigSnapshotMode::MigrationPrecreatedEmpty {
            expected_identity: active.staging.expected_identity,
        },
    )
    .await
    .map_err(|e| format!("cannot reserve configuration staging file: {e}"))?;
    let ActiveMigration {
        mut staging,
        _lock: lock,
    } = active;
    let validation_fingerprint = fingerprint.clone();
    let legacy_path = legacy.to_path_buf();
    let task_staging_path = staging_path.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // The task owns every resource through snapshot execution, validation and
    // explicit validation-handle closure. Dropping `rx` cancels publication,
    // but never detaches those resources from their cleanup owner.
    tokio::spawn(async move {
        #[cfg(test)]
        pause_before_snapshot_task(&task_staging_path).await;
        #[cfg(test)]
        let mut validation_closed = false;
        let result = crate::internal::db::worker_gate::managed(
            conn.execute_unprepared(&format!("VACUUM INTO {literal}")),
        )
        .await;
        #[cfg(test)]
        let result = if snapshot_failure_requested(&task_staging_path, SnapshotFailure::Sql) {
            Err(sea_orm::DbErr::Custom(
                "injected snapshot SQL failure".to_string(),
            ))
        } else {
            result
        };
        close_connection(conn).await;
        match result {
            Ok(_) if tx.is_closed() => {
                if let Err(error) = staging.cleanup_now() {
                    report_cleanup_failure(&task_staging_path, &error, "cancelled snapshot");
                }
                drop(snapshot_guard);
                drop(lock);
            }
            Ok(_) => {
                // Validation opens the staged file read-only, so the
                // secondary-open reservation must be gone first. Staging and
                // the migration lock remain owned by this task.
                drop(snapshot_guard);
                let validation =
                    validate_snapshot(&task_staging_path, &validation_fingerprint).await;
                #[cfg(test)]
                let validation = if snapshot_failure_requested(
                    &task_staging_path,
                    SnapshotFailure::Validation,
                ) {
                    Err("injected snapshot validation failure".to_string())
                } else {
                    validation
                };
                #[cfg(test)]
                {
                    validation_closed = crate::storage::capture_origin::migration_lifecycle_has(
                        &task_staging_path,
                        crate::storage::capture_origin::MigrationLifecycleEvent::ValidationConnCloseCompleted,
                    );
                }
                match validation {
                    Ok(()) if tx.is_closed() => {
                        if let Err(error) = staging.cleanup_now() {
                            report_cleanup_failure(
                                &task_staging_path,
                                &error,
                                "cancelled validation",
                            );
                        }
                        drop(lock);
                    }
                    Ok(()) => {
                        #[cfg(test)]
                        pause_at(&task_staging_path, MigrationPause::BeforePublication).await;
                        if let Err(Ok(mut active)) = tx.send(Ok(ActiveMigration {
                            staging,
                            _lock: lock,
                        })) {
                            if let Err(error) = active.staging.cleanup_now() {
                                report_cleanup_failure(
                                    &task_staging_path,
                                    &error,
                                    "undeliverable migration",
                                );
                            }
                            drop(active._lock);
                        }
                    }
                    Err(validation_err) => {
                        let cleanup = staging.cleanup_now();
                        if let Err(error) = &cleanup {
                            report_cleanup_failure(&task_staging_path, error, "validation failure");
                        }
                        drop(lock);
                        let error = format!(
                            "cannot validate the migrated snapshot '{}': {validation_err}",
                            task_staging_path.display()
                        );
                        let _ = tx.send(Err((error, cleanup.err())));
                    }
                }
            }
            Err(sql_err) => {
                let cleanup = staging.cleanup_now();
                if let Err(error) = &cleanup {
                    report_cleanup_failure(&task_staging_path, error, "snapshot SQL failure");
                }
                drop(snapshot_guard);
                drop(lock);
                let error = format!(
                    "cannot snapshot '{}' into '{}': {sql_err}",
                    legacy_path.display(),
                    task_staging_path.display()
                );
                let _ = tx.send(Err((error, cleanup.err())));
            }
        }
        #[cfg(test)]
        snapshot_task_finished(&task_staging_path, validation_closed);
    });
    match rx.await {
        Ok(Ok(active)) => Ok(active),
        Ok(Err((error, cleanup))) => {
            let cleanup = cleanup
                .map(|error| format!("; staging cleanup also failed: {error}"))
                .unwrap_or_default();
            Err(format!("{error}{cleanup}"))
        }
        Err(_) => Err(format!(
            "configuration snapshot task ended before returning ownership of '{}'",
            staging_path.display()
        )),
    }
}

/// Prove the staged copy is intact and carries exactly the source's contents.
async fn validate_snapshot(staging: &Path, source: &Fingerprint) -> Result<(), String> {
    match detect_config_path_backend(staging)? {
        crate::storage::StorageBackendKind::Redb => Err(format!(
            "'{}' is in a redb-backed configuration scope and cannot be validated as a legacy SQLite snapshot",
            staging.display()
        )),
        crate::storage::StorageBackendKind::Sqlite => {
            let conn = open_validation_connection(staging).await?;
            let result = validate_snapshot_with_conn(&conn, source, staging).await;
            // The handle MUST be gone before cleanup or rename: Windows refuses
            // either operation while the validation handle remains open.
            close_connection(conn).await;
            result
        }
    }
}

async fn open_validation_connection(staging: &Path) -> Result<DatabaseConnection, String> {
    let opening = schema::open_readonly_connection_for_role(staging, BUSY_TIMEOUT, ROLE);
    #[cfg(test)]
    let result = {
        let mut opening = Box::pin(opening);
        let early = poll_once(&mut opening).await;
        if early.is_none() {
            pause_validation_snapshot(staging, MigrationPause::ValidationEstablish).await;
        }
        match early {
            Some(result) => result,
            None => opening.await,
        }
    };
    #[cfg(not(test))]
    let result = opening.await;
    result.map_err(|error| format!("cannot verify the migrated snapshot: {error}"))
}

async fn validate_snapshot_with_conn(
    conn: &DatabaseConnection,
    source: &Fingerprint,
    staging: &Path,
) -> Result<(), String> {
    // Keep validation on the ordinary pager read path. Besides avoiding an
    // mmap lifetime during close/removal, this makes the test-only xRead
    // checkpoint deterministically observable on platforms that enable mmap.
    crate::internal::db::worker_gate::managed(conn.execute_unprepared("PRAGMA mmap_size=0"))
        .await
        .map_err(|error| format!("cannot disable snapshot mmap validation I/O: {error}"))?;
    crate::internal::db::worker_gate::managed(conn.execute_unprepared("PRAGMA shrink_memory"))
        .await
        .map_err(|error| format!("cannot release snapshot validation page cache: {error}"))?;
    let report = integrity_check_for_validation(conn, staging).await?;
    if report != "ok" {
        return Err(format!(
            "the migrated snapshot failed SQLite's integrity check ({report})"
        ));
    }
    let copy = fingerprint(conn).await?;
    if copy.ledger != source.ledger {
        return Err(
            "the migrated snapshot does not carry the legacy migration receipts verbatim"
                .to_string(),
        );
    }
    if copy.kv_rows != source.kv_rows {
        return Err(format!(
            "the migrated snapshot holds {} configuration entries instead of {}",
            describe_rows(copy.kv_rows),
            describe_rows(source.kv_rows)
        ));
    }
    Ok(())
}

async fn integrity_check_for_validation(
    conn: &DatabaseConnection,
    staging: &Path,
) -> Result<String, String> {
    // Arming happens only after validation has acquired its connection. The
    // next VFS read therefore belongs to this integrity statement, not pool
    // acquisition or SQLite's connection ping.
    #[cfg(test)]
    crate::storage::capture_origin::arm_validation_query(staging);
    #[cfg(not(test))]
    let _ = staging;
    integrity_check(conn).await
}

fn describe_rows(rows: Option<i64>) -> String {
    rows.map_or_else(|| "no config_kv table".to_string(), |rows| rows.to_string())
}

// ---------------------------------------------------------------------------
// SQLite helpers
// ---------------------------------------------------------------------------

async fn fingerprint(conn: &DatabaseConnection) -> Result<Fingerprint, String> {
    Ok(Fingerprint {
        ledger: if relation_exists(conn, "configuration_schema_versions").await? {
            Some(ledger_rows(conn).await?)
        } else {
            None
        },
        kv_rows: if relation_exists(conn, "config_kv").await? {
            Some(count_rows(conn, "config_kv").await?)
        } else {
            None
        },
    })
}

/// `config_kv` is a table in current databases and a view in the pre-ledger
/// compatibility layout, so both spellings count as present.
async fn relation_exists(conn: &DatabaseConnection, name: &str) -> Result<bool, String> {
    for kind in ["table", "view"] {
        if sqlite_schema_contains(conn, kind, name)
            .await
            .map_err(|error| format!("cannot inspect the '{name}' schema entry: {error}"))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn ledger_rows(conn: &DatabaseConnection) -> Result<Vec<(i64, String)>, String> {
    let rows =
        crate::internal::db::worker_gate::managed(conn.query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT version, name FROM configuration_schema_versions ORDER BY version",
        )))
        .await
        .map_err(|error| format!("cannot read the configuration migration receipts: {error}"))?;
    rows.into_iter()
        .map(|row| {
            let version = row
                .try_get::<i64>("", "version")
                .map_err(|error| format!("cannot read a migration receipt version: {error}"))?;
            let name = row
                .try_get::<String>("", "name")
                .map_err(|error| format!("cannot read a migration receipt name: {error}"))?;
            Ok((version, name))
        })
        .collect()
}

async fn count_rows(conn: &DatabaseConnection, relation: &str) -> Result<i64, String> {
    let row =
        crate::internal::db::worker_gate::managed(conn.query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("SELECT COUNT(*) AS row_count FROM {relation}"),
        )))
        .await
        .map_err(|error| format!("cannot count the '{relation}' rows: {error}"))?
        .ok_or_else(|| format!("counting the '{relation}' rows returned no row"))?;
    row.try_get::<i64>("", "row_count")
        .map_err(|error| format!("cannot read the '{relation}' row count: {error}"))
}

async fn integrity_check(conn: &DatabaseConnection) -> Result<String, String> {
    let row = crate::internal::db::worker_gate::managed(conn.query_one_raw(
        Statement::from_string(conn.get_database_backend(), "PRAGMA integrity_check"),
    ))
    .await
    .map_err(|error| format!("cannot run the snapshot integrity check: {error}"))?
    .ok_or_else(|| "the snapshot integrity check returned no row".to_string())?;
    row.try_get::<String>("", "integrity_check")
        .map_err(|error| format!("cannot read the snapshot integrity check result: {error}"))
}

async fn sqlite_version(conn: &DatabaseConnection) -> Result<(u32, u32, u32), String> {
    let row =
        crate::internal::db::worker_gate::managed(conn.query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT sqlite_version() AS version",
        )))
        .await
        .map_err(|error| format!("cannot read the SQLite version: {error}"))?
        .ok_or_else(|| "reading the SQLite version returned no row".to_string())?;
    let raw = row
        .try_get::<String>("", "version")
        .map_err(|error| format!("cannot read the SQLite version: {error}"))?;
    parse_sqlite_version(&raw).ok_or_else(|| format!("unrecognized SQLite version '{raw}'"))
}

fn parse_sqlite_version(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split('.');
    let major = parts.next()?.trim().parse().ok()?;
    let minor = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
    let patch = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
    Some((major, minor, patch))
}

/// Quote a path as a SQL string literal. `VACUUM INTO` takes an expression, so
/// the destination cannot be bound as a parameter.
fn sql_string_literal(path: &Path) -> Result<String, String> {
    let absolute = std::path::absolute(path)
        .map_err(|error| format!("cannot resolve '{}': {error}", path.display()))?;
    let text = absolute.to_str().ok_or_else(|| {
        format!(
            "the configuration directory path '{}' is not valid UTF-8; use a UTF-8 path",
            absolute.display()
        )
    })?;
    Ok(format!("'{}'", text.replace('\'', "''")))
}

/// Close a pool explicitly so its file handles are gone before the rename.
async fn close_connection(conn: DatabaseConnection) {
    if let Err(error) = conn.close().await {
        tracing::debug!(%error, "failed to close a global config migration handle");
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MigrationPause {
    BeforeOpen,
    ValidationEstablish,
    ValidationQuery,
    BeforePublication,
}

#[cfg(test)]
struct SnapshotTaskControl {
    dir: PathBuf,
    pause: MigrationPause,
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    resume: Option<std::sync::mpsc::Receiver<()>>,
    completed: tokio::sync::mpsc::UnboundedSender<SnapshotTaskCompletion>,
    fail_cleanup_with: Option<i32>,
    fail_sql: bool,
    fail_validation: bool,
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum SnapshotFailure {
    Sql,
    Validation,
}

#[cfg(test)]
#[derive(Debug)]
struct SnapshotTaskCompletion {
    path: PathBuf,
    validation_closed: bool,
}

#[cfg(test)]
static SNAPSHOT_TASK_CONTROL: std::sync::Mutex<Option<SnapshotTaskControl>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn migration_pause_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

/// Arm a validation xRead whose release channel is already disconnected.
/// The returned guard restores the process-global fixture before other tests.
#[cfg(test)]
pub(crate) struct DisconnectedValidationReadGuard;

#[cfg(test)]
impl Drop for DisconnectedValidationReadGuard {
    fn drop(&mut self) {
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[cfg(test)]
pub(crate) fn disconnect_validation_read_for_test(dir: &Path) -> DisconnectedValidationReadGuard {
    let (entered, _entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    drop(resume);
    let (completed, _completed_rx) = tokio::sync::mpsc::unbounded_channel();
    *SNAPSHOT_TASK_CONTROL
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(SnapshotTaskControl {
        dir: dir.to_path_buf(),
        pause: MigrationPause::ValidationQuery,
        entered,
        resume: Some(resume_rx),
        completed,
        fail_cleanup_with: None,
        fail_sql: false,
        fail_validation: false,
    });
    DisconnectedValidationReadGuard
}

#[cfg(test)]
async fn poll_once<F: std::future::Future>(
    future: &mut std::pin::Pin<Box<F>>,
) -> Option<F::Output> {
    std::future::poll_fn(
        |context| match std::future::Future::poll(future.as_mut(), context) {
            std::task::Poll::Ready(result) => std::task::Poll::Ready(Some(result)),
            std::task::Poll::Pending => std::task::Poll::Ready(None),
        },
    )
    .await
}

#[cfg(test)]
fn snapshot_dir_matches(path: &Path, dir: &Path) -> bool {
    match (
        path.parent().and_then(|parent| parent.canonicalize().ok()),
        dir.canonicalize().ok(),
    ) {
        (Some(path), Some(dir)) => path == dir,
        _ => path.parent() == Some(dir),
    }
}

#[cfg(test)]
fn pause_control(
    path: &Path,
    pause: MigrationPause,
) -> Option<(
    tokio::sync::mpsc::UnboundedSender<()>,
    std::sync::mpsc::Receiver<()>,
)> {
    let mut control = SNAPSHOT_TASK_CONTROL
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let control = control
        .as_mut()
        .filter(|control| control.pause == pause && snapshot_dir_matches(path, &control.dir))?;
    let resume = control.resume.take()?;
    Some((control.entered.clone(), resume))
}

#[cfg(test)]
fn try_wait_for_pause_release(
    resume: std::sync::mpsc::Receiver<()>,
    pause: MigrationPause,
) -> Result<(), String> {
    match resume.recv_timeout(Duration::from_secs(5)) {
        Ok(()) => Ok(()),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(format!(
            "migration pause release channel closed at {pause:?}"
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("migration pause timed out at {pause:?}"))
        }
    }
}

#[cfg(test)]
fn wait_for_pause_release(resume: std::sync::mpsc::Receiver<()>, pause: MigrationPause) {
    if let Err(error) = try_wait_for_pause_release(resume, pause) {
        panic!("{error}");
    }
}

#[cfg(test)]
async fn pause_at(path: &Path, pause: MigrationPause) {
    let Some((entered, resume)) = pause_control(path, pause) else {
        return;
    };
    let _ = entered.send(());
    tokio::task::spawn_blocking(move || wait_for_pause_release(resume, pause))
        .await
        .unwrap_or_else(|error| panic!("migration pause worker failed at {pause:?}: {error}"));
}

/// Called by the capture-origin VFS wrapper on SQLx's worker thread. No Tokio
/// runtime thread is blocked while SQLite is inside `PRAGMA integrity_check`.
#[cfg(test)]
pub(crate) fn pause_validation_vfs_read(path: &Path) -> Result<(), String> {
    let Some((entered, resume)) = pause_control(path, MigrationPause::ValidationQuery) else {
        return Ok(());
    };
    let _ = entered.send(());
    try_wait_for_pause_release(resume, MigrationPause::ValidationQuery)
}

#[cfg(test)]
fn snapshot_failure_requested(path: &Path, failure: SnapshotFailure) -> bool {
    let control = SNAPSHOT_TASK_CONTROL
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    control.as_ref().is_some_and(|control| {
        path.parent() == Some(control.dir.as_path())
            && match failure {
                SnapshotFailure::Sql => control.fail_sql,
                SnapshotFailure::Validation => control.fail_validation,
            }
    })
}

#[cfg(test)]
async fn pause_before_snapshot_task(path: &Path) {
    pause_at(path, MigrationPause::BeforeOpen).await;
}

#[cfg(test)]
async fn pause_validation_snapshot(path: &Path, pause: MigrationPause) {
    pause_at(path, pause).await;
}

#[cfg(test)]
fn snapshot_task_finished(path: &Path, validation_closed: bool) {
    let control = SNAPSHOT_TASK_CONTROL
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(control) = control.as_ref()
        && path.parent() == Some(control.dir.as_path())
    {
        let _ = control.completed.send(SnapshotTaskCompletion {
            path: path.to_path_buf(),
            validation_closed,
        });
    }
}

// ---------------------------------------------------------------------------
// Staging file
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
enum AnchorConstructionFault {
    ReplaceRegular,
    ReplaceSymlink,
    FailOpen,
}

#[cfg(all(test, unix))]
static ANCHOR_CONSTRUCTION_FAULTS: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, AnchorConstructionFault>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(all(test, unix))]
fn arm_anchor_construction_fault(dir: &Path, fault: AnchorConstructionFault) {
    ANCHOR_CONSTRUCTION_FAULTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(dir.to_path_buf(), fault);
}

/// Deterministic construction-time substitution seam. The creation descriptor
/// remains open in `Staging::create`, pinning the original inode while this
/// hook replaces the live pathname or rejects the anchor open.
#[cfg(all(test, unix))]
fn inject_anchor_construction_fault(path: &Path) -> io::Result<()> {
    let fault = path.parent().and_then(|dir| {
        ANCHOR_CONSTRUCTION_FAULTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(dir)
    });
    let Some(fault) = fault else {
        return Ok(());
    };
    let foreign = path.with_extension("foreign");
    fs::write(&foreign, b"foreign anchor replacement")?;
    match fault {
        AnchorConstructionFault::ReplaceRegular => fs::rename(foreign, path),
        AnchorConstructionFault::ReplaceSymlink => {
            fs::remove_file(path)?;
            std::os::unix::fs::symlink(foreign, path)
        }
        AnchorConstructionFault::FailOpen => {
            fs::rename(foreign, path)?;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected anchor-open failure",
            ))
        }
    }
}

/// Deletes its file on drop unless publication or a single explicit cleanup
/// attempt disarmed it. Cleanup verifies physical identity before removal.
struct Staging {
    path: PathBuf,
    expected_identity: crate::storage::capture_origin::OpenedIdentity,
    disarmed: bool,
    // Unix keeps the original inode alive without any advisory lock. This
    // prevents identifier recycling after an unlink/recreate substitution.
    // Non-Unix platforms deliberately retain no long-lived anchor: Windows
    // relies on its handle sharing/delete isolation instead.
    #[cfg(unix)]
    _identity_anchor: Option<fs::File>,
    #[cfg(test)]
    fail_cleanup_with: Option<i32>,
    #[cfg(test)]
    cleanup_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Staging {
    fn create(dir: &Path) -> Result<Self, String> {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        for _ in 0..1024 {
            let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = dir.join(format!(
                "{TEMP_PREFIX}{}.{nonce:08x}.{sequence:016x}{TEMP_SUFFIX}",
                std::process::id()
            ));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "cannot exclusively create configuration staging file '{}': {error}",
                        path.display()
                    ));
                }
            };
            let expected_identity = match crate::storage::capture_origin::file_opened_identity(
                &file,
            ) {
                Ok(identity) => identity,
                Err(error) => {
                    return Err(format!(
                        "cannot identify configuration staging file '{}': {error}; \
                         cleanup not attempted because file identity is unknown; pathname preserved",
                        path.display()
                    ));
                }
            };
            #[cfg(unix)]
            let identity_anchor = {
                use std::os::unix::fs::OpenOptionsExt;
                let anchored = (|| -> io::Result<fs::File> {
                    #[cfg(test)]
                    inject_anchor_construction_fault(&path)?;
                    let anchor = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(&path)?;
                    if crate::storage::capture_origin::file_opened_identity(&anchor)?
                        != expected_identity
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "staging identity changed while opening its lifetime anchor",
                        ));
                    }
                    Ok(anchor)
                })();
                match anchored {
                    Ok(anchor) => Some(anchor),
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        return Err(format!(
                            "cannot anchor configuration staging file '{}': {error}; \
                             pathname belongs to another object; foreign entry preserved; \
                             cleanup not attempted",
                            path.display()
                        ));
                    }
                    Err(error) => {
                        return Err(format!(
                            "cannot anchor configuration staging file '{}': {error}; \
                             staging ownership could not be established; pathname preserved; \
                             cleanup not attempted",
                            path.display()
                        ));
                    }
                }
            };
            // The creation handle closes only after the Unix read-only anchor
            // has been verified. The anchor itself takes no flock/fcntl lock.
            drop(file);
            #[cfg(test)]
            let fail_cleanup_with = SNAPSHOT_TASK_CONTROL
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .filter(|control| control.dir == dir)
                .and_then(|control| control.fail_cleanup_with);
            return Ok(Self {
                path,
                expected_identity,
                disarmed: false,
                #[cfg(unix)]
                _identity_anchor: identity_anchor,
                #[cfg(test)]
                fail_cleanup_with,
                #[cfg(test)]
                cleanup_attempts: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            });
        }
        Err(format!(
            "cannot allocate a unique configuration staging file in '{}'",
            dir.display()
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Verify the live pathname immediately before adopting the staged copy.
    /// The Unix anchor keeps the originally validated inode pinned through the
    /// final check, rename, permission tightening and directory sync. A known
    /// substitution is preserved and disarms cleanup. As with any pathname
    /// check/rename sequence, a genuinely simultaneous kernel race after the
    /// final identity check remains outside this userspace guarantee.
    fn publish(&mut self, target: &Path) -> io::Result<()> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.disarmed = true;
                #[cfg(unix)]
                self._identity_anchor.take();
                return Err(error);
            }
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            self.disarmed = true;
            #[cfg(unix)]
            self._identity_anchor.take();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "configuration staging path '{}' is not a regular file; foreign entry preserved",
                    self.path.display()
                ),
            ));
        }
        let actual = match crate::storage::capture_origin::read_opened_identity(&self.path) {
            Ok(identity) => identity,
            Err(error) => {
                self.disarmed = true;
                #[cfg(unix)]
                self._identity_anchor.take();
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot verify configuration staging identity for '{}': {error}; foreign entry preserved",
                        self.path.display()
                    ),
                ));
            }
        };
        if actual != self.expected_identity {
            self.disarmed = true;
            #[cfg(unix)]
            self._identity_anchor.take();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "configuration staging file '{}' was replaced; foreign entry preserved",
                    self.path.display()
                ),
            ));
        }

        // If rename fails, leave staging armed so ActiveMigration's Drop can
        // perform one terminal identity-checked cleanup before lock release.
        fs::rename(&self.path, target)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(target, fs::Permissions::from_mode(0o600))?;
            // Durability of the directory entry itself: without this the rename
            // can be lost by a crash even though the file contents survived.
            if let Some(dir) = target.parent()
                && let Ok(handle) = fs::File::open(dir)
            {
                let _ = handle.sync_all();
            }
        }
        self.disarmed = true;
        #[cfg(unix)]
        self._identity_anchor.take();
        Ok(())
    }

    fn cleanup_now(&mut self) -> io::Result<()> {
        if self.disarmed {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.cleanup_attempts
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if crate::storage::capture_origin::migration_lifecycle_active(&self.path) {
                let held = self.path.parent().is_some_and(|dir| {
                    matches!(
                        try_acquire_migration_lock(&dir.join(LOCK_FILE_NAME)),
                        Ok(None)
                    )
                });
                assert!(held, "staging cleanup started without the migration lock");
                crate::storage::capture_origin::record_migration_lifecycle(
                    &self.path,
                    crate::storage::capture_origin::MigrationLifecycleEvent::StagingCleanupStarted,
                );
            }
        }
        let result = self.cleanup_terminal();
        // Keep the original inode pinned through the identity check and
        // pathname removal (or foreign-entry preservation), then release it.
        #[cfg(unix)]
        self._identity_anchor.take();
        result
    }

    fn cleanup_terminal(&mut self) -> io::Result<()> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.disarmed = true;
                return Ok(());
            }
            Err(error) => {
                self.disarmed = true;
                return Err(error);
            }
        };
        // Any cleanup attempt is terminal. In particular, a sharing violation
        // must not lead Drop to retry an unchecked pathname after lock release.
        self.disarmed = true;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "configuration staging path '{}' is not a regular file; foreign entry preserved",
                    self.path.display()
                ),
            ));
        }
        let actual =
            crate::storage::capture_origin::read_opened_identity(&self.path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot verify configuration staging identity for '{}': {error}",
                        self.path.display()
                    ),
                )
            })?;
        if actual != self.expected_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "configuration staging file '{}' was replaced; foreign entry preserved",
                    self.path.display()
                ),
            ));
        }
        #[cfg(test)]
        if let Some(code) = self.fail_cleanup_with.take() {
            return Err(io::Error::from_raw_os_error(code));
        }
        fs::remove_file(&self.path)
    }

    #[cfg(test)]
    fn published(mut self) {
        self.disarmed = true;
        #[cfg(unix)]
        self._identity_anchor.take();
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.disarmed
            && let Err(error) = self.cleanup_now()
        {
            report_cleanup_failure(&self.path, &error, "unconsumed ActiveMigration drop");
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-process lock
// ---------------------------------------------------------------------------

/// Held for the duration of one migration. Dropping it releases the lock.
struct MigrationLock {
    #[allow(dead_code)]
    file: fs::File,
    #[cfg(all(not(unix), not(windows)))]
    path: PathBuf,
    #[cfg(test)]
    _trace: MigrationLockTrace,
}

#[cfg(test)]
struct MigrationLockTrace(PathBuf);

#[cfg(test)]
impl Drop for MigrationLockTrace {
    fn drop(&mut self) {
        crate::storage::capture_origin::record_migration_lock_released(&self.0);
    }
}

impl MigrationLock {
    fn new(file: fs::File, _path: &Path) -> Self {
        Self {
            file,
            #[cfg(all(not(unix), not(windows)))]
            path: _path.to_path_buf(),
            #[cfg(test)]
            _trace: MigrationLockTrace(_path.to_path_buf()),
        }
    }
}

/// Wait for the migration lock, adopting a concurrently published file instead.
///
/// `Ok(None)` means this process must not migrate: either the target appeared
/// while waiting, or the holder outlived the wait budget. The caller
/// distinguishes the two by probing the target once more.
async fn acquire_migration_lock(
    dir: &Path,
    target: &Path,
) -> Result<Option<MigrationLock>, String> {
    let lock_path = dir.join(LOCK_FILE_NAME);
    let deadline = Instant::now()
        .checked_add(LOCK_WAIT_BUDGET)
        .ok_or("configuration migration deadline out of range")?;
    loop {
        if target.exists() {
            return Ok(None);
        }
        if let Some(lock) = try_acquire_migration_lock(&lock_path)? {
            return Ok(Some(lock));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
    }
}

#[cfg(unix)]
fn try_acquire_migration_lock(path: &Path) -> Result<Option<MigrationLock>, String> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| lock_open_error(path, error))?;
    // SAFETY: `flock` operates on a descriptor owned by `file`, which outlives
    // the call. The kernel releases the lock when the descriptor closes, so a
    // crashed holder cannot wedge the migration.
    let acquired = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if acquired == 0 {
        return Ok(Some(MigrationLock::new(file, path)));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
        _ => Err(format!(
            "cannot lock '{}' for the configuration migration: {error}",
            path.display()
        )),
    }
}

#[cfg(windows)]
fn is_windows_migration_contention(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION (32) and ERROR_LOCK_VIOLATION (33) are what a
    // zero-share-mode OpenOptions reports when another migration owns the lock.
    // Rust versions differ in how they map these raw codes, so match both the
    // raw values and PermissionDenied explicitly.
    matches!(error.raw_os_error(), Some(32 | 33)) || error.kind() == io::ErrorKind::PermissionDenied
}

#[cfg(windows)]
fn try_acquire_migration_lock(path: &Path) -> Result<Option<MigrationLock>, String> {
    use std::os::windows::fs::OpenOptionsExt;

    match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        // A zero share mode is released by the kernel on process death and is
        // Windows' equivalent of the advisory lock used on Unix.
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(Some(MigrationLock::new(file, path))),
        Err(error) if is_windows_migration_contention(&error) => Ok(None),
        Err(error) => Err(lock_open_error(path, error)),
    }
}

/// Platforms without a kernel-released lock fall back to an exclusive create
/// plus a stale-age reclaim, which is weaker but still serializes the common
/// case (ADR-GCX-03 step 1).
#[cfg(all(not(unix), not(windows)))]
fn try_acquire_migration_lock(path: &Path) -> Result<Option<MigrationLock>, String> {
    const STALE_LOCK_AGE: Duration = Duration::from_secs(300);

    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
    {
        Ok(file) => Ok(Some(MigrationLock::new(file, path))),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let stale = fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .map(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|elapsed| elapsed > STALE_LOCK_AGE)
                })
                .unwrap_or(false);
            if stale {
                let _ = fs::remove_file(path);
            }
            Ok(None)
        }
        Err(error) => Err(lock_open_error(path, error)),
    }
}

#[cfg(all(not(unix), not(windows)))]
impl Drop for MigrationLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lock_open_error(path: &Path, error: io::Error) -> String {
    format!(
        "cannot open '{}' for the configuration migration lock: {error}",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a real global-configuration database so the migration exercises
    /// the production schema, receipts included, rather than a hand-rolled file.
    async fn seed_configuration_database(path: &Path, entries: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        let conn = schema::create_configuration_database(path, ROLE)
            .await
            .expect("create fixture configuration database");
        for index in 0..entries {
            conn.execute_unprepared(&format!(
                "INSERT INTO config_kv (`key`, `value`, `encrypted`) \
                 VALUES ('fixture.key{index}', 'value{index}', 0)"
            ))
            .await
            .expect("seed fixture entry");
        }
        conn.close().await.expect("close fixture connection");
    }

    async fn read_fingerprint(path: &Path) -> Fingerprint {
        let conn = schema::open_readonly_connection_for_role(path, BUSY_TIMEOUT, ROLE)
            .await
            .expect("open fixture read-only");
        let observed = fingerprint(&conn).await.expect("fingerprint fixture");
        close_connection(conn).await;
        observed
    }

    fn pause_migration_tasks(
        dir: &Path,
        pause: MigrationPause,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<()>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::mpsc::UnboundedReceiver<SnapshotTaskCompletion>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (completed_tx, completed_rx) = tokio::sync::mpsc::unbounded_channel();
        if matches!(
            pause,
            MigrationPause::ValidationEstablish
                | MigrationPause::ValidationQuery
                | MigrationPause::BeforePublication
        ) {
            crate::storage::capture_origin::arm_migration_lifecycle(dir);
        }
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(SnapshotTaskControl {
            dir: dir.to_path_buf(),
            pause,
            entered: entered_tx,
            resume: Some(resume_rx),
            completed: completed_tx,
            fail_cleanup_with: None,
            fail_sql: false,
            fail_validation: false,
        });
        (entered_rx, resume_tx, completed_rx)
    }

    fn pause_snapshot_tasks(
        dir: &Path,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<()>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::mpsc::UnboundedReceiver<SnapshotTaskCompletion>,
    ) {
        pause_migration_tasks(dir, MigrationPause::BeforeOpen)
    }

    fn inject_snapshot_failures(
        dir: &Path,
        fail_cleanup_with: Option<i32>,
        fail_sql: bool,
        fail_validation: bool,
    ) {
        let mut slot = SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let control = slot
            .as_mut()
            .filter(|control| control.dir == dir)
            .expect("snapshot failure control");
        control.fail_cleanup_with = fail_cleanup_with;
        control.fail_sql = fail_sql;
        control.fail_validation = fail_validation;
    }

    fn only_staging_file(dir: &Path) -> PathBuf {
        let staging: Vec<_> = fs::read_dir(dir)
            .expect("read migration directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX)
                    })
            })
            .collect();
        assert_eq!(staging.len(), 1, "unexpected staging files: {staging:?}");
        staging[0].clone()
    }

    fn assert_migration_lock_held(dir: &Path) {
        let lock = try_acquire_migration_lock(&dir.join(LOCK_FILE_NAME))
            .expect("probe held migration lock");
        assert!(lock.is_none(), "cancelled caller released the lock early");
    }

    fn assert_migration_resources_held(dir: &Path, staging: &Path) {
        assert_migration_lock_held(dir);
        let error = crate::storage::capture_origin::install_admission_guard(
            staging,
            crate::storage::capture_origin::OpenLane::Ordinary,
            false,
            false,
            true,
        )
        .expect_err("cancelled caller released Installing early");
        assert!(
            error.to_string().contains("installation in progress"),
            "unexpected admission error: {error}"
        );
    }

    async fn assert_cancelled_snapshot_cleaned(
        dir: &Path,
        target: &Path,
        staging: &Path,
        completed: &mut tokio::sync::mpsc::UnboundedReceiver<SnapshotTaskCompletion>,
        expect_validation: bool,
    ) {
        let finished = tokio::time::timeout(Duration::from_secs(1), completed.recv())
            .await
            .expect("snapshot task did not finish")
            .expect("snapshot completion channel closed");
        assert_eq!(finished.path, staging);
        assert_eq!(finished.validation_closed, expect_validation);
        assert!(!staging.exists(), "cancelled staging file survived");
        assert!(!target.exists(), "cancelled migration published a target");
        let lock = try_acquire_migration_lock(&dir.join(LOCK_FILE_NAME))
            .expect("probe released migration lock")
            .expect("migration lock remains held after task completion");
        drop(lock);
        crate::storage::capture_origin::install_admission_guard(
            staging,
            crate::storage::capture_origin::OpenLane::Ordinary,
            false,
            false,
            true,
        )
        .expect("Installing remains held after task completion");
    }

    fn file_digest(path: &Path) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(fs::read(path).expect("read file"));
        hasher.finalize().to_vec()
    }

    /// The happy path: the copy carries the legacy receipts and entries, and
    /// the legacy file is byte-for-byte untouched (GC-GCX-02).
    #[cfg(windows)]
    #[test]
    fn windows_lock_sharing_and_lock_violations_are_contention() {
        assert!(is_windows_migration_contention(
            &io::Error::from_raw_os_error(32)
        ));
        assert!(is_windows_migration_contention(
            &io::Error::from_raw_os_error(33)
        ));
        // PermissionDenied remains a contention fallback for Rust versions
        // that map sharing/lock violations to that kind, while unrelated
        // errors such as a missing lock directory still fail immediately.
        assert!(is_windows_migration_contention(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "sharing violation mapped to PermissionDenied"
        )));
        assert!(!is_windows_migration_contention(
            &io::Error::from_raw_os_error(2)
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn migration_lock_waits_for_release_instead_of_failing_permission_denied() {
        let dir = tempfile::tempdir().expect("create migration lock directory");
        let lock_path = dir.path().join(LOCK_FILE_NAME);
        let target = dir.path().join("config.db");
        let first = try_acquire_migration_lock(&lock_path)
            .expect("probe migration lock")
            .expect("first migration lock must be acquired");

        let waiter_dir = dir.path().to_path_buf();
        let waiter_target = target.clone();
        let waiter =
            tokio::spawn(async move { acquire_migration_lock(&waiter_dir, &waiter_target).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !waiter.is_finished(),
            "a sharing-violation error must wait rather than fail immediately"
        );
        drop(first);
        let acquired = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must finish after lock release")
            .expect("waiter task must not panic")
            .expect("waiter must not return an error")
            .expect("waiter must acquire the released lock");
        drop(acquired);
    }

    #[tokio::test]
    async fn migration_copies_the_legacy_database_and_never_touches_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra").join("config.db");
        let target = root.path().join(".config").join("libra").join("config.db");
        seed_configuration_database(&legacy, 3).await;
        let before = file_digest(&legacy);
        let source = read_fingerprint(&legacy).await;

        let outcome = migrate_legacy_global_config(&legacy, &target).await;

        assert_eq!(outcome, GlobalConfigMigration::Migrated);
        assert!(target.exists(), "the migrated database must be published");
        assert_eq!(read_fingerprint(&target).await, source);
        assert_eq!(source.kv_rows, Some(3));
        assert_eq!(file_digest(&legacy), before, "legacy file must not change");
    }

    /// A second call adopts the published file instead of copying again, and no
    /// staging file survives either run.
    #[tokio::test]
    async fn migration_is_idempotent_and_leaves_no_staging_file() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra").join("config.db");
        let dir = root.path().join(".config").join("libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;

        assert_eq!(
            migrate_legacy_global_config(&legacy, &target).await,
            GlobalConfigMigration::Migrated
        );
        let published = file_digest(&target);
        assert_eq!(
            migrate_legacy_global_config(&legacy, &target).await,
            GlobalConfigMigration::AlreadyPresent
        );
        assert_eq!(file_digest(&target), published);

        let staging: Vec<_> = fs::read_dir(&dir)
            .expect("read config dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(TEMP_PREFIX))
            .collect();
        assert!(staging.is_empty(), "staging files left behind: {staging:?}");
    }

    /// A file that is not a configuration database is never adopted as one.
    #[tokio::test]
    async fn migration_refuses_a_file_that_is_not_a_configuration_database() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra").join("config.db");
        let target = root.path().join(".config").join("libra").join("config.db");
        fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("create legacy dir");
        fs::write(&legacy, b"this is not a sqlite database").expect("write legacy");

        let outcome = migrate_legacy_global_config(&legacy, &target).await;

        assert!(
            matches!(outcome, GlobalConfigMigration::Failed(_)),
            "{outcome:?}"
        );
        assert!(
            !target.exists(),
            "a rejected source must not publish a target"
        );
        assert_eq!(
            fs::read(&legacy).expect("read legacy"),
            b"this is not a sqlite database"
        );
    }

    /// A SQLite database that carries neither the configuration ledger nor
    /// `config_kv` is a foreign file, not an empty configuration.
    #[tokio::test]
    async fn migration_refuses_a_foreign_sqlite_database() {
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra").join("config.db");
        let target = root.path().join(".config").join("libra").join("config.db");
        fs::create_dir_all(legacy.parent().expect("legacy parent")).expect("create legacy dir");
        // An empty file is a valid (zero-page) SQLite database; the connector
        // deliberately refuses to create one itself.
        fs::write(&legacy, b"").expect("create empty database file");
        let conn = crate::internal::db::open_connection_without_schema_management(
            legacy.to_str().expect("utf-8 fixture path"),
            BUSY_TIMEOUT,
        )
        .await
        .expect("create foreign database");
        conn.execute_unprepared("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)")
            .await
            .expect("create foreign table");
        close_connection(conn).await;

        let outcome = migrate_legacy_global_config(&legacy, &target).await;

        assert!(
            matches!(outcome, GlobalConfigMigration::Failed(_)),
            "{outcome:?}"
        );
        assert!(!target.exists());
    }

    /// Failure injection: an unwritable configuration directory reports a
    /// failure instead of panicking, and leaves the legacy file in place.
    #[cfg(unix)]
    #[tokio::test]
    async fn migration_reports_an_unwritable_configuration_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra").join("config.db");
        let config_home = root.path().join(".config");
        let target = config_home.join("libra").join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&config_home).expect("create config home");
        let before = file_digest(&legacy);
        fs::set_permissions(&config_home, fs::Permissions::from_mode(0o500))
            .expect("make the config home read-only");

        let outcome = migrate_legacy_global_config(&legacy, &target).await;

        // Restore first so the temp dir can always be cleaned up.
        fs::set_permissions(&config_home, fs::Permissions::from_mode(0o700))
            .expect("restore the config home");
        let GlobalConfigMigration::Failed(reason) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert!(
            reason.contains("cannot create the configuration directory"),
            "unexpected reason: {reason}"
        );
        assert!(!target.exists());
        assert_eq!(file_digest(&legacy), before);
    }

    /// The staging guard is what keeps a failed migration from leaving a
    /// partial snapshot next to the real database.
    #[tokio::test]
    async fn staging_is_removed_unless_the_migration_published_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("libra");
        fs::create_dir_all(&dir).expect("create dir");

        let abandoned = Staging::create(&dir).expect("create staging");
        fs::write(abandoned.path(), b"partial").expect("write partial snapshot");
        let abandoned_path = abandoned.path().to_path_buf();
        assert!(
            abandoned_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX))
        );
        drop(abandoned);
        assert!(
            !abandoned_path.exists(),
            "an unpublished snapshot is removed"
        );

        let kept = Staging::create(&dir).expect("create staging");
        fs::write(kept.path(), b"complete").expect("write snapshot");
        let kept_path = kept.path().to_path_buf();
        kept.published();
        assert!(
            kept_path.exists(),
            "a published snapshot survives the guard"
        );
    }

    #[test]
    fn staging_successful_cleanup_is_idempotent_and_disarms_drop() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut staging = Staging::create(root.path()).expect("create staging");
        fs::write(staging.path(), b"snapshot").expect("write staging");
        let path = staging.path().to_path_buf();

        staging.cleanup_now().expect("remove staging");
        assert!(!path.exists());
        staging.cleanup_now().expect("cleanup remains idempotent");
        drop(staging);
        assert!(!path.exists());
    }

    #[test]
    fn staging_absent_file_is_disarmed_without_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut staging = Staging::create(root.path()).expect("create staging");
        let path = staging.path().to_path_buf();
        fs::remove_file(&path).expect("remove fixture staging file");

        staging.cleanup_now().expect("absent staging is clean");
        staging.cleanup_now().expect("absence remains idempotent");
        drop(staging);
        assert!(!path.exists());
    }

    #[test]
    fn staging_failed_cleanup_keeps_lock_and_never_retries_on_drop() {
        let root = tempfile::tempdir().expect("tempdir");
        let lock_path = root.path().join(LOCK_FILE_NAME);
        let lock = try_acquire_migration_lock(&lock_path)
            .expect("open migration lock")
            .expect("acquire migration lock");
        let mut staging = Staging::create(root.path()).expect("create staging");
        fs::write(staging.path(), b"snapshot").expect("write staging");
        staging.fail_cleanup_with = Some(32);
        let path = staging.path().to_path_buf();
        let attempts = staging.cleanup_attempts.clone();

        let error = staging
            .cleanup_now()
            .expect_err("simulated Windows sharing violation must surface");
        assert_eq!(error.raw_os_error(), Some(32));
        assert_migration_lock_held(root.path());
        assert_eq!(fs::read(&path).expect("read retained staging"), b"snapshot");
        assert!(staging.fail_cleanup_with.is_none());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Acquire), 1);

        // If Drop retried after the failed attempt, it would delete this
        // replacement after the cleanup error had already been observed.
        fs::remove_file(&path).expect("remove original fixture");
        fs::write(&path, b"foreign replacement").expect("write replacement");
        drop(staging);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(
            fs::read(&path).expect("read replacement after Drop"),
            b"foreign replacement"
        );
        drop(lock);
        try_acquire_migration_lock(&lock_path)
            .expect("reopen migration lock")
            .expect("migration lock releases only after cleanup owner is gone");

        // A receiver can disappear after a successful send without consuming
        // its ActiveMigration. Field-order Drop must still report cleanup
        // failure before the migration lock is released.
        let lock = try_acquire_migration_lock(&lock_path)
            .expect("open delivery migration lock")
            .expect("acquire delivery migration lock");
        let mut staging = Staging::create(root.path()).expect("create delivery staging");
        staging.fail_cleanup_with = Some(32);
        let delivery_path = staging.path().to_path_buf();
        let delivery_attempts = staging.cleanup_attempts.clone();
        let active = ActiveMigration {
            staging,
            _lock: lock,
        };
        let (tx, rx) =
            tokio::sync::oneshot::channel::<Result<ActiveMigration, (String, Option<io::Error>)>>();
        assert!(tx.send(Ok(active)).is_ok());
        drop(rx);
        let failures = take_cleanup_failures(&delivery_path);
        let failure = failures
            .iter()
            .find(|failure| failure.path == delivery_path)
            .expect("unconsumed delivery cleanup failure");
        assert!(failure.lock_held);
        assert!(failure.error.contains("os error 32"));
        assert_eq!(
            delivery_attempts.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(delivery_path.exists());
        try_acquire_migration_lock(&lock_path)
            .expect("reopen delivery migration lock")
            .expect("delivery lock released after staging drop");
    }

    #[test]
    fn staging_foreign_identity_is_preserved_and_disarms_cleanup() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut staging = Staging::create(root.path()).expect("create staging");
        let path = staging.path().to_path_buf();
        let replacement = root.path().join("foreign-replacement");
        fs::write(&replacement, b"foreign replacement").expect("write sibling replacement");
        let foreign = crate::storage::capture_origin::read_opened_identity(&replacement)
            .expect("foreign identity");
        assert_ne!(foreign, staging.expected_identity);
        fs::rename(&replacement, &path).expect("atomically replace staging");

        let error = staging
            .cleanup_now()
            .expect_err("foreign staging identity must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("foreign entry preserved"));
        assert_eq!(
            fs::read(&path).expect("read preserved replacement"),
            b"foreign replacement"
        );
        staging.cleanup_now().expect("disarmed cleanup is a no-op");
        drop(staging);
        assert_eq!(
            fs::read(&path).expect("replacement survives Drop"),
            b"foreign replacement"
        );

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut staging = Staging::create(root.path()).expect("create anchored staging");
            let path = staging.path().to_path_buf();
            let original = staging.expected_identity;
            let anchor = staging._identity_anchor.as_ref().expect("Unix anchor");
            // Acquiring and immediately releasing a probe lock proves the
            // production anchor itself holds no flock reservation.
            let probe = unsafe { libc::flock(anchor.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(probe, 0, "anchor unexpectedly holds a flock");
            assert_eq!(unsafe { libc::flock(anchor.as_raw_fd(), libc::LOCK_UN) }, 0);
            fs::remove_file(&path).expect("unlink original staging");
            fs::write(&path, b"sequential replacement").expect("recreate staging pathname");
            let replacement = crate::storage::capture_origin::read_opened_identity(&path)
                .expect("sequential replacement identity");
            assert_ne!(
                replacement, original,
                "anchor must prevent original inode recycling"
            );
            let error = staging
                .cleanup_now()
                .expect_err("sequential replacement must be preserved");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            drop(staging);
            assert_eq!(
                fs::read(&path).expect("sequential replacement survives"),
                b"sequential replacement"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_anchor_construction_failures_preserve_foreign_entries() {
        for fault in [
            AnchorConstructionFault::ReplaceRegular,
            AnchorConstructionFault::ReplaceSymlink,
            AnchorConstructionFault::FailOpen,
        ] {
            let root = tempfile::tempdir().expect("anchor construction tempdir");
            arm_anchor_construction_fault(root.path(), fault);
            let error = match Staging::create(root.path()) {
                Ok(_) => panic!("anchor construction fault unexpectedly created staging"),
                Err(error) => error,
            };
            assert!(
                error.contains("pathname preserved") || error.contains("foreign entry preserved"),
                "construction error must report preservation: {error}"
            );
            let path = root.path().join("foreign.anchor").with_file_name(
                fs::read_dir(root.path())
                    .expect("read anchor fixture")
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name())
                    .find(|name| {
                        let name = name.to_string_lossy();
                        name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX)
                    })
                    .expect("substituted foreign pathname"),
            );
            assert_eq!(
                fs::read(&path).expect("foreign entry survives construction failure"),
                b"foreign anchor replacement"
            );
            if matches!(fault, AnchorConstructionFault::ReplaceSymlink) {
                assert!(
                    fs::symlink_metadata(&path)
                        .expect("foreign symlink metadata")
                        .file_type()
                        .is_symlink()
                );
            }
            if matches!(fault, AnchorConstructionFault::ReplaceRegular) {
                assert!(
                    error.contains("pathname belongs to another object"),
                    "{error}"
                );
            }
            if matches!(fault, AnchorConstructionFault::FailOpen) {
                assert!(error.contains("injected anchor-open failure"), "{error}");
            }
        }
    }

    #[cfg(unix)]
    #[allow(clippy::await_holding_lock)]
    async fn assert_publication_substitution_is_preserved(symlink: bool) {
        let _pause_exclusive = migration_pause_lock();
        let _exclusive = crate::storage::capture_origin::test_guard_lock();
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("publication substitution tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create publication substitution directory");
        let (mut entered, resume, _completed) =
            pause_migration_tasks(&dir, MigrationPause::BeforePublication);
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let migration = migrate_legacy_global_config(&legacy, &target);
        tokio::pin!(migration);
        tokio::select! {
            outcome = &mut migration => panic!("migration completed before publication pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        assert!(
            crate::storage::capture_origin::migration_lifecycle_has(
                &staging,
                crate::storage::capture_origin::MigrationLifecycleEvent::ValidationConnCloseCompleted,
            ),
            "substitution must happen after the validation connection closes"
        );
        let foreign = dir.join(if symlink {
            "foreign-symlink-target"
        } else {
            "foreign-regular-replacement"
        });
        fs::write(&foreign, b"foreign publication replacement")
            .expect("write foreign publication replacement");
        if symlink {
            fs::remove_file(&staging)
                .expect("unlink validated staging before symlink substitution");
            std::os::unix::fs::symlink(&foreign, &staging)
                .expect("substitute a foreign symlink for validated staging");
        } else {
            fs::rename(&foreign, &staging)
                .expect("substitute a foreign regular file for validated staging");
        }
        resume.send(()).expect("resume paused publication");
        let outcome = tokio::time::timeout(Duration::from_secs(1), migration)
            .await
            .expect("publication substitution check must not stall");
        let GlobalConfigMigration::Failed(reason) = outcome else {
            panic!("foreign staging substitution unexpectedly published: {outcome:?}");
        };
        assert!(reason.contains("cannot publish"), "{reason}");
        assert!(!target.exists(), "foreign staging reached the target");
        let metadata = fs::symlink_metadata(&staging).expect("preserved foreign entry metadata");
        assert_eq!(metadata.file_type().is_symlink(), symlink);
        assert_eq!(
            fs::read(&staging).expect("read preserved foreign publication entry"),
            b"foreign publication replacement"
        );
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r17_staging_publish_rejects_post_validation_regular_replacement() {
        assert_publication_substitution_is_preserved(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r17_staging_publish_rejects_post_validation_symlink_replacement() {
        assert_publication_substitution_is_preserved(true).await;
    }

    #[test]
    fn concurrent_cleanup_and_lifecycle_recorders_are_scoped_to_their_staging_paths() {
        struct Observation {
            failures: Vec<CleanupFailureRecord>,
            events_before_reset: Vec<crate::storage::capture_origin::MigrationLifecycleEvent>,
            events_after_first_reset:
                Option<Vec<crate::storage::capture_origin::MigrationLifecycleEvent>>,
            events_at_second_barrier:
                Option<Vec<crate::storage::capture_origin::MigrationLifecycleEvent>>,
            lock_error: Option<String>,
        }

        let roots = [
            tempfile::tempdir().expect("first recorder tempdir"),
            tempfile::tempdir().expect("second recorder tempdir"),
        ];
        let dirs = [roots[0].path().join("libra"), roots[1].path().join("libra")];
        let paths = [
            dirs[0].join(format!("{TEMP_PREFIX}first{TEMP_SUFFIX}")),
            dirs[1].join(format!("{TEMP_PREFIX}second{TEMP_SUFFIX}")),
        ];
        for (dir, path) in dirs.iter().zip(&paths) {
            fs::create_dir_all(dir).expect("create recorder directory");
            fs::write(path, b"staging").expect("write recorder staging file");
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let observations = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for index in 0..2 {
                let dir = &dirs[index];
                let path = &paths[index];
                let barrier = barrier.clone();
                workers.push(scope.spawn(move || {
                    crate::storage::capture_origin::arm_migration_lifecycle(dir);
                    let mut lifecycle =
                        Some(crate::storage::capture_origin::MigrationLifecycleReset::new(dir));
                    let (_lock, lock_error) =
                        match try_acquire_migration_lock(&dir.join(LOCK_FILE_NAME)) {
                            Ok(Some(lock)) => (Some(lock), None),
                            Ok(None) => (None, Some("recorder lock was already held".to_string())),
                            Err(error) => (None, Some(error)),
                        };
                    crate::storage::capture_origin::record_migration_lifecycle(
                        path,
                        crate::storage::capture_origin::MigrationLifecycleEvent::StagingCleanupStarted,
                    );
                    report_cleanup_failure(
                        path,
                        &io::Error::from_raw_os_error(32),
                        "concurrent recorder fixture",
                    );
                    barrier.wait();

                    // Workers only collect observations while barriers are
                    // pending. Every assertion runs on the parent after join.
                    let failures = take_cleanup_failures(path);
                    let events_before_reset =
                        crate::storage::capture_origin::migration_lifecycle_events(dir);
                    let events_after_first_reset = if index == 0 {
                        drop(lifecycle.take());
                        Some(crate::storage::capture_origin::migration_lifecycle_events(dir))
                    } else {
                        None
                    };
                    barrier.wait();
                    let events_at_second_barrier = if index == 1 {
                        let events =
                            crate::storage::capture_origin::migration_lifecycle_events(dir);
                        drop(lifecycle.take());
                        Some(events)
                    } else {
                        None
                    };
                    Observation {
                        failures,
                        events_before_reset,
                        events_after_first_reset,
                        events_at_second_barrier,
                        lock_error,
                    }
                }));
            }
            workers
                .into_iter()
                .map(|worker| worker.join().expect("join recorder observation worker"))
                .collect::<Vec<_>>()
        });

        for (index, observation) in observations.into_iter().enumerate() {
            assert_eq!(observation.lock_error, None, "fixture {index} lock");
            assert_eq!(
                observation.failures.len(),
                1,
                "fixture {index} lost its diagnostic"
            );
            assert_eq!(observation.failures[0].path, paths[index]);
            assert!(observation.failures[0].lock_held);
            assert_eq!(
                observation.events_before_reset,
                vec![
                    crate::storage::capture_origin::MigrationLifecycleEvent::StagingCleanupStarted
                ]
            );
            if index == 0 {
                assert_eq!(observation.events_after_first_reset, Some(Vec::new()));
                assert_eq!(observation.events_at_second_barrier, None);
            } else {
                assert_eq!(observation.events_after_first_reset, None);
                assert_eq!(
                    observation.events_at_second_barrier,
                    Some(vec![crate::storage::capture_origin::MigrationLifecycleEvent::StagingCleanupStarted]),
                    "another fixture reset this lifecycle trace"
                );
            }
        }
    }

    async fn assert_cancelled_sql_failure_preserves_cleanup_diagnostic() {
        let root = tempfile::tempdir().expect("SQL failure tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create SQL failure directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, mut completed) = pause_snapshot_tasks(&dir);
        inject_snapshot_failures(&dir, Some(32), true, false);
        let mut migration = Box::pin(migrate_legacy_global_config(&legacy, &target));
        tokio::select! {
            outcome = &mut migration => panic!("SQL failure migration completed before pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        drop(migration);
        resume.send(()).expect("resume injected SQL failure");
        let finished = tokio::time::timeout(Duration::from_secs(1), completed.recv())
            .await
            .expect("SQL failure task timeout")
            .expect("SQL failure completion");
        assert_eq!(finished.path, staging);
        assert!(!finished.validation_closed);
        assert!(staging.exists(), "injected cleanup failure retains staging");
        let failures = take_cleanup_failures(&staging);
        let failure = failures
            .iter()
            .find(|failure| failure.path == staging)
            .expect("SQL failure cleanup diagnostic");
        assert!(failure.lock_held);
        assert!(failure.error.contains("os error 32"));
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        assert_eq!(
            migrate_legacy_global_config(&legacy, &target).await,
            GlobalConfigMigration::Migrated
        );
    }

    async fn assert_cancelled_validation_failure_preserves_cleanup_diagnostic() {
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("validation failure tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create validation failure directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, mut completed) =
            pause_migration_tasks(&dir, MigrationPause::ValidationEstablish);
        inject_snapshot_failures(&dir, Some(32), false, true);
        let mut migration = Box::pin(migrate_legacy_global_config(&legacy, &target));
        tokio::select! {
            outcome = &mut migration => panic!("validation failure migration completed before pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        drop(migration);
        resume.send(()).expect("resume injected validation failure");
        let finished = tokio::time::timeout(Duration::from_secs(1), completed.recv())
            .await
            .expect("validation failure task timeout")
            .expect("validation failure completion");
        assert_eq!(finished.path, staging);
        assert!(finished.validation_closed);
        assert!(staging.exists(), "injected cleanup failure retains staging");
        let failures = take_cleanup_failures(&staging);
        let failure = failures
            .iter()
            .find(|failure| failure.path == staging)
            .expect("validation failure cleanup diagnostic");
        assert!(failure.lock_held);
        assert!(failure.error.contains("os error 32"));
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        assert_eq!(
            migrate_legacy_global_config(&legacy, &target).await,
            GlobalConfigMigration::Migrated
        );
    }

    #[tokio::test]
    // The test-wide admission lock intentionally spans the deterministic pauses.
    #[allow(clippy::await_holding_lock)]
    async fn migration_cancellation_before_secondary_open_cleans_up() {
        let _pause_exclusive = migration_pause_lock();
        let _exclusive = crate::storage::capture_origin::test_guard_lock();
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create target directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, mut completed) = pause_snapshot_tasks(&dir);
        let mut migration = Box::pin(migrate_legacy_global_config(&legacy, &target));
        tokio::select! {
            outcome = &mut migration => panic!("migration completed before pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        assert_eq!(fs::metadata(&staging).expect("staging metadata").len(), 0);
        drop(migration);
        assert_migration_resources_held(&dir, &staging);
        resume.send(()).expect("resume pre-open pause");
        assert_cancelled_snapshot_cleaned(&dir, &target, &staging, &mut completed, false).await;
        assert_cancelled_sql_failure_preserves_cleanup_diagnostic().await;
    }

    #[tokio::test]
    // The test-wide admission lock intentionally spans the deterministic pauses.
    #[allow(clippy::await_holding_lock)]
    async fn migration_cancellation_after_secondary_open_cleans_up() {
        let _pause_exclusive = migration_pause_lock();
        let _exclusive = crate::storage::capture_origin::test_guard_lock();
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create target directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, mut completed) = pause_snapshot_tasks(&dir);
        let mut migration = Box::pin(migrate_legacy_global_config(&legacy, &target));
        tokio::select! {
            outcome = &mut migration => panic!("migration completed before pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        let secondary = crate::storage::capture_origin::sqr105::Release::new(
            &crate::storage::capture_origin::sqr105::SNAPSHOT,
            &staging,
        );
        resume.send(()).expect("resume pre-open pause");
        let mut secondary_wait = tokio::task::spawn_blocking(move || {
            secondary.entered();
            secondary
        });
        let secondary = tokio::select! {
            outcome = &mut migration => panic!("migration completed before secondary-open pause: {outcome:?}"),
            secondary = &mut secondary_wait => secondary.expect("secondary-open pause task"),
        };
        assert!(staging.exists(), "secondary xOpen did not create staging");
        drop(migration);
        assert_migration_resources_held(&dir, &staging);
        drop(secondary);
        assert_cancelled_snapshot_cleaned(&dir, &target, &staging, &mut completed, false).await;
    }

    #[allow(clippy::await_holding_lock)]
    async fn assert_cancelled_during_validation(pause: MigrationPause) {
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create target directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, mut completed) = pause_migration_tasks(&dir, pause);
        let mut migration = Box::pin(migrate_legacy_global_config(&legacy, &target));
        tokio::select! {
            outcome = &mut migration => panic!("migration completed before {pause:?}: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        assert!(fs::metadata(&staging).expect("staging metadata").len() > 0);
        assert!(!target.exists(), "validation published the target early");
        drop(migration);
        assert_migration_lock_held(&dir);
        resume.send(()).expect("resume validation pause");
        assert_cancelled_snapshot_cleaned(&dir, &target, &staging, &mut completed, true).await;
        if pause == MigrationPause::ValidationQuery {
            use crate::storage::capture_origin::MigrationLifecycleEvent as Event;
            assert_eq!(
                crate::storage::capture_origin::migration_lifecycle_events(&dir),
                vec![
                    Event::ValidationIntegrityVfsRead,
                    Event::ValidationConnCloseCompleted,
                    Event::StagingCleanupStarted,
                    Event::MigrationLockReleased,
                ]
            );
            assert_eq!(
                crate::storage::capture_origin::validation_callback_error(&staging),
                None,
                "a successful validation callback must not retain an error"
            );
        }
    }

    async fn assert_validation_callback_disconnect_returns_sqlite_error() {
        let _reset = crate::storage::capture_origin::GuardReset;
        let root = tempfile::tempdir().expect("callback disconnect tempdir");
        let legacy = root.path().join(".libra/config.db");
        let dir = root.path().join(".config/libra");
        let target = dir.join("config.db");
        seed_configuration_database(&legacy, 1).await;
        fs::create_dir_all(&dir).expect("create callback disconnect directory");
        let _lifecycle = crate::storage::capture_origin::MigrationLifecycleReset::new(&dir);
        let (mut entered, resume, _completed) =
            pause_migration_tasks(&dir, MigrationPause::ValidationQuery);
        let migration = migrate_legacy_global_config(&legacy, &target);
        tokio::pin!(migration);
        tokio::select! {
            outcome = &mut migration => panic!("callback migration completed before pause: {outcome:?}"),
            entered = entered.recv() => assert_eq!(entered, Some(())),
        }
        let staging = only_staging_file(&dir);
        drop(resume);
        let outcome = tokio::time::timeout(Duration::from_secs(1), migration)
            .await
            .expect("callback disconnect must not stall or abort the migration");
        assert!(
            matches!(outcome, GlobalConfigMigration::Failed(_)),
            "disconnected validation callback must fail migration: {outcome:?}"
        );
        let callback = crate::storage::capture_origin::validation_callback_error(&staging)
            .expect("worker-side callback error recorded for Rust assertions");
        assert!(callback.contains("release channel closed"), "{callback}");
        assert!(!target.exists());
        assert!(!staging.exists());
        *SNAPSHOT_TASK_CONTROL
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn migration_cancellation_during_validation_establishment_closes_and_cleans_up() {
        let _pause_exclusive = migration_pause_lock();
        let _exclusive = crate::storage::capture_origin::test_guard_lock();
        assert_cancelled_during_validation(MigrationPause::ValidationEstablish).await;
        assert_cancelled_validation_failure_preserves_cleanup_diagnostic().await;
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn migration_cancellation_during_active_validation_query_closes_and_cleans_up() {
        let _pause_exclusive = migration_pause_lock();
        let _exclusive = crate::storage::capture_origin::test_guard_lock();
        assert_cancelled_during_validation(MigrationPause::ValidationQuery).await;
        assert_validation_callback_disconnect_returns_sqlite_error().await;
    }

    #[test]
    fn parse_sqlite_version_accepts_partial_and_rejects_garbage() {
        assert_eq!(parse_sqlite_version("3.27.0"), Some((3, 27, 0)));
        assert_eq!(parse_sqlite_version("3.53.4"), Some((3, 53, 4)));
        assert_eq!(parse_sqlite_version("3.45"), Some((3, 45, 0)));
        assert_eq!(parse_sqlite_version("3"), Some((3, 0, 0)));
        assert_eq!(parse_sqlite_version("not-a-version"), None);
        assert!((3, 26, 9) < MIN_SQLITE_VERSION);
        assert!((3, 27, 0) >= MIN_SQLITE_VERSION);
    }

    #[test]
    fn sql_string_literal_quotes_and_escapes_the_destination() {
        let root = tempfile::tempdir().expect("tempdir");
        let quoted = root.path().join("o'brien").join("config.db.tmp");
        let literal = sql_string_literal(&quoted).expect("literal");
        assert!(literal.starts_with('\'') && literal.ends_with('\''));
        assert!(literal.contains("o''brien"), "unescaped quote in {literal}");
    }
}
