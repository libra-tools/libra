//! SQLite connection bootstrapping and schema migration.
//!
//! Responsibilities:
//! - Open SQLite databases under `.libra/libra.db` (per-repo) and
//!   `~/.libra/config.db` (global), cached by path.
//! - Bootstrap the schema from the embedded `sqlite_20260309_init.sql`.
//! - Run idempotent schema upgrades only from explicit creation / upgrade paths:
//!   - `ensure_config_kv_schema` adds the `config_kv` table to old DBs.
//!   - `ensure_ai_projection_schema` adds the AI projection tables (using
//!     the bootstrap section delimited by `BEGIN/END AI PROJECTION SCHEMA`).
//!   - [`ensure_ai_runtime_contract_schema`] applies Phase 0 contract DDL.
//!   - [`migration::run_builtin_migrations`] (CEX-12.5) applies every
//!     versioned migration registered in
//!     [`migration::builtin_migrations`]. Future schema changes (CEX-13b /
//!     CEX-15 / CEX-16) **must** add a [`migration::Migration`] there
//!     instead of introducing a new ad-hoc `ensure_*_schema` helper.
//! - Provide a process-wide cache (`TEST_DB_CONNECTIONS`) keyed by absolute
//!   path so concurrent callers share a single sea-orm `DbConn` per database
//!   (matching SQLite's "one writer at a time" model).
//!
//! Hash and ref invariants are not enforced here; that work lives in the
//! `reference` model and `branch`/`tag` modules.

pub mod migration;
pub mod schema;

use std::{
    io,
    io::{Error as IOError, ErrorKind},
    path::Path,
    time::Duration,
};

pub use schema::{
    DatabaseRole, create_database_for_role, establish_connection_for_role,
    establish_connection_with_busy_timeout_for_role,
    establish_connection_with_lock_timeout_for_role, inspect_database_schema_for_role,
    upgrade_database_schema_for_role,
};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbConn, DbErr, Statement,
    TransactionError, TransactionTrait,
};

use crate::utils::path;

/// Local SQLite connections live until their pool closes. SQLx 0.9.0 publishes
/// an idle connection before incrementing `num_idle`; a concurrent acquisition
/// can transiently underflow that count. Its reaper snapshots the count as an
/// unbounded, non-yielding loop, which can strand runtime shutdown forever.
/// Disable both timers to avoid spawning that reaper. Keep connection limits
/// and acquisition timeouts supplied by each caller (SeaORM defaults to one).
pub fn sqlite_pool_options(
    options: sea_orm::sqlx::sqlite::SqlitePoolOptions,
) -> sea_orm::sqlx::sqlite::SqlitePoolOptions {
    options.idle_timeout(None).max_lifetime(None)
}

/// Result of applying repository database schema upgrades.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaUpgradeReport {
    pub previous_version: Option<i64>,
    pub current_version: Option<i64>,
    pub latest_version: Option<i64>,
    pub applied_versions: Vec<i64>,
}

/// Compatibility between an on-disk database and this Libra build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaCompatibility {
    Compatible {
        current_version: Option<i64>,
        latest_version: Option<i64>,
    },
    UpgradeRequired {
        current_version: Option<i64>,
        latest_version: i64,
    },
    UnsupportedFuture {
        current_version: i64,
        latest_version: Option<i64>,
    },
}

// #[cfg(not(test))]
// use tokio::sync::OnceCell;

/// Normalize a file path for use in a SQLite connection string.
///
/// Boundary conditions:
/// - On Windows, strips the `\\?\` extended-length prefix and converts
///   backslashes to forward slashes so sqlx accepts the URL. Canonical paths
///   may spell the prefix with either slash style and the UNC marker in any
///   ASCII case.
/// - On Unix, returns the input unchanged (allocation-only).
fn normalize_path_for_sqlite(db_path: &str) -> String {
    #[cfg(windows)]
    {
        // Strip the verbatim prefix *after* slash normalization. Otherwise a
        // canonical //?/C:/... path leaves '?' in the SQLite connection URL,
        // which sqlx parses as the start of query parameters.
        let path = db_path.replace('\\', "/");
        if let Some(rest) = path.strip_prefix("//?/") {
            let is_unc = rest
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"UNC/"));
            if is_unc {
                format!("//{}", rest.get(4..).unwrap_or_default())
            } else {
                rest.to_string()
            }
        } else {
            path
        }
    }
    #[cfg(not(windows))]
    {
        db_path.to_string()
    }
}

/// Build a SQLite connection URL for `db_path`.
///
/// The path is normalized for SQLite URL syntax before formatting.
pub fn sqlite_url_for_path(db_path: &Path) -> String {
    sqlite_url_for_path_with_query(db_path, "")
}

/// Build a SQLite connection URL for `db_path` with an optional query string.
///
/// `query` may include a leading `?` or omit it; an empty query (including a
/// lone `?`) produces no trailing `?`.
pub fn sqlite_url_for_path_with_query(db_path: &Path, query: &str) -> String {
    let normalized_path = normalize_path_for_sqlite(&db_path.to_string_lossy());
    let query = query.strip_prefix('?').unwrap_or(query);
    if query.is_empty() {
        format!("sqlite://{normalized_path}")
    } else {
        format!("sqlite://{normalized_path}?{query}")
    }
}

/// Return the literal filename passed to SQLite.
///
/// On Windows, paths near the legacy Win32 limit are promoted to their
/// extended-length spelling so SQLite can open the database together with its
/// `-journal`, `-wal`, and `-shm` sidecars even when `LongPathsEnabled=0`.
pub fn sqlite_filename_for_path(db_path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        const SQLITE_SIDECAR_MARGIN: usize = 16;
        let absolute = match std::path::absolute(db_path) {
            Ok(path) => path,
            Err(_) => db_path.to_path_buf(),
        };
        crate::utils::path_ntfs::to_extended_length_path_if_needed_with_margin(
            &absolute,
            SQLITE_SIDECAR_MARGIN,
        )
    }
    #[cfg(not(windows))]
    {
        db_path.to_path_buf()
    }
}

#[cfg(test)]
#[test]
fn sqlite_url_helpers_append_optional_query() {
    let path = Path::new("repo").join("libra.db");
    assert_eq!(sqlite_url_for_path(&path), "sqlite://repo/libra.db");
    assert_eq!(
        sqlite_url_for_path_with_query(&path, ""),
        "sqlite://repo/libra.db"
    );
    assert_eq!(
        sqlite_url_for_path_with_query(&path, "?"),
        "sqlite://repo/libra.db"
    );
    assert_eq!(
        sqlite_url_for_path_with_query(&path, "mode=ro"),
        "sqlite://repo/libra.db?mode=ro"
    );
    assert_eq!(
        sqlite_url_for_path_with_query(&path, "?mode=ro"),
        "sqlite://repo/libra.db?mode=ro"
    );
}

#[cfg(all(test, windows))]
#[test]
fn windows_sqlite_paths_drop_verbatim_prefix_before_url_parsing() {
    assert_eq!(
        normalize_path_for_sqlite(r"\\?\C:\Users\example\repo\.libra\libra.db"),
        "C:/Users/example/repo/.libra/libra.db"
    );
    assert_eq!(
        normalize_path_for_sqlite("//?/C:/Users/example/repo/.libra/libra.db"),
        "C:/Users/example/repo/.libra/libra.db"
    );
    assert_eq!(
        normalize_path_for_sqlite(r"\\?\UNC\server\share\repo\libra.db"),
        "//server/share/repo/libra.db"
    );
    assert_eq!(
        normalize_path_for_sqlite(r"\\?\unc\server\share\repo\libra.db"),
        "//server/share/repo/libra.db"
    );
    assert_eq!(
        normalize_path_for_sqlite("//?/unc/server/share/repo/libra.db"),
        "//server/share/repo/libra.db"
    );
}

#[cfg(all(test, windows))]
#[test]
fn windows_sqlite_url_helpers_drop_verbatim_prefixes() {
    assert_eq!(
        sqlite_url_for_path(Path::new(r"\\?\C:\Users\example\repo\.libra\libra.db")),
        "sqlite://C:/Users/example/repo/.libra/libra.db"
    );
    assert_eq!(
        sqlite_url_for_path_with_query(
            Path::new(r"\\?\UNC\server\share\repo\libra.db"),
            "?mode=ro"
        ),
        "sqlite:////server/share/repo/libra.db?mode=ro"
    );
}

/// Establish a connection to the database with the default 30-second busy timeout.
///
/// Functional scope: opens the file and brings its schema up to date,
/// automatically applying any pending built-in migrations (see
/// [`schema::upgrade_connection_for_role`]). Opening the database is therefore
/// sufficient to upgrade it — there is no separate explicit upgrade step.
///
/// Boundary conditions:
/// - Returns `IOError(NotFound)` if the database file does not exist on disk.
/// - A schema *newer* than this binary supports is surfaced as `IOError::other`
///   with an "install a newer Libra binary" hint (it cannot be migrated down).
pub async fn establish_connection(db_path: &str) -> Result<DatabaseConnection, IOError> {
    establish_connection_with_busy_timeout(db_path, DEFAULT_CONNECTION_TIMEOUT).await
}

/// The busy timeout and open budget of an ordinary connection.
pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Establish a SQLite connection with a caller-specified busy timeout.
///
/// The timeout bounds the whole open as well: it is also the pool's
/// connect/acquire timeout, so a caller with a hard deadline (the managed hook
/// hot path) never waits longer for any part of it. Like
/// [`establish_connection`], it brings the schema up to date by applying any
/// pending migrations on open. Callers that only want to give up quickly on
/// lock contention use [`establish_connection_with_lock_timeout`] instead.
pub async fn establish_connection_with_busy_timeout(
    db_path: &str,
    busy_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    establish_connection_with_busy_timeout_for_role(db_path, busy_timeout, DatabaseRole::Repository)
        .await
}

/// Establish a SQLite connection whose `lock_timeout` bounds only waits for
/// another connection's lock, while opening keeps the ordinary 30-second
/// budget (or `lock_timeout`, if that is longer).
///
/// For best-effort/background work that should fail fast on lock contention
/// but must not fail merely because opening was slow: every fresh connection
/// loads the full schema (its `synchronous = FULL` pragma requires it), which
/// can take far longer than a short lock wait on a loaded host. A lock held by
/// another connection still fails the open after `lock_timeout`. Like
/// [`establish_connection`], it applies pending migrations on open.
pub async fn establish_connection_with_lock_timeout(
    db_path: &str,
    lock_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    establish_connection_with_lock_timeout_for_role(db_path, lock_timeout, DatabaseRole::Repository)
        .await
}

/// Open the repository database (`libra.db`) with a caller-specified busy timeout.
///
/// Capture catalog I/O does not use this entry. Capture modules keep
/// repository metadata on this connection and open `.libra/private/capture.db`
/// separately.
pub async fn open_repository_with_busy_timeout(
    db_path: &str,
    busy_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    establish_connection_with_busy_timeout(db_path, busy_timeout).await
}

/// Open the repository database (`libra.db`) with a lock-only timeout.
///
/// See [`open_repository_with_busy_timeout`]. The open budget stays the
/// ordinary connection timeout; `lock_timeout` bounds only lock waits.
pub async fn open_repository_with_lock_timeout(
    db_path: &str,
    lock_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    establish_connection_with_lock_timeout(db_path, lock_timeout).await
}

/// Open a SQLite connection WITHOUT inspecting or migrating the schema.
///
/// For best-effort READ paths that must never mutate the store they read
/// (W5-09 / Codex r12: the fresh-connection config-cascade reader opens
/// per-lookup connections with a 200 ms busy timeout — letting that path
/// apply pending migrations under such a timeout could half-apply or
/// spuriously fail against a concurrent writer). Callers own the
/// consequence: a query may fail against an incompatible schema and must
/// treat that as a read failure, not as "no value".
pub async fn open_connection_without_schema_management(
    db_path: &str,
    busy_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    // A caller selecting a short SQLite busy timeout (notably the managed
    // hook hot path) must not still wait for SeaORM's independent default
    // pool-acquire timeout before that pragma can take effect.
    open_connection_without_schema_management_within(db_path, busy_timeout, busy_timeout).await
}

/// [`open_connection_without_schema_management`] with the pool's
/// connect/acquire timeout (`open_timeout`) independent of SQLite's busy
/// timeout.
pub(crate) async fn open_connection_without_schema_management_within(
    db_path: &str,
    busy_timeout: Duration,
    open_timeout: Duration,
) -> Result<DatabaseConnection, IOError> {
    crate::utils::util::check_protected_repository_path(Path::new(db_path))?;
    if !Path::new(db_path).exists() {
        return Err(IOError::new(
            ErrorKind::NotFound,
            "Database file does not exist.",
        ));
    }

    let filename = sqlite_filename_for_path(Path::new(db_path));
    let mut option = ConnectOptions::new("sqlite://libra-core-database");
    option.sqlx_logging(false); // TODO use better option
    option.connect_timeout(open_timeout);
    option.map_sqlx_sqlite_pool_opts(sqlite_pool_options);
    // Recovery-critical durability (lore.md 2.6 / _general.md §12): the
    // sequencer, refs, reflog, and config all live here, so every commit MUST
    // reach disk — pin `synchronous = FULL` explicitly rather than relying on
    // SQLite's journal-mode-dependent default (a future WAL adoption would
    // silently drop it to NORMAL). The `--sync-data` switch never weakens it.
    // POOL SIZE — an invariant callers must know about. sea-orm pins SQLite
    // pools to `max_connections(1)` whenever the caller leaves it unset, and
    // this code leaves it unset deliberately: one connection is what makes
    // read-then-write sequences safe without a second serialization layer
    // (see `begin_write_transaction`). The consequence is that the single
    // connection is a process-wide resource, so:
    //
    //   NEVER make a BLOCKING call on a runtime worker thread while a pooled
    //   connection may be checked out or in the middle of being returned.
    //
    // sqlx returns a connection by SPAWNING a task; a spawn from inside a
    // poll lands in that worker's non-stealable LIFO slot, so blocking the
    // worker strands the return and every other DB user in the process waits
    // out the acquire timeout. `libra service`'s dirty-mark handler wedged
    // exactly this way (it took a blocking `flock` right after a query) and
    // now takes that lock via `spawn_blocking`. Raising the pool size would
    // change SQLite read-then-write contention semantics product-wide and is
    // deliberately NOT done as a side effect of that fix.
    option.map_sqlx_sqlite_opts(move |sqlx_opts| {
        sqlx_opts
            .filename(&filename)
            .busy_timeout(busy_timeout)
            .synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Full)
    });
    Database::connect(option)
        .await
        .map_err(|err| IOError::other(format!("Database connection error: {err:?}")))
}
// #[cfg(not(test))]
// static DB_CONN: OnceCell<DbConn> = OnceCell::const_new();

// /// Get global database connection instance (singleton)
// #[cfg(not(test))]
// pub async fn get_db_conn_instance() -> &'static DbConn {
//     DB_CONN
//         .get_or_init(|| async { get_db_conn().await.unwrap() })
//         .await
// }

// #[cfg(test)]
// #[cfg(test)]
use std::collections::HashMap;
//#[cfg(test)]
//use std::ops::Deref;
// #[cfg(test)]
use std::path::PathBuf;

use once_cell::sync::Lazy;
// #[cfg(test)]
use tokio::sync::Mutex;

/// Shared sea-orm connections cached by absolute database path.
///
/// Despite the historical `TEST_` prefix, this cache is used in production
/// too. Sharing one connection per file matches SQLite's lock model and lets
/// callers run multiple concurrent reads without re-opening the file.
static TEST_DB_CONNECTIONS: Lazy<Mutex<HashMap<PathBuf, DbConn>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Lookup-or-create routine for [`TEST_DB_CONNECTIONS`].
///
/// Functional scope:
/// - Verifies the file exists; missing files evict any stale cache entry and
///   return `IOError(NotFound)`.
/// - Returns a clone of the cached `DbConn` on hit.
/// - On miss, opens a new connection — automatically upgrading the schema to
///   this build via [`establish_connection`] — and re-acquires the lock to
///   publish it. The double-check pattern is used to avoid two threads racing
///   to install the same connection.
async fn get_or_init_db_conn_instance(db_path: PathBuf) -> io::Result<DbConn> {
    let mut connections = TEST_DB_CONNECTIONS.lock().await;

    if !db_path.exists() {
        connections.remove(&db_path);
        return Err(IOError::new(
            ErrorKind::NotFound,
            format!("Database file does not exist: {}", db_path.display()),
        ));
    }

    if !schema_upgrade_allowed() {
        drop(connections);
        return open_database_without_migrations(&db_path).await;
    }

    if let Some(conn) = connections.get(&db_path) {
        let conn = conn.clone();
        drop(connections);
        // The fence must hold for CACHED connections too (W2 r5 #6): a
        // long-lived process (the `libra code` server) whose cache predates
        // another process's migration would otherwise keep writing under a
        // schema its code does not know. One indexed MAX() on a tiny table
        // per hit; an upgrade requirement or a future schema evicts the
        // entry and re-resolves.
        //
        // SCOPE of the guarantee: this fences every acquisition THROUGH THIS
        // CACHE. A different (old) binary is fenced by its own open-time
        // check at its next connect; a connection handle an old process
        // already holds is inherently beyond any new binary's reach — the
        // migration protocol's claim-first transaction is what bounds the
        // damage there (a schema rebuild fails the old writer's statements
        // rather than accepting them).
        match inspect_database_schema_for_connection(&conn).await {
            Ok(SchemaCompatibility::Compatible { .. }) => return Ok(conn),
            // PROVEN incompatibility: evict, and CLOSE the shared pool so
            // every already-returned clone is refused too (W2 r7 #4). The
            // close is spawned: `Pool::close` marks the pool closed at once
            // (clones fail from that moment) but then WAITS for outstanding
            // connections — awaiting that here while another task holds an
            // open transaction on this pool would deadlock the process.
            Ok(_) => {
                let mut connections = TEST_DB_CONNECTIONS.lock().await;
                let evicted = connections.remove(&db_path);
                drop(connections);
                // The pool must be MARKED closed before this function
                // returns, or a concurrent holder of an evicted clone can
                // still execute SQL in the window before a spawned task runs
                // (W2 r8 #3). `Pool::close` marks the pool on its FIRST poll
                // and only then waits for outstanding connections — so a
                // zero-duration timeout polls it exactly once: the marking is
                // synchronous with this call, every clone's next statement is
                // refused from here on, and the drain (which can only end
                // when open transactions conclude — awaiting it inline
                // deadlocks) is abandoned to the connections' own drops.
                if let Some(stale) = evicted {
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_millis(0), stale.close())
                            .await;
                }
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(0), conn.close()).await;
                // Fall through: re-establish, which re-checks and either
                // upgrades or reports the future schema with its hint.
            }
            // A FAILED inspection is not evidence of incompatibility — a
            // legitimate writer's open transaction makes this read report
            // BUSY, and evicting (let alone closing) on that would tear the
            // pool out from under the writer. Hand back the cached
            // connection; the next acquisition re-checks.
            Err(_) => {
                // Callers can reach this from metadata diagnostics. Do not
                // turn a malformed database path or driver error into a log
                // disclosure merely because the cached connection is kept.
                tracing::debug!(
                    "schema re-check on a cached connection failed transiently; keeping it"
                );
                return Ok(conn);
            }
        }
    } else {
        drop(connections);
    }

    let conn = get_db_conn_for_path(&db_path).await?;

    let mut connections = TEST_DB_CONNECTIONS.lock().await;
    if let Some(existing) = connections.get(&db_path) {
        return Ok(existing.clone());
    }
    connections.insert(db_path, conn.clone());
    Ok(conn)
}

/// The one statement that turns SQLite's DEFERRED `BEGIN` into a write
/// transaction without writing anything: any DML acquires the database write
/// lock before it evaluates its `WHERE`, so a clause that matches no row still
/// takes the lock and still changes nothing. `config_kv` is created by the
/// bootstrap schema, so it exists in every repository database.
const ACQUIRE_WRITE_LOCK_SQL: &str = "UPDATE `config_kv` SET `id` = `id` WHERE 0";

/// Begin a transaction that already holds SQLite's write lock.
///
/// SQLite will NOT run the busy handler for a transaction that holds a read
/// lock and then asks for the write lock: two such upgraders could deadlock
/// each other, so it returns `SQLITE_BUSY` ("database is locked") immediately
/// and `busy_timeout` never applies. A transaction that reads before it writes
/// — the natural shape of "look up the ref, then move it" — therefore FAILS
/// outright whenever another process happens to be writing, instead of waiting
/// its turn. Two worktrees rebasing at the same moment hit exactly this.
///
/// sea-orm cannot emit `BEGIN IMMEDIATE` for SQLite (`set_transaction_config`
/// warns and ignores both isolation level and access mode), so the equivalent
/// is a no-op write as the transaction's FIRST statement: the lock is acquired
/// while no read lock is held, which is the case the busy handler DOES cover,
/// so a losing writer queues for its `busy_timeout` instead of erroring.
///
/// Use this for any transaction that reads before it writes. A transaction
/// whose first statement is already a write needs nothing.
pub async fn begin_write_transaction<
    C: TransactionTrait<Transaction = sea_orm::DatabaseTransaction>,
>(
    db: &C,
) -> Result<sea_orm::DatabaseTransaction, DbErr> {
    let txn = db.begin().await?;
    // Every failure propagates, including a missing `config_kv`. Swallowing
    // that one would silently downgrade to a deferred transaction in exactly
    // the database that most needs reporting: the bootstrap creates the table
    // and the upgrade path ensures it before any migration runs, so a
    // current-schema repository without it is corrupt — and a
    // schema-compatible open returns early without repairing it. A named
    // failure beats intermittent "database is locked" on every read-then-write
    // command.
    if let Err(err) = txn.execute_unprepared(ACQUIRE_WRITE_LOCK_SQL).await {
        // `.libra/private/capture.db` never has `config_kv`. A connection that
        // holds the capture catalog takes that database's writer lock with
        // the same no-op update `begin_catalog_or_repository_write` uses. A
        // repository database without `config_kv` has no catalog tables any
        // more, so it still fails here as corrupt.
        if is_capture_catalog(&txn).await
            && txn.execute_unprepared(CAPTURE_WRITE_LOCK_SQL).await.is_ok()
        {
            return Ok(txn);
        }
        let _ = txn.rollback().await;
        return Err(err);
    }
    Ok(txn)
}

/// Writer lock of the capture catalog database, which has no `config_kv`.
const CAPTURE_WRITE_LOCK_SQL: &str = "UPDATE `schema_versions` SET `version` = `version` WHERE 0";

/// Whether this connection is the capture catalog. The role comes from the
/// database file itself (`<storage>/private/capture.db`); the table shape
/// (`agent_session`, no `config_kv`) must agree. A repository database that
/// lost `config_kv` keeps its repository role and fails closed.
async fn is_capture_catalog(conn: &impl ConnectionTrait) -> bool {
    matches!(
        connection_main_file(conn).await,
        Ok(file) if is_capture_database_file(&file)
    ) && matches!(connection_has_table(conn, "agent_session").await, Ok(true))
        && matches!(connection_has_table(conn, "config_kv").await, Ok(false))
}

/// `true` for `<storage>/private/capture.db`.
fn is_capture_database_file(file: &Path) -> bool {
    file.file_name().and_then(|name| name.to_str()) == Some("capture.db")
        && file
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("private")
}

/// The main database file of `conn` (empty for an in-memory database).
async fn connection_main_file(conn: &impl ConnectionTrait) -> io::Result<PathBuf> {
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT file FROM pragma_database_list WHERE name = 'main'".to_string(),
        ))
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    let file: Option<String> = row.and_then(|row| row.try_get_by("file").ok());
    Ok(file.map(PathBuf::from).unwrap_or_default())
}

/// The sole writer of the configuration-owned legacy reader barrier. The
/// caller owns commit/rollback so its setting mutation and the marker are one
/// atomic unit. Even callers using a deferred transaction acquire the writer
/// lock here before inspecting any receipts.
pub async fn write_configuration_barrier(
    txn: &sea_orm::DatabaseTransaction,
    role: DatabaseRole,
) -> io::Result<()> {
    let barrier = schema::schema_manifest().configuration_barrier;
    if !barrier.roles.contains(&role) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot write a configuration compatibility barrier for {role}"),
        ));
    }
    txn.execute_unprepared(ACQUIRE_WRITE_LOCK_SQL)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "failed to lock {role} before updating configuration: {error}"
            ))
        })?;
    let inspection = schema::inspect_configuration_schema(txn, role).await?;
    if let Some(issue) = inspection.issue {
        return Err(io::Error::other(issue.to_string()));
    }
    if !inspection.base_receipt_present {
        return Err(io::Error::other(format!(
            "{role} is missing its configuration base receipt; reopen it with a compatible Libra binary before writing"
        )));
    }
    if inspection.barrier_present {
        return Ok(());
    }
    txn.execute_unprepared(barrier.legacy_ledger_sql)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "failed to prepare the {role} compatibility ledger: {error}"
            ))
        })?;
    txn.execute_raw(Statement::from_sql_and_values(
        txn.get_database_backend(),
        "INSERT INTO schema_versions (version, name, applied_at) VALUES (?, ?, CURRENT_TIMESTAMP)",
        [barrier.version.into(), barrier.name.into()],
    ))
    .await
    .map_err(|error| {
        io::Error::other(format!(
            "failed to protect {role} from older Libra writers: {error}"
        ))
    })?;
    Ok(())
}

/// `ConnectionTrait::transaction` with the write lock taken up front.
///
/// Same shape and same `TransactionError` mapping as sea-orm's own, so a call
/// site converts by replacing `db.transaction(...)` with
/// `db::write_transaction(&db, ...)`. Use it wherever the closure reads before
/// it writes — see [`begin_write_transaction`] for why that ordering fails
/// instead of waiting.
pub async fn write_transaction<C, F, T, E>(db: &C, callback: F) -> Result<T, TransactionError<E>>
where
    C: TransactionTrait<Transaction = sea_orm::DatabaseTransaction>,
    F: for<'c> FnOnce(
            &'c sea_orm::DatabaseTransaction,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, E>> + Send + 'c>,
        > + Send,
    T: Send,
    E: std::fmt::Display + std::fmt::Debug + Send,
{
    let txn = begin_write_transaction(db)
        .await
        .map_err(TransactionError::Connection)?;
    match callback(&txn).await {
        Ok(value) => {
            let post_commit_sidecars = match prepare_db_shared_permissions_in_txn(&txn).await {
                Ok(target) => target,
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(TransactionError::Connection(DbErr::Custom(err.to_string())));
                }
            };
            txn.commit().await.map_err(TransactionError::Connection)?;
            if let Some((db_path, shared_mode)) = post_commit_sidecars
                && let Err(err) = crate::utils::shared_perm::adjust_shared_perm_for_db_sidecars(
                    &db_path,
                    &shared_mode,
                )
            {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %err,
                    "failed to adjust permissions on newly materialized database sidecars after commit"
                );
            }
            Ok(value)
        }
        Err(err) => {
            let _ = txn.rollback().await;
            Err(TransactionError::Transaction(err))
        }
    }
}

/// Get global database connection instance for the current repository.
///
/// Functional scope: discovers `.libra/libra.db` via [`path::database`] and
/// returns a shared sea-orm connection from the process-wide cache.
///
/// Boundary conditions:
/// - **Panics** when the database is missing or cannot be opened. This is the
///   convenience entry point used by every command after `libra init`; the
///   panic message includes the resolved path and the underlying error.
/// - TODO(error): migrate legacy call sites to `get_db_conn_instance_for_path`
///   and make this wrapper return `io::Result` instead of panicking.
pub async fn get_db_conn_instance() -> DbConn {
    let db_path = path::database();
    get_db_conn_instance_for_path(&db_path)
        .await
        .unwrap_or_else(|err| panic!("Failed to open database {}: {}", db_path.display(), err))
}

/// Get a shared database connection instance for an explicit SQLite file path.
///
/// The connection is cached, so concurrent callers see the same handle.
/// Returns `Err(IOError)` when the file is missing or the schema migrations
/// fail.
/// When `false`, every connection acquisition for the rest of this process
/// opens the database WITHOUT applying pending migrations. The CLI sets this
/// for read-only commands (e.g. `hash-object` without `--write`) so their
/// config/filter reads never upgrade the on-disk schema.
static ALLOW_SCHEMA_UPGRADE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn set_schema_upgrade_allowed(allowed: bool) {
    ALLOW_SCHEMA_UPGRADE.store(allowed, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn schema_upgrade_allowed() -> bool {
    ALLOW_SCHEMA_UPGRADE.load(std::sync::atomic::Ordering::SeqCst)
}

pub async fn get_db_conn_instance_for_path(db_path: &Path) -> io::Result<DbConn> {
    crate::utils::util::check_protected_repository_path(db_path)?;
    get_or_init_db_conn_instance(db_path.to_path_buf()).await
}

/// Cached open of the repository database (`libra.db`).
///
/// See [`open_repository_with_busy_timeout`]. Capture catalog I/O does not
/// use this entry.
pub async fn open_cached_repository(db_path: &Path) -> io::Result<DbConn> {
    get_db_conn_instance_for_path(db_path).await
}

/// Whether `table` is present in this connection's `sqlite_master`.
pub async fn connection_has_table(conn: &impl ConnectionTrait, table: &str) -> Result<bool, DbErr> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
            [table.into()],
        ))
        .await?;
    Ok(row.is_some())
}

/// Storage root (`.libra`) of the database behind `conn`, taken from the
/// connection's own file rather than the process working directory:
/// `<storage>/private/capture.db` and `<storage>/libra.db` both name it. Any
/// other file (an in-memory or differently named database) is an error, never
/// the current directory's repository.
pub async fn connection_storage_root(conn: &impl ConnectionTrait) -> io::Result<PathBuf> {
    let file = connection_main_file(conn).await?;
    let name = file.file_name().and_then(|name| name.to_str());
    let storage = if is_capture_database_file(&file) {
        file.parent().and_then(Path::parent).map(Path::to_path_buf)
    } else if name == Some(crate::utils::util::DATABASE) {
        file.parent().map(Path::to_path_buf)
    } else {
        None
    };
    storage.ok_or_else(|| {
        io::Error::other("the database is neither a repository nor a capture database file")
    })
}

/// A fresh connection to the repository database paired with `conn` (see
/// [`connection_storage_root`]). It is not the cached one-connection pool:
/// a caller may already hold a write transaction on that handle, and a
/// nested use of the same pool would wait for itself. The process that holds
/// `conn` has already opened (and migrated) this repository database, so the
/// peer skips schema management and only opens the file.
pub async fn open_paired_repository(conn: &impl ConnectionTrait) -> io::Result<DatabaseConnection> {
    let database = connection_storage_root(conn)
        .await?
        .join(crate::utils::util::DATABASE);
    let database = database
        .to_str()
        .ok_or_else(|| io::Error::other("the repository database path is not valid UTF-8"))?;
    open_connection_without_schema_management(database, DEFAULT_CONNECTION_TIMEOUT).await
}

/// Catalog statements guard workspace leases with a correlated
/// `EXISTS (SELECT 1 FROM workspace_record …)` clause. `workspace_record`
/// lives in `libra.db`, so on the capture catalog (`capture.db`) SQLite
/// cannot even prepare that clause. There each such subquery becomes an
/// always-true expression that still consumes its bind parameters; the lease
/// itself is verified by the caller's `CaptureScope::assert_workspace_fence_live`,
/// which reads the paired repository database. The two files are never
/// attached, so that check is not in the same transaction as the write.
pub async fn catalog_lease_sql(conn: &impl ConnectionTrait, sql: &str) -> Result<String, DbErr> {
    if connection_has_table(conn, "workspace_record").await? {
        return Ok(sql.to_string());
    }
    Ok(strip_workspace_lease_subqueries(sql))
}

/// See [`catalog_lease_sql`].
pub fn strip_workspace_lease_subqueries(sql: &str) -> String {
    let mut out = sql.to_string();
    while let Some(from) = out.find("FROM workspace_record") {
        let Some(exists) = out[..from].rfind("EXISTS (") else {
            break;
        };
        let open = exists + "EXISTS ".len();
        let mut depth = 0_usize;
        let mut close = None;
        for (offset, ch) in out[open..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = Some(open + offset + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            break;
        };
        let parameters = out[exists..close].matches('?').count();
        let replacement = if parameters == 0 {
            "(1 = 1)".to_string()
        } else {
            format!(
                "(1 = 1 OR ({}))",
                vec!["? IS NULL"; parameters].join(" AND ")
            )
        };
        out.replace_range(exists..close, &replacement);
    }
    out
}

/// Refs live in `libra.db`. For a connection without the `reference` table
/// (the capture catalog) this returns its paired repository database;
/// otherwise `None`.
pub async fn reference_peer(conn: &impl ConnectionTrait) -> io::Result<Option<DatabaseConnection>> {
    if connection_has_table(conn, "reference")
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    {
        return Ok(None);
    }
    open_paired_repository(conn).await.map(Some)
}

/// Repository connection paired with `conn`.
///
/// A combined database (the repository file, or an injected test database that
/// still contains `config_kv`) is its own peer. A capture-only connection is
/// paired with the current repository's `libra.db`. The two files are never
/// attached.
pub async fn repository_peer(conn: &DatabaseConnection) -> io::Result<DatabaseConnection> {
    if connection_has_table(conn, "config_kv")
        .await
        .map_err(|err| io::Error::other(err.to_string()))?
    {
        Ok(conn.clone())
    } else {
        open_paired_repository(conn).await
    }
}

/// Writer lock for either database.
///
/// Repository connections lock `config_kv`. Capture connections have no
/// `config_kv`, so they lock `schema_versions` with an empty update. A missing
/// `config_kv` on a repository connection stays a hard failure inside
/// [`begin_write_transaction`].
pub async fn begin_catalog_or_repository_write(
    conn: &DatabaseConnection,
) -> Result<sea_orm::DatabaseTransaction, DbErr> {
    if connection_has_table(conn, "config_kv").await? {
        return begin_write_transaction(conn).await;
    }
    let txn = conn.begin().await?;
    if txn
        .execute_unprepared(CAPTURE_WRITE_LOCK_SQL)
        .await
        .is_err()
    {
        let _ = txn.rollback().await;
        return Err(DbErr::Custom(
            "capture catalog transaction could not start".to_string(),
        ));
    }
    Ok(txn)
}

/// Close and remove the cached shared pool for a SQLite file. A caller that
/// deletes the file must wait for this result, especially on Windows.
pub async fn close_cached_db_conn_instance_for_path(db_path: &Path) -> io::Result<()> {
    let mut connections = TEST_DB_CONNECTIONS.lock().await;
    // Callers may have opened the same file through a `..` or symlink alias.
    // Close every matching pool before removing the file on Windows.
    let canonical = canonicalize_cached_db_path(db_path);
    let matching = connections
        .keys()
        .filter(|candidate| {
            candidate.as_path() == db_path
                || canonical.as_ref().is_some_and(|path| {
                    canonicalize_cached_db_path(candidate).as_ref() == Some(path)
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    let removed = matching
        .into_iter()
        .filter_map(|path| connections.remove(&path).map(|conn| (path, conn)))
        .collect::<Vec<_>>();
    drop(connections);
    close_removed_db_connections(removed).await
}

/// Close every cached shared SQLite pool whose normalized canonical file path
/// lies beneath `dir`, including repository databases and capture catalogs in
/// nested private directories.
///
/// Directory-moving and recursive-delete workflows must await this before
/// touching the tree: SQLite connections kept open by the process-wide cache
/// otherwise make Windows rename/delete operations fail with a sharing
/// violation.
pub async fn close_cached_db_conn_instances_under_dir(dir: &Path) -> io::Result<()> {
    let canonical_dir = std::fs::canonicalize(dir)
        .or_else(|_| std::path::absolute(dir))
        .map_err(|error| {
            IOError::other(format!(
                "cannot resolve cached database root '{}': {error}",
                dir.display()
            ))
        })?;

    let mut connections = TEST_DB_CONNECTIONS.lock().await;
    let matching = connections
        .keys()
        .filter(|candidate| {
            canonicalize_cached_db_path(candidate)
                .or_else(|| std::path::absolute(candidate).ok())
                .is_some_and(|path| path.starts_with(&canonical_dir))
        })
        .cloned()
        .collect::<Vec<_>>();
    let removed = matching
        .into_iter()
        .filter_map(|path| connections.remove(&path).map(|conn| (path, conn)))
        .collect::<Vec<_>>();
    drop(connections);
    close_removed_db_connections(removed).await
}

/// Canonicalize a cached database key, tolerating a deleted leaf file by
/// canonicalizing its parent and appending the file name. This keeps path
/// aliases with `..` comparable before and after cleanup starts.
fn canonicalize_cached_db_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    std::fs::canonicalize(parent)
        .ok()
        .map(|parent| parent.join(name))
}

async fn close_removed_db_connections(removed: Vec<(PathBuf, DbConn)>) -> io::Result<()> {
    let mut first_error = None;
    for (path, conn) in removed {
        if let Err(error) = conn.close().await
            && first_error.is_none()
        {
            first_error = Some(IOError::other(format!(
                "cannot close cached database connection '{}': {error}",
                path.display()
            )));
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(())
}

/// Drop a cached shared connection for an explicit SQLite file path.
///
/// Used by tests and by `libra config` flows that recreate the underlying
/// database. Logs (but does not surface) any errors raised while closing the
/// connection — the cache entry is removed regardless.
pub async fn reset_db_conn_instance_for_path(db_path: &Path) {
    if let Err(error) = close_cached_db_conn_instance_for_path(db_path).await {
        tracing::warn!(%error, "failed to close cached database connection during reset");
    }
}

/// Internal: convert a `Path` to a UTF-8 string and call [`establish_connection`].
async fn get_db_conn_for_path(db_path: &Path) -> io::Result<DatabaseConnection> {
    let db_path = db_path.to_str().ok_or_else(|| {
        IOError::new(
            ErrorKind::InvalidData,
            format!("Database path is not valid UTF-8: {}", db_path.display()),
        )
    })?;
    establish_connection(db_path).await
}

/// Build the SQLite connection URL for a strictly read-only connection (`mode=ro`).
pub fn sqlite_readonly_url(db_path: &str) -> String {
    sqlite_url_for_path_with_query(Path::new(db_path), "mode=ro")
}

/// Open an existing SQLite database strictly read-only (`SQLITE_OPEN_READONLY`,
/// `create_if_missing(false)`, literal path binding immune to URI `?`/`#`
/// injection, bounded `busy_timeout`, and no WAL/migration side effects) and
/// verify its schema version against `role`.
///
/// Returns `None` on any missing file, non-regular file, lock timeout, corrupt
/// database, or unsupported future schema version.
pub async fn open_sqlite_readonly_checked_with_timeout(
    db_path: &Path,
    role: schema::DatabaseRole,
    busy_timeout: std::time::Duration,
) -> Option<DatabaseConnection> {
    let meta = std::fs::metadata(db_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let filename = sqlite_filename_for_path(db_path);
    filename.to_str()?;
    let mut options = ConnectOptions::new("sqlite://completion-readonly");
    options.max_connections(1);
    options.sqlx_logging(false);
    options.map_sqlx_sqlite_pool_opts(sqlite_pool_options);
    options.map_sqlx_sqlite_opts(move |opts| {
        opts.filename(&filename)
            .read_only(true)
            .create_if_missing(false)
            .busy_timeout(busy_timeout)
    });
    let conn = Database::connect(options).await.ok()?;
    let valid = match role {
        schema::DatabaseRole::Repository => matches!(
            schema::inspect_schema_for_connection(&conn, schema::DatabaseRole::Repository).await,
            Ok(SchemaCompatibility::Compatible { .. }
                | SchemaCompatibility::UpgradeRequired { .. })
        ),
        schema::DatabaseRole::Capture => {
            match schema::current_schema_version_for_role(&conn, schema::DatabaseRole::Capture)
                .await
            {
                Ok(Some(version)) if version > schema::CAPTURE_SCHEMA_VERSION => false,
                Ok(_) => true,
                Err(_) => false,
            }
        }
        schema::DatabaseRole::GlobalConfig | schema::DatabaseRole::SystemConfig => {
            matches!(
                schema::inspect_configuration_schema(&conn, role).await,
                Ok(inspection) if inspection.issue.is_none()
            )
        }
        schema::DatabaseRole::Derived => false,
    };
    if !valid {
        let _ = conn.close().await;
        return None;
    }
    Some(conn)
}

/// Open an existing SQLite database strictly read-only (`mode=ro`) without
/// running schema migrations or creating the file if missing.
pub async fn open_database_readonly_without_migrations(
    db_path: &Path,
) -> io::Result<DatabaseConnection> {
    crate::utils::util::check_protected_repository_path(db_path)?;
    if !db_path.exists() {
        return Err(IOError::new(
            ErrorKind::NotFound,
            format!("Database file does not exist: {}", db_path.display()),
        ));
    }
    let db_path = db_path.to_str().ok_or_else(|| {
        IOError::new(
            ErrorKind::InvalidData,
            format!("Database path is not valid UTF-8: {}", db_path.display()),
        )
    })?;
    connect_database_readonly(db_path).await
}

/// Open an existing SQLite database without applying any schema changes.
///
/// Used by read-only inspection paths (e.g. schema-version queries and the
/// read-only `hash-object` hash-kind preflight) that must observe the schema
/// exactly as stored, without triggering the automatic upgrade that
/// [`establish_connection`] performs.
pub async fn open_database_without_migrations(db_path: &Path) -> io::Result<DatabaseConnection> {
    crate::utils::util::check_protected_repository_path(db_path)?;
    if !db_path.exists() {
        return Err(IOError::new(
            ErrorKind::NotFound,
            format!("Database file does not exist: {}", db_path.display()),
        ));
    }
    let db_path = db_path.to_str().ok_or_else(|| {
        IOError::new(
            ErrorKind::InvalidData,
            format!("Database path is not valid UTF-8: {}", db_path.display()),
        )
    })?;
    connect_database(db_path).await
}

/// Inspect whether an existing repository DB can be used by this Libra build.
///
/// This function is intentionally read-only. It does not create
/// `schema_versions`, run idempotent DDL, or apply pending migrations.
pub async fn inspect_database_schema(db_path: &Path) -> io::Result<SchemaCompatibility> {
    inspect_database_schema_for_role(db_path, DatabaseRole::Repository).await
}

/// Explicitly upgrade an existing repository database to the schema known by this
/// Libra build.
pub async fn upgrade_database_schema(db_path: &Path) -> io::Result<SchemaUpgradeReport> {
    upgrade_database_schema_for_role(db_path, DatabaseRole::Repository).await
}

async fn inspect_database_schema_for_connection(
    conn: &DatabaseConnection,
) -> io::Result<SchemaCompatibility> {
    schema::inspect_schema_for_connection(conn, DatabaseRole::Repository).await
}

fn format_schema_version(version: Option<i64>) -> String {
    version
        .map(|value| value.to_string())
        .unwrap_or_else(|| "none".to_string())
}

/// Embedded canonical SQLite schema. Compiled into the binary via `include_str!`.
const BOOTSTRAP_SQL: &str = include_str!(concat!(
    env!("LIBRA_WORKSPACE_ROOT"),
    "/sql/sqlite_20260309_init.sql"
));
/// Phase 0 AI runtime contract migration; safe to run repeatedly.
const AI_RUNTIME_CONTRACT_MIGRATION_SQL: &str = include_str!(concat!(
    env!("LIBRA_WORKSPACE_ROOT"),
    "/sql/sqlite_20260415_ai_runtime_contract.sql"
));
const AI_PROJECTION_SCHEMA_START: &str = "-- BEGIN AI PROJECTION SCHEMA";
/// Marker delimiting the end of the AI projection schema inside `BOOTSTRAP_SQL`.
const AI_PROJECTION_SCHEMA_END: &str = "-- END AI PROJECTION SCHEMA";

/// Apply the entire bootstrap SQL to a fresh database in a single transaction.
///
/// Used by [`create_database`]. Existing databases use the idempotent
/// `ensure_*` migrators instead.
async fn setup_database_sql(conn: &DatabaseConnection) -> Result<(), TransactionError<DbErr>> {
    conn.transaction::<_, _, DbErr>(|txn| {
        Box::pin(async move {
            let backend = txn.get_database_backend();

            // `include_str!` will expand the file while compiling, so `.sql` is not needed after that
            for bootstrap in schema::bootstraps_for_role(DatabaseRole::Repository) {
                txn.execute_raw(Statement::from_string(backend, bootstrap.sql))
                    .await?;
            }
            Ok(())
        })
    })
    .await
}

/// Extract the AI projection section from `BOOTSTRAP_SQL`.
///
/// Functional scope: locates the `BEGIN/END AI PROJECTION SCHEMA` markers and
/// returns the text between them, trimmed.
///
/// Boundary conditions:
/// - Returns `IOError(InvalidData)` if either marker is missing or the section
///   is empty (which would indicate a corrupt bootstrap SQL file).
fn ai_projection_sql() -> io::Result<&'static str> {
    let start = BOOTSTRAP_SQL
        .find(AI_PROJECTION_SCHEMA_START)
        .ok_or_else(|| {
            IOError::new(
                ErrorKind::InvalidData,
                format!("Bootstrap schema is missing marker: {AI_PROJECTION_SCHEMA_START}"),
            )
        })?;
    let start = start + AI_PROJECTION_SCHEMA_START.len();
    let end = BOOTSTRAP_SQL[start..]
        .find(AI_PROJECTION_SCHEMA_END)
        .ok_or_else(|| {
            IOError::new(
                ErrorKind::InvalidData,
                format!("Bootstrap schema is missing marker: {AI_PROJECTION_SCHEMA_END}"),
            )
        })?;
    let sql = BOOTSTRAP_SQL[start..start + end].trim();
    if sql.is_empty() {
        return Err(IOError::new(
            ErrorKind::InvalidData,
            "Bootstrap schema AI projection section is empty.",
        ));
    }

    Ok(sql)
}

pub async fn sqlite_schema_contains(
    conn: &DatabaseConnection,
    entry_type: &str,
    name: &str,
) -> Result<bool, DbErr> {
    let backend = conn.get_database_backend();
    let stmt = Statement::from_sql_and_values(
        backend,
        "SELECT 1 FROM sqlite_master WHERE type = ? AND name = ? LIMIT 1",
        [entry_type.into(), name.into()],
    );
    let row = conn.query_one_raw(stmt).await?;
    Ok(row.is_some())
}

/// Ensure the `config_kv` table exists in the database.
/// Existing databases (created before this table was added) will have the table
/// created on first connection, similar to the AI projection schema pattern.
async fn ensure_config_kv_schema(conn: &DatabaseConnection) -> Result<(), IOError> {
    if sqlite_schema_contains(conn, "table", "config_kv")
        .await
        .map_err(|err| IOError::other(format!("Failed to inspect config_kv schema: {err}")))?
    {
        return Ok(());
    }

    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(backend, schema::CONFIG_KV_SQL))
        .await
        .map_err(|err| IOError::other(format!("Failed to create config_kv table: {err}")))?;
    Ok(())
}

async fn ensure_ai_projection_schema(conn: &DatabaseConnection) -> Result<(), IOError> {
    if !sqlite_schema_contains(conn, "table", "object_index")
        .await
        .map_err(|err| IOError::other(format!("Failed to inspect core schema: {err}")))?
    {
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_string(backend, BOOTSTRAP_SQL))
            .await
            .map_err(|err| IOError::other(format!("Failed to bootstrap SQLite schema: {err}")))?;
        return Ok(());
    }

    let has_ai_table = sqlite_schema_contains(conn, "table", "ai_index_intent_context_frame")
        .await
        .map_err(|err| IOError::other(format!("Failed to inspect AI schema: {err}")))?;
    let has_ai_index = sqlite_schema_contains(conn, "index", "uq_ai_thread_intent_intent")
        .await
        .map_err(|err| IOError::other(format!("Failed to inspect AI schema: {err}")))?;

    if has_ai_table && has_ai_index {
        return Ok(());
    }

    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(backend, ai_projection_sql()?))
        .await
        .map_err(|err| IOError::other(format!("Failed to apply AI projection schema: {err}")))?;
    Ok(())
}

/// Ensure Phase 0 AI runtime contract read-model tables exist.
///
/// This migration is safe to run repeatedly. Fresh databases get the same DDL
/// from the bootstrap schema; deployed databases get the idempotent migration
/// here on first connection.
pub async fn ensure_ai_runtime_contract_schema(conn: &DatabaseConnection) -> Result<(), IOError> {
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        AI_RUNTIME_CONTRACT_MIGRATION_SQL,
    ))
    .await
    .map_err(|err| IOError::other(format!("Failed to apply AI runtime contract schema: {err}")))?;
    Ok(())
}

async fn connect_database(db_path: &str) -> io::Result<DatabaseConnection> {
    let filename = sqlite_filename_for_path(Path::new(db_path));
    let mut option = ConnectOptions::new("sqlite://libra-core-database");
    option.sqlx_logging(false); // TODO use better option
    option.map_sqlx_sqlite_pool_opts(sqlite_pool_options);
    option.map_sqlx_sqlite_opts(move |opts| opts.filename(&filename));
    Database::connect(option)
        .await
        .map_err(|err| IOError::other(format!("Database connection error: {err:?}")))
}

async fn connect_database_readonly(db_path: &str) -> io::Result<DatabaseConnection> {
    let filename = sqlite_filename_for_path(Path::new(db_path));
    let mut option = ConnectOptions::new("sqlite://libra-core-database-readonly");
    option.sqlx_logging(false);
    option.map_sqlx_sqlite_pool_opts(sqlite_pool_options);
    option.map_sqlx_sqlite_opts(move |opts| {
        opts.filename(&filename)
            .read_only(true)
            .create_if_missing(false)
    });
    Database::connect(option)
        .await
        .map_err(|err| IOError::other(format!("Database connection error: {err:?}")))
}

async fn apply_database_schema_upgrades(
    conn: &DatabaseConnection,
) -> io::Result<SchemaUpgradeReport> {
    let previous_version = migration::current_builtin_schema_version_readonly(conn)
        .await
        .map_err(|err| IOError::other(format!("Failed to read schema version: {err}")))?;
    let latest_version = migration::latest_builtin_schema_version()
        .map_err(|err| IOError::other(format!("Failed to inspect built-in migrations: {err}")))?;

    for top_up in schema::top_ups_for_role(DatabaseRole::Repository) {
        match top_up {
            schema::SchemaTopUp::ConfigKv => ensure_config_kv_schema(conn).await?,
            schema::SchemaTopUp::AiProjection => ensure_ai_projection_schema(conn).await?,
            schema::SchemaTopUp::AiRuntimeContract => {
                ensure_ai_runtime_contract_schema(conn).await?
            }
            // These two retain their version guards in the repository runner.
            schema::SchemaTopUp::RebaseShape | schema::SchemaTopUp::BisectShape => {}
        }
    }
    // CEX-12.5: apply every migration registered in
    // `migration::builtin_migrations`. The runner is idempotent — on a
    // fresh DB or a legacy DB it ensures the `schema_versions` tracking
    // table and runs only the migrations whose `version` is not already
    // recorded. Future persistence-touching CEXes plug in by adding to
    // `builtin_migrations`; no new `ensure_*_schema` helpers should be
    // added here.
    // The cause chain stays in the message: the failing migration's own
    // actionable text follows the generic context (PI-07).
    let applied_versions = migration::run_builtin_migrations(conn)
        .await
        .map_err(|err| {
            IOError::other(format!(
                "Failed to run schema migrations: {}",
                error_chain_text(&err)
            ))
        })?;
    let current_version = migration::current_builtin_schema_version_readonly(conn)
        .await
        .map_err(|err| IOError::other(format!("Failed to read schema version: {err}")))?;

    Ok(SchemaUpgradeReport {
        previous_version,
        current_version,
        latest_version,
        applied_versions,
    })
}

/// `error` and its causes joined with ": ", skipping a cause the text so far
/// already ends with (an error that wraps its source repeats it).
fn error_chain_text(error: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in error.chain() {
        let cause = cause.to_string();
        if text.ends_with(&cause) {
            continue;
        }
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&cause);
    }
    text
}

/// Create a new SQLite database file at the specified path.
/// **should only be called in init or test**
/// - `db_path` is the path to the SQLite database file.
/// - Returns `Ok(())` if the database file was created and the schema was set up successfully.
/// - Returns an `IOError` if the database file already exists, or if there was an error creating the file or setting up the schema.
pub async fn create_database(db_path: &str) -> io::Result<DatabaseConnection> {
    let conn = create_database_for_role(db_path, DatabaseRole::Repository).await?;
    let path = Path::new(db_path);
    if let Some(shared_mode) =
        crate::utils::shared_perm::get_shared_mode_for_path(path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to read core.sharedRepository for '{}': {err}",
                    path.display()
                ),
            )
        })?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_db(path, &shared_mode).map_err(
            |err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to adjust shared permissions on database '{}': {err}",
                        path.display()
                    ),
                )
            },
        )?;
    }
    Ok(conn)
}

async fn resolve_shared_mode_for_txn(
    txn: &sea_orm::DatabaseTransaction,
    db_path: &Path,
) -> io::Result<Option<crate::utils::shared_perm::SharedMode>> {
    crate::utils::shared_perm::check_config_read_failpoint(db_path)?;

    let mut raw_value = None;
    for key in ["core.sharedRepository", "core.sharedrepository"] {
        match crate::internal::config::ConfigKv::get_with_conn(txn, key).await {
            Ok(Some(entry)) => {
                raw_value = Some(entry.value);
                break;
            }
            Ok(None) => {}
            Err(err) => {
                return Err(io::Error::other(format!(
                    "failed to read {key} from '{}': {err}",
                    db_path.display()
                )));
            }
        }
    }
    if let Some(raw) = raw_value {
        let mode = crate::utils::shared_perm::SharedMode::parse(&raw)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        return Ok(Some(mode));
    }

    // Fallback to the process cache for repositories mid-init whose
    // `core.sharedRepository` row has not yet been written to `config_kv`.
    if let Some(storage_root) = crate::utils::shared_perm::find_storage_root(db_path)
        && let Some(cached) = crate::utils::shared_perm::get_cached_repo_shared_mode(&storage_root)?
    {
        return Ok(cached);
    }

    Ok(None)
}

async fn prepare_db_shared_permissions_in_txn(
    txn: &sea_orm::DatabaseTransaction,
) -> io::Result<Option<(PathBuf, crate::utils::shared_perm::SharedMode)>> {
    let db_path = connection_main_file(txn).await?;
    if db_path.as_os_str().is_empty()
        || crate::utils::shared_perm::is_owner_only_path(&db_path)
        || is_capture_database_file(&db_path)
    {
        return Ok(None);
    }

    let Some(shared_mode) = resolve_shared_mode_for_txn(txn, &db_path)
        .await
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to read core.sharedRepository for '{}': {err}",
                    db_path.display()
                ),
            )
        })?
    else {
        return Ok(None);
    };

    if matches!(shared_mode, crate::utils::shared_perm::SharedMode::Umask) {
        return Ok(None);
    }

    crate::utils::shared_perm::adjust_shared_perm_for_db(&db_path, &shared_mode).map_err(
        |err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to adjust shared permissions on database '{}': {err}",
                    db_path.display()
                ),
            )
        },
    )?;
    Ok(Some((db_path, shared_mode)))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, sync::Arc};

    use sea_orm::{
        ActiveModelTrait, ActiveValue::NotSet, ColumnTrait, EntityTrait, QueryFilter, Set,
    };
    use tokio::sync::Barrier;

    use super::*;
    use crate::internal::model::{
        config, object_index,
        reference::{self, ConfigKind},
    };

    #[test]
    fn migration_failure_text_keeps_each_cause_once() {
        // PI-07: a repository-open error carries the failing migration's own
        // text after its generic context, each cause once, whether the
        // migration error wraps an anyhow error or a database error.
        let other = anyhow::Error::new(migration::MigrationError::Other(anyhow::anyhow!(
            "migration 7 (seven) could not add its column; fix it and retry"
        )))
        .context("failed to run built-in schema migrations");
        assert_eq!(
            error_chain_text(&other),
            "failed to run built-in schema migrations: migration 7 (seven) could not add its column; fix it and retry"
        );
        let database = anyhow::Error::new(migration::MigrationError::Database(
            sea_orm::DbErr::Custom("no such table: missing".to_string()),
        ))
        .context("failed to run built-in schema migrations");
        assert_eq!(
            error_chain_text(&database),
            "failed to run built-in schema migrations: database error: Custom Error: no such table: missing"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_pools_disable_the_racy_reaper_and_preserve_single_connection() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        for conn in [
            connect_database(path).await.unwrap(),
            open_connection_without_schema_management(path, Duration::from_millis(200))
                .await
                .unwrap(),
        ] {
            let pool = conn.get_sqlite_connection_pool();
            assert_eq!(pool.options().get_idle_timeout(), None);
            assert_eq!(pool.options().get_max_lifetime(), None);
            assert_eq!(pool.options().get_max_connections(), 1);
            conn.execute_unprepared("CREATE TABLE IF NOT EXISTS regression (value INTEGER)")
                .await
                .unwrap();
            // Exercise connection return/acquisition across workers, the path
            // that raced with SQLx's reaper in the hung merge subprocess. Use
            // reads: 128 FULL-synchronous commits measure disk flush latency,
            // not pool lifecycle, and exceeded this deadline on disk-backed TMPDIR.
            let mut queries = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let conn = conn.clone();
                queries.spawn(async move {
                    for _ in 0..16 {
                        conn.execute_unprepared("SELECT COUNT(*) FROM regression")
                            .await
                            .unwrap();
                    }
                });
            }
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(result) = queries.join_next().await {
                    result.unwrap();
                }
                conn.close().await.unwrap();
            })
            .await
            .expect("SQLite queries and pool closure must complete");
        }
    }

    /// `LIBSQLITE3_FLAGS` in `.cargo/config.toml` builds the bundled SQLite
    /// without memory statistics: they take one process-wide mutex in every
    /// SQLite allocation, which convoys when many connections work in one
    /// process and made opening a connection about 40 times slower.
    #[tokio::test]
    async fn bundled_sqlite_keeps_memory_statistics_off() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let conn = open_connection_without_schema_management(
            file.path().to_str().unwrap(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let options: Vec<String> = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                "PRAGMA compile_options",
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect();
        assert!(
            options.iter().any(|option| option == "DEFAULT_MEMSTATUS=0"),
            "the bundled SQLite must be compiled with SQLITE_DEFAULT_MEMSTATUS=0 \
             (LIBSQLITE3_FLAGS in .cargo/config.toml); compile options: {options:?}"
        );
    }

    /// A short lock timeout must not also bound the open: opening parses the
    /// whole schema (`synchronous = FULL` needs it), which can outlast a short
    /// lock wait on a loaded host. The busy-timeout helper keeps bounding the
    /// whole open, which the managed hook's hard deadline relies on.
    #[tokio::test]
    async fn lock_timeout_bounds_only_lock_waits_but_busy_timeout_bounds_the_open() {
        async fn busy_timeout(conn: &DatabaseConnection) -> Duration {
            let row = conn
                .query_one_raw(Statement::from_string(
                    conn.get_database_backend(),
                    "PRAGMA busy_timeout",
                ))
                .await
                .unwrap()
                .expect("PRAGMA busy_timeout returns a row");
            Duration::from_millis(u64::try_from(row.try_get_by_index::<i64>(0).unwrap()).unwrap())
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libra.db");
        let path = path.to_str().unwrap();
        create_database(path).await.unwrap();

        for (lock_timeout, open_timeout) in [
            (Duration::from_millis(50), DEFAULT_CONNECTION_TIMEOUT),
            (Duration::from_secs(45), Duration::from_secs(45)),
        ] {
            let conn = establish_connection_with_lock_timeout(path, lock_timeout)
                .await
                .unwrap();
            assert_eq!(busy_timeout(&conn).await, lock_timeout);
            assert_eq!(
                conn.get_sqlite_connection_pool()
                    .options()
                    .get_acquire_timeout(),
                open_timeout
            );
        }

        let deadline = Duration::from_secs(5);
        let conn = establish_connection_with_busy_timeout(path, deadline)
            .await
            .unwrap();
        assert_eq!(busy_timeout(&conn).await, deadline);
        assert_eq!(
            conn.get_sqlite_connection_pool()
                .options()
                .get_acquire_timeout(),
            deadline
        );

        // A lock held by another connection still fails the open after the
        // lock timeout, not after the open budget.
        let locker = establish_connection(path).await.unwrap();
        locker
            .execute_unprepared("PRAGMA journal_mode = DELETE")
            .await
            .unwrap();
        locker.execute_unprepared("BEGIN EXCLUSIVE").await.unwrap();
        let lock_timeout = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let blocked = establish_connection_with_lock_timeout(path, lock_timeout).await;
        let waited = started.elapsed();
        locker.execute_unprepared("ROLLBACK").await.unwrap();
        let error = blocked.expect_err("an exclusive lock must fail the open");
        assert!(
            error.to_string().contains("database is locked"),
            "unexpected open error: {error}"
        );
        assert!(
            waited < Duration::from_secs(10),
            "the open gave up on the lock only after {waited:?}"
        );
    }

    /// TestDbPath is a helper struct create and delete test database file
    struct TestDbPath(String);
    impl Drop for TestDbPath {
        fn drop(&mut self) {
            if Path::new(&self.0).exists() {
                let _ = fs::remove_file(&self.0);
            }
        }
    }
    impl TestDbPath {
        async fn new(name: &str) -> Self {
            let mut db_path = std::env::temp_dir();
            db_path.push("test_db");
            if !db_path.exists() {
                let _ = fs::create_dir_all(&db_path);
            }
            db_path.push(name);
            let db_path_str = db_path.to_str().unwrap().to_string();
            if db_path.exists() {
                let _ = fs::remove_file(&db_path);
            }
            let rt = TestDbPath(db_path_str);
            create_database(rt.0.as_str()).await.unwrap();
            rt
        }
    }

    /// The defect `begin_write_transaction` exists for, and the fix, on ONE
    /// database file through two independent connections — which is what two
    /// processes in two worktrees are.
    ///
    /// Both halves must run: without the first, the second proves nothing (a
    /// transaction that never contends succeeds either way), and without the
    /// second, the first is just a description of SQLite.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_read_then_write_transaction_cannot_wait_but_a_write_first_one_can() {
        let test_db = TestDbPath::new("write_lock_upgrade.db").await;
        let holder = establish_connection(&test_db.0).await.unwrap();
        let waiter = establish_connection(&test_db.0).await.unwrap();

        // The holder takes the write lock and keeps it.
        let held = holder.begin().await.unwrap();
        held.execute_unprepared("INSERT INTO `config_kv` (`key`, `value`) VALUES ('a', '1')")
            .await
            .unwrap();

        // A DEFERRED transaction that reads first: the busy timeout is 30
        // seconds, and it still fails at once, because SQLite does not run the
        // busy handler for a read→write upgrade.
        let upgrading = waiter.begin().await.unwrap();
        upgrading
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT `id` FROM `config_kv`",
            ))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let upgrade = upgrading
            .execute_unprepared("INSERT INTO `config_kv` (`key`, `value`) VALUES ('b', '2')")
            .await;
        let elapsed = started.elapsed();
        let error = upgrade.expect_err("the upgrade cannot take a lock another writer holds");
        assert!(
            error.to_string().to_ascii_lowercase().contains("locked"),
            "and it fails BECAUSE of the lock: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "immediately, not after the 30s busy timeout — that is the defect: {elapsed:?}"
        );
        let _ = upgrading.rollback().await;

        // Release the lock shortly, so the write-first transaction below has
        // something to wait FOR rather than something to walk into.
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            held.commit().await.unwrap();
        });

        // The same read-then-write body, with the lock taken up front: it
        // queues behind the holder and succeeds.
        let started = std::time::Instant::now();
        let txn = begin_write_transaction(&waiter).await.unwrap();
        txn.query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT `id` FROM `config_kv`",
        ))
        .await
        .unwrap();
        txn.execute_unprepared("INSERT INTO `config_kv` (`key`, `value`) VALUES ('b', '2')")
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "it WAITED for the holder rather than racing past it"
        );
        release.await.unwrap();

        let rows = waiter
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT `key` FROM `config_kv` WHERE `key` IN ('a', 'b') ORDER BY `key`",
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "both writers' rows are present");
    }

    /// W2 r6 #5: the REAL lifecycle of the cache fence — a connection this
    /// process already cached is refused (and evicted) the moment the
    /// database's recorded schema moves past what this binary registers.
    #[tokio::test]
    async fn a_cached_connection_is_refused_after_the_schema_moves_ahead() {
        let test_db = TestDbPath::new("cache_fence_lifecycle.db").await;
        let path = std::path::PathBuf::from(&test_db.0);

        // Populate the cache.
        let cached = get_db_conn_instance_for_path(&path)
            .await
            .expect("first acquisition caches");

        // Another actor moves the schema ahead of this binary. The write goes
        // through the CACHED handle on purpose: the file is the same either
        // way, and this proves the eviction is not relying on a fresh open.
        cached
            .execute_unprepared(
                "INSERT INTO schema_versions (version, name, applied_at) \
                  VALUES (2126010101, 'from-the-future', datetime('now'))",
            )
            .await
            .expect("plant a future version");

        // The NEXT acquisition through the cache must refuse, not hand the
        // stale-schema handle back.
        let error = get_db_conn_instance_for_path(&path)
            .await
            .expect_err("a cache hit over a future schema must refuse");
        assert!(
            error
                .to_string()
                .contains("newer than this Libra binary supports"),
            "the refusal says why: {error}"
        );

        // And it stays refused — the eviction did not accidentally re-cache.
        get_db_conn_instance_for_path(&path)
            .await
            .expect_err("still refused on the following acquisition");

        // The RETAINED clone is dead too (W2 r7 #4): eviction closed the
        // shared pool, so the old handle cannot keep writing under the stale
        // schema from inside this process.
        cached
            .execute_unprepared("INSERT INTO config_kv (key, value) VALUES ('x', 'y')")
            .await
            .expect_err("the pre-eviction clone must be refused as well");
        reset_db_conn_instance_for_path(&path).await;
    }

    #[tokio::test]
    async fn test_create_database() {
        let mut db_path_buf = std::env::temp_dir();
        db_path_buf.push("test_create_database.db");
        let db_path = db_path_buf.to_str().unwrap();

        if Path::new(db_path).exists() {
            fs::remove_file(db_path).unwrap();
        }
        let conn = create_database(db_path).await.unwrap();
        assert!(Path::new(db_path).exists());

        let result = create_database(db_path).await;
        assert!(result.is_err());

        conn.close().await.unwrap();
        fs::remove_file(db_path).unwrap();
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn test_insert_config() {
        // insert into config_entry & config_section, check foreign key constraint
        let test_db = TestDbPath::new("test_insert_config.db").await;
        let db_path = test_db.0.as_str();

        let conn = establish_connection(db_path).await.unwrap();
        // test insert config without name
        {
            let entries = [
                ("repositoryformatversion", "0"),
                ("filemode", "true"),
                ("bare", "false"),
                ("logallrefupdates", "true"),
            ];
            for (key, value) in entries.iter() {
                let entry = config::ActiveModel {
                    configuration: Set("core".to_string()),
                    name: Set(None),
                    key: Set(key.to_string()),
                    value: Set(value.to_string()),
                    ..Default::default()
                };
                let config = entry.save(&conn).await.unwrap();
                assert_eq!(config.key.unwrap(), key.to_string());
            }
            let result = config::Entity::find().all(&conn).await.unwrap();
            assert_eq!(result.len(), entries.len(), "config_section count is not 1");
        }
        // test insert config with name
        {
            let entry = config::ActiveModel {
                id: NotSet,
                configuration: Set("remote".to_string()),
                name: Set(Some("origin".to_string())),
                key: Set("url".to_string()),
                value: Set("https://localhost".to_string()),
            };
            let config = entry.save(&conn).await.unwrap();
            assert_ne!(config.id.unwrap(), 0);
        }

        // test search config
        {
            let result = config::Entity::find()
                .filter(config::Column::Configuration.eq("core"))
                .all(&conn)
                .await
                .unwrap();
            assert_eq!(result.len(), 4, "config_section count is not 5");
        }
    }

    #[tokio::test]
    async fn test_insert_reference() {
        // insert into reference, check foreign key constraint
        let test_db = TestDbPath::new("test_insert_reference.db").await;
        let db_path = test_db.0.as_str();

        let conn = establish_connection(db_path).await.unwrap();
        // test insert reference
        let entries = [
            (Some("master"), ConfigKind::Head, None, None), // attached head
            (Some("master"), ConfigKind::Branch, Some("2019"), None), // local branch
            (Some("release1"), ConfigKind::Tag, Some("2019"), None), // tag (remote tag store same as local tag)
            (
                Some("main"),
                ConfigKind::Head,
                None,
                Some("origin".to_string()),
            ), // remote head — a remote HEAD is not a scope's HEAD
            (
                Some("main"),
                ConfigKind::Branch,
                Some("a"),
                Some("origin".to_string()),
            ),
        ];
        for (name, kind, commit, remote) in entries.iter() {
            let entry = reference::ActiveModel {
                name: Set(name.map(|s| s.to_string())),
                kind: Set(kind.clone()),
                commit: Set(commit.map(|s| s.to_string())),
                remote: Set(remote.clone()),
                ..Default::default()
            };
            let reference_entry = entry.save(&conn).await.unwrap();
            assert_eq!(reference_entry.name.unwrap(), name.map(|s| s.to_string()));
        }

        // plan-20260714 W0 (§C.4.1, migration 2026072901): a scope has exactly
        // ONE local HEAD row. This insert used to be part of the list above —
        // a detached HEAD landing NEXT TO the attached one — and two HEAD rows
        // for the main worktree is precisely the ambiguity the partial unique
        // index exists to prevent, so it must now be refused rather than
        // stored. Updating the existing row is how a detach is recorded.
        let second_main_head = reference::ActiveModel {
            name: Set(None),
            kind: Set(ConfigKind::Head),
            commit: Set(Some("2019".to_string())),
            remote: Set(None),
            ..Default::default()
        };
        let refused = second_main_head.save(&conn).await;
        assert!(
            refused.is_err(),
            "a second local HEAD row for the main scope must be refused"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_reference_check() {
        // test reference check
        let test_db = TestDbPath::new("test_reference_check.db").await;
        let db_path = test_db.0.as_str();

        let conn = establish_connection(db_path).await.unwrap();

        // test `remote`` can't be ''
        let entry = reference::ActiveModel {
            name: Set(Some("master".to_string())),
            kind: Set(ConfigKind::Head),
            commit: Set(Some("2019922235".to_string())),
            remote: Set(Some("".to_string())),
            ..Default::default()
        };
        let result = entry.save(&conn).await;
        assert!(
            result.is_err(),
            "reference check `remote` can't be '' failed"
        );

        // test `name`` can't be ''
        let entry = reference::ActiveModel {
            name: Set(Some("".to_string())),
            kind: Set(ConfigKind::Head),
            commit: Set(Some("2019922235".to_string())),
            remote: Set(Some("origin".to_string())),
            ..Default::default()
        };
        let result = entry.save(&conn).await;
        assert!(result.is_err(), "reference check `name` can't be '' failed");

        // test `remote` must be None for tag
        let entry = reference::ActiveModel {
            name: Set(Some("master".to_string())),
            kind: Set(ConfigKind::Tag),
            commit: Set(Some("2019922235".to_string())),
            remote: Set(Some("origin".to_string())),
            ..Default::default()
        };
        let result = entry.save(&conn).await;
        assert!(
            result.is_err(),
            "reference check `remote` must be None for tag failed"
        );

        // test (`name`, `type`) can't be duplicated when `remote` is None
        let entry = reference::ActiveModel {
            name: Set(Some("test_branch".to_string())),
            kind: Set(ConfigKind::Branch),
            ..Default::default()
        };
        let result = entry.clone().save(&conn).await;
        assert!(result.is_ok());
        let result = entry.save(&conn).await;
        assert!(result.is_err(), "reference check duplicated failed");

        // test (`name`, `type`) can't be duplicated when `remote` is not None
        let entry = reference::ActiveModel {
            name: Set(Some("test_branch".to_string())),
            kind: Set(ConfigKind::Branch),
            remote: Set(Some("origin".to_string())),
            ..Default::default()
        };
        let result = entry.clone().save(&conn).await;
        assert!(result.is_ok()); // not duplicated because remote is different
        let result = entry.save(&conn).await;
        assert!(result.is_err(), "reference check duplicated failed");
    }

    #[tokio::test]
    async fn test_object_index_crud() {
        // Test CRUD operations on object_index table
        let test_db = TestDbPath::new("test_object_index_crud.db").await;
        let db_path = test_db.0.as_str();

        let conn = establish_connection(db_path).await.unwrap();

        // Test insert
        let repo_id = "test-repo-uuid-1234";
        let obj_hash = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
        let entry = object_index::ActiveModel {
            o_id: Set(obj_hash.to_string()),
            o_type: Set("blob".to_string()),
            o_size: Set(0),
            repo_id: Set(repo_id.to_string()),
            created_at: Set(chrono::Utc::now().timestamp()),
            is_synced: Set(0),
            ..Default::default()
        };
        let result = entry.save(&conn).await;
        assert!(result.is_ok(), "Failed to insert object_index");

        // Test query by repo_id
        let results = object_index::Entity::find()
            .filter(object_index::Column::RepoId.eq(repo_id))
            .all(&conn)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].o_id, obj_hash);
        assert_eq!(results[0].o_type, "blob");
        assert_eq!(results[0].is_synced, 0);

        // Test update is_synced
        let mut active: object_index::ActiveModel = results[0].clone().into();
        active.is_synced = Set(1);
        let updated = active.update(&conn).await.unwrap();
        assert_eq!(updated.is_synced, 1);

        // Test query unsynced objects
        let unsynced = object_index::Entity::find()
            .filter(object_index::Column::RepoId.eq(repo_id))
            .filter(object_index::Column::IsSynced.eq(0))
            .all(&conn)
            .await
            .unwrap();
        assert_eq!(
            unsynced.len(),
            0,
            "Should have no unsynced objects after update"
        );

        // Test unique constraint on (repo_id, o_id)
        let duplicate_entry = object_index::ActiveModel {
            o_id: Set(obj_hash.to_string()),
            o_type: Set("tree".to_string()),
            o_size: Set(100),
            repo_id: Set(repo_id.to_string()),
            created_at: Set(chrono::Utc::now().timestamp()),
            is_synced: Set(0),
            ..Default::default()
        };
        let result = duplicate_entry.insert(&conn).await;
        assert!(
            result.is_err(),
            "Should fail due to unique constraint on o_id"
        );

        // Test insert different object types
        let types = ["tree", "commit", "tag"];
        for (i, obj_type) in types.iter().enumerate() {
            let entry = object_index::ActiveModel {
                o_id: Set(format!("hash_{i}_{obj_type}")),
                o_type: Set(obj_type.to_string()),
                o_size: Set((i * 100) as i64),
                repo_id: Set(repo_id.to_string()),
                created_at: Set(chrono::Utc::now().timestamp()),
                is_synced: Set(0),
                ..Default::default()
            };
            entry.insert(&conn).await.unwrap();
        }

        // Verify all objects in repo
        let all_objects = object_index::Entity::find()
            .filter(object_index::Column::RepoId.eq(repo_id))
            .all(&conn)
            .await
            .unwrap();
        assert_eq!(all_objects.len(), 4, "Should have 4 objects total");
    }

    #[tokio::test]
    async fn test_upgrade_database_schema_backfills_ai_projection_tables() {
        let mut db_path_buf = std::env::temp_dir();
        db_path_buf.push("test_ai_projection_backfill.db");
        let db_path = db_path_buf.to_str().unwrap();

        if Path::new(db_path).exists() {
            fs::remove_file(db_path).unwrap();
        }

        fs::File::create(db_path).unwrap();

        upgrade_database_schema(Path::new(db_path)).await.unwrap();
        let conn = open_database_without_migrations(Path::new(db_path))
            .await
            .unwrap();
        let backend = conn.get_database_backend();
        let stmt = Statement::from_sql_and_values(
            backend,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            ["ai_thread".into()],
        );
        let row = conn.query_one_raw(stmt).await.unwrap();

        assert!(row.is_some(), "expected ai_thread table to exist");

        conn.close().await.unwrap();
        fs::remove_file(db_path).unwrap();
    }

    #[test]
    fn test_ai_projection_sql_only_contains_ai_schema() {
        let ai_sql = ai_projection_sql().unwrap();

        assert!(ai_sql.contains("CREATE TABLE IF NOT EXISTS `ai_thread`"));
        assert!(ai_sql.contains("CREATE TABLE IF NOT EXISTS `ai_scheduler_state`"));
        assert!(!ai_sql.contains("CREATE TABLE IF NOT EXISTS `config`"));
        assert!(!ai_sql.contains("CREATE TABLE IF NOT EXISTS `reference`"));
        assert!(!ai_sql.contains("CREATE TABLE IF NOT EXISTS `object_index`"));
    }

    #[tokio::test]
    async fn test_upgrade_database_schema_backfills_ai_projection_schema_for_core_only_db() {
        let mut db_path_buf = std::env::temp_dir();
        db_path_buf.push("test_ai_projection_backfill_core_only.db");
        let db_path = db_path_buf.to_str().unwrap();

        if Path::new(db_path).exists() {
            fs::remove_file(db_path).unwrap();
        }

        fs::File::create(db_path).unwrap();

        let conn = connect_database(db_path).await.unwrap();
        let core_sql_end = BOOTSTRAP_SQL.find(AI_PROJECTION_SCHEMA_START).unwrap();
        let core_sql = BOOTSTRAP_SQL[..core_sql_end].trim();
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_string(backend, core_sql))
            .await
            .unwrap();
        conn.close().await.unwrap();

        upgrade_database_schema(Path::new(db_path)).await.unwrap();
        let conn = open_database_without_migrations(Path::new(db_path))
            .await
            .unwrap();
        let backend = conn.get_database_backend();

        let ai_stmt = Statement::from_sql_and_values(
            backend,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            ["ai_thread".into()],
        );
        let ai_row = conn.query_one_raw(ai_stmt).await.unwrap();
        assert!(ai_row.is_some(), "expected ai_thread table to exist");

        let core_stmt = Statement::from_sql_and_values(
            backend,
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            ["object_index".into()],
        );
        let core_row = conn.query_one_raw(core_stmt).await.unwrap();
        assert!(
            core_row.is_some(),
            "expected object_index table to remain present"
        );

        conn.close().await.unwrap();
        fs::remove_file(db_path).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_get_db_conn_instance_for_path_caches_requested_path_under_race() {
        let test_db =
            TestDbPath::new("test_get_db_conn_instance_for_path_reuses_under_race.db").await;
        let db_path = PathBuf::from(&test_db.0);

        reset_db_conn_instance_for_path(&db_path).await;

        let barrier = Arc::new(Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let barrier = Arc::clone(&barrier);
            let db_path = db_path.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                get_db_conn_instance_for_path(&db_path).await
            }));
        }

        for task in tasks {
            let conn = task.await.unwrap().unwrap();
            let backend = conn.get_database_backend();
            let stmt = Statement::from_sql_and_values(backend, "SELECT 1", []);
            let row = conn.query_one_raw(stmt).await.unwrap();
            assert!(row.is_some());
        }

        let connections = TEST_DB_CONNECTIONS.lock().await;
        let cached = connections.get(&db_path);
        assert!(cached.is_some());
        assert_eq!(
            connections.keys().filter(|path| *path == &db_path).count(),
            1
        );
    }

    #[tokio::test]
    async fn test_reset_db_conn_instance_for_path_drops_cached_connection() {
        let test_db = TestDbPath::new("test_reset_db_conn_instance_for_path.db").await;
        let db_path = PathBuf::from(&test_db.0);

        let _conn = get_db_conn_instance_for_path(&db_path).await.unwrap();
        {
            let connections = TEST_DB_CONNECTIONS.lock().await;
            assert!(connections.contains_key(&db_path));
        }

        reset_db_conn_instance_for_path(&db_path).await;

        let connections = TEST_DB_CONNECTIONS.lock().await;
        assert!(!connections.contains_key(&db_path));
    }

    #[tokio::test]
    async fn closes_every_cached_database_under_directory_before_removal() {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path().join("repo").join(".libra");
        fs::create_dir_all(&storage).unwrap();
        let db_path = storage.join("libra.db");
        let outside_path = temp.path().join("outside.db");
        for path in [&db_path, &outside_path] {
            let conn = create_database(path.to_str().unwrap()).await.unwrap();
            conn.close().await.unwrap();
        }

        let alias_dir = temp.path().join("repo").join("alias");
        fs::create_dir_all(&alias_dir).unwrap();
        let alias = alias_dir.join("..").join(".libra").join("libra.db");
        let under_conn = get_db_conn_instance_for_path(&alias).await.unwrap();
        let outside_conn = get_db_conn_instance_for_path(&outside_path).await.unwrap();
        {
            let connections = TEST_DB_CONNECTIONS.lock().await;
            assert!(connections.keys().any(|path| path.ends_with("libra.db")));
            assert!(connections.contains_key(&outside_path));
        }

        close_cached_db_conn_instances_under_dir(&storage)
            .await
            .unwrap();
        {
            let connections = TEST_DB_CONNECTIONS.lock().await;
            assert!(
                !connections
                    .keys()
                    .any(
                        |path| canonicalize_cached_db_path(path)
                            .is_some_and(|canonical| canonical
                                .starts_with(fs::canonicalize(&storage).unwrap()))
                    ),
                "every cached pool beneath the storage directory must be closed"
            );
            assert!(
                connections.contains_key(&outside_path),
                "unrelated cached pools must remain open"
            );
        }
        under_conn
            .execute_unprepared("SELECT 1")
            .await
            .expect_err("closed repository pool must reject further queries");
        assert!(
            outside_conn.execute_unprepared("SELECT 1").await.is_ok(),
            "outside pool must still be usable"
        );
        close_cached_db_conn_instance_for_path(&outside_path)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_close_cached_db_conn_instance_for_path_matches_dotdot_alias() {
        let test_db = TestDbPath::new("test_close_cached_db_conn_alias.db").await;
        let db_path = PathBuf::from(&test_db.0);
        let parent = db_path.parent().unwrap();
        let alias_dir = parent.join("close_cached_db_alias_dir");
        fs::create_dir_all(&alias_dir).unwrap();
        let alias = alias_dir.join("..").join(db_path.file_name().unwrap());

        let cached = get_db_conn_instance_for_path(&alias).await.unwrap();
        let exact = get_db_conn_instance_for_path(&db_path).await.unwrap();
        {
            let connections = TEST_DB_CONNECTIONS.lock().await;
            assert!(connections.contains_key(&alias));
            assert!(connections.contains_key(&db_path));
        }

        close_cached_db_conn_instance_for_path(&db_path)
            .await
            .unwrap();
        {
            let connections = TEST_DB_CONNECTIONS.lock().await;
            assert!(!connections.contains_key(&alias));
            assert!(!connections.contains_key(&db_path));
        }
        cached
            .execute_unprepared("SELECT 1")
            .await
            .expect_err("a returned clone must also be closed");
        exact
            .execute_unprepared("SELECT 1")
            .await
            .expect_err("the exact-path pool must also be closed");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn write_transaction_adjusts_target_db_permissions_outside_cwd_repo() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let cwd_repo = temp.path().join("cwd_repo");
        let cwd_dot_libra = cwd_repo.join(".libra");
        fs::create_dir_all(&cwd_dot_libra).unwrap();
        let cwd_db_path = cwd_dot_libra.join("libra.db");
        let cwd_conn = create_database(cwd_db_path.to_str().unwrap())
            .await
            .unwrap();
        cwd_conn
            .execute_unprepared(
                "INSERT INTO config_kv (key, value) VALUES ('core.sharedRepository', 'group')",
            )
            .await
            .unwrap();
        fs::set_permissions(&cwd_db_path, fs::Permissions::from_mode(0o600)).unwrap();

        let target_repo = temp.path().join("target_repo");
        let target_dot_libra = target_repo.join(".libra");
        fs::create_dir_all(&target_dot_libra).unwrap();
        let target_db_path = target_dot_libra.join("libra.db");
        let target_conn = create_database(target_db_path.to_str().unwrap())
            .await
            .unwrap();
        target_conn
            .execute_unprepared(
                "INSERT INTO config_kv (key, value) VALUES ('core.sharedRepository', '0640')",
            )
            .await
            .unwrap();
        fs::set_permissions(&target_db_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Point cwd at `cwd_repo`, then run `write_transaction` on `target_conn`.
        let _cwd_guard = crate::utils::test::ChangeDirGuard::new(&cwd_repo);
        write_transaction(&target_conn, |txn| {
            Box::pin(async move {
                txn.execute_unprepared(
                    "INSERT INTO config_kv (key, value) VALUES ('test.remote_write', 'ok')",
                )
                .await
            })
        })
        .await
        .expect("write_transaction on target DB should succeed");

        // Target DB must be adjusted to its own 0640 mode; cwd DB must stay 0600.
        assert_eq!(
            fs::metadata(&target_db_path).unwrap().permissions().mode() & 0o7777,
            0o640,
            "target DB must be adjusted to its own configured shared mode"
        );
        assert_eq!(
            fs::metadata(&cwd_db_path).unwrap().permissions().mode() & 0o7777,
            0o600,
            "caller cwd DB must not be touched by a write_transaction on another DB"
        );

        let _ = target_conn.close().await;
        let _ = cwd_conn.close().await;
        crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&cwd_dot_libra));
        crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&target_dot_libra));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn write_transaction_rolls_back_when_db_chmod_fails() {
        let temp = tempfile::tempdir().unwrap();
        let dot_libra = temp.path().join(".libra");
        fs::create_dir_all(&dot_libra).unwrap();
        let db_path = dot_libra.join("libra.db");
        let conn = create_database(db_path.to_str().unwrap()).await.unwrap();
        conn.execute_unprepared(
            "INSERT INTO config_kv (key, value) VALUES ('core.sharedRepository', 'group')",
        )
        .await
        .unwrap();

        let _test_flag = crate::utils::test::ScopedEnvVar::set("LIBRA_TEST", "1");
        let _failpoint =
            crate::utils::test::ScopedEnvVar::set("LIBRA_TEST_SHARED_PERM_FAIL", "db-chmod");

        let err = write_transaction(&conn, |txn| {
            Box::pin(async move {
                txn.execute_unprepared(
                    "INSERT INTO config_kv (key, value) VALUES ('test.rollback_canary', 'committed')",
                )
                .await
            })
        })
        .await
        .expect_err("write_transaction must fail when db-chmod fails");

        assert!(
            err.to_string().contains("shared permissions"),
            "expected shared permissions error, got: {err}"
        );

        let canary =
            crate::internal::config::ConfigKv::get_with_conn(&conn, "test.rollback_canary")
                .await
                .unwrap();
        assert!(
            canary.is_none(),
            "database write must be rolled back when shared permission adjustment fails"
        );

        let _ = conn.close().await;
        crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&dot_libra));
    }

    #[cfg(windows)]
    fn long_sqlite_test_directory(root: &Path, minimum_units: usize) -> PathBuf {
        use std::os::windows::ffi::OsStrExt;

        let mut directory = root.to_path_buf();
        while directory.as_os_str().encode_wide().count() < minimum_units {
            directory.push("sqlite-long-path-segment");
        }
        fs::create_dir_all(&directory).expect("create long SQLite directory");
        directory
    }

    #[cfg(windows)]
    #[test]
    fn sqlite_filename_uses_extended_length_and_normalizes_windows_separators() {
        assert_eq!(
            sqlite_filename_for_path(Path::new(r"\\?\C:/repo/libra.db")),
            PathBuf::from(r"\\?\C:\repo\libra.db")
        );

        let temp = tempfile::tempdir().expect("create SQLite filename test directory");
        let directory = long_sqlite_test_directory(temp.path(), 260);
        let db_path = directory.join("libra.db");
        let filename = sqlite_filename_for_path(&db_path);
        let rendered = filename.to_string_lossy();
        assert!(
            rendered.starts_with(r"\\?\"),
            "long SQLite filename must use extended length: {rendered}"
        );
        assert!(
            !rendered.contains('/'),
            "extended SQLite filename must use backslashes: {rendered}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn sqlite_long_path_database_bootstraps_reopens_writes_reads_and_opens_readonly() {
        let temp = tempfile::tempdir().expect("create long-path SQLite test directory");
        let directory = long_sqlite_test_directory(temp.path(), 260);
        let db_path = directory.join("libra.db");
        let db_path_text = db_path.to_str().expect("UTF-8 long SQLite path");

        let writer = create_database_for_role(db_path_text, DatabaseRole::Repository)
            .await
            .expect("bootstrap SQLite database beyond MAX_PATH");
        writer
            .execute_unprepared("PRAGMA journal_mode = WAL")
            .await
            .expect("enable WAL on long-path database");
        writer
            .execute_unprepared("CREATE TABLE long_path_probe (value TEXT NOT NULL)")
            .await
            .expect("create long-path probe table");
        writer
            .execute_unprepared("INSERT INTO long_path_probe (value) VALUES ('persisted')")
            .await
            .expect("write long-path probe row");

        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
        assert!(
            wal_path.is_file(),
            "SQLite WAL sidecar must exist for long-path database: {}",
            wal_path.display()
        );
        assert!(
            shm_path.is_file(),
            "SQLite SHM sidecar must exist for long-path database: {}",
            shm_path.display()
        );
        writer
            .close()
            .await
            .expect("cleanly close initial long-path SQLite connection");

        let reopened = establish_connection_for_role(db_path_text, DatabaseRole::Repository)
            .await
            .expect("reopen SQLite database beyond MAX_PATH");
        let row = reopened
            .query_one_raw(Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT value FROM long_path_probe LIMIT 1",
            ))
            .await
            .expect("read long-path probe row")
            .expect("long-path probe row exists");
        let value: String = row
            .try_get_by_index(0)
            .expect("decode long-path probe value");
        assert_eq!(value, "persisted");
        reopened
            .close()
            .await
            .expect("cleanly close reopened long-path SQLite connection");

        let readonly = schema::open_readonly_connection_for_role(
            &db_path,
            Duration::from_secs(5),
            DatabaseRole::Repository,
        )
        .await
        .expect("open long-path SQLite database read-only");
        let row = readonly
            .query_one_raw(Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT value FROM long_path_probe LIMIT 1",
            ))
            .await
            .expect("read long-path probe row read-only")
            .expect("long-path probe row exists read-only");
        let value: String = row
            .try_get_by_index(0)
            .expect("decode read-only long-path probe value");
        assert_eq!(value, "persisted");
        readonly
            .close()
            .await
            .expect("cleanly close read-only long-path SQLite connection");
    }
}
