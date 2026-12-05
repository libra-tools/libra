//! Strictly read-only dynamic completion context and bounded storage readers (CP-07 / ADR-CP-04).
//!
//! Responsibilities:
//! - Parse raw completion argv tokens (before subcommand) for Git/Libra location overrides
//!   (`-C`, `--git-dir`, `--work-tree`, `--bare`) plus `GIT_DIR` / `GIT_WORK_TREE` without
//!   mutating process-global state or changing the process working directory.
//! - Parse sibling flags and positional arguments on the active subcommand using the live
//!   compiled `clap::Command` tree (including top-level/subcommand aliases).
//! - Discover repository storage and linked-worktree identity strictly read-only.
//! - Open SQLite databases strictly read-only (`read_only(true)`, `create_if_missing(false)`,
//!   short `busy_timeout`) with schema-version fail-closed guards, and open Redb stores strictly
//!   read-only (`redb::ReadOnlyDatabase` with `meta_schema` checks).
//! - Enforce provider-level (100 ms) and process-level (250 ms) deadlines plus deterministic
//!   literal-prefix filtering and 500-candidate truncation.

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    future::Future,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

#[cfg(feature = "storage-redb")]
use crate::storage::{
    GitStore, RedbCaptureStore, RedbConfigStore, RedbGitStateStore, RedbGitStore,
};
use crate::{
    internal::db::{self, schema::DatabaseRole},
    storage::{
        StorageBackendKind,
        manifest::{StorageAuthority, detect_storage_authority},
    },
    utils::util,
};

/// Maximum number of completion candidates emitted per request after literal-prefix
/// filtering and deterministic ordering.
pub const MAX_CANDIDATES: usize = 500;

/// Per-provider time budget for local read-only discovery and queries.
pub const PROVIDER_DEADLINE: Duration = Duration::from_millis(100);

/// End-to-end process-level deadline for a dynamic completion callback invocation.
pub const PROCESS_DEADLINE: Duration = Duration::from_millis(250);

/// Short SQLite busy timeout so a locked repository database fails closed well inside
/// the provider budget instead of waiting 30 seconds.
pub const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(25);

/// Maximum character length for a sanitized completion help description.
const MAX_HELP_LEN: usize = 80;

/// Resolved storage backend for a discovered repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoStorageBackend {
    /// SQLite repository database at `<common_storage>/libra.db`.
    Sqlite { db_path: PathBuf },
    /// Pure-Redb repository databases resolved from `<common_storage>/storage-format.json`.
    #[cfg(feature = "storage-redb")]
    Redb {
        git_path: PathBuf,
        capture_path: PathBuf,
    },
}

/// Strictly read-only resolved repository and worktree scope for a completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRepo {
    /// Common repository storage directory (shared `.libra` or bare repo root).
    pub common_storage: PathBuf,
    /// Effective working tree root (or bare repo root).
    pub workdir: PathBuf,
    /// Per-worktree gitdir (equals `common_storage` for main worktree; linked `<wt>/.libra` otherwise).
    pub worktree_gitdir: PathBuf,
    /// Linked worktree identifier (`None` for main worktree).
    pub worktree_id: Option<String>,
    /// Active storage backend detected from manifest / database presence.
    pub backend: RepoStorageBackend,
}

impl DiscoveredRepo {
    /// Storage key used by `NOT NULL` worktree-scoped columns (`""` for main, `<id>` for linked).
    pub fn worktree_storage_key(&self) -> &str {
        self.worktree_id.as_deref().unwrap_or("")
    }

    /// Whether this repository scope is a linked worktree (`worktree_gitdir != common_storage`).
    pub fn is_linked_worktree(&self) -> bool {
        self.worktree_gitdir != self.common_storage
    }
}

/// Extracted root-level location overrides parsed from leading argv tokens (before subcommand)
/// and environment variables.
#[derive(Debug, Clone, Default)]
pub struct LocationOverrides {
    /// Effective working directory after applying all leading `-C <PATH>` options sequentially.
    pub effective_cwd: Option<PathBuf>,
    /// Explicit `--git-dir` (or `GIT_DIR` env var) resolved against initial cwd.
    pub git_dir: Option<PathBuf>,
    /// Explicit `--work-tree` (or `GIT_WORK_TREE` env var) resolved against initial cwd.
    pub work_tree: Option<PathBuf>,
    /// Whether leading global `--bare` was supplied.
    pub bare: bool,
}

/// Parsed sibling flags and positional arguments on the active subcommand line.
#[derive(Debug, Clone, Default)]
pub struct SubcommandLine {
    /// Canonical subcommand path segments (aliases resolved), e.g. `["branch"]` or `["agent", "session", "stop"]`.
    pub canonical_path: Vec<String>,
    /// Canonical clap arg IDs of flags seen on the active subcommand (excluding the target cursor word).
    pub present_arg_ids: HashSet<String>,
    /// Captured option values keyed by canonical clap arg ID (in argv order).
    pub option_values: HashMap<String, Vec<String>>,
    /// Positional tokens seen on the active subcommand before the target cursor word.
    pub positionals_before_cursor: Vec<String>,
    /// All positional tokens seen on the active subcommand (excluding the target cursor word).
    pub all_positionals: Vec<String>,
    /// Whether the target cursor word appears after `--`.
    pub after_double_dash: bool,
}

impl SubcommandLine {
    /// Return `true` if a flag with clap `arg_id` appeared on the active subcommand line.
    pub fn has_arg(&self, arg_id: &str) -> bool {
        self.present_arg_ids.contains(arg_id)
    }

    /// Return the last captured value for option `arg_id`, if any.
    pub fn last_option_value(&self, arg_id: &str) -> Option<&str> {
        self.option_values
            .get(arg_id)
            .and_then(|vals| vals.last())
            .map(String::as_str)
    }

    /// Return the positional token at 0-based `index` (before the cursor), if present.
    pub fn positional(&self, index: usize) -> Option<&str> {
        self.positionals_before_cursor
            .get(index)
            .map(String::as_str)
    }

    /// Number of positional tokens already present before the cursor on the active subcommand.
    pub fn positional_index(&self) -> usize {
        self.positionals_before_cursor.len()
    }
}

/// Shared, strictly read-only context for one dynamic completion request.
#[derive(Debug)]
pub struct CompletionContext {
    location: LocationOverrides,
    subcommand: SubcommandLine,
    process_deadline: Instant,
    provider_deadline: Duration,
    discovered_repo: OnceLock<Option<DiscoveredRepo>>,
    runtime: OnceLock<Option<tokio::runtime::Runtime>>,
}

impl CompletionContext {
    /// Build a completion context from raw callback words (starting with binary name at index 0),
    /// the cursor word index, and the process working directory.
    pub fn from_env_words(
        root_cmd: &clap::Command,
        words: &[OsString],
        target_index: usize,
        cwd: Option<PathBuf>,
    ) -> Self {
        let (process_budget, provider_budget) = configured_deadlines();
        Self::from_env_words_with_deadlines(
            root_cmd,
            words,
            target_index,
            cwd,
            Instant::now() + process_budget,
            provider_budget,
        )
    }

    /// Build a completion context with explicit process and provider deadlines (for tests
    /// and deterministic deadline enforcement).
    pub fn from_env_words_with_deadlines(
        root_cmd: &clap::Command,
        words: &[OsString],
        target_index: usize,
        cwd: Option<PathBuf>,
        process_deadline: Instant,
        provider_deadline: Duration,
    ) -> Self {
        let (location, subcommand) = parse_completion_argv(root_cmd, words, target_index, cwd);
        Self {
            location,
            subcommand,
            process_deadline,
            provider_deadline,
            discovered_repo: OnceLock::new(),
            runtime: OnceLock::new(),
        }
    }

    /// Construct an empty context (used during shell registration script generation where no
    /// providers are invoked).
    pub fn empty() -> Self {
        Self {
            location: LocationOverrides::default(),
            subcommand: SubcommandLine::default(),
            process_deadline: Instant::now() + PROCESS_DEADLINE,
            provider_deadline: PROVIDER_DEADLINE,
            discovered_repo: OnceLock::new(),
            runtime: OnceLock::new(),
        }
    }

    /// Remaining process-level budget.
    pub fn remaining_process_budget(&self) -> Duration {
        self.process_deadline
            .saturating_duration_since(Instant::now())
    }

    /// Effective budget for the current provider call (minimum of provider deadline and
    /// remaining process deadline).
    pub fn provider_budget(&self) -> Duration {
        self.provider_deadline.min(self.remaining_process_budget())
    }

    /// Concrete deadline timestamp for a synchronous bounded provider operation.
    pub fn effective_provider_deadline(&self) -> Instant {
        Instant::now() + self.provider_budget()
    }

    /// Return `true` when the process-level deadline has already expired.
    pub fn is_expired(&self) -> bool {
        self.remaining_process_budget().is_zero()
    }

    /// SQLite busy timeout clamped to the remaining provider budget.
    pub fn sqlite_busy_timeout(&self) -> Duration {
        SQLITE_BUSY_TIMEOUT.min(self.provider_budget())
    }

    /// Effective working directory after applying any leading `-C` options.
    pub fn effective_cwd(&self) -> Option<&Path> {
        self.location.effective_cwd.as_deref()
    }

    /// Parsed location overrides.
    pub fn location(&self) -> &LocationOverrides {
        &self.location
    }

    /// Parsed sibling flags and positionals on the active subcommand.
    pub fn subcommand(&self) -> &SubcommandLine {
        &self.subcommand
    }

    /// Lazily discover the repository scope for this request, strictly read-only.
    pub fn discover_repo(&self) -> Option<DiscoveredRepo> {
        if self.is_expired() {
            return None;
        }
        self.discovered_repo
            .get_or_init(|| discover_repo_from_location(&self.location))
            .clone()
    }

    /// Discover a repository rooted at or above an explicit `path` (e.g. `agent graph --repo`).
    pub fn discover_repo_at(&self, path: &Path) -> Option<DiscoveredRepo> {
        if self.is_expired() {
            return None;
        }
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(cwd) = self.effective_cwd() {
            cwd.join(path)
        } else {
            path.to_path_buf()
        };
        let loc = LocationOverrides {
            effective_cwd: Some(resolved),
            git_dir: None,
            work_tree: None,
            bare: false,
        };
        discover_repo_from_location(&loc)
    }

    /// Execute an async read-only storage operation bounded by the provider and process deadlines.
    ///
    /// Safe to invoke both from synchronous `clap_complete` callbacks and from inside an active
    /// Tokio runtime (such as `#[tokio::test]` unit tests).
    pub fn block_on_bounded<F, T>(&self, fut: F) -> Option<T>
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        let budget = self.provider_budget();
        if budget.is_zero() {
            return None;
        }

        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|scope| {
                let handle = scope.spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .ok()?;
                    rt.block_on(async move { tokio::time::timeout(budget, fut).await })
                        .ok()
                });
                handle.join().ok().flatten()
            });
        }

        let rt = self
            .runtime
            .get_or_init(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .ok()
            })
            .as_ref()?;
        rt.block_on(async move { tokio::time::timeout(budget, fut).await })
            .ok()
    }

    /// Open a SQLite database strictly read-only (`SQLITE_OPEN_READONLY`, `create_if_missing = false`,
    /// bounded `busy_timeout`) and enforce the schema-version guard for `role`.
    ///
    /// Any missing file, unreadable/corrupt DB, lock contention past timeout, or unsupported
    /// future/unknown schema version returns `None` (fail closed to empty candidates).
    pub async fn open_sqlite_readonly_checked(
        &self,
        db_path: &Path,
        role: DatabaseRole,
    ) -> Option<DatabaseConnection> {
        if self.is_expired() {
            return None;
        }
        db::open_sqlite_readonly_checked_with_timeout(db_path, role, self.sqlite_busy_timeout())
            .await
    }

    /// Open the SQLite capture database strictly read-only, matching Libra's legacy fallback:
    /// tries `<common_storage>/private/capture.db` first; only if that file does not exist does
    /// it fall back to `<common_storage>/libra.db` and verify `fallback_table` exists.
    pub async fn open_sqlite_capture_readonly(
        &self,
        repo: &DiscoveredRepo,
        fallback_table: &str,
    ) -> Option<DatabaseConnection> {
        if self.is_expired() {
            return None;
        }
        match &repo.backend {
            RepoStorageBackend::Sqlite { db_path } => {
                let capture_db = repo.common_storage.join("private").join("capture.db");
                match std::fs::symlink_metadata(&capture_db) {
                    Ok(meta) => {
                        // Capture DB path exists: must be a regular file and pass Capture schema check.
                        // Never fall back to `libra.db` when `capture.db` exists but is corrupt/future.
                        if !meta.file_type().is_file() {
                            return None;
                        }
                        let conn = self
                            .open_sqlite_readonly_checked(&capture_db, DatabaseRole::Capture)
                            .await?;
                        if sqlite_has_table(&conn, fallback_table).await {
                            return Some(conn);
                        }
                        let _ = conn.close().await;
                        None
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        let conn = self
                            .open_sqlite_readonly_checked(db_path, DatabaseRole::Repository)
                            .await?;
                        if sqlite_has_table(&conn, fallback_table).await {
                            return Some(conn);
                        }
                        let _ = conn.close().await;
                        None
                    }
                    Err(_) => None,
                }
            }
            #[cfg(feature = "storage-redb")]
            RepoStorageBackend::Redb { .. } => None,
        }
    }

    /// Open a Redb [`GitStore`] strictly read-only (`meta_schema` verified, zero write locks).
    #[cfg(feature = "storage-redb")]
    pub fn open_redb_git_store(
        &self,
        repo: &DiscoveredRepo,
    ) -> Option<std::sync::Arc<dyn GitStore>> {
        let store = self.open_redb_git_store_concrete(repo)?;
        Some(std::sync::Arc::new(store))
    }

    /// Open a concrete [`RedbGitStore`] strictly read-only (`meta_schema` verified, zero write
    /// locks) for synchronous bounded B-tree range scans with cooperative deadline checks.
    #[cfg(feature = "storage-redb")]
    pub fn open_redb_git_store_concrete(&self, repo: &DiscoveredRepo) -> Option<RedbGitStore> {
        if self.is_expired() {
            return None;
        }
        let RepoStorageBackend::Redb { git_path, .. } = &repo.backend else {
            return None;
        };
        if !std::fs::metadata(git_path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        RedbGitStore::open_read_only(git_path).ok()
    }

    /// Open a concrete [`RedbGitStateStore`] strictly read-only (`meta_schema` verified,
    /// zero write locks) for synchronous bounded completion scans with cooperative deadline checks.
    #[cfg(feature = "storage-redb")]
    pub fn open_redb_git_state_store(&self, repo: &DiscoveredRepo) -> Option<RedbGitStateStore> {
        if self.is_expired() {
            return None;
        }
        let RepoStorageBackend::Redb { git_path, .. } = &repo.backend else {
            return None;
        };
        if !std::fs::metadata(git_path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        RedbGitStateStore::open_read_only(git_path).ok()
    }

    /// Open a concrete repository [`RedbConfigStore`] strictly read-only for synchronous
    /// bounded completion scans with cooperative deadline checks.
    #[cfg(feature = "storage-redb")]
    pub fn open_redb_config_store(&self, repo: &DiscoveredRepo) -> Option<RedbConfigStore> {
        if self.is_expired() {
            return None;
        }
        let RepoStorageBackend::Redb { git_path, .. } = &repo.backend else {
            return None;
        };
        if !std::fs::metadata(git_path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        RedbConfigStore::open_read_only(git_path, DatabaseRole::Repository).ok()
    }

    /// Open a concrete [`RedbCaptureStore`] strictly read-only.
    #[cfg(feature = "storage-redb")]
    pub async fn open_redb_capture_store(&self, repo: &DiscoveredRepo) -> Option<RedbCaptureStore> {
        if self.is_expired() {
            return None;
        }
        let RepoStorageBackend::Redb { capture_path, .. } = &repo.backend else {
            return None;
        };
        if !std::fs::symlink_metadata(capture_path).is_ok_and(|m| m.file_type().is_file()) {
            return None;
        }
        RedbCaptureStore::open_read_only(capture_path).await.ok()
    }

    /// Synchronously read `libra.repoid` from a Redb repository strictly read-only without
    /// spawning a blocking worker.
    #[cfg(feature = "storage-redb")]
    pub fn read_repo_id_redb_sync(&self, repo: &DiscoveredRepo) -> Option<String> {
        if self.is_expired() {
            return None;
        }
        let store = self.open_redb_config_store(repo)?;
        store
            .get_sync("libra.repoid")
            .ok()
            .flatten()
            .map(|entry| entry.value)
            .filter(|val| !val.trim().is_empty())
    }
}

/// Read `libra.repoid` from an already-opened, schema-checked SQLite repository connection.
pub async fn read_repo_id_from_sqlite_conn(conn: &DatabaseConnection) -> Option<String> {
    if !sqlite_has_table(conn, "config_kv").await {
        return None;
    }
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT value FROM config_kv WHERE key = ? ORDER BY id DESC LIMIT 1",
            ["libra.repoid".into()],
        ))
        .await
        .ok()
        .flatten()?;
    let val: String = row.try_get_by_index(0).ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Check whether `table_name` exists in `sqlite_master` on an open SQLite connection.
pub async fn sqlite_has_table(conn: &DatabaseConnection, table_name: &str) -> bool {
    sqlite_table_exists_strict(conn, table_name)
        .await
        .unwrap_or(false)
}

/// Strictly check whether `table_name` exists in `sqlite_master`, returning `None` if the
/// query itself fails so security-sensitive callers (e.g. tombstone exclusion) fail closed.
pub async fn sqlite_table_exists_strict(
    conn: &DatabaseConnection,
    table_name: &str,
) -> Option<bool> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
            [table_name.into()],
        ))
        .await
        .ok()?;
    Some(row.is_some())
}

/// Read configured process and provider deadlines.
///
/// Production binaries always enforce [`PROCESS_DEADLINE`] (250 ms) and [`PROVIDER_DEADLINE`]
/// (100 ms). Debug test binaries with `LIBRA_TEST=1` may tighten the deadline via
/// `LIBRA_TEST_COMPLETION_DEADLINE_MS` to verify deadline-expiry fail-closed behavior
/// deterministically.
pub fn configured_deadlines() -> (Duration, Duration) {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Some(ms) = std::env::var("LIBRA_TEST_COMPLETION_DEADLINE_MS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
    {
        let proc_budget = Duration::from_millis(ms);
        let prov_budget = proc_budget.min(PROVIDER_DEADLINE);
        return (proc_budget, prov_budget);
    }
    (PROCESS_DEADLINE, PROVIDER_DEADLINE)
}

/// Optional debug-only test delay (in milliseconds) injected inside providers when
/// `LIBRA_TEST=1` and `LIBRA_TEST_COMPLETION_DELAY_MS` are set so subprocess integration tests
/// can verify the 250 ms process-level deadline terminates cleanly with exit 0 and empty output.
pub fn maybe_apply_test_delay() {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && let Some(ms) = std::env::var("LIBRA_TEST_COMPLETION_DELAY_MS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
        && ms > 0
    {
        std::thread::sleep(Duration::from_millis(ms.min(5_000)));
    }
}

/// Escape SQL `LIKE` wildcard characters (`\`, `%`, `_`) using `\` as the escape character.
///
/// Always pair with `ESCAPE '\'` and a literal-prefix check (`substr(...)` or Rust `starts_with`)
/// for exact case-sensitive literal matching.
pub fn escape_sql_like(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len());
    for ch in prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Sanitize an optional candidate help description to a bounded single line free of control
/// characters (`\r`, `\n`, `\t`, ANSI escapes, NUL).
pub fn sanitize_help(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        out.push(ch);
        prev_space = false;
        if out.chars().count() >= MAX_HELP_LEN {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Extract a UTF-8 prefix from `current` (returns `None` for non-UTF-8 input).
pub fn current_prefix(current: &OsStr) -> Option<&str> {
    current.to_str()
}

/// Build a [`CompletionCandidate`] with an optional sanitized single-line help string.
pub fn candidate_with_help(value: impl Into<String>, help: Option<&str>) -> CompletionCandidate {
    let mut cand = CompletionCandidate::new(value.into());
    if let Some(h) = help.and_then(sanitize_help) {
        cand = cand.help(Some(h.into()));
    }
    cand
}

/// Apply strict literal-prefix filtering, deduplication, deterministic ordering, and the
/// 500-candidate cap.
///
/// When `preserve_order` is `false`, candidates are sorted lexicographically by value before
/// truncation. When `preserve_order` is `true` (e.g. index-ordered `stash@{0}`, `@{0}`),
/// incoming order is preserved across deduplication and truncation.
pub fn finalize_candidates(
    candidates: Vec<CompletionCandidate>,
    prefix: &str,
    preserve_order: bool,
) -> Vec<CompletionCandidate> {
    let mut filtered: Vec<CompletionCandidate> = candidates
        .into_iter()
        .filter(|cand| cand.get_value().to_string_lossy().starts_with(prefix))
        .collect();

    if !preserve_order {
        filtered.sort_by(|a, b| a.get_value().cmp(b.get_value()));
    }

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(filtered.len().min(MAX_CANDIDATES));
    for cand in filtered {
        let key = cand.get_value().to_os_string();
        if seen.insert(key) {
            out.push(cand);
            if out.len() >= MAX_CANDIDATES {
                break;
            }
        }
    }
    out
}

/// Discover repository metadata strictly read-only from parsed [`LocationOverrides`].
fn discover_repo_from_location(loc: &LocationOverrides) -> Option<DiscoveredRepo> {
    if let Some(git_dir) = &loc.git_dir {
        if !git_dir.is_dir() {
            return None;
        }
        let common_storage = util::worktree_common_storage(git_dir).ok()?;
        let workdir = if let Some(wt) = &loc.work_tree {
            if !wt.is_dir() {
                return None;
            }
            wt.clone()
        } else {
            loc.effective_cwd
                .clone()
                .or_else(|| git_dir.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| git_dir.clone())
        };
        let worktree_id = util::worktree_id_for_gitdir(git_dir);
        let backend = detect_backend_readonly(&common_storage)?;
        return Some(DiscoveredRepo {
            common_storage,
            workdir,
            worktree_gitdir: git_dir.clone(),
            worktree_id,
            backend,
        });
    }

    let start_dir = loc
        .effective_cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())?;

    if loc.bare
        && !util::is_global_libra_home(&start_dir)
        && let Some(backend) = detect_backend_readonly(&start_dir)
    {
        return Some(DiscoveredRepo {
            common_storage: start_dir.clone(),
            workdir: loc.work_tree.clone().unwrap_or_else(|| start_dir.clone()),
            worktree_gitdir: start_dir,
            worktree_id: None,
            backend,
        });
    }

    let (common_storage, discovered_workdir, worktree_gitdir) =
        util::try_get_request_paths(Some(start_dir)).ok()?;
    let workdir = if let Some(wt) = &loc.work_tree {
        if !wt.is_dir() {
            return None;
        }
        wt.clone()
    } else {
        discovered_workdir
    };
    let worktree_id = util::worktree_id_for_gitdir(&worktree_gitdir);
    let backend = detect_backend_readonly(&common_storage)?;
    Some(DiscoveredRepo {
        common_storage,
        workdir,
        worktree_gitdir,
        worktree_id,
        backend,
    })
}

/// Detect the active storage backend strictly read-only without creating files or upgrading.
fn detect_backend_readonly(common_storage: &Path) -> Option<RepoStorageBackend> {
    match detect_storage_authority(common_storage) {
        Ok(StorageAuthority::Manifest(layout)) => match layout.backend {
            StorageBackendKind::Sqlite => {
                let db_path = common_storage.join(util::DATABASE);
                db_path
                    .is_file()
                    .then_some(RepoStorageBackend::Sqlite { db_path })
            }
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    if layout.git_db_path.is_file() {
                        Some(RepoStorageBackend::Redb {
                            git_path: layout.git_db_path,
                            capture_path: layout.capture_db_path,
                        })
                    } else {
                        None
                    }
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    None
                }
            }
        },
        Ok(StorageAuthority::LegacySqlite { git_db_path }) => {
            git_db_path.is_file().then_some(RepoStorageBackend::Sqlite {
                db_path: git_db_path,
            })
        }
        Ok(StorageAuthority::FreshEmpty) | Err(_) => None,
    }
}

/// Parse leading global location overrides (`-C`, `--git-dir`, `--work-tree`, `--bare`) and
/// active subcommand sibling flags/positionals from completion callback words.
fn parse_completion_argv(
    root_cmd: &clap::Command,
    words: &[OsString],
    target_index: usize,
    initial_cwd: Option<PathBuf>,
) -> (LocationOverrides, SubcommandLine) {
    let mut loc = LocationOverrides {
        effective_cwd: initial_cwd.clone(),
        git_dir: None,
        work_tree: None,
        bare: false,
    };
    let mut subline = SubcommandLine::default();

    let mut current_cmd = root_cmd;
    let mut at_root = true;
    let mut after_double_dash = false;
    let mut idx = 1usize; // skip binary name at index 0

    while idx < words.len() {
        let is_cursor = idx == target_index;
        let raw = &words[idx];
        let text_opt = raw.to_str();

        if after_double_dash {
            if is_cursor {
                subline.after_double_dash = true;
            } else if !at_root {
                let val = raw.to_string_lossy().into_owned();
                if idx < target_index {
                    subline.positionals_before_cursor.push(val.clone());
                }
                subline.all_positionals.push(val);
            }
            idx += 1;
            continue;
        }

        if text_opt == Some("--") {
            after_double_dash = true;
            idx += 1;
            continue;
        }

        // At root level, parse location flags before the subcommand.
        if at_root {
            if is_cursor {
                idx += 1;
                continue;
            }
            if let Some(text) = text_opt {
                if text == "--bare" {
                    loc.bare = true;
                    idx += 1;
                    continue;
                }
                if text == "-C" {
                    if let Some(dir_os) = words.get(idx + 1)
                        && idx + 1 != target_index
                    {
                        if !dir_os.is_empty() {
                            apply_dash_c(&mut loc.effective_cwd, Path::new(dir_os));
                        }
                        idx += 2;
                        continue;
                    }
                    idx += 1;
                    continue;
                }
                if let Some(rest) = text.strip_prefix("-C")
                    && !rest.is_empty()
                {
                    apply_dash_c(&mut loc.effective_cwd, Path::new(rest));
                    idx += 1;
                    continue;
                }
                if text == "--git-dir" {
                    if let Some(dir_os) = words.get(idx + 1)
                        && idx + 1 != target_index
                        && !dir_os.is_empty()
                    {
                        loc.git_dir =
                            Some(resolve_against(initial_cwd.as_deref(), Path::new(dir_os)));
                        idx += 2;
                        continue;
                    }
                    idx += 1;
                    continue;
                }
                if let Some(val) = text.strip_prefix("--git-dir=") {
                    if !val.is_empty() {
                        loc.git_dir = Some(resolve_against(initial_cwd.as_deref(), Path::new(val)));
                    }
                    idx += 1;
                    continue;
                }
                if text == "--work-tree" {
                    if let Some(dir_os) = words.get(idx + 1)
                        && idx + 1 != target_index
                        && !dir_os.is_empty()
                    {
                        loc.work_tree =
                            Some(resolve_against(initial_cwd.as_deref(), Path::new(dir_os)));
                        idx += 2;
                        continue;
                    }
                    idx += 1;
                    continue;
                }
                if let Some(val) = text.strip_prefix("--work-tree=") {
                    if !val.is_empty() {
                        loc.work_tree =
                            Some(resolve_against(initial_cwd.as_deref(), Path::new(val)));
                    }
                    idx += 1;
                    continue;
                }
                // Check for top-level subcommand (resolving aliases).
                if !text.starts_with('-')
                    && let Some(sub) = find_subcommand_or_alias(current_cmd, text)
                {
                    subline.canonical_path.push(sub.get_name().to_string());
                    current_cmd = sub;
                    at_root = false;
                    idx += 1;
                    continue;
                }
                // Skip other root options that take a separate value (e.g. -c, --max-connections).
                if text.starts_with('-') {
                    if let Some(consumed) =
                        skip_option_value_if_separate(current_cmd, text, words, idx, target_index)
                    {
                        idx += consumed;
                        continue;
                    }
                    idx += 1;
                    continue;
                }
            }
            idx += 1;
            continue;
        }

        // Inside a subcommand: check nested subcommands, options, and positionals.
        if is_cursor {
            idx += 1;
            continue;
        }

        if let Some(text) = text_opt {
            if !text.starts_with('-')
                && let Some(sub) = find_subcommand_or_alias(current_cmd, text)
            {
                subline.canonical_path.push(sub.get_name().to_string());
                current_cmd = sub;
                subline.present_arg_ids.clear();
                subline.option_values.clear();
                subline.positionals_before_cursor.clear();
                subline.all_positionals.clear();
                idx += 1;
                continue;
            }

            if let Some(body) = text.strip_prefix("--") {
                let (flag_name, inline_val) = match body.split_once('=') {
                    Some((name, val)) => (name, Some(val)),
                    None => (body, None),
                };
                if let Some(arg) = find_long_arg(current_cmd, flag_name) {
                    let arg_id = arg.get_id().as_str().to_string();
                    subline.present_arg_ids.insert(arg_id.clone());
                    if let Some(val) = inline_val {
                        subline
                            .option_values
                            .entry(arg_id)
                            .or_default()
                            .push(val.to_string());
                        idx += 1;
                        continue;
                    }
                    if arg_takes_separate_value(arg) {
                        let min_vals = arg
                            .get_num_args()
                            .map(|r| r.min_values())
                            .unwrap_or(1)
                            .max(1);
                        let mut step = 1usize;
                        while step <= min_vals && idx + step < words.len() {
                            if idx + step == target_index {
                                break;
                            }
                            let next = &words[idx + step];
                            if next == "--"
                                || (!arg.is_allow_hyphen_values_set()
                                    && next.to_str().is_some_and(|s| s.starts_with('-')))
                            {
                                break;
                            }
                            subline
                                .option_values
                                .entry(arg_id.clone())
                                .or_default()
                                .push(next.to_string_lossy().into_owned());
                            step += 1;
                        }
                        idx += step;
                        continue;
                    }
                }
                idx += 1;
                continue;
            }

            if let Some(short_cluster) = text.strip_prefix('-')
                && !short_cluster.is_empty()
            {
                let mut consumed_next = false;
                for (offset, ch) in short_cluster.char_indices() {
                    if let Some(arg) = find_short_arg(current_cmd, ch) {
                        let arg_id = arg.get_id().as_str().to_string();
                        subline.present_arg_ids.insert(arg_id.clone());
                        if arg_takes_separate_value(arg) {
                            let rest = &text[1 + offset + ch.len_utf8()..];
                            if !rest.is_empty() {
                                let val = rest.strip_prefix('=').unwrap_or(rest);
                                subline
                                    .option_values
                                    .entry(arg_id)
                                    .or_default()
                                    .push(val.to_string());
                            } else if idx + 1 < words.len() && idx + 1 != target_index {
                                let next = &words[idx + 1];
                                if next != "--"
                                    && (arg.is_allow_hyphen_values_set()
                                        || !next.to_str().is_some_and(|s| s.starts_with('-')))
                                {
                                    subline
                                        .option_values
                                        .entry(arg_id)
                                        .or_default()
                                        .push(next.to_string_lossy().into_owned());
                                    consumed_next = true;
                                }
                            }
                            break;
                        }
                    } else {
                        break;
                    }
                }
                idx += if consumed_next { 2 } else { 1 };
                continue;
            }
        }

        // Positional token on the active subcommand.
        let val = raw.to_string_lossy().into_owned();
        if idx < target_index {
            subline.positionals_before_cursor.push(val.clone());
        }
        subline.all_positionals.push(val);
        idx += 1;
    }

    // Fall back to GIT_DIR / GIT_WORK_TREE env vars when not overridden on CLI.
    if loc.git_dir.is_none()
        && let Some(env_git_dir) = std::env::var_os("GIT_DIR")
        && !env_git_dir.is_empty()
    {
        loc.git_dir = Some(resolve_against(
            initial_cwd.as_deref(),
            Path::new(&env_git_dir),
        ));
    }
    if loc.work_tree.is_none()
        && let Some(env_wt) = std::env::var_os("GIT_WORK_TREE")
        && !env_wt.is_empty()
    {
        loc.work_tree = Some(resolve_against(initial_cwd.as_deref(), Path::new(&env_wt)));
    }

    (loc, subline)
}

fn apply_dash_c(effective_cwd: &mut Option<PathBuf>, dir: &Path) {
    if dir.is_absolute() {
        *effective_cwd = Some(dir.to_path_buf());
    } else if let Some(base) = effective_cwd.as_ref() {
        *effective_cwd = Some(base.join(dir));
    } else {
        *effective_cwd = Some(dir.to_path_buf());
    }
}

fn resolve_against(base: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = base {
        base.join(path)
    } else {
        path.to_path_buf()
    }
}

fn find_subcommand_or_alias<'a>(cmd: &'a clap::Command, token: &str) -> Option<&'a clap::Command> {
    cmd.get_subcommands()
        .find(|sub| sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token))
}

fn find_long_arg<'a>(cmd: &'a clap::Command, flag_name: &str) -> Option<&'a clap::Arg> {
    cmd.get_arguments().find(|arg| {
        arg.get_long() == Some(flag_name)
            || arg
                .get_long_and_visible_aliases()
                .is_some_and(|vals| vals.contains(&flag_name))
            || arg
                .get_aliases()
                .is_some_and(|vals| vals.contains(&flag_name))
    })
}

fn find_short_arg(cmd: &clap::Command, short_flag: char) -> Option<&clap::Arg> {
    cmd.get_arguments().find(|arg| {
        arg.get_short() == Some(short_flag)
            || arg
                .get_short_and_visible_aliases()
                .is_some_and(|vals| vals.contains(&short_flag))
            || arg
                .get_all_short_aliases()
                .is_some_and(|vals| vals.contains(&short_flag))
    })
}

fn arg_takes_separate_value(arg: &clap::Arg) -> bool {
    arg.get_action().takes_values() && !arg.is_require_equals_set()
}

fn skip_option_value_if_separate(
    cmd: &clap::Command,
    text: &str,
    words: &[OsString],
    idx: usize,
    target_index: usize,
) -> Option<usize> {
    if let Some(long_body) = text.strip_prefix("--") {
        if long_body.contains('=') {
            return Some(1);
        }
        let arg = find_long_arg(cmd, long_body)?;
        if arg_takes_separate_value(arg) && idx + 1 < words.len() && idx + 1 != target_index {
            // Special case: `--progress` may be followed directly by a subcommand token.
            if long_body == "progress"
                && words[idx + 1]
                    .to_str()
                    .is_some_and(|s| !matches!(s, "json" | "text" | "none" | "auto"))
            {
                return Some(1);
            }
            return Some(2);
        }
        return Some(1);
    }
    if text.starts_with('-') && text.len() == 2 {
        let ch = text.chars().nth(1)?;
        let arg = find_short_arg(cmd, ch)?;
        if arg_takes_separate_value(arg) && idx + 1 < words.len() && idx + 1 != target_index {
            return Some(2);
        }
        return Some(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_sql_like_escapes_all_wildcards() {
        assert_eq!(escape_sql_like("plain"), "plain");
        assert_eq!(escape_sql_like("100%done"), r"100\%done");
        assert_eq!(escape_sql_like("a_b_c"), r"a\_b\_c");
        assert_eq!(escape_sql_like(r"slash\path"), r"slash\\path");
        assert_eq!(escape_sql_like(r"a%_b\c"), r"a\%\_b\\c");
    }

    #[test]
    fn sanitize_help_strips_controls_and_bounds_length() {
        assert_eq!(
            sanitize_help("  hello\nworld\t!  ").as_deref(),
            Some("hello world !")
        );
        assert_eq!(sanitize_help("\n\r\t   "), None);
        let long = "a".repeat(200);
        let sanitized = sanitize_help(&long).expect("non-empty");
        assert_eq!(sanitized.chars().count(), MAX_HELP_LEN);
    }

    #[test]
    fn finalize_candidates_filters_before_truncation_and_orders_deterministically() {
        let make_raw = || {
            let mut raw = Vec::new();
            for i in 0..1_200 {
                raw.push(CompletionCandidate::new(format!("a-{i:04}")));
            }
            raw.push(CompletionCandidate::new("zzz-match"));
            raw.push(CompletionCandidate::new("zzz-match")); // duplicate
            raw
        };

        // Unfiltered returns first 500 lexicographically.
        let all = finalize_candidates(make_raw(), "", false);
        assert_eq!(all.len(), MAX_CANDIDATES);
        assert_eq!(all[0].get_value(), "a-0000");
        assert_eq!(all[499].get_value(), "a-0499");

        // Matching prefix beyond first 500 unfiltered rows is still found!
        let zzz = finalize_candidates(make_raw(), "zzz", false);
        assert_eq!(zzz.len(), 1);
        assert_eq!(zzz[0].get_value(), "zzz-match");
    }

    #[test]
    fn parse_completion_argv_extracts_location_flags_and_subcommand_aliases() {
        let root = crate::cli::build_cli_command();
        let words: Vec<OsString> = [
            "libra",
            "-C",
            "/tmp/base",
            "-C",
            "nested",
            "--bare",
            "br",
            "-r",
            "-d",
            "orig",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let (loc, sub) = parse_completion_argv(&root, &words, 9, Some(PathBuf::from("/start")));
        assert_eq!(
            loc.effective_cwd.as_deref(),
            Some(Path::new("/tmp/base/nested"))
        );
        assert!(loc.bare);
        assert_eq!(sub.canonical_path, vec!["branch".to_string()]);
        assert!(sub.has_arg("remotes"));
        assert!(sub.has_arg("delete_safe"));
    }
}
