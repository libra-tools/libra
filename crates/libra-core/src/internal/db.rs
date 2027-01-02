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
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, DbConn, DbErr,
    ExecResult, QueryResult, Statement, TransactionError, TransactionTrait,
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
    let opts = options.idle_timeout(None).max_lifetime(None);
    let pinned =
        std::sync::Arc::new(std::sync::OnceLock::<std::sync::Arc<origin::Borrower>>::new());
    let checkout = pinned.clone();
    opts.after_connect(move |conn, _| {
        let pinned = pinned.clone();
        Box::pin(async move {
            let file = physical_file(conn).await?;
            if file.is_empty() {
                if pinned.get().is_some() {
                    return Err(io::Error::other("missing physical database").into());
                }
                return Ok(());
            }
            if pinned.get().is_none() {
                let b = origin::Borrower::new(
                    Path::new(&file),
                    DatabaseRole::Repository,
                    handle_read_only(conn).await?,
                    origin::OpenLane::Ordinary,
                    None,
                )?;
                let _ = pinned.set(b);
            }
            let b = pinned
                .get()
                .ok_or_else(|| io::Error::other("missing borrower"))?;
            install_commit_hook(conn, b.clone()).await
        })
    })
    .before_acquire(move |_, _| {
        let checkout = checkout.clone();
        Box::pin(async move {
            if let Some(b) = checkout.get() {
                b.check(true)?
            }
            Ok(true)
        })
    })
}

async fn physical_file(
    conn: &mut sea_orm::sqlx::SqliteConnection,
) -> Result<String, sea_orm::sqlx::Error> {
    sea_orm::sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
        .fetch_one(conn)
        .await
}
use crate::storage::{capture_origin as origin, capture_witness::WitnessAuthorization};
async fn handle_read_only(
    conn: &mut sea_orm::sqlx::SqliteConnection,
) -> Result<bool, sea_orm::sqlx::Error> {
    let mut handle = conn.lock_handle().await?;
    unsafe extern "C" {
        fn sqlite3_db_readonly(
            db: *mut std::ffi::c_void,
            name: *const std::ffi::c_char,
        ) -> std::ffi::c_int;
    }
    // SAFETY: lock_handle keeps this SQLite handle live and exclusive throughout the call.
    let mode =
        unsafe { sqlite3_db_readonly(handle.as_raw_handle().as_ptr().cast(), c"main".as_ptr()) };

    match mode {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(io::Error::other("SQLite main database mode unavailable").into()),
    }
}
async fn install_commit_hook(
    conn: &mut sea_orm::sqlx::SqliteConnection,
    borrower: std::sync::Arc<origin::Borrower>,
) -> Result<(), sea_orm::sqlx::Error> {
    let file = physical_file(conn).await?;
    if file.is_empty() {
        borrower.close_pool();
        return Err(io::Error::other("guarded reconnect requires fresh admission").into());
    }
    crate::storage::capture_witness::with_observation_deadline(
        CALLER_DEADLINE.try_with(|d| *d).unwrap_or_default(),
        || borrower.physical(Path::new(&file)),
    )?;
    async_check(&borrower, false).await?;
    // A connection-local collation is visible to transactions through
    // pragma_collation_list without opening a second (temp) database.
    if handle_read_only(conn).await? != borrower.read_only {
        return Err(io::Error::other("SQLite handle mode conflicts with admission").into());
    }
    let mut handle = conn.lock_handle().await?;
    handle.create_collation(&format!("libra_borrower_{}", borrower.id), str::cmp)?;
    handle.create_collation(
        &format!("libra_generation_{}", borrower.generation()),
        str::cmp,
    )?;
    // SQLite invokes this on the worker thread for explicit and implicit
    // commits, including direct DatabaseTransaction::commit calls.
    // Explicit SQLx close skips after_release. Clear the checkout flag
    // when SQLite destroys this connection's commit hook as well.
    struct HookOwner(std::sync::Arc<origin::Borrower>);
    impl Drop for HookOwner {
        fn drop(&mut self) {
            self.0
                .idle_checkout_active
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }
    let owner = HookOwner(borrower);
    handle.set_commit_hook(move || owner.0.check_commit().is_ok());
    Ok(())
}

// SeaORM owns the pool by value. Its clone-shared callback keeps the weak
// registration alive without a pool -> borrower -> pool reference cycle.
struct PoolOwner(std::sync::Arc<sea_orm::sqlx::SqlitePool>);
impl Drop for PoolOwner {
    fn drop(&mut self) {
        drop(self.0.close());
    }
}
#[doc(hidden)]
pub fn validate_sqlite_busy_timeout(busy: std::time::Duration) -> io::Result<()> {
    i32::try_from(busy.as_millis()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "SQLite busy timeout exceeds 2147483647 ms; use a shorter timeout",
        )
    })?;
    Ok(())
}
/// Account for pre-VFS failures in capture adapters that acquire directly.
#[doc(hidden)]
pub use worker_gate::managed as managed_sqlite_acquisition;

/// A SeaORM connection adapter that keeps every implicit pool acquisition inside
/// the managed worker-accounting scope. Higher-level helpers may stringify
/// [`DbErr`]; wrapping their `ConnectionTrait` argument ensures cleanup happens
/// while the typed error is still available.
pub struct ManagedDbConn<'a>(&'a DatabaseConnection);

/// Wrap a pool-backed SeaORM connection for use by generic command helpers.
pub fn managed_conn(conn: &DatabaseConnection) -> ManagedDbConn<'_> {
    ManagedDbConn(conn)
}

/// Enumerate raw SQLite tag rows for clone dissociation through the managed
/// acquisition adapter. Decoding stays in the clone command so raw object IDs
/// and tag names retain their command-level error context.
#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub struct CloneTestPoolAccounting(std::sync::Arc<origin::Borrower>);

#[cfg(feature = "test-bridge-hooks")]
impl CloneTestPoolAccounting {
    pub fn snapshot(&self) -> (bool, usize) {
        (
            worker_gate::pending_for(self.0.id),
            self.0
                .reconnecting
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_test_pool_accounting(
    conn: &DatabaseConnection,
) -> io::Result<Option<CloneTestPoolAccounting>> {
    Ok(bound_borrower(conn).await?.map(CloneTestPoolAccounting))
}

pub async fn list_clone_tag_refs(
    conn: &DatabaseConnection,
) -> Result<Vec<crate::internal::model::reference::Model>, DbErr> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

    use crate::internal::model::reference;
    reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .order_by_asc(reference::Column::Id)
        .all(&managed_conn(conn))
        .await
}

#[async_trait::async_trait]
impl ConnectionTrait for ManagedDbConn<'_> {
    fn get_database_backend(&self) -> DbBackend {
        self.0.get_database_backend()
    }

    async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
        worker_gate::managed(self.0.execute_raw(stmt)).await
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        worker_gate::managed(self.0.execute_unprepared(sql)).await
    }

    async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
        worker_gate::managed(self.0.query_one_raw(stmt)).await
    }

    async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
        worker_gate::managed(self.0.query_all_raw(stmt)).await
    }

    fn support_returning(&self) -> bool {
        self.0.support_returning()
    }

    fn is_mock_connection(&self) -> bool {
        self.0.is_mock_connection()
    }
}

// SQLx can time out while sqlite3_open_v2 is still on its worker stack.
// Register before spawn. On cancellation the worker drops its TLS sender
// only after SQLite has returned and the undeliverable connection is gone.
pub(crate) mod worker_gate {
    use std::{
        collections::BTreeMap,
        ffi::{c_char, c_void},
        io,
        sync::{Arc, Mutex, Weak},
    };

    use tokio::sync::oneshot;

    use super::origin::{self, Borrower};
    struct Signal {
        primary_opened: bool,
        claimed: Option<Arc<Borrower>>,
        _exit: oneshot::Sender<()>,
        borrower: Weak<Borrower>,
        attempt: Option<Arc<Attempt>>,
    }
    impl Drop for Signal {
        fn drop(&mut self) {
            if let Some(a) = &self.attempt {
                a.finish();
            }
        }
    }
    static PENDING: Mutex<BTreeMap<String, Signal>> = Mutex::new(BTreeMap::new());
    thread_local! { static EXIT:std::cell::RefCell<Option<Signal>>=const{std::cell::RefCell::new(None)}; }

    fn pending_map() -> std::sync::MutexGuard<'static, BTreeMap<String, Signal>> {
        let mut map = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, s| s.borrower.strong_count() != 0);
        map
    }
    struct VfsInFlightGuard(Arc<Borrower>);
    impl Drop for VfsInFlightGuard {
        fn drop(&mut self) {
            self.0
                .vfs_in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
    fn guarded(target: Option<(&std::path::Path, bool)>, call: impl FnOnce() -> i32) -> i32 {
        let thread = std::thread::current();
        let Some(name) = thread.name().filter(|n| n.starts_with("lo-")) else {
            return 14;
        };
        let _gate = origin::serial();
        let allowed = EXIT.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                let mut signal = pending_map().remove(name)?;
                signal.claimed = Some(signal.borrower.upgrade()?);
                *slot = Some(signal);
            }
            let signal = slot.as_ref()?;
            Some((signal.claimed.clone()?, signal.primary_opened))
        });
        drop(_gate);
        let Some((b, opened)) = allowed else {
            return 14;
        };
        let snapshot = match target {
            Some((path, true)) if opened => {
                let Ok(dest) = origin::SnapshotDestination::observe(path) else {
                    return 14;
                };
                Some(dest)
            }
            Some((_, true)) => return 14,
            Some((path, false)) if !b.matches_target(path) => return 14,
            _ => None,
        };
        if b.verify_identity().is_err() {
            return 14;
        }
        let _gate = origin::serial();
        if !b.worker_allowed() || snapshot.is_some_and(|dest| !b.consume_config_snapshot(dest)) {
            return 14;
        }
        b.vfs_in_flight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let _reservation = VfsInFlightGuard(b);
        drop(_gate);
        let rc = call();
        #[cfg(test)]
        if rc == 0
            && let Some((path, true)) = target
        {
            origin::probe_snapshot(path);
        }

        if rc == 0 && target.is_some() && !opened {
            EXIT.with_borrow_mut(|slot| {
                if let Some(signal) = slot {
                    signal.primary_opened = true
                }
            });
        }
        rc
    }
    type Vfs = *mut Sqlite3Vfs;
    type Name = *const c_char;
    type Ptr = *mut c_void;
    type Proc = Option<unsafe extern "C" fn()>;

    // Test-only sqlite3_file/sqlite3_io_methods ABI. A per-file copied method
    // table delegates every operation except xRead/xClose, which provide an
    // independently observable integrity-query and physical-close checkpoint.
    #[cfg(test)]
    type File = *mut Sqlite3File;
    #[cfg(test)]
    #[repr(C)]
    struct Sqlite3File {
        methods: *const Sqlite3IoMethods,
    }
    #[cfg(test)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Sqlite3IoMethods {
        version: i32,
        close: Option<unsafe extern "C" fn(File) -> i32>,
        read: Option<unsafe extern "C" fn(File, Ptr, i32, i64) -> i32>,
        write: Option<unsafe extern "C" fn(File, *const c_void, i32, i64) -> i32>,
        truncate: Option<unsafe extern "C" fn(File, i64) -> i32>,
        sync: Option<unsafe extern "C" fn(File, i32) -> i32>,
        file_size: Option<unsafe extern "C" fn(File, *mut i64) -> i32>,
        lock: Option<unsafe extern "C" fn(File, i32) -> i32>,
        unlock: Option<unsafe extern "C" fn(File, i32) -> i32>,
        check_reserved_lock: Option<unsafe extern "C" fn(File, *mut i32) -> i32>,
        file_control: Option<unsafe extern "C" fn(File, i32, Ptr) -> i32>,
        sector_size: Option<unsafe extern "C" fn(File) -> i32>,
        device_characteristics: Option<unsafe extern "C" fn(File) -> i32>,
        shm_map: Option<unsafe extern "C" fn(File, i32, i32, i32, *mut Ptr) -> i32>,
        shm_lock: Option<unsafe extern "C" fn(File, i32, i32, i32) -> i32>,
        shm_barrier: Option<unsafe extern "C" fn(File)>,
        shm_unmap: Option<unsafe extern "C" fn(File, i32) -> i32>,
        fetch: Option<unsafe extern "C" fn(File, i64, i32, *mut Ptr) -> i32>,
        unfetch: Option<unsafe extern "C" fn(File, i64, Ptr) -> i32>,
    }
    // sqlite3.h: SQLITE_IOERR | (1 << 8). Keep the extended result code local
    // to the test wrapper; the owned dependency boundary does not add a direct
    // libsqlite3-sys crate.
    #[cfg(test)]
    mod libsqlite3_sys {
        pub const SQLITE_IOERR_READ: i32 = 10 | (1 << 8);
    }

    #[cfg(test)]
    struct ValidationFile {
        path: std::path::PathBuf,
        original: usize,
        wrapped: usize,
    }
    #[cfg(test)]
    static VALIDATION_FILES: Mutex<BTreeMap<usize, ValidationFile>> = Mutex::new(BTreeMap::new());

    // sqlite3.h, sqlite3_vfs versions 1..3. Keep optional methods null and
    // substitute the original receiver even for callbacks using pAppData.
    macro_rules! delegate {
        ($($version:literal $method:ident ($($arg:ident:$ty:ty),*) -> $ret:ty $body:block)*)=>{
            #[repr(C)]
            struct Sqlite3Vfs {
                version:i32, file_size:i32, max_path:i32, next:Vfs, name:Name, app:Ptr,
                $($method:Option<unsafe extern "C" fn(Vfs,$($ty),*)->$ret>,)*
            }
            $(unsafe extern "C" fn $method(vfs:Vfs,$($arg:$ty),*)->$ret {
                // SAFETY: SQLite supplies the registered wrapper. Only non-null
                // parent methods get a trampoline, with unchanged ABI and arguments.
                let call=||unsafe {
                    let parent=(*vfs).app.cast::<Sqlite3Vfs>();
                    match (*parent).$method {Some(f)=>f(parent,$($arg),*),None=>Default::default()}
                };
                ($body)(call)
            })*
            unsafe fn register(parent:Vfs)->i32{
                if parent.is_null(){return 14}
                // SAFETY: the default VFS lives for the process lifetime. Read
                // only fields supported by its version. SQLite retains this wrapper.
                unsafe {
                    let version=(*parent).version.min(3);
                    let wrapper=Box::new(Sqlite3Vfs{
                        version,file_size:(*parent).file_size,max_path:(*parent).max_path,
                        next:std::ptr::null_mut(),name:c"libra-guarded".as_ptr(),app:parent.cast(),
                        $($method:if version >= $version && (*parent).$method.is_some(){Some($method)}else{None},)*
                    });
                    sqlite3_vfs_register(Box::into_raw(wrapper),0)
                }
            }
        }
    }
    #[cfg(test)]
    fn validation_file(file: File) -> Option<ValidationFile> {
        VALIDATION_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(file as usize))
            .map(|state| ValidationFile {
                path: state.path.clone(),
                original: state.original,
                wrapped: state.wrapped,
            })
    }

    #[cfg(test)]
    unsafe extern "C" fn validation_read(file: File, buffer: Ptr, amount: i32, offset: i64) -> i32 {
        let Some(state) = validation_file(file) else {
            return 14;
        };
        if let Err(error) = origin::validation_vfs_read(&state.path) {
            origin::record_validation_callback_error(&state.path, &error);
            return libsqlite3_sys::SQLITE_IOERR_READ;
        }
        // SAFETY: the original VFS method table has process lifetime and the
        // arguments are forwarded unchanged from SQLite's xRead invocation.
        let original = unsafe { &*(state.original as *const Sqlite3IoMethods) };
        match original.read {
            Some(read) => unsafe { read(file, buffer, amount, offset) },
            None => 14,
        }
    }

    #[cfg(test)]
    unsafe extern "C" fn validation_close(file: File) -> i32 {
        let Some(state) = validation_file(file) else {
            return 14;
        };
        // SAFETY: delegate to the original xClose exactly once. The wrapped
        // table is retained until that physical close has returned.
        let original = unsafe { &*(state.original as *const Sqlite3IoMethods) };
        let result = match original.close {
            Some(close) => unsafe { close(file) },
            None => 14,
        };
        VALIDATION_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(file as usize));
        // SAFETY: `wrapped` was allocated once for this file and is no longer
        // reachable after SQLite's close returned.
        drop(unsafe { Box::from_raw(state.wrapped as *mut Sqlite3IoMethods) });
        if result == 0 {
            origin::validation_vfs_close_completed(&state.path);
        }
        result
    }

    #[cfg(test)]
    unsafe fn wrap_validation_file(path: &std::path::Path, file: Ptr) {
        if file.is_null() || !origin::validation_vfs_should_wrap(path) {
            return;
        }
        let file = file.cast::<Sqlite3File>();
        // SAFETY: successful xOpen initialized pMethods for this sqlite3_file.
        let original = unsafe { (*file).methods };
        if original.is_null() {
            return;
        }
        let mut files = VALIDATION_FILES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if files.contains_key(&(file as usize)) {
            return;
        }
        // SAFETY: the parent's method table is valid for process lifetime.
        let mut wrapped = Box::new(unsafe { *original });
        wrapped.read = Some(validation_read);
        wrapped.close = Some(validation_close);
        let wrapped = Box::into_raw(wrapped);
        files.insert(
            file as usize,
            ValidationFile {
                path: path.to_path_buf(),
                original: original as usize,
                wrapped: wrapped as usize,
            },
        );
        // SAFETY: the boxed table stays alive until validation_close.
        unsafe {
            (*file).methods = wrapped;
        }
    }

    #[cfg(test)]
    mod validation_tests {
        use super::*;

        #[test]
        fn sqr105_validation_read_returns_sqlite_ioerr_read_on_disconnect() {
            assert_eq!(libsqlite3_sys::SQLITE_IOERR_READ, 266);
            let _pause_exclusive =
                crate::internal::config::global_migration::migration_pause_lock();
            let _exclusive = origin::test_guard_lock();
            let root = tempfile::tempdir().expect("validation read fixture");
            let dir = root.path().join("libra");
            std::fs::create_dir_all(&dir).expect("create validation read directory");
            let path = dir.join("config.db.migrate.test.tmp");
            let _lifecycle = origin::MigrationLifecycleReset::new(&dir);
            let _disconnected =
                crate::internal::config::global_migration::disconnect_validation_read_for_test(
                    &dir,
                );
            origin::arm_migration_lifecycle(&dir);
            origin::arm_validation_query(&path);

            unsafe extern "C" fn delegated_read(
                _file: File,
                _buffer: Ptr,
                _amount: i32,
                _offset: i64,
            ) -> i32 {
                14
            }
            // SAFETY: this C method table consists solely of integers and
            // nullable function pointers, for which an all-zero representation
            // is valid. A valid delegate below prevents a null dereference if
            // the disconnected-channel branch regresses and falls through.
            let mut original: Sqlite3IoMethods = unsafe { std::mem::zeroed() };
            original.read = Some(delegated_read);
            let mut sqlite_file = Sqlite3File {
                methods: std::ptr::null(),
            };
            let file = &mut sqlite_file as File;
            VALIDATION_FILES
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(
                    file as usize,
                    ValidationFile {
                        path: path.clone(),
                        original: &original as *const Sqlite3IoMethods as usize,
                        wrapped: 0,
                    },
                );
            // SAFETY: `file` is registered above and `original` outlives the
            // call. The null buffer is never dereferenced by either branch.
            let result = unsafe { validation_read(file, std::ptr::null_mut(), 0, 0) };
            VALIDATION_FILES
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&(file as usize));
            let callback = origin::validation_callback_error(&path);
            assert_eq!(result, 266);
            assert!(
                callback
                    .as_deref()
                    .is_some_and(|error| error.contains("release channel closed")),
                "disconnected validation callback diagnostic missing: {callback:?}"
            );
        }
    }

    fn forward<T>(call: impl FnOnce() -> T) -> T {
        call()
    }
    fn open_main<F: FnOnce() -> i32>(name: Name, file: Ptr, flags: i32) -> impl FnOnce(F) -> i32 {
        move |call| {
            if flags & 0x100 == 0 {
                return call();
            }
            // SAFETY: xOpen supplies writable sqlite3_file storage. Even a
            // rejected open must initialize its first field, pMethods.
            if !file.is_null() {
                unsafe {
                    file.cast::<*const c_void>()
                        .write_unaligned(std::ptr::null())
                }
            }
            if name.is_null() {
                return 14;
            }
            // SAFETY: SQLite's main filename is NUL-terminated for this call.
            let Ok(path) = unsafe { std::ffi::CStr::from_ptr(name) }.to_str() else {
                return 14;
            };
            let path = std::path::Path::new(path);
            let result = guarded(Some((path, flags & 0x04 != 0)), call);
            #[cfg(test)]
            if result == 0 && flags & 0x04 == 0 {
                // SAFETY: successful guarded xOpen initialized this file. Only
                // read-only validation opens are wrapped, never VACUUM's
                // creating secondary connection to the same staging pathname.
                unsafe {
                    wrap_validation_file(path, file);
                }
            }
            result
        }
    }
    #[cfg(test)]
    pub(crate) fn denied_open(file: Ptr) -> i32 {
        // SAFETY: unregistered test thread cannot dispatch to a parent.
        unsafe {
            open(
                std::ptr::null_mut(),
                c"test".as_ptr(),
                file,
                0x100,
                std::ptr::null_mut(),
            )
        }
    }
    #[cfg(all(test, unix))]
    pub(crate) fn test_parent(call: impl FnOnce() -> i32) -> i32 {
        guarded(None, call)
    }
    delegate! {
        1 open(name:Name,file:Ptr,flags:i32,out:*mut i32)->i32 {open_main(name,file,flags)}
        1 delete(name:Name,sync:i32)->i32 {forward}
        1 access(name:Name,flags:i32,out:*mut i32)->i32 {forward}
        1 full_path(name:Name,n:i32,out:*mut c_char)->i32 {|call|guarded(None,call)}
        1 dl_open(name:Name)->Ptr {forward}
        1 dl_error(n:i32,out:*mut c_char)->() {forward}
        1 dl_sym(handle:Ptr,name:Name)->Proc {forward}
        1 dl_close(handle:Ptr)->() {forward}
        1 randomness(n:i32,out:*mut c_char)->i32 {forward}
        1 sleep(us:i32)->i32 {forward}
        1 current_time(out:*mut f64)->i32 {forward}
        1 last_error(n:i32,out:*mut c_char)->i32 {forward}
        2 current_time64(out:*mut i64)->i32 {forward}
        3 set_system_call(name:Name,proc:Proc)->i32 {forward}
        3 get_system_call(name:Name)->Proc {forward}
        3 next_system_call(name:Name)->Name {forward}
    }
    unsafe extern "C" {
        fn sqlite3_vfs_find(name: Name) -> Vfs;
        fn sqlite3_vfs_register(vfs: Vfs, default: i32) -> i32;
    }
    pub(crate) fn install() -> io::Result<()> {
        static STATUS: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        // SAFETY: NULL selects SQLite's default VFS. Register once, never as default.
        if *STATUS.get_or_init(|| unsafe { register(sqlite3_vfs_find(std::ptr::null())) }) != 0 {
            return Err(io::Error::other("cannot register guarded SQLite VFS"));
        }
        Ok(())
    }
    #[cfg(any(test, feature = "test-bridge-hooks"))]
    pub(crate) fn pending_for(id: u64) -> bool {
        pending_map()
            .values()
            .any(|s| s.borrower.upgrade().is_some_and(|b| b.id == id))
    }
    #[cfg(test)]
    pub(crate) fn pending(name: &str) -> bool {
        pending_map().contains_key(name)
    }
    #[derive(Default)]
    pub(crate) struct Gate(Mutex<Option<(String, oneshot::Receiver<()>)>>);
    #[derive(Default)]
    pub(crate) struct Reconnect(Mutex<Weak<Attempt>>);
    struct Attempt {
        borrower: Weak<Borrower>,
        finished: std::sync::atomic::AtomicBool,
    }
    impl Attempt {
        fn finish(&self) {
            use std::sync::atomic::Ordering;
            if !self.finished.swap(true, Ordering::AcqRel)
                && let Some(b) = self.borrower.upgrade()
            {
                b.reconnecting.fetch_sub(1, Ordering::Release);
            }
        }
    }
    tokio::task_local! {static ACQUISITION:std::cell::RefCell<Vec<String>>;}
    pub trait AcquisitionError {
        fn driver_failed(&self) -> bool;
    }
    impl AcquisitionError for sea_orm::sqlx::Error {
        fn driver_failed(&self) -> bool {
            matches!(self, Self::Io(_) | Self::Database(_) | Self::WorkerCrashed)
        }
    }
    impl AcquisitionError for sea_orm::DbErr {
        fn driver_failed(&self) -> bool {
            use sea_orm::RuntimeErr::SqlxError;
            matches!(self, Self::Conn(SqlxError(e))|Self::Query(SqlxError(e))|Self::Exec(SqlxError(e)) if e.driver_failed())
        }
    }
    impl<E: AcquisitionError + std::fmt::Debug + std::fmt::Display> AcquisitionError
        for sea_orm::TransactionError<E>
    {
        fn driver_failed(&self) -> bool {
            match self {
                Self::Connection(e) => e.driver_failed(),
                Self::Transaction(e) => e.driver_failed(),
            }
        }
    }
    pub fn managed<T, E: AcquisitionError>(
        future: impl std::future::Future<Output = Result<T, E>>,
    ) -> impl std::future::Future<Output = Result<T, E>> {
        Box::pin(ACQUISITION.scope(Default::default(), async move {
            let result = future.await;
            // Only a completed driver error retires unclaimed registrations.
            if result.as_ref().is_err_and(AcquisitionError::driver_failed) {
                for name in ACQUISITION.with(|s| s.take()) {
                    pending_map().remove(&name);
                }
            }
            result
        }))
    }
    impl Reconnect {
        pub(crate) fn start(
            &self,
            id: u64,
            borrower: std::sync::Arc<super::origin::Borrower>,
        ) -> String {
            #[cfg(test)]
            origin::probe_registration(&borrower.path);
            self.register(&Gate::default(), id, borrower)
        }
        // The single-slot pool serializes establishment. Both first opens and
        // reconnects retain their attempt through hook installation or TLS exit.
        pub(super) fn register(&self, gate: &Gate, id: u64, borrower: Arc<Borrower>) -> String {
            let _lock = origin::serial();
            borrower
                .reconnecting
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let attempt = std::sync::Arc::new(Attempt {
                borrower: Arc::downgrade(&borrower),
                finished: Default::default(),
            });

            let name = gate.register(id, attempt.borrower.clone(), Some(attempt.clone()));
            let _ = ACQUISITION.try_with(|s| s.borrow_mut().push(name.clone()));
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&attempt);
            name
        }
        pub(super) fn finish(&self) {
            if let Some(a) = self.0.lock().unwrap_or_else(|e| e.into_inner()).upgrade() {
                a.finish()
            }
        }
    }
    impl Gate {
        #[cfg(test)]
        pub(crate) fn start(&self, id: u64, b: &Arc<Borrower>) -> String {
            Reconnect::default().register(self, id, b.clone())
        }
        fn register(
            &self,
            id: u64,
            borrower: Weak<Borrower>,
            attempt: Option<Arc<Attempt>>,
        ) -> String {
            let name = format!("lo-{:x}", id & 0xffff_ffff_ffff);
            let (tx, rx) = oneshot::channel();
            let prior = self
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replace((name.clone(), rx));
            let mut map = pending_map();
            if let Some((old, _)) = prior {
                map.remove(&old);
            }
            map.insert(
                name.clone(),
                Signal {
                    primary_opened: false,
                    claimed: None,
                    _exit: tx,
                    borrower,
                    attempt,
                },
            );
            name
        }
        pub(crate) async fn wait(&self, timeout: bool) {
            let slot = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((name, rx)) = slot {
                if timeout {
                    let _ = rx.await;
                } else {
                    pending_map().remove(&name);
                }
            }
        }
    }
}
#[cfg(test)]
pub(crate) static SENT_WAIT: std::sync::Mutex<Option<std::sync::Arc<CacheWait>>> =
    std::sync::Mutex::new(None);

tokio::task_local! {static CALLER_DEADLINE:Option<std::time::Instant>;}
async fn async_check(b: &std::sync::Arc<origin::Borrower>, delivery: bool) -> io::Result<()> {
    let deadline = CALLER_DEADLINE.try_with(|d| *d).unwrap_or_default();
    if b.auth.is_some() {
        let borrower = b.clone();
        tokio::task::spawn_blocking(move || borrower.authorize(deadline))
            .await
            .map_err(io::Error::other)??;
    }
    b.finish_check(delivery, deadline)
}
pub struct PoolTicket(
    std::sync::Arc<origin::Borrower>,
    ConnectOptions,
    Option<Duration>,
    std::sync::Arc<worker_gate::Gate>,
    Option<std::time::Instant>,
);
impl PoolTicket {
    pub async fn connect(self) -> Result<DatabaseConnection, DbErr> {
        if self.0.lane == origin::OpenLane::Controlled || self.0.auth.is_some() {
            return Err(DbErr::Custom(
                "controlled access requires checked checkout".into(),
            ));
        }
        self.connect_inner().await
    }
    pub async fn connect_controlled(self) -> Result<ControlledPool, DbErr> {
        let borrower = self.0.clone();
        let caller_timeout = self.2.unwrap_or(DEFAULT_CONTROLLED_TIMEOUT);
        borrower
            .checked_api
            .store(true, std::sync::atomic::Ordering::Release);
        let conn = self.connect_inner().await?;
        Ok(ControlledPool {
            conn,
            borrower,
            caller_timeout,
        })
    }
    async fn connect_inner(self) -> Result<DatabaseConnection, DbErr> {
        let deadline = if self.4.is_none()
            && self
                .0
                .checked_api
                .load(std::sync::atomic::Ordering::Acquire)
        {
            Some(
                capture_deadline(DEFAULT_CONTROLLED_TIMEOUT)
                    .map_err(|e| DbErr::Custom(e.to_string()))?,
            )
        } else {
            self.4
        };
        let worker = self.3.clone();
        // Dropping the join handle detaches establishment. The task retains the
        // reservation until the driver returns, including orphan cleanup.

        let (send, recv) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let b = self.0.clone();
            let opening = if b.auth.is_some() {
                tokio::task::spawn_blocking(move || b.opening_with_deadline(deadline))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|v| v)
            } else {
                b.opening_with_deadline(deadline)
            };
            let _opening = match opening {
                Ok(v) => v,
                Err(e) => {
                    let _ = send.send(Err(DbErr::Custom(e.to_string())));
                    return;
                }
            };
            #[cfg(test)]
            physical_wait(&self.0.path, false).await;
            #[cfg(test)]
            let path = self.0.path.clone();
            let result = CALLER_DEADLINE.scope(deadline, self.establish()).await;
            let timeout = result.as_ref().is_err_and(|e| {
                matches!(
                    e,
                    DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout)
                )
            });
            worker.wait(timeout).await;
            if let Err(Ok(conn)) = send.send(result) {
                let _ = conn.close().await;
            }
            #[cfg(test)]
            {
                let wait = SENT_WAIT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(b) = wait
                    && b.path == path
                {
                    b.entered.notify_one();
                    b.resume.notified().await;
                }
            }
        });
        match deadline {
            Some(t) => tokio::time::timeout_at(t.into(), recv)
                .await
                .map_err(|_| DbErr::Custom("SQLite open timed out".into()))?,
            None => recv.await,
        }
        .map_err(|_| DbErr::Custom("SQLite establishment interrupted".into()))?
    }
    async fn establish(self) -> Result<DatabaseConnection, DbErr> {
        // SeaORM may issue a version query even on a lazy pool. Cancel its
        // pending acquisition before SQLx can retry a rejected first handle.
        let mut conn = tokio::select! {
        biased;
        _=self.0.rejected.notified()=>return Err(DbErr::Custom("SQLite handle failed physical admission".into())),
        conn=worker_gate::managed(Database::connect(self.1))=>conn?,
        };
        let pool = std::sync::Arc::new(conn.get_sqlite_connection_pool().clone());
        let owner = PoolOwner(pool.clone());
        crate::storage::capture_witness::with_observation_deadline(
            CALLER_DEADLINE.try_with(|d| *d).unwrap_or_default(),
            || self.0.attach(&pool),
        )
        .map_err(|e| DbErr::Custom(e.to_string()))?;
        let first = worker_gate::managed(pool.acquire())
            .await
            .map_err(|e| match e {
                sea_orm::sqlx::Error::PoolTimedOut => {
                    DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout)
                }
                other => DbErr::Custom(other.to_string()),
            })?;
        if self.0.generation() != 0 || self.0.lane == origin::OpenLane::Controlled {
            origin::disable_reconnect(&pool);
        }
        async_check(&self.0, false)
            .await
            .map_err(|e| DbErr::Custom(e.to_string()))?;
        drop(first);
        self.0.watch().map_err(|e| DbErr::Custom(e.to_string()))?;
        self.0
            .delivery_armed
            .store(true, std::sync::atomic::Ordering::Release);
        conn.set_metric_callback(move |_| {
            let _ = &owner;
        });
        Ok(conn)
    }
}
/// No caller-supplied URL, creation flag or opaque SQLx mapper crosses admission.
pub struct PoolSettings {
    filename: std::path::PathBuf,
    read_only: bool,
    busy: Duration,
    timeout: Option<Duration>,
    capture: bool,
}
impl PoolSettings {
    pub fn existing(filename: std::path::PathBuf, read_only: bool, busy: Duration) -> Self {
        Self {
            filename,
            read_only,
            busy,
            timeout: None,
            capture: false,
        }
    }
    pub fn capture(mut self) -> Self {
        self.capture = true;
        self
    }
    pub fn timeout(mut self, value: Duration) -> Self {
        self.timeout = Some(value);
        self
    }
}
tokio::task_local! {pub(crate) static OUTER_DEADLINE:std::time::Instant;}
pub fn capture_deadline(busy: Duration) -> io::Result<std::time::Instant> {
    let end = controlled_deadline(DEFAULT_CONTROLLED_TIMEOUT.max(busy))?;
    Ok(OUTER_DEADLINE.try_with(|t| end.min(*t)).unwrap_or(end))
}
pub async fn within_controlled_budget<T>(
    busy: Duration,
    future: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    let end = capture_deadline(busy)?;
    tokio::time::timeout_at(end.into(), OUTER_DEADLINE.scope(end, future))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}
pub const DEFAULT_CONTROLLED_TIMEOUT: Duration = Duration::from_secs(30);
pub fn controlled_deadline(timeout: Duration) -> io::Result<std::time::Instant> {
    std::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::other("SQLite timeout exceeds monotonic clock range"))
}
pub async fn prepare_controlled<T: Send + 'static>(
    deadline: std::time::Instant,
    prepare: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::time::timeout_at(deadline.into(), tokio::task::spawn_blocking(prepare))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
        .map_err(io::Error::other)?
}
pub fn configure_sqlite_pool(
    settings: PoolSettings,
    path: &Path,
    role: DatabaseRole,
    read_only: bool,
    lane: origin::OpenLane,
    auth: Option<crate::storage::capture_witness::WitnessAuthorization>,
) -> io::Result<PoolTicket> {
    let timeout = settings
        .timeout
        .or_else(|| (lane == origin::OpenLane::Controlled).then_some(DEFAULT_CONTROLLED_TIMEOUT));
    configure_sqlite_pool_with_deadline(
        settings,
        path,
        role,
        read_only,
        lane,
        auth,
        timeout.map(controlled_deadline).transpose()?,
    )
}
const MAX_SQLITE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(31 * 24 * 3600);
pub(crate) fn validate_sqlite_acquire_timeout(timeout: Duration) -> io::Result<()> {
    if timeout > MAX_SQLITE_ACQUIRE_TIMEOUT || controlled_deadline(timeout).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SQLite acquisition timeout exceeds monotonic clock range",
        ));
    }
    Ok(())
}
pub fn configure_sqlite_pool_with_deadline(
    mut settings: PoolSettings,
    path: &Path,
    role: DatabaseRole,
    read_only: bool,
    lane: origin::OpenLane,
    auth: Option<WitnessAuthorization>,
    deadline: Option<std::time::Instant>,
) -> io::Result<PoolTicket> {
    validate_sqlite_busy_timeout(settings.busy)?;
    if let Some(t) = settings.timeout {
        validate_sqlite_acquire_timeout(t)?;
    }
    if lane == origin::OpenLane::Controlled {
        settings.timeout.get_or_insert(DEFAULT_CONTROLLED_TIMEOUT);
    }
    let deadline = match deadline {
        Some(t) => Some(t),
        None => settings.timeout.map(controlled_deadline).transpose()?,
    };
    if settings.filename != std::path::absolute(path)? || settings.read_only != read_only {
        return Err(io::Error::other(
            "SQLite filename or mode conflicts with admission",
        ));
    }
    let borrower =
        origin::Borrower::new_with_deadline(path, role, read_only, lane, auth, deadline)?;
    let mut options = ConnectOptions::new("sqlite://managed");
    options.sqlx_logging(false);
    if let Some(t) = settings.timeout {
        options.connect_timeout(t);
    }
    worker_gate::install()?;
    let gate = std::sync::Arc::new(worker_gate::Gate::default());
    let reconnect = std::sync::Arc::new(worker_gate::Reconnect::default());
    let reconnect_monitor = reconnect.clone();
    let monitor = gate.clone();
    let tracking = std::sync::Arc::downgrade(&borrower);
    let file = borrower.path.clone();
    options.map_sqlx_sqlite_opts(move |o| {
        let gate = monitor.clone();
        let reconnect = reconnect_monitor.clone();
        let tracking = tracking.clone();
        let o = o
            .vfs("libra-guarded")
            .thread_name(move |id| {
                let Some(tracking) = tracking.upgrade() else {
                    return "retired".into();
                };
                if tracking
                    .delivery_armed
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    reconnect.start(id, tracking.clone())
                } else {
                    reconnect.register(&gate, id, tracking)
                }
            })
            .filename(&file)
            .read_only(read_only)
            .create_if_missing(false)
            .busy_timeout(settings.busy)
            .foreign_keys(true);
        if read_only {
            return o;
        }
        let o = o.synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Full);
        if settings.capture {
            o.journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Delete)
        } else {
            o
        }
    });
    options
        .connect_lazy(true)
        .min_connections(0)
        .max_connections(1);
    let registered = borrower.clone();
    options.map_sqlx_sqlite_pool_opts(move |opts| {
        let opened = borrower.clone();
        let checkout = borrower.clone();
        let returning = borrower.clone();
        let connected = reconnect.clone();
        let opts = if borrower.generation() != 0 || borrower.lane == origin::OpenLane::Controlled {
            opts.acquire_timeout(Duration::from_secs(3600))
        } else {
            opts
        };
        let opts = opts.after_release(move |_, _| {
            let b = returning.clone();
            Box::pin(async move {
                #[cfg(test)]
                physical_wait(&b.path, true).await;
                b.idle_checkout_active
                    .store(false, std::sync::atomic::Ordering::Release);
                Ok(true)
            })
        });
        opts.idle_timeout(None)
            .max_lifetime(None)
            .after_connect(move |conn, _| {
                let b = opened.clone();
                let connected = connected.clone();
                Box::pin(async move {
                    #[cfg(test)]
                    {
                        let barrier = FINAL_WAIT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(wait) = barrier
                            && wait.path == b.path
                        {
                            wait.entered.notify_one();
                            let _ = tokio::time::timeout(
                                Duration::from_secs(5),
                                wait.resume.notified(),
                            )
                            .await;
                        }
                    }
                    let result = install_commit_hook(conn, b.clone()).await;
                    if result.is_err() {
                        b.close_pool();
                        b.rejected.notify_one();
                    }
                    if result.is_ok() {
                        b.idle_checkout_active
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    if result.is_ok() {
                        connected.finish();
                    }
                    result
                })
            })
            .before_acquire(move |_, _| {
                let b = checkout.clone();
                Box::pin(async move {
                    if let Err(e) = async_check(
                        &b,
                        b.delivery_armed.load(std::sync::atomic::Ordering::Acquire)
                            && !b.checked_api.load(std::sync::atomic::Ordering::Acquire),
                    )
                    .await
                    {
                        b.close_pool();
                        return Err(e.into());
                    }
                    b.idle_checkout_active
                        .store(true, std::sync::atomic::Ordering::Release);
                    Ok(true)
                })
            })
    });
    Ok(PoolTicket(
        registered,
        options,
        settings.timeout,
        gate,
        deadline,
    ))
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
    open_connection_without_schema_management_with_lane(
        db_path,
        busy_timeout,
        open_timeout,
        crate::storage::capture_origin::OpenLane::Ordinary,
    )
    .await
}

pub(crate) async fn open_connection_without_schema_management_with_lane(
    db_path: &str,
    busy_timeout: Duration,
    open_timeout: Duration,
    lane: crate::storage::capture_origin::OpenLane,
) -> Result<DatabaseConnection, IOError> {
    open_with_authorization(
        db_path,
        busy_timeout,
        open_timeout,
        lane,
        None,
        DatabaseRole::Repository,
    )
    .await
}
async fn open_with_authorization(
    db_path: &str,
    busy_timeout: Duration,
    open_timeout: Duration,
    lane: origin::OpenLane,
    auth: Option<WitnessAuthorization>,
    role: DatabaseRole,
) -> io::Result<DatabaseConnection> {
    crate::utils::util::check_protected_repository_path(Path::new(db_path))?;
    if !Path::new(db_path).exists() {
        return Err(IOError::new(
            ErrorKind::NotFound,
            "Database file does not exist.",
        ));
    }

    let read_only = match &auth {
        Some(a) => a.permits(role, true),
        None => {
            lane == origin::OpenLane::Ordinary
                && std::fs::metadata(db_path)?.permissions().readonly()
        }
    };
    let filename = std::path::absolute(db_path)?;
    let option = PoolSettings::existing(filename, read_only, busy_timeout).timeout(open_timeout);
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
    let ticket = configure_sqlite_pool(option, Path::new(db_path), role, read_only, lane, auth)?;

    ticket
        .connect()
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
#[derive(Clone)]
struct CacheEntry {
    instance: std::sync::Arc<()>,
    canonical_path: PathBuf,
    file: Option<origin::OpenedIdentity>,
    conn: DbConn,
    identity: Option<origin::PoolIdentity>,
}
static TEST_DB_CONNECTIONS: Lazy<Mutex<HashMap<PathBuf, CacheEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct CacheWait {
    pub path: PathBuf,
    pub hit: bool,
    pub entered: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}
#[cfg(test)]
pub(crate) static CACHE_WAIT: std::sync::Mutex<Option<std::sync::Arc<CacheWait>>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
async fn cache_wait(path: &Path, hit: bool) {
    let control = CACHE_WAIT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(c) = control
        && c.path == path
        && c.hit == hit
    {
        c.entered.notify_one();
        c.resume.notified().await;
    }
}
#[cfg(test)]
pub(crate) static FINAL_WAIT: std::sync::Mutex<Option<std::sync::Arc<CacheWait>>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) static PHYSICAL_WAIT: std::sync::Mutex<Option<std::sync::Arc<CacheWait>>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
async fn physical_wait(path: &Path, returning: bool) {
    let barrier = PHYSICAL_WAIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(b) = barrier
        && b.path == path
        && b.hit == returning
    {
        b.entered.notify_one();
        b.resume.notified().await;
    }
}
#[cfg(all(test, not(unix)))]
pub(crate) static CACHE_OBSERVE_OVERRIDE: std::sync::Mutex<Option<(PathBuf, PathBuf)>> =
    std::sync::Mutex::new(None);
fn verify_cache_file(
    path: &Path,
    canonical: &Path,
    file: Option<origin::OpenedIdentity>,
) -> io::Result<()> {
    #[cfg(all(test, not(unix)))]
    let redirect = CACHE_OBSERVE_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(from, _)| from == path)
        .map(|(_, to)| to.clone());
    #[cfg(all(test, not(unix)))]
    let path = redirect.as_deref().unwrap_or(path);
    let observed = path.canonicalize()?;
    let identity = origin::read_opened_identity(path)?;
    if observed != canonical || Some(identity) != file {
        return Err(io::Error::other(
            "cached database replaced; reopen the database",
        ));
    }
    Ok(())
}
pub(crate) fn sqlite_contention(code: i32) -> bool {
    matches!(code & 0xff, 5 | 6)
}
pub(crate) fn transient_inspection(error: &io::Error) -> bool {
    use sea_orm::{ConnAcquireErr, RuntimeErr::SqlxError, sqlx::Error};
    let transient = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    };
    if transient(error) {
        return true;
    }
    let mut cause = error.get_ref().map(|e| e as &dyn std::error::Error);
    while let Some(e) = cause {
        let driver = match e.downcast_ref::<DbErr>() {
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::Timeout)) => return true,
            Some(
                DbErr::Conn(SqlxError(err))
                | DbErr::Query(SqlxError(err))
                | DbErr::Exec(SqlxError(err)),
            ) => Some(err.as_ref()),
            _ => e.downcast_ref::<Error>(),
        };
        if let Some(err) = driver {
            return match err {
                Error::PoolTimedOut => true,
                Error::Io(err) => transient(err),
                Error::Database(err) => err
                    .code()
                    .and_then(|c| c.parse().ok())
                    .is_some_and(sqlite_contention),
                _ => false,
            };
        }
        cause = e.source();
    }
    false
}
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
    let epoch = origin::activation_epoch();
    if !db_path.exists() {
        let prior = TEST_DB_CONNECTIONS.lock().await.get(&db_path).cloned();
        if let Some(entry) = prior
            && !db_path.exists()
        {
            let mut entries = TEST_DB_CONNECTIONS.lock().await;
            if entries
                .get(&db_path)
                .is_some_and(|e| std::sync::Arc::ptr_eq(&entry.instance, &e.instance))
            {
                entries.remove(&db_path);
                drop(entry.conn.get_sqlite_connection_pool().close());
            }
        }
        return Err(IOError::new(
            ErrorKind::NotFound,
            format!("Database file does not exist: {}", db_path.display()),
        ));
    }
    if !schema_upgrade_allowed() {
        return open_database_without_migrations(&db_path).await;
    }
    let token = origin::identity(&db_path, origin::OpenLane::Ordinary, None)?;
    let cached = TEST_DB_CONNECTIONS.lock().await.get(&db_path).cloned();
    if let Some(entry) = cached {
        if entry.identity != token {
            return Err(io::Error::other(
                "cached generation does not match admission",
            ));
        }
        // A short-lived lazy-fetch runtime can stop while SQLx is returning
        // the sole connection. Retire that empty pool and refill via a new
        // ticket instead of allowing the driver to reconnect on its own.
        let pool = entry.conn.get_sqlite_connection_pool();
        let inspected = if pool.size() == 0 {
            None
        } else {
            Some(inspect_database_schema_for_connection(&entry.conn).await)
        };
        #[cfg(test)]
        cache_wait(&db_path, true).await;
        let usable = match inspected {
            Some(Err(ref error)) => transient_inspection(error),
            Some(Ok(SchemaCompatibility::Compatible { .. })) => true,
            _ => false,
        } && pool.size() != 0;
        let validation = async {
            if !usable && let Some(Err(error)) = inspected {
                return Err(error);
            }
            if usable && let Some(t) = token {
                verify_borrowed_generation(&entry.conn, t).await?;
                origin::record_lend(&db_path, t, origin::OpenLane::Ordinary)?;
            }
            Ok(())
        }
        .await;
        let mut entries = TEST_DB_CONNECTIONS.lock().await;
        let validation = validation
            .and_then(|()| verify_cache_file(&db_path, &entry.canonical_path, entry.file))
            .and_then(|()| origin::publication(epoch, &db_path, token));
        if entries
            .get(&db_path)
            .is_none_or(|e| !std::sync::Arc::ptr_eq(&entry.instance, &e.instance))
        {
            return Err(io::Error::other("cached pool changed during inspection"));
        }
        let _publication = match validation {
            Ok(guard) => guard,
            Err(error) => {
                entries.remove(&db_path);
                drop(pool.close());
                return Err(error);
            }
        };
        if usable && !entry.conn.get_sqlite_connection_pool().is_closed() {
            return Ok(entry.conn);
        }
        entries.remove(&db_path);
        drop(entry.conn.get_sqlite_connection_pool().close());
    }
    let conn = Box::pin(get_db_conn_for_path(&db_path)).await?;
    let binding = async {
        let (canonical, file) = match bound_borrower(&conn).await? {
            Some(b) => (b.canonical.clone(), Some(b.recorded_identity()?)),
            None => (
                db_path.canonicalize()?,
                Some(origin::read_opened_identity(&db_path)?),
            ),
        };
        #[cfg(test)]
        cache_wait(&db_path, false).await;
        if let Some(t) = token {
            verify_borrowed_generation(&conn, t).await?;
            origin::record_lend(&db_path, t, origin::OpenLane::Ordinary)?;
        }
        Ok::<_, io::Error>((canonical, file))
    }
    .await;
    let mut entries = TEST_DB_CONNECTIONS.lock().await;
    let (canonical_path, file, _publication) = match binding.and_then(|(canonical, file)| {
        verify_cache_file(&db_path, &canonical, file)?;
        Ok((
            canonical,
            file,
            origin::publication(epoch, &db_path, token)?,
        ))
    }) {
        Ok(v) => v,
        Err(error) => {
            drop(entries);
            drop(conn.get_sqlite_connection_pool().close());
            return Err(error);
        }
    };
    let entry = entries.entry(db_path).or_insert(CacheEntry {
        conn,
        identity: token,
        instance: Default::default(),
        canonical_path,
        file,
    });
    if entry.identity != token
        || entry.file != file
        || entry.conn.get_sqlite_connection_pool().is_closed()
    {
        return Err(io::Error::other("cache publication generation mismatch"));
    }
    Ok(entry.conn.clone())
}
pub(crate) fn try_evict_guarded(pin: &origin::AdmissionGuard) -> bool {
    let Ok(mut entries) = TEST_DB_CONNECTIONS.try_lock() else {
        return false;
    };
    entries.retain(|_, entry| {
        if pin.matches(&entry.canonical_path, entry.file.as_ref())
            || entry.identity.is_some_and(|id| pin.owns(id))
        {
            // SQLx starts closing synchronously. Dropping the cache owner leaves
            // outstanding clones tracked until their callbacks are released.
            drop(entry.conn.get_sqlite_connection_pool().close());
            false
        } else {
            true
        }
    });
    true
}
pub(crate) async fn bound_borrower(
    conn: &impl ConnectionTrait,
) -> io::Result<Option<std::sync::Arc<origin::Borrower>>> {
    lookup_borrower(conn, false).await
}
async fn bound_borrower_for_commit(
    conn: &impl ConnectionTrait,
) -> io::Result<Option<std::sync::Arc<origin::Borrower>>> {
    lookup_borrower(conn, true).await
}
async fn lookup_borrower(
    conn: &impl ConnectionTrait,
    commit: bool,
) -> io::Result<Option<std::sync::Arc<origin::Borrower>>> {
    let path = connection_main_file(conn).await?;
    if path.as_os_str().is_empty() {
        return Ok(None);
    }
    let row = worker_gate::managed(conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        "SELECT name FROM pragma_collation_list WHERE name GLOB 'libra_borrower_[0-9]*'",
    )))
    .await
    .map_err(io::Error::other)?;
    let Some(row) = row else {
        if origin::identity(&path, origin::OpenLane::Ordinary, None)?.is_some() {
            return Err(io::Error::other("guarded connection lacks borrower"));
        }
        return Ok(None);
    };
    let name: String = row.try_get_by_index(0).map_err(io::Error::other)?;
    let id = name
        .trim_start_matches("libra_borrower_")
        .parse()
        .map_err(io::Error::other)?;
    let b = origin::borrower(id)?;
    b.verify_path(&path)?;
    b.verify_identity()?;
    if commit {
        if b.auth.is_some() {
            let owner = b.clone();
            tokio::task::spawn_blocking(move || owner.check_commit())
                .await
                .map_err(io::Error::other)??
        } else {
            b.check_commit()?
        }
    } else {
        async_check(&b, false).await?
    }
    Ok(Some(b))
}

async fn verify_borrowed_generation(
    conn: &impl ConnectionTrait,
    t: origin::PoolIdentity,
) -> io::Result<()> {
    let generation = worker_gate::managed(conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        format!(
            "SELECT 1 FROM pragma_collation_list WHERE name='libra_generation_{}'",
            t.generation
        ),
    )))
    .await
    .map_err(|_| io::Error::other("connection predates generation guard"))?
    .and_then(|r| r.try_get_by_index::<i64>(0).ok());
    if generation != Some(1) {
        return Err(io::Error::other("connection generation changed"));
    }
    Ok(())
}

/// Obtain the writer lock in a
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
    let txn = worker_gate::managed(db.begin()).await?;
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
    let row = worker_gate::managed(conn.query_one_raw(Statement::from_string(
        conn.get_database_backend(),
        "SELECT file FROM pragma_database_list WHERE name = 'main'".to_string(),
    )))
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
            let gate = if origin::admission_guards_active() {
                match bound_borrower_for_commit(&txn).await {
                    Ok(b) => b.and_then(|b| b.commit_gate()),
                    Err(e) => {
                        let _ = txn.rollback().await;
                        return Err(TransactionError::Connection(DbErr::Custom(e.to_string())));
                    }
                }
            } else {
                None
            };
            let post_commit_sidecars = match prepare_db_shared_permissions_in_txn(&txn).await {
                Ok(target) => target,
                Err(err) => {
                    let _ = txn.rollback().await;
                    return Err(TransactionError::Connection(DbErr::Custom(err.to_string())));
                }
            };
            {
                let _gate = match gate {
                    Some(g) => Some(g.lock_owned().await),
                    None => None,
                };
                txn.commit().await.map_err(TransactionError::Connection)?;
            }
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
    let row = worker_gate::managed(conn.query_one_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        [table.into()],
    )))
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
    open_paired_repository_with_lane(conn, origin::OpenLane::Ordinary).await
}
pub async fn open_paired_repository_with_lane(
    conn: &impl ConnectionTrait,
    lane: origin::OpenLane,
) -> io::Result<DatabaseConnection> {
    if lane == origin::OpenLane::Controlled
        || crate::storage::capture_witness::controlled_capture_requested()
        || (origin::admission_guards_active()
            && bound_borrower(conn).await?.is_some_and(|b| b.lane != lane))
    {
        return Err(io::Error::other(
            "controlled peer requires checked checkout",
        ));
    }
    let database = connection_storage_root(conn)
        .await?
        .join(crate::utils::util::DATABASE);
    open_with_authorization(
        database
            .to_str()
            .ok_or_else(|| io::Error::other("invalid repository path"))?,
        DEFAULT_CONNECTION_TIMEOUT,
        DEFAULT_CONNECTION_TIMEOUT,
        lane,
        None,
        DatabaseRole::Repository,
    )
    .await
}
pub async fn controlled_repository(
    capture: &ControlledPool,
    path: &Path,
    read_only: bool,
) -> io::Result<ControlledPool> {
    let deadline = capture_deadline(DEFAULT_CONTROLLED_TIMEOUT)?;
    let borrower = capture.borrower.clone();
    let path = path.to_owned();
    prepare_controlled(deadline, move || {
        crate::utils::util::check_protected_repository_path(&path)?;
        borrower
            .check_with_deadline(false, Some(deadline))
            .inspect_err(|_| borrower.close_pool())?;
        let auth = borrower
            .auth
            .as_ref()
            .ok_or_else(|| io::Error::other("missing capture capability"))?
            .repository_with_deadline(read_only, Some(deadline))?;
        let settings = PoolSettings::existing(
            std::path::absolute(&path)?,
            read_only,
            DEFAULT_CONNECTION_TIMEOUT,
        )
        .timeout(DEFAULT_CONTROLLED_TIMEOUT);
        configure_sqlite_pool_with_deadline(
            settings,
            &path,
            DatabaseRole::Repository,
            read_only,
            origin::OpenLane::Controlled,
            Some(auth),
            Some(deadline),
        )
    })
    .await?
    .connect_controlled()
    .await
    .map_err(io::Error::other)
}
pub async fn open_paired_repository_with_auth(
    capture: &ControlledPool,
) -> io::Result<ControlledPool> {
    let storage = capture
        .borrower
        .path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing storage root"))?;
    controlled_repository(capture, &storage.join(crate::utils::util::DATABASE), true).await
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
        if origin::admission_guards_active()
            && let Some(b) = bound_borrower(conn).await?
        {
            async_check(&b, false).await?
        }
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
    let txn = worker_gate::managed(conn.begin()).await?;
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
    let canonical = canonicalize_cached_db_path(db_path);
    let mut connections = TEST_DB_CONNECTIONS.lock().await;
    let matching = connections
        .iter()
        .filter(|(candidate, e)| {
            candidate.as_path() == db_path || canonical.as_ref() == Some(&e.canonical_path)
        })
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    let removed = matching
        .into_iter()
        .filter_map(|path| connections.remove(&path).map(|entry| (path, entry.conn)))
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
        .iter()
        .filter(|(_, e)| e.canonical_path.starts_with(&canonical_dir))
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    let removed = matching
        .into_iter()
        .filter_map(|path| connections.remove(&path).map(|entry| (path, entry.conn)))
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
    let lane = match role {
        schema::DatabaseRole::GlobalConfig
        | schema::DatabaseRole::SystemConfig
        | schema::DatabaseRole::WorktreeConfig
        | schema::DatabaseRole::Derived => crate::storage::capture_origin::OpenLane::Unrelated,
        schema::DatabaseRole::Repository | schema::DatabaseRole::Capture => {
            crate::storage::capture_origin::OpenLane::Ordinary
        }
    };
    if crate::storage::capture_origin::admission_guards_active()
        && crate::storage::capture_origin::open_with_lane(db_path, lane).is_err()
    {
        return None;
    }
    let meta = std::fs::metadata(db_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let filename = std::path::absolute(db_path).ok()?;
    filename.to_str()?;
    let options = PoolSettings::existing(filename, true, busy_timeout);
    let ticket = configure_sqlite_pool(options, db_path, role, true, lane, None).ok()?;

    let conn = ticket.connect().await.ok()?;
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
        schema::DatabaseRole::WorktreeConfig | schema::DatabaseRole::Derived => false,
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

pub(crate) async fn inspect_database_schema_for_connection(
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
pub(crate) async fn setup_database_sql(
    conn: &DatabaseConnection,
) -> Result<(), TransactionError<DbErr>> {
    worker_gate::managed(conn.transaction::<_, _, DbErr>(|txn| {
        Box::pin(async move {
            let backend = txn.get_database_backend();

            // `include_str!` will expand the file while compiling, so `.sql` is not needed after that
            for bootstrap in schema::bootstraps_for_role(DatabaseRole::Repository) {
                txn.execute_raw(Statement::from_string(backend, bootstrap.sql))
                    .await?;
            }
            Ok(())
        })
    }))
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
    let row = worker_gate::managed(conn.query_one_raw(stmt)).await?;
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
    worker_gate::managed(conn.execute_raw(Statement::from_string(backend, schema::CONFIG_KV_SQL)))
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
        worker_gate::managed(conn.execute_raw(Statement::from_string(backend, BOOTSTRAP_SQL)))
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
    worker_gate::managed(conn.execute_raw(Statement::from_string(backend, ai_projection_sql()?)))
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
    worker_gate::managed(conn.execute_raw(Statement::from_string(
        backend,
        AI_RUNTIME_CONTRACT_MIGRATION_SQL,
    )))
    .await
    .map_err(|err| IOError::other(format!("Failed to apply AI runtime contract schema: {err}")))?;
    Ok(())
}

async fn connect_database(db_path: &str) -> io::Result<DatabaseConnection> {
    connect_database_with_lane(db_path, crate::storage::capture_origin::OpenLane::Ordinary).await
}

/// Open `db_path` on an explicit admission lane.
///
/// Ordinary callers keep [`connect_database`]. A controlled lane validates the
/// bound witness before the physical pool is created.
pub async fn open_physical_connection_with_lane(
    db_path: &Path,
    lane: crate::storage::capture_origin::OpenLane,
) -> io::Result<DatabaseConnection> {
    let db_path = db_path
        .to_str()
        .ok_or_else(|| IOError::new(ErrorKind::InvalidData, "Database path is not valid UTF-8"))?;
    connect_database_with_lane(db_path, lane).await
}

/// Explicitly authorized callers never receive a raw SQLx pool.
pub struct ControlledPool {
    caller_timeout: Duration,
    conn: DatabaseConnection,
    borrower: std::sync::Arc<origin::Borrower>,
}
impl std::fmt::Debug for ControlledPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlledPool")
    }
}
type Checkout = sea_orm::sqlx::pool::PoolConnection<sea_orm::sqlx::Sqlite>;
impl ControlledPool {
    fn deadline(&self) -> io::Result<Option<std::time::Instant>> {
        controlled_deadline(self.caller_timeout)
            .map(|end| Some(OUTER_DEADLINE.try_with(|t| end.min(*t)).unwrap_or(end)))
    }
    pub fn try_acquire_checked(&self) -> io::Result<Option<Checkout>> {
        let deadline = self.deadline()?;
        let pool = self.conn.get_sqlite_connection_pool();
        let c = pool.try_acquire();
        self.borrower
            .check_with_deadline(c.is_some(), deadline)
            .inspect_err(|_| self.borrower.close_pool())?;
        if pool.is_closed() {
            return Err(io::Error::other("controlled connection closed"));
        }
        Ok(c)
    }
    async fn deliver_with_deadline(
        &self,
        c: Checkout,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Checkout> {
        CALLER_DEADLINE
            .scope(deadline, async_check(&self.borrower, true))
            .await?;
        Ok(c)
    }
    pub async fn acquire_checked(&self) -> io::Result<Checkout> {
        let deadline = self.deadline()?;
        let acquire = CALLER_DEADLINE.scope(deadline, async {
            let c = worker_gate::managed(self.conn.get_sqlite_connection_pool().acquire())
                .await
                .map_err(io::Error::other)?;
            self.deliver_with_deadline(c, deadline).await
        });
        let result = match deadline {
            Some(t) => tokio::time::timeout_at(t.into(), acquire)
                .await
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())),
            None => acquire.await,
        };
        result.inspect_err(|_| self.borrower.close_pool())
    }
    pub fn storage_root(&self) -> io::Result<PathBuf> {
        self.borrower
            .check(false)
            .inspect_err(|_| self.borrower.close_pool())?;
        let path = &self.borrower.path;
        let root = if is_capture_database_file(path) {
            path.parent().and_then(Path::parent)
        } else {
            path.parent()
        };
        root.map(Path::to_owned)
            .ok_or_else(|| io::Error::other("missing storage root"))
    }
    pub fn repository_auth(&self, read_only: bool) -> io::Result<WitnessAuthorization> {
        self.borrower
            .check(false)
            .inspect_err(|_| self.borrower.close_pool())?;
        self.borrower
            .auth
            .as_ref()
            .ok_or_else(|| io::Error::other("missing capture capability"))?
            .repository(read_only)
    }
    pub async fn close(self) -> io::Result<()> {
        self.conn.close().await.map_err(io::Error::other)
    }
    pub async fn begin_immediate_checked(
        &self,
    ) -> io::Result<sea_orm::sqlx::Transaction<'static, sea_orm::sqlx::Sqlite>> {
        use sea_orm::sqlx::SqlSafeStr;
        sea_orm::sqlx::Transaction::begin(
            self.acquire_checked().await?,
            Some("BEGIN IMMEDIATE".into_sql_str()),
        )
        .await
        .map_err(io::Error::other)
    }
    pub async fn execute_checked(&self, sql: &str) -> io::Result<()> {
        use sea_orm::sqlx::{AssertSqlSafe, Executor};
        self.acquire_checked()
            .await?
            .execute(AssertSqlSafe(sql))
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }
    pub async fn query_one_checked(&self, sql: &str) -> io::Result<Option<sea_orm::QueryResult>> {
        Ok(sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
            .fetch_optional(&mut *self.acquire_checked().await?)
            .await
            .map_err(io::Error::other)?
            .map(Into::into))
    }
    pub async fn query_all_checked(&self, sql: &str) -> io::Result<Vec<sea_orm::QueryResult>> {
        Ok(sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
            .fetch_all(&mut *self.acquire_checked().await?)
            .await
            .map_err(io::Error::other)?
            .into_iter()
            .map(Into::into)
            .collect())
    }
    #[cfg(test)]
    pub(crate) fn idle(&self) -> usize {
        self.conn.get_sqlite_connection_pool().num_idle()
    }
    #[cfg(test)]
    pub(crate) fn closed(&self) -> bool {
        self.conn.get_sqlite_connection_pool().is_closed()
    }
}
pub async fn open_physical_connection_with_auth(
    db_path: &Path,
    lane: origin::OpenLane,
    auth: Option<WitnessAuthorization>,
) -> io::Result<ControlledPool> {
    let role = if auth.is_some() {
        DatabaseRole::Capture
    } else {
        DatabaseRole::Repository
    };
    let deadline = capture_deadline(DEFAULT_CONTROLLED_TIMEOUT)?;
    let path = db_path.to_owned();
    let ticket = prepare_controlled(deadline, move || {
        configure_sqlite_pool_with_deadline(
            PoolSettings::existing(std::path::absolute(&path)?, false, Duration::from_secs(5))
                .timeout(DEFAULT_CONTROLLED_TIMEOUT),
            &path,
            role,
            false,
            lane,
            auth,
            Some(deadline),
        )
    })
    .await?;
    ticket.connect_controlled().await.map_err(io::Error::other)
}
async fn connect_role(
    db_path: &Path,
    role: DatabaseRole,
    lane: origin::OpenLane,
    auth: Option<WitnessAuthorization>,
) -> io::Result<DatabaseConnection> {
    let read_only = auth.is_none()
        && lane == origin::OpenLane::Ordinary
        && std::fs::metadata(db_path)?.permissions().readonly();
    let filename = std::path::absolute(db_path)?;
    let option = PoolSettings::existing(filename, read_only, Duration::from_secs(5));
    let ticket = configure_sqlite_pool(option, db_path, role, read_only, lane, auth)?;
    ticket.connect().await.map_err(io::Error::other)
}

async fn connect_database_with_lane(
    db_path: &str,
    lane: crate::storage::capture_origin::OpenLane,
) -> io::Result<DatabaseConnection> {
    connect_role(Path::new(db_path), DatabaseRole::Repository, lane, None).await
}

async fn connect_database_readonly(db_path: &str) -> io::Result<DatabaseConnection> {
    let lane = origin::OpenLane::Ordinary;
    let filename = std::path::absolute(db_path)?;
    let option = PoolSettings::existing(filename, true, Duration::from_secs(5));
    let ticket = configure_sqlite_pool(
        option,
        Path::new(db_path),
        DatabaseRole::Repository,
        true,
        lane,
        None,
    )?;
    ticket
        .connect()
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
}
