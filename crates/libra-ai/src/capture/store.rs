//! The only production entry that opens `.libra/private/capture.db`.
//!
//! Repository commands keep using `.libra/libra.db`. This module never
//! `ATTACH`es the two files onto one connection. The catalog copy reads
//! primary-key batches of at most 500 rows so a transcript column is not
//! loaded for the whole table at once.

use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use libra_core::storage::capture_witness::controlled_capture_requested;
use sea_orm::{
    DatabaseConnection, Statement,
    sqlx::{self, AssertSqlSafe, Executor, Row, ValueRef},
};

use crate::{
    internal::db::{
        self,
        schema::{self, DatabaseRole},
    },
    utils::util,
};

pub(super) enum Opened {
    Ordinary(DatabaseConnection),
    Controlled(db::ControlledPool),
}
impl Opened {
    pub(super) fn handle(&self) -> CaptureHandle<'_> {
        match self {
            Self::Ordinary(c) => CaptureHandle::Ordinary(c),
            Self::Controlled(c) => CaptureHandle::Controlled(c),
        }
    }
    fn ordinary(self) -> io::Result<DatabaseConnection> {
        match self {
            Self::Ordinary(c) => Ok(c),
            _ => Err(io::Error::other("expected ordinary connection")),
        }
    }
    fn controlled(self) -> io::Result<db::ControlledPool> {
        match self {
            Self::Controlled(c) => Ok(c),
            _ => Err(io::Error::other("expected controlled connection")),
        }
    }
    pub(super) async fn close(self) -> io::Result<()> {
        match self {
            Self::Ordinary(c) => c.close().await.map_err(io::Error::other),
            Self::Controlled(c) => c.close().await,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) enum CaptureHandle<'a> {
    Ordinary(&'a DatabaseConnection),
    Controlled(&'a db::ControlledPool),
}
impl CaptureHandle<'_> {
    async fn acquire(self) -> io::Result<sqlx::pool::PoolConnection<sqlx::Sqlite>> {
        match self {
            Self::Ordinary(c) => {
                db::managed_sqlite_acquisition(c.get_sqlite_connection_pool().acquire())
                    .await
                    .map_err(sqlx_io)
            }
            Self::Controlled(c) => c.acquire_checked().await,
        }
    }
    async fn begin(self) -> io::Result<sqlx::Transaction<'static, sqlx::Sqlite>> {
        match self {
            Self::Controlled(c) => c.begin_immediate_checked().await,
            Self::Ordinary(c) => db::managed_sqlite_acquisition(
                c.get_sqlite_connection_pool().begin_with("BEGIN IMMEDIATE"),
            )
            .await
            .map_err(sqlx_io),
        }
    }
    pub(super) fn get_database_backend(self) -> sea_orm::DbBackend {
        sea_orm::DbBackend::Sqlite
    }
    pub(super) async fn execute_unprepared(self, sql: &str) -> io::Result<()> {
        self.acquire()
            .await?
            .execute(AssertSqlSafe(sql))
            .await
            .map_err(sqlx_io)?;
        Ok(())
    }
    pub(super) async fn query_all_raw(
        self,
        stmt: Statement,
    ) -> io::Result<Vec<sea_orm::QueryResult>> {
        let mut q = sqlx::query(AssertSqlSafe(stmt.sql));
        if let Some(values) = stmt.values {
            for v in values.0 {
                let sea_orm::Value::String(text) = v else {
                    return Err(io::Error::other("expected text capture parameter"));
                };
                q = q.bind(text);
            }
        }
        Ok(q.fetch_all(&mut *self.acquire().await?)
            .await
            .map_err(sqlx_io)?
            .into_iter()
            .map(Into::into)
            .collect())
    }
    pub(super) async fn query_one_raw(
        self,
        stmt: Statement,
    ) -> io::Result<Option<sea_orm::QueryResult>> {
        Ok(self.query_all_raw(stmt).await?.into_iter().next())
    }
}
pub(super) fn require_mode(controlled: bool) -> io::Result<()> {
    if controlled_capture_requested() != controlled {
        return Err(io::Error::other(
            "use the capture opener matching the witness request",
        ));
    }
    Ok(())
}

/// Rows copied from one capture table in a single read. The catalog copy
/// never issues a larger `SELECT` of table data.
pub const CAPTURE_COPY_BATCH: usize = 500;

/// Highest data-row batch observed by the copy. Integration tests read this
/// to prove the shipped loop stays within [`CAPTURE_COPY_BATCH`].
#[doc(hidden)]
pub static CAPTURE_COPY_BATCH_PEAK: AtomicUsize = AtomicUsize::new(0);

const COPY_RECEIPT_TABLE: &str = "capture_catalog_copy_receipt";

/// `.libra/private/capture.db` for a repository storage directory.
pub fn capture_database_path(storage_root: &Path) -> PathBuf {
    storage_root.join("private").join("capture.db")
}

/// Busy timeout for command-path capture opens.
pub const COMMAND_BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Open the capture database for the current repository.
///
/// The storage root is the parent of [`crate::utils::path::database`].
pub async fn open_current() -> io::Result<DatabaseConnection> {
    let database = crate::utils::path::database();
    let Some(storage) = database.parent() else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "repository database path has no parent directory",
        ));
    };
    open(storage, COMMAND_BUSY_TIMEOUT).await
}

/// Open the capture database for `storage_root` (the `.libra` directory).
///
/// Creates `.libra/private` (mode `0700` on Unix) and `capture.db` when they
/// are missing, applies the capture schema, and copies catalog rows out of
/// `libra.db` once. A capture schema newer than this binary rejects only
/// this file.
pub async fn open(storage_root: &Path, busy_timeout: Duration) -> io::Result<DatabaseConnection> {
    require_mode(false)?;
    db::validate_sqlite_busy_timeout(busy_timeout)?;
    open_inner(storage_root, busy_timeout, false)
        .await?
        .ordinary()
}
pub async fn open_controlled(
    storage_root: &Path,
    busy_timeout: Duration,
) -> io::Result<db::ControlledPool> {
    require_mode(true)?;
    db::validate_sqlite_busy_timeout(busy_timeout)?;
    db::within_controlled_budget(busy_timeout, open_inner(storage_root, busy_timeout, true))
        .await?
        .controlled()
}
async fn open_inner(
    storage_root: &Path,
    busy_timeout: Duration,
    controlled: bool,
) -> io::Result<Opened> {
    let repo_root = storage_root.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "capture storage root has no repository parent",
        )
    })?;
    // The witness sees both roots before this function creates, copies, or
    // detaches anything. A mismatch leaves the repository untouched.
    if controlled {
        use libra_core::storage::capture_origin as origin;
        let path = storage_root.join(util::DATABASE);
        if origin::guard_lane(&path).is_none() {
            origin::install_admission_guard(
                &path,
                origin::OpenLane::Controlled,
                false,
                false,
                true,
            )?;
        }
    }
    if controlled {
        libra_core::storage::capture_witness::observe_async(
            repo_root,
            Some(storage_root),
            "capture-open",
        )
        .await?;
    }
    let private_dir = storage_root.join("private");
    ensure_private_dir(&private_dir)?;
    let db_path = private_dir.join("capture.db");
    reject_symlink(&db_path)?;
    let conn = connect_capture_file(&db_path, busy_timeout, false, controlled).await?;
    ensure_capture_schema(conn.handle()).await?;
    let repository = storage_root.join(util::DATABASE);
    if !copy_receipt_present(conn.handle()).await? {
        if repository.is_file() && !repository_is_symlink(&repository)? {
            copy_batch(conn.handle(), &repository, true).await?;
        } else {
            write_copy_receipt(conn.handle()).await?;
        }
    }
    if controlled {
        conn.close().await.map_err(io::Error::other)?;
        libra_core::storage::capture_witness::observe_async(
            repo_root,
            Some(storage_root),
            "capture-copied",
        )
        .await?;
        let reader = open_readonly_controlled(storage_root, busy_timeout).await?;
        super::detach::detach_handle(CaptureHandle::Controlled(&reader), &repository).await?;
        reader.close().await.map_err(io::Error::other)?;
        libra_core::storage::capture_witness::observe_async(
            repo_root,
            Some(storage_root),
            "capture-settled",
        )
        .await?;
        return open_existing_writer_inner(storage_root, busy_timeout, true).await;
    }
    if repository.is_file() && !repository_is_symlink(&repository)? {
        libra_core::storage::capture_witness::observe_async(
            repo_root,
            Some(storage_root),
            "capture-copied",
        )
        .await?;
        super::detach::detach_handle(conn.handle(), &repository).await?;
    }
    libra_core::storage::capture_witness::observe_async(
        repo_root,
        Some(storage_root),
        "capture-settled",
    )
    .await?;
    Ok(conn)
}

/// Open an existing capture database without creating it or copying rows.
///
/// A missing file is [`ErrorKind::NotFound`]. Schema repair and the catalog
/// copy stay on [`open`]. This is still the capture-store entry: callers do
/// not open `.libra/private/capture.db` themselves.
pub async fn open_readonly(
    storage_root: &Path,
    busy_timeout: Duration,
) -> io::Result<DatabaseConnection> {
    require_mode(false)?;
    open_readonly_inner(storage_root, busy_timeout, false)
        .await?
        .ordinary()
}
pub async fn open_readonly_controlled(
    storage_root: &Path,
    busy_timeout: Duration,
) -> io::Result<db::ControlledPool> {
    require_mode(true)?;
    db::within_controlled_budget(
        busy_timeout,
        open_readonly_inner(storage_root, busy_timeout, true),
    )
    .await?
    .controlled()
}
async fn open_readonly_inner(
    storage_root: &Path,
    busy_timeout: Duration,
    controlled: bool,
) -> io::Result<Opened> {
    let db_path = capture_database_path(storage_root);
    if !db_path.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "capture database is not present",
        ));
    }
    reject_symlink(&db_path)?;
    connect_capture_file(&db_path, busy_timeout, true, controlled).await
}

/// Open an existing capture database for a catalog write.
///
/// Does not copy rows and does not detach. Detach takes an immediate lock on
/// `libra.db`, and the caller may already hold the traces-ref transaction on
/// that file. The two databases are never attached.
pub async fn open_existing_writer(
    storage_root: &Path,
    busy_timeout: Duration,
) -> io::Result<DatabaseConnection> {
    require_mode(false)?;
    open_existing_writer_inner(storage_root, busy_timeout, false)
        .await?
        .ordinary()
}
pub async fn open_existing_writer_controlled(
    storage_root: &Path,
    busy_timeout: Duration,
) -> io::Result<db::ControlledPool> {
    require_mode(true)?;
    db::within_controlled_budget(
        busy_timeout,
        open_existing_writer_inner(storage_root, busy_timeout, true),
    )
    .await?
    .controlled()
}
async fn open_existing_writer_inner(
    storage_root: &Path,
    busy_timeout: Duration,
    controlled: bool,
) -> io::Result<Opened> {
    let db_path = capture_database_path(storage_root);
    if !db_path.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "capture database is not present",
        ));
    }
    reject_symlink(&db_path)?;
    let conn = connect_capture_file(&db_path, busy_timeout, false, controlled).await?;
    ensure_capture_schema(conn.handle()).await?;
    Ok(conn)
}

/// Copy capture-catalog rows from a repository database into an open capture
/// database. A second call inserts no additional rows. Primary keys are read
/// at most [`CAPTURE_COPY_BATCH`] at a time.
pub async fn copy_catalog_from_repository(
    capture: &DatabaseConnection,
    repository_db: &Path,
) -> io::Result<()> {
    require_mode(false)?;
    copy_batch(CaptureHandle::Ordinary(capture), repository_db, false).await
}
#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub static INTERRUPT_COPY: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "test-bridge-hooks")]
struct ArmedCopyInterrupt {
    id: u64,
    path: PathBuf,
    point: usize,
}

#[cfg(feature = "test-bridge-hooks")]
static COPY_INTERRUPT_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(feature = "test-bridge-hooks")]
static COPY_INTERRUPT: std::sync::Mutex<Vec<ArmedCopyInterrupt>> =
    std::sync::Mutex::new(Vec::new());

/// Arm a copy-boundary failure for one canonical repository database.
///
/// Several repositories may be armed at once. Drop removes only this guard's
/// id, including during unwind, and leaves every other arm in place.
#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub fn arm_copy_interrupt(repository_db: &Path, point: usize) -> io::Result<CopyInterruptGuard> {
    let path = repository_db.canonicalize().map_err(|error| {
        io::Error::other(format!(
            "copy interrupt could not canonicalize the repository database: {error}"
        ))
    })?;
    let id = COPY_INTERRUPT_IDS.fetch_add(1, Ordering::Relaxed);
    let mut slot = COPY_INTERRUPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.push(ArmedCopyInterrupt { id, path, point });
    Ok(CopyInterruptGuard { id })
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub struct CopyInterruptGuard {
    id: u64,
}

#[cfg(feature = "test-bridge-hooks")]
impl Drop for CopyInterruptGuard {
    fn drop(&mut self) {
        let mut slot = COPY_INTERRUPT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.retain(|armed| armed.id != self.id);
    }
}

fn copy_boundary_for(repository_db: &Path, point: usize) -> io::Result<()> {
    #[cfg(feature = "test-bridge-hooks")]
    {
        // Legacy process-wide arm. Existing callers that store `INTERRUPT_COPY`
        // keep that behavior. Path-scoped arms do not set the atomic, so they
        // cannot interrupt a different repository database.
        if INTERRUPT_COPY.load(Ordering::Relaxed) == point {
            return Err(io::Error::other("copy interrupted"));
        }
        let slot = COPY_INTERRUPT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot
            .iter()
            .any(|armed| armed.point == point && copy_interrupt_targets(&armed.path, repository_db))
        {
            return Err(io::Error::other("copy interrupted"));
        }
    }
    #[cfg(not(feature = "test-bridge-hooks"))]
    {
        let _ = (repository_db, point);
    }
    Ok(())
}

#[cfg(feature = "test-bridge-hooks")]
fn copy_interrupt_targets(canonical: &Path, repository_db: &Path) -> bool {
    if canonical == repository_db {
        return true;
    }
    match repository_db.canonicalize() {
        Ok(live) => live == canonical,
        // An unproven path must not inherit another database's fault.
        Err(_) => false,
    }
}
async fn copy_batch(
    capture: CaptureHandle<'_>,
    repository_db: &Path,
    receipt: bool,
) -> io::Result<()> {
    if !repository_db.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "capture catalog copy could not find the repository database; create the repository, then retry",
        ));
    }
    reject_symlink(repository_db)?;
    let controlled = matches!(capture, CaptureHandle::Controlled(_));
    let opened = if let CaptureHandle::Controlled(c) = capture {
        Opened::Controlled(db::controlled_repository(c, repository_db, true).await?)
    } else {
        Opened::Ordinary(
            schema::open_readonly_connection_for_role(
                repository_db,
                Duration::from_secs(30),
                DatabaseRole::Repository,
            )
            .await
            .map_err(|error| {
                io::Error::other(format!(
                    "capture catalog copy could not read the repository database: {error}"
                ))
            })?,
        )
    };
    let source = opened.handle();
    assert_single_database(source, "repository").await?;
    assert_single_database(capture, "capture").await?;
    let tables = declared_capture_tables();

    if controlled {
        for table in &tables {
            if table_exists(source, table).await?
                && table_columns(source, table).await? != table_columns(capture, table).await?
            {
                return Err(io::Error::other("unsupported controlled copy shape"));
            }
        }
    }
    set_foreign_keys(capture, false).await?;
    let copy_result = async {
        let mut tx = capture.begin().await?;
        // A repository that never inserted into an AUTOINCREMENT table has no
        // sqlite_sequence at all. That is not contradictory; there is no
        // allocation floor to restore.
        let source_has_sequence = table_exists(source, "sqlite_sequence").await?;
        for table in tables {
            if !table_exists(source, &table).await? {
                continue;
            }
            let bridge = libra_core::storage::capture_origin::BRIDGE_SEQUENCE_TABLES
                .contains(&table.as_str());
            let prepared = if bridge {
                // Destination evidence is judged before INSERT. SQLite would
                // otherwise advance a negative or low counter while copying
                // explicit primary keys, hiding the contradiction.
                Some(prepare_bridge_sequence(source, &mut tx, &table, source_has_sequence).await?)
            } else {
                None
            };
            copy_table(source, &mut tx, &table, repository_db).await?;
            if let Some(prepared) = prepared {
                restore_bridge_sequence(&mut tx, &table, prepared).await?;
                if table == "agent_bridge_event" {
                    copy_boundary_for(repository_db, 2)?;
                }
            }
        }
        copy_boundary_for(repository_db, 3)?;
        if receipt {
            sea_orm::sqlx::query(
                "INSERT OR IGNORE INTO capture_catalog_copy_receipt(id,copied_at) VALUES(1,?)",
            )
            .bind(
                libra_core::storage::capture_witness::split_timestamp()
                    .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
            )
            .execute(&mut *tx)
            .await
            .map_err(sqlx_io)?;
        }
        tx.commit().await.map_err(sqlx_io)
    }
    .await;
    let restored = set_foreign_keys(capture, true).await;
    opened.close().await.map_err(|error| {
        io::Error::other(format!(
            "capture catalog copy could not close the repository database: {error}"
        ))
    })?;
    copy_result?;
    restored?;
    Ok(())
}

pub(crate) fn declared_capture_tables() -> Vec<String> {
    let mut tables = Vec::new();
    for line in schema::CAPTURE_DATABASE_SQL.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("CREATE TABLE IF NOT EXISTS ")
            .or_else(|| trimmed.strip_prefix("CREATE TABLE "));
        let Some(rest) = rest else {
            continue;
        };
        let name = rest
            .trim_start_matches('`')
            .trim_start_matches('"')
            .split(['`', '"', ' ', '('])
            .next()
            .unwrap_or("");
        if name.is_empty()
            || name == "schema_versions"
            || name == COPY_RECEIPT_TABLE
            || !safe_ident(name)
        {
            continue;
        }
        if !tables.iter().any(|existing| existing == name) {
            tables.push(name.to_owned());
        }
    }
    // Tombstone triggers reject session and checkpoint inserts that match an
    // existing tombstone. Copy those guarding rows after the rows they protect.
    if let Some(index) = tables
        .iter()
        .position(|name| name == "agent_import_tombstone")
    {
        let tombstone = tables.remove(index);
        tables.push(tombstone);
    }
    tables
}

async fn copy_table(
    source: CaptureHandle<'_>,
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    repository_db: &Path,
) -> io::Result<()> {
    let columns = table_columns(source, table).await?;
    if columns.is_empty() {
        return Err(io::Error::other(format!(
            "capture catalog copy found no columns on table '{table}'"
        )));
    }
    let quoted_columns = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let without_rowid = table_sql(source, table)
        .await?
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("WITHOUT ROWID"));
    let controlled = matches!(source, CaptureHandle::Controlled(_));
    if controlled {
        let hidden = text_column(
            source,
            &format!("SELECT name FROM pragma_table_xinfo('{table}') WHERE hidden<>0"),
        )
        .await?;
        if without_rowid || !hidden.is_empty() {
            return Err(io::Error::other(format!(
                "unsupported controlled copy shape for '{table}'; repository catalog retained"
            )));
        }
    }
    let primary_key = if controlled {
        Vec::new()
    } else {
        primary_key_columns(source, table).await?
    };
    if without_rowid {
        copy_without_rowid(
            source,
            capture,
            table,
            &columns,
            &quoted_columns,
            &primary_key,
            repository_db,
        )
        .await
    } else {
        copy_by_rowid(
            source,
            capture,
            table,
            &columns,
            &quoted_columns,
            &primary_key,
            repository_db,
        )
        .await
    }
}

async fn copy_by_rowid(
    source: CaptureHandle<'_>,
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    columns: &[String],
    quoted_columns: &str,
    primary_key: &[String],
    repository_db: &Path,
) -> io::Result<()> {
    let controlled = matches!(source, CaptureHandle::Controlled(_));
    // Controlled qualification keeps the hidden signed rowid. Ordinary copies
    // must not: a TEXT primary key such as agent_session(session_id) has an
    // independent hidden rowid, and inserting it makes INSERT OR IGNORE drop
    // a distinct business key that happens to share that rowid.
    if controlled
        && columns.iter().any(|column| {
            ["rowid", "oid", "_rowid_"]
                .iter()
                .any(|alias| column.eq_ignore_ascii_case(alias))
        })
    {
        return Err(io::Error::other(
            "capture copy cannot preserve a shadowed rowid",
        ));
    }
    let mut columns = columns.to_vec();
    let selected = if controlled {
        columns.insert(0, "rowid".into());
        format!("rowid,{quoted_columns}")
    } else {
        quoted_columns.to_owned()
    };
    let key_positions = if controlled {
        Vec::new()
    } else {
        primary_key_positions(table, &columns, primary_key)?
    };
    let mut last_rowid: Option<i64> = None;
    loop {
        let predicate = if last_rowid.is_some() {
            "WHERE rowid > ?"
        } else {
            ""
        };
        let keys = query_i64s(
            source,
            &format!(
                "SELECT rowid FROM \"{table}\" {predicate} ORDER BY rowid LIMIT {CAPTURE_COPY_BATCH}"
            ),
            last_rowid,
        )
        .await?;
        let Some(batch_last) = keys.last().copied() else {
            return Ok(());
        };
        last_rowid = Some(batch_last);
        let placeholders = vec!["?"; keys.len()].join(", ");
        let sql = format!("SELECT {selected} FROM \"{table}\" WHERE rowid IN ({placeholders})");
        let rows = fetch_cells(source, &sql, &keys).await?;
        note_batch(rows.len())?;
        insert_rows(
            controlled,
            capture,
            table,
            &columns,
            &rows,
            &key_positions,
            repository_db,
        )
        .await?;
        if keys.len() < CAPTURE_COPY_BATCH {
            return Ok(());
        }
    }
}

async fn copy_without_rowid(
    source: CaptureHandle<'_>,
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    columns: &[String],
    quoted_columns: &str,
    primary_key: &[String],
    repository_db: &Path,
) -> io::Result<()> {
    if primary_key.is_empty() {
        return Err(io::Error::other(format!(
            "capture catalog copy cannot page table '{table}' because it has no primary key"
        )));
    }
    let key_positions = primary_key_positions(table, columns, primary_key)?;
    let order = primary_key
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut offset = 0_i64;
    loop {
        let key_sql = format!(
            "SELECT {order} FROM \"{table}\" ORDER BY {order} LIMIT {CAPTURE_COPY_BATCH} OFFSET {offset}"
        );
        let key_rows = fetch_cells(source, &key_sql, &[]).await?;
        if key_rows.is_empty() {
            return Ok(());
        }
        offset += i64::try_from(key_rows.len()).unwrap_or(i64::MAX);
        // The key query already loaded only key columns. Fetch the matching
        // data rows, still capped at the batch size, so transcript bodies
        // from later keys stay on disk.
        let mut predicate = String::new();
        let mut binds = Vec::new();
        for key in &key_rows {
            if !predicate.is_empty() {
                predicate.push_str(" OR ");
            }
            predicate.push('(');
            for (index, column) in primary_key.iter().enumerate() {
                if index > 0 {
                    predicate.push_str(" AND ");
                }
                predicate.push_str(&format!("\"{column}\" IS ?"));
                binds.push(key.get(index).cloned().unwrap_or(Cell::Null));
            }
            predicate.push(')');
        }
        let sql = format!("SELECT {quoted_columns} FROM \"{table}\" WHERE {predicate}");
        let rows = fetch_bound_cells(source, &sql, &binds).await?;
        note_batch(rows.len())?;
        insert_rows(
            matches!(source, CaptureHandle::Controlled(_)),
            capture,
            table,
            columns,
            &rows,
            &key_positions,
            repository_db,
        )
        .await?;
        if key_rows.len() < CAPTURE_COPY_BATCH {
            return Ok(());
        }
    }
}

fn note_batch(len: usize) -> io::Result<()> {
    if len > CAPTURE_COPY_BATCH {
        return Err(io::Error::other(format!(
            "capture catalog copy loaded {len} rows in one batch; the limit is {CAPTURE_COPY_BATCH}"
        )));
    }
    let mut current = CAPTURE_COPY_BATCH_PEAK.load(Ordering::Relaxed);
    while current < len {
        match CAPTURE_COPY_BATCH_PEAK.compare_exchange_weak(
            current,
            len,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
    Ok(())
}

fn primary_key_positions(
    table: &str,
    columns: &[String],
    primary_key: &[String],
) -> io::Result<Vec<usize>> {
    let mut positions = Vec::with_capacity(primary_key.len());
    for key in primary_key {
        let Some(index) = columns.iter().position(|column| column == key) else {
            return Err(io::Error::other(format!(
                "capture catalog copy could not find primary key column '{key}' on table '{table}'"
            )));
        };
        positions.push(index);
    }
    Ok(positions)
}

async fn insert_rows(
    controlled: bool,
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    columns: &[String],
    rows: &[Vec<Cell>],
    key_positions: &[usize],
    repository_db: &Path,
) -> io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let quoted = columns
        .iter()
        .map(|column| format!("\"{column}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = vec!["?"; columns.len()].join(", ");
    let insert = if controlled {
        "INSERT"
    } else {
        "INSERT OR IGNORE"
    };
    let sql = format!("{insert} INTO \"{table}\" ({quoted}) VALUES ({placeholders})");
    let connection = capture;
    for row in rows {
        if row.len() != columns.len() {
            return Err(io::Error::other(format!(
                "capture catalog copy read an unexpected column count from table '{table}'"
            )));
        }
        let mut query = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql.clone()));
        for cell in row {
            query = bind_cell(query, cell);
        }
        let inserted = query.execute(&mut *connection).await.map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not write table '{table}': {error}"
            ))
        })?;
        // Tombstone triggers RAISE(ABORT), so an intentional erasure refusal
        // fails this statement instead of looking like a skipped insert.
        // INSERT OR IGNORE only reports zero rows for a constraint conflict.
        // That is success solely when the same primary key is already present.
        if !controlled && inserted.rows_affected() == 0 {
            verify_ignored_primary_key(connection, table, columns, row, key_positions).await?;
        }
        copy_boundary_for(repository_db, 1)?;
    }
    Ok(())
}

async fn verify_ignored_primary_key(
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    columns: &[String],
    row: &[Cell],
    key_positions: &[usize],
) -> io::Result<()> {
    if key_positions.is_empty() {
        return Err(io::Error::other(format!(
            "capture catalog copy ignored a row in table '{table}' that has no primary key to verify"
        )));
    }
    let mut predicate = String::new();
    for (index, position) in key_positions.iter().copied().enumerate() {
        if index > 0 {
            predicate.push_str(" AND ");
        }
        let Some(column) = columns.get(position) else {
            return Err(io::Error::other(format!(
                "capture catalog copy could not verify an ignored row in table '{table}'"
            )));
        };
        predicate.push_str(&format!("\"{column}\" IS ?"));
    }
    let sql = format!("SELECT 1 FROM \"{table}\" WHERE {predicate} LIMIT 1");
    let mut query = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql));
    for position in key_positions {
        let Some(cell) = row.get(*position) else {
            return Err(io::Error::other(format!(
                "capture catalog copy could not verify an ignored row in table '{table}'"
            )));
        };
        query = bind_cell(query, cell);
    }
    let present = query
        .fetch_optional(&mut *capture)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not verify an ignored row in table '{table}': {error}"
            ))
        })?
        .is_some();
    if !present {
        return Err(io::Error::other(format!(
            "capture catalog copy ignored a row in table '{table}' whose primary key is not already present"
        )));
    }
    Ok(())
}

fn bind_cell<'q>(
    query: sea_orm::sqlx::query::Query<
        'q,
        sea_orm::sqlx::Sqlite,
        sea_orm::sqlx::sqlite::SqliteArguments,
    >,
    cell: &Cell,
) -> sea_orm::sqlx::query::Query<'q, sea_orm::sqlx::Sqlite, sea_orm::sqlx::sqlite::SqliteArguments>
{
    match cell {
        Cell::Null => query.bind(Option::<i64>::None),
        Cell::Integer(value) => query.bind(*value),
        Cell::Real(value) => query.bind(*value),
        Cell::Text(value) => query.bind(value.clone()),
        Cell::Blob(value) => query.bind(value.clone()),
    }
}

#[derive(Clone, Debug)]
enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

async fn fetch_cells(
    source: CaptureHandle<'_>,
    sql: &str,
    rowids: &[i64],
) -> io::Result<Vec<Vec<Cell>>> {
    let mut connection = source.acquire().await?;
    let mut query = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()));
    for rowid in rowids {
        query = query.bind(*rowid);
    }
    let rows = query.fetch_all(&mut *connection).await.map_err(|error| {
        io::Error::other(format!("capture catalog copy could not read rows: {error}"))
    })?;
    rows_to_cells(&rows)
}

async fn fetch_bound_cells(
    source: CaptureHandle<'_>,
    sql: &str,
    binds: &[Cell],
) -> io::Result<Vec<Vec<Cell>>> {
    let mut connection = source.acquire().await?;
    let mut query = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()));
    for cell in binds {
        query = bind_cell(query, cell);
    }
    let rows = query.fetch_all(&mut *connection).await.map_err(|error| {
        io::Error::other(format!(
            "capture catalog copy could not read keyed rows: {error}"
        ))
    })?;
    rows_to_cells(&rows)
}

fn rows_to_cells(rows: &[sea_orm::sqlx::sqlite::SqliteRow]) -> io::Result<Vec<Vec<Cell>>> {
    let mut decoded = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells = Vec::with_capacity(row.len());
        for index in 0..row.len() {
            cells.push(decode_cell(row, index)?);
        }
        decoded.push(cells);
    }
    Ok(decoded)
}

fn decode_cell(row: &sea_orm::sqlx::sqlite::SqliteRow, index: usize) -> io::Result<Cell> {
    let type_name = {
        let raw = row.try_get_raw(index).map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not decode a column: {error}"
            ))
        })?;
        if raw.is_null() {
            return Ok(Cell::Null);
        }
        raw.type_info().to_string()
    };
    let decode_error = |kind: &str| {
        io::Error::other(format!(
            "capture catalog copy could not decode a {kind} column"
        ))
    };
    match type_name.as_str() {
        "NULL" => Ok(Cell::Null),
        "INTEGER" | "INT4" => row
            .try_get(index)
            .map(Cell::Integer)
            .map_err(|_| decode_error("integer")),
        "BOOLEAN" => row
            .try_get::<bool, _>(index)
            .map(|value| Cell::Integer(i64::from(value)))
            .map_err(|_| decode_error("boolean")),
        "REAL" => row
            .try_get(index)
            .map(Cell::Real)
            .map_err(|_| decode_error("real")),
        "TEXT" | "DATE" | "TIME" | "DATETIME" => row
            .try_get(index)
            .map(Cell::Text)
            .map_err(|_| decode_error("text")),
        "BLOB" => row
            .try_get(index)
            .map(Cell::Blob)
            .map_err(|_| decode_error("blob")),
        "NUMERIC" => {
            if let Ok(value) = row.try_get::<i64, _>(index) {
                Ok(Cell::Integer(value))
            } else if let Ok(value) = row.try_get::<f64, _>(index) {
                Ok(Cell::Real(value))
            } else {
                row.try_get(index)
                    .map(Cell::Text)
                    .map_err(|_| decode_error("numeric"))
            }
        }
        other => Err(io::Error::other(format!(
            "capture catalog copy found an unsupported SQLite type '{other}'"
        ))),
    }
}

async fn query_i64s(
    source: CaptureHandle<'_>,
    sql: &str,
    bound: Option<i64>,
) -> io::Result<Vec<i64>> {
    let mut connection = source.acquire().await?;
    let query = sea_orm::sqlx::query_scalar::<_, i64>(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()));
    let query = if let Some(key) = bound {
        query.bind(key)
    } else {
        query
    };
    query.fetch_all(&mut *connection).await.map_err(|error| {
        io::Error::other(format!(
            "capture catalog copy could not read primary keys: {error}"
        ))
    })
}

struct PreparedBridgeSequence {
    source_seq: Option<i64>,
    existing_dest: Option<i64>,
    pk_column: &'static str,
}

async fn prepare_bridge_sequence(
    source: CaptureHandle<'_>,
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    source_has_sequence: bool,
) -> io::Result<PreparedBridgeSequence> {
    let pk_column = match table {
        "agent_bridge_event" => "event_id",
        "agent_bridge_link" => "link_id",
        _ => {
            return Err(io::Error::other(format!(
                "capture catalog copy cannot restore an unknown bridge sequence for '{table}'"
            )));
        }
    };
    if !safe_ident(table) || !safe_ident(pk_column) {
        return Err(io::Error::other(format!(
            "capture catalog copy refused sequence metadata for '{table}'"
        )));
    }
    let existing_dest = if sequence_table_exists(capture).await? {
        match query_integer_sequence(capture, table).await? {
            Some(value) if value < 0 => {
                return Err(io::Error::other(format!(
                    "capture catalog copy refused negative destination sqlite_sequence {value} for table '{table}'"
                )));
            }
            Some(value) => {
                let preexisting_max = max_pk(capture, table, pk_column).await?;
                if value < preexisting_max {
                    return Err(io::Error::other(format!(
                        "capture catalog copy refused contradictory destination sqlite_sequence {value} below preexisting max {pk_column} {preexisting_max} for table '{table}'"
                    )));
                }
                Some(value)
            }
            None => None,
        }
    } else {
        None
    };
    let source_seq = if source_has_sequence {
        let mut source_conn = source.acquire().await?;
        match query_integer_sequence(&mut source_conn, table).await? {
            Some(n) if n < 0 => {
                return Err(io::Error::other(format!(
                    "capture catalog copy refused negative sqlite_sequence {n} for table '{table}'"
                )));
            }
            Some(n) => {
                let source_max = max_pk(&mut source_conn, table, pk_column).await?;
                if n < source_max {
                    return Err(io::Error::other(format!(
                        "capture catalog copy refused contradictory sqlite_sequence {n} below max {pk_column} {source_max} for table '{table}'"
                    )));
                }
                Some(n)
            }
            None => None,
        }
    } else {
        None
    };
    Ok(PreparedBridgeSequence {
        source_seq,
        existing_dest,
        pk_column,
    })
}

async fn restore_bridge_sequence(
    capture: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    prepared: PreparedBridgeSequence,
) -> io::Result<()> {
    let Some(n) = prepared.source_seq else {
        return Ok(());
    };
    ensure_sequence_table(capture).await?;
    let dest_max = max_pk(capture, table, prepared.pk_column).await?;
    let target_seq = prepared.existing_dest.unwrap_or(0).max(n).max(dest_max);
    let updated = sea_orm::sqlx::query("UPDATE sqlite_sequence SET seq=? WHERE name=?")
        .bind(target_seq)
        .bind(table)
        .execute(&mut *capture)
        .await
        .map_err(sqlx_io)?
        .rows_affected();
    if updated > 1 {
        return Err(io::Error::other(format!(
            "capture catalog copy refused duplicate destination sqlite_sequence rows for table '{table}'"
        )));
    }
    if updated == 0 {
        sea_orm::sqlx::query("INSERT INTO sqlite_sequence(name,seq) VALUES (?,?)")
            .bind(table)
            .bind(target_seq)
            .execute(&mut *capture)
            .await
            .map_err(sqlx_io)?;
    }
    Ok(())
}

fn parse_sequence(table: &str, text: &str) -> io::Result<i64> {
    text.parse::<i64>().map_err(|_| {
        io::Error::other(format!(
            "capture catalog copy refused malformed sqlite_sequence value for table '{table}'"
        ))
    })
}

async fn max_pk(
    conn: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
    pk_column: &str,
) -> io::Result<i64> {
    let Some(text) = query_optional_text(
        conn,
        &format!("SELECT CAST(MAX(\"{pk_column}\") AS TEXT) FROM \"{table}\""),
        None,
    )
    .await?
    else {
        return Ok(0);
    };
    text.parse::<i64>().map_err(|_| {
        io::Error::other(format!(
            "capture catalog copy could not read max {pk_column} for table '{table}'"
        ))
    })
}

async fn ensure_sequence_table(capture: &mut sea_orm::sqlx::SqliteConnection) -> io::Result<()> {
    let exists = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
    )
    .fetch_optional(&mut *capture)
    .await
    .map_err(sqlx_io)?
    .is_some();
    if exists {
        return Ok(());
    }
    // SQLite normally creates this table with the first AUTOINCREMENT table.
    // An empty capture file that has not initialized one yet still needs the
    // allocation floor before the receipt is published.
    sea_orm::sqlx::query("CREATE TABLE sqlite_sequence(name,seq)")
        .execute(&mut *capture)
        .await
        .map_err(sqlx_io)?;
    Ok(())
}

async fn sequence_table_exists(conn: &mut sea_orm::sqlx::SqliteConnection) -> io::Result<bool> {
    Ok(sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(sqlx_io)?
    .is_some())
}

async fn query_integer_sequence(
    conn: &mut sea_orm::sqlx::SqliteConnection,
    table: &str,
) -> io::Result<Option<i64>> {
    let rows = sea_orm::sqlx::query(
        "SELECT typeof(seq), CAST(seq AS TEXT) FROM sqlite_sequence WHERE name=? LIMIT 2",
    )
    .bind(table.to_owned())
    .fetch_all(&mut *conn)
    .await
    .map_err(sqlx_io)?;
    let row = match rows.len() {
        0 => return Ok(None),
        1 => &rows[0],
        _ => {
            return Err(io::Error::other(format!(
                "capture catalog copy refused duplicate sqlite_sequence rows for table '{table}'"
            )));
        }
    };
    let storage = row
        .try_get::<Option<String>, _>(0)
        .map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not read sqlite_sequence storage class for table '{table}': {error}"
            ))
        })?
        .ok_or_else(|| {
            io::Error::other(format!(
                "capture catalog copy refused sqlite_sequence storage class 'null' for table '{table}'"
            ))
        })?;
    if storage != "integer" {
        return Err(io::Error::other(format!(
            "capture catalog copy refused sqlite_sequence storage class '{storage}' for table '{table}'"
        )));
    }
    let text = row
        .try_get::<Option<String>, _>(1)
        .map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not read sqlite_sequence for table '{table}': {error}"
            ))
        })?
        .ok_or_else(|| {
            io::Error::other(format!(
                "capture catalog copy refused malformed sqlite_sequence value for table '{table}'"
            ))
        })?;
    parse_sequence(table, &text).map(Some)
}

async fn query_optional_text(
    conn: &mut sea_orm::sqlx::SqliteConnection,
    sql: &str,
    bind: Option<&str>,
) -> io::Result<Option<String>> {
    let mut query = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql.to_owned()));
    if let Some(value) = bind {
        query = query.bind(value.to_owned());
    }
    let Some(row) = query.fetch_optional(&mut *conn).await.map_err(sqlx_io)? else {
        return Ok(None);
    };
    row.try_get::<Option<String>, _>(0).map_err(|error| {
        io::Error::other(format!(
            "capture catalog copy could not read a sequence value: {error}"
        ))
    })
}

async fn table_columns(source: CaptureHandle<'_>, table: &str) -> io::Result<Vec<String>> {
    let sql = format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid");
    text_column(source, &sql).await
}

async fn primary_key_columns(source: CaptureHandle<'_>, table: &str) -> io::Result<Vec<String>> {
    let sql = format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0 ORDER BY pk");
    text_column(source, &sql).await
}

async fn table_sql(source: CaptureHandle<'_>, table: &str) -> io::Result<Option<String>> {
    let row = source
        .query_one_raw(Statement::from_sql_and_values(
            source.get_database_backend(),
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
            [table.into()],
        ))
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not read the schema of table '{table}': {error}"
            ))
        })?;
    match row {
        Some(row) => row.try_get_by_index::<Option<String>>(0).map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not read the schema text of table '{table}': {error}"
            ))
        }),
        None => Ok(None),
    }
}

async fn text_column(source: CaptureHandle<'_>, sql: &str) -> io::Result<Vec<String>> {
    let rows = source
        .query_all_raw(Statement::from_string(
            source.get_database_backend(),
            sql.to_owned(),
        ))
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture catalog copy could not read table metadata: {error}"
            ))
        })?;
    rows.into_iter()
        .map(|row| {
            row.try_get_by_index::<String>(0).map_err(|error| {
                io::Error::other(format!(
                    "capture catalog copy could not read a column name: {error}"
                ))
            })
        })
        .collect()
}

pub(super) async fn table_exists(conn: CaptureHandle<'_>, table: &str) -> io::Result<bool> {
    Ok(
        sqlx::query("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?")
            .bind(table)
            .fetch_optional(&mut *conn.acquire().await?)
            .await
            .map_err(sqlx_io)?
            .is_some(),
    )
}
async fn ensure_capture_schema(conn: CaptureHandle<'_>) -> io::Result<()> {
    let current = if table_exists(conn, "schema_versions").await? {
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(version) FROM schema_versions")
            .fetch_one(&mut *conn.acquire().await?)
            .await
            .map_err(sqlx_io)?
    } else {
        None
    };
    let latest = schema::latest_schema_version_for_role(DatabaseRole::Capture)?;
    if let Some(current) = current
        && latest.is_none_or(|latest| current > latest)
    {
        return Err(io::Error::other(format!(
            "capture database schema version {current} is newer than this Libra binary supports (latest supported: {}); install a newer Libra binary. The repository database was not changed",
            schema_version_text(latest)
        )));
    }
    if current == latest && current.is_some() {
        return Ok(());
    }
    let mut txn = conn.begin().await?;
    async {
        txn.execute(schema::CAPTURE_DATABASE_SQL).await?;
        sqlx::query(
            "INSERT OR IGNORE INTO schema_versions (version,name,applied_at) VALUES (?,?,?)",
        )
        .bind(schema::CAPTURE_SCHEMA_VERSION)
        .bind(schema::CAPTURE_SCHEMA_NAME)
        .bind(
            libra_core::storage::capture_witness::split_timestamp()
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        )
        .execute(&mut *txn)
        .await?;
        txn.commit().await
    }
    .await
    .map_err(|error| {
        io::Error::other(format!(
            "failed to apply the capture database schema; the transaction was rolled back: {error}"
        ))
    })?;
    Ok(())
}

async fn copy_receipt_present(conn: CaptureHandle<'_>) -> io::Result<bool> {
    if !table_exists(conn, COPY_RECEIPT_TABLE).await? {
        return Ok(false);
    }
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("SELECT COUNT(*) FROM {COPY_RECEIPT_TABLE}"),
        ))
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture database copy receipt could not be read: {error}"
            ))
        })?;
    let row = row.ok_or_else(|| {
        io::Error::other("capture database copy receipt query returned no result")
    })?;
    let count: i64 = row.try_get_by_index(0).map_err(|error| {
        io::Error::other(format!(
            "capture database copy receipt count was invalid: {error}"
        ))
    })?;
    Ok(count > 0)
}

async fn write_copy_receipt(conn: CaptureHandle<'_>) -> io::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO capture_catalog_copy_receipt(id,copied_at) VALUES(1,?)")
        .bind(
            libra_core::storage::capture_witness::split_timestamp()
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        )
        .execute(&mut *conn.acquire().await?)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture database copy receipt could not be recorded: {error}"
            ))
        })?;
    Ok(())
}

async fn set_foreign_keys(conn: CaptureHandle<'_>, enabled: bool) -> io::Result<()> {
    let sql = if enabled {
        "PRAGMA foreign_keys = ON"
    } else {
        "PRAGMA foreign_keys = OFF"
    };
    conn.execute_unprepared(sql).await.map_err(|error| {
        io::Error::other(format!(
            "capture database could not set foreign key enforcement: {error}"
        ))
    })?;
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "PRAGMA foreign_keys".to_owned(),
        ))
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "capture database could not read foreign key enforcement: {error}"
            ))
        })?;
    let value: i64 = row
        .ok_or_else(|| io::Error::other("capture database foreign key query returned no result"))?
        .try_get_by_index(0)
        .map_err(|error| {
            io::Error::other(format!(
                "capture database foreign key setting was invalid: {error}"
            ))
        })?;
    let expected = i64::from(enabled);
    if value != expected {
        return Err(io::Error::other(format!(
            "capture database foreign key enforcement stayed {value}; expected {expected}"
        )));
    }
    Ok(())
}

async fn assert_single_database(conn: CaptureHandle<'_>, role: &str) -> io::Result<()> {
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) FROM pragma_database_list".to_owned(),
        ))
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "could not list databases on the {role} connection: {error}"
            ))
        })?;
    let count: i64 = row
        .ok_or_else(|| io::Error::other(format!("{role} database list returned no result")))?
        .try_get_by_index(0)
        .map_err(|error| {
            io::Error::other(format!("{role} database list count was invalid: {error}"))
        })?;
    if count != 1 {
        return Err(io::Error::other(format!(
            "the {role} connection is attached to {count} databases; capture copy refuses ATTACH"
        )));
    }
    Ok(())
}

async fn connect_capture_file(
    db_path: &Path,
    busy_timeout: Duration,
    read_only: bool,
    controlled: bool,
) -> io::Result<Opened> {
    require_mode(controlled)?;
    let ticket = if controlled {
        let deadline = db::capture_deadline(busy_timeout)?;
        let path = db_path.to_owned();
        db::prepare_controlled(deadline, move || {
            capture_ticket(&path, busy_timeout, read_only, Some(deadline))
        })
        .await?
    } else {
        capture_ticket(db_path, busy_timeout, read_only, None)?
    };
    if controlled {
        ticket.connect_controlled().await.map(Opened::Controlled)
    } else {
        ticket.connect().await.map(Opened::Ordinary)
    }
    .map_err(|error| {
        io::Error::other(format!(
            "failed to open capture database '{}': {error}; check the file and its permissions",
            db_path.display()
        ))
    })
}
fn capture_ticket(
    db_path: &Path,
    busy_timeout: Duration,
    read_only: bool,
    deadline: Option<std::time::Instant>,
) -> io::Result<db::PoolTicket> {
    db::validate_sqlite_busy_timeout(busy_timeout)?;
    let controlled = deadline.is_some();
    use libra_core::storage::{capture_origin as origin, capture_witness as witness};
    let (lane, auth) = if controlled {
        let auth = witness::WitnessAuthorization::capture_mode_with_deadline(
            db_path, read_only, deadline,
        )?;
        if origin::guard_lane(db_path).is_none() {
            origin::install_admission_guard(
                db_path,
                origin::OpenLane::Controlled,
                false,
                false,
                true,
            )?;
        }
        (origin::OpenLane::Controlled, Some(auth))
    } else {
        origin::before_physical_connect(db_path)?;
        (origin::OpenLane::Ordinary, None)
    };
    if !read_only
        && !db_path.exists()
        && let Some(file) = create_private_file(db_path)?
        && let Some(token) = origin::confirm_created(db_path, &file, DatabaseRole::Capture)?
    {
        token.commit();
    }
    let filename = std::path::absolute(db_path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot resolve capture database path '{}': {error}",
                db_path.display()
            ),
        )
    })?;
    if filename.to_str().is_none() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "capture database path '{}' is not valid UTF-8; use a UTF-8 path",
                db_path.display()
            ),
        ));
    }
    let options = db::PoolSettings::existing(filename, read_only, busy_timeout).capture();
    let options = if controlled {
        options.timeout(db::DEFAULT_CONNECTION_TIMEOUT.max(busy_timeout))
    } else {
        options
    };
    db::configure_sqlite_pool_with_deadline(
        options,
        db_path,
        DatabaseRole::Capture,
        read_only,
        lane,
        auth,
        deadline,
    )
}

fn schema_version_text(version: Option<i64>) -> String {
    version
        .map(|value| value.to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn sqlx_io(error: sea_orm::sqlx::Error) -> io::Error {
    io::Error::other(format!("capture database connection failed: {error}"))
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "capture database directory '.libra/private' is a symlink; remove it and retry",
            ));
        }
        if !metadata.is_dir() {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "capture database path '.libra/private' is not a directory",
            ));
        }
        return Ok(());
    }
    #[cfg(windows)]
    {
        if let Err(error) = crate::utils::windows_fs::create_private_directory(path) {
            if error.kind() == ErrorKind::AlreadyExists
                && let Ok(metadata) = fs::symlink_metadata(path)
            {
                if metadata.file_type().is_symlink() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "capture database directory '.libra/private' is a symlink; remove it and retry",
                    ));
                }
                if !metadata.is_dir() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "capture database path '.libra/private' is not a directory",
                    ));
                }
                return Ok(());
            }
            return Err(io::Error::new(
                error.kind(),
                format!("cannot create capture database directory '.libra/private': {error}"),
            ));
        }
    }
    #[cfg(not(windows))]
    {
        fs::create_dir(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot create capture database directory '.libra/private': {error}"),
            )
        })?;
        set_private_dir_mode(path)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn set_private_dir_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
            io::Error::other(format!(
                "cannot set permissions on capture database directory '.libra/private': {error}"
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<Option<fs::File>> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(Some).or_else(|error| {
        if error.kind() == ErrorKind::AlreadyExists
            && libra_core::storage::capture_origin::guard_lane(path).is_none()
        {
            Ok(None)
        } else {
            Err(io::Error::new(
                error.kind(),
                format!("cannot create capture database '.libra/private/capture.db': {error}"),
            ))
        }
    })
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "capture database path is a symlink; remove it and retry",
        ));
    }
    Ok(())
}

fn repository_is_symlink(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn safe_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}
