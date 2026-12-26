//! Case-fold path utilities (lore.md §1.14) — the substrate for file
//! case-change handling on case-insensitive filesystems.
//!
//! FOLD SEMANTICS: `fold_path_key` lowercases per `char::to_lowercase` — a
//! documented APPROXIMATION of the real NTFS `$UpCase` / APFS
//! `caseFolding.txt` tables (e.g. final sigma `ς`≡`σ` folds on APFS but not
//! here; one-to-many mappings differ). Misses fail OPEN (a real collision
//! can slip past the `error` guard on exotic paths) — never CLOSED (two
//! genuinely distinct paths are never conflated beyond real lowercase
//! equality). Unicode normalization (NFC/NFD — APFS and HFS+ are both
//! normalization-insensitive) is out of scope for v1, documented.
//!
//! POLICY: `core.casehandling` = `error` (default, conservative per the lore
//! row) | `warn` | `allow`; an unrecognized value is a HARD error (a typo
//! must not silently weaken the default). Consulted only when the effective
//! filesystem view is case-insensitive.
//!
//! DETECTION: explicit `core.ignorecase` (git-bool, invalid = hard error) >
//! runtime probe > false. The probe stats a case-swapped spelling of the
//! repo's `.libra` entry and confirms identity via device+inode on Unix
//! (canonicalize-equality is NOT trustworthy for this on macOS: it returns
//! the queried casing, not the on-disk one).

use std::{collections::HashMap, path::Path};

use anyhow::{Result, anyhow};
use sea_orm::{EntityTrait, QueryOrder};

use crate::{internal::config::ConfigKv, utils::util};

/// The case-handling policy (lore.md 1.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseHandling {
    /// Refuse implicit case events with a path-level error (conservative
    /// default per the lore row).
    #[default]
    Error,
    /// Proceed with Git-parity behavior plus a per-path warning.
    Warn,
    /// Proceed silently.
    Allow,
}

impl CaseHandling {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(CaseHandling::Error),
            "warn" => Ok(CaseHandling::Warn),
            "allow" => Ok(CaseHandling::Allow),
            other => Err(anyhow!(
                "unsupported core.casehandling '{other}' (expected 'error', 'warn', or 'allow')"
            )),
        }
    }
}

/// Resolve `core.casehandling` (default [`CaseHandling::Error`]; unknown
/// value = hard error).
pub async fn case_handling_from_config() -> Result<CaseHandling> {
    let entry = ConfigKv::get_var_case_insensitive("core.", "casehandling")
        .await
        .map_err(|error| anyhow!("failed to read core.casehandling: {error}"))?;
    match entry {
        None => Ok(CaseHandling::Error),
        Some(entry) if entry.value.trim().is_empty() => Ok(CaseHandling::Error),
        Some(entry) => CaseHandling::parse(&entry.value),
    }
}

/// Locale-independent fold key for a repo-relative path (see module docs for
/// the approximation caveats).
pub fn fold_path_key(path: &str) -> String {
    path.chars().flat_map(char::to_lowercase).collect()
}

/// Windows NTFS ordinal case key (`OBJ_CASE_INSENSITIVE` / `$UpCase`).
///
/// This works on UTF-16 code units directly so non-UTF-8 Windows paths and
/// non-ASCII characters such as `É` fold exactly like NTFS path lookups.
#[cfg(windows)]
pub(crate) fn windows_ordinal_case_key(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlUpcaseUnicodeChar(source_character: u16) -> u16;
    }

    value
        .encode_wide()
        .map(|unit| {
            let unit = if unit == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                unit
            };
            // SAFETY: `RtlUpcaseUnicodeChar` is a pure ntdll value transform
            // on a single UTF-16 code unit matching NTFS `$UpCase` semantics.
            unsafe { RtlUpcaseUnicodeChar(unit) }
        })
        .collect()
}

/// Component-aware case-folded prefix check for paths.
///
/// This intentionally compares path components instead of folded path strings,
/// so `FooBar` is not treated as a descendant of `foo`.
pub fn path_starts_with_casefold(path: &Path, parent: &Path) -> bool {
    let mut path_components = path.components();
    for parent_component in parent.components() {
        let Some(path_component) = path_components.next() else {
            return false;
        };
        let path_key = fold_path_key(path_component.as_os_str().to_string_lossy().as_ref());
        let parent_key = fold_path_key(parent_component.as_os_str().to_string_lossy().as_ref());
        if path_key != parent_key {
            return false;
        }
    }
    true
}

/// Whether two paths differ ONLY by case (fold-equal but byte-different).
pub fn is_case_only_pair(a: &str, b: &str) -> bool {
    a != b && fold_path_key(a) == fold_path_key(b)
}

/// Group paths that collide under the fold (groups, not pairs — Foo/foo/FOO
/// all land in one group). Returns only groups with ≥2 members, each group
/// in first-seen order.
pub fn find_case_collision_groups<'a, I>(paths: I) -> Vec<Vec<&'a str>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut by_key: HashMap<String, Vec<&'a str>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for path in paths {
        let key = fold_path_key(path);
        let entry = by_key.entry(key.clone()).or_default();
        if entry.is_empty() {
            order.push(key);
        }
        entry.push(path);
    }
    order
        .into_iter()
        .filter_map(|key| {
            let group = by_key.remove(&key)?;
            (group.len() >= 2).then_some(group)
        })
        .collect()
}

/// Whether two existing paths are the SAME filesystem entry.
///
/// Unix compares `(st_dev, st_ino)` and Windows compares the volume serial and
/// file index of no-follow metadata handles, so distinct symlinks to the same
/// target remain distinct. Other platforms use best-effort canonicalize
/// equality.
pub fn same_file_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        matches!(
            (windows_entry_identity(a), windows_entry_identity(b)),
            (Ok(left), Ok(right)) if left == right
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(ca), Ok(cb)) => ca == cb,
            _ => false,
        }
    }
}

#[cfg(windows)]
fn windows_entry_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::{fs::File, os::windows::io::FromRawHandle, ptr};

    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
    };

    let wide = crate::utils::windows_fs::wide(path.as_os_str())?;
    // Access mask 0 requests metadata only: this must succeed for dangling
    // links and does not require read permission on the link target. Opening
    // with FILE_FLAG_OPEN_REPARSE_POINT matches Unix symlink_metadata
    // (dev, ino) semantics and never follows a junction or symlink.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned one newly owned valid handle.
    let file = unsafe { File::from_raw_handle(handle) };
    crate::utils::windows_fs::identity(&file)
}

/// Whether `candidate` and `tracked` differ only by case and resolve to the
/// same worktree entry. This is the case-only alias path on case-insensitive
/// filesystems; it is not an index twin.
pub fn is_same_file_case_alias(workdir: &Path, candidate: &Path, tracked: &Path) -> bool {
    let candidate_text = candidate.to_string_lossy();
    let tracked_text = tracked.to_string_lossy();
    candidate_text != tracked_text
        && fold_path_key(candidate_text.as_ref()) == fold_path_key(tracked_text.as_ref())
        && same_file_entry(&workdir.join(candidate), &workdir.join(tracked))
}

fn parse_ignore_case_value(value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" | "" => Ok(false),
        other => Err(anyhow!(
            "unsupported core.ignorecase '{other}' (expected a boolean)"
        )),
    }
}

/// The repo's EFFECTIVE case-insensitivity: explicit `core.ignorecase`
/// (git-bool, invalid = hard error) wins; otherwise a per-process runtime
/// probe of the workdir; missing workdir → false (guards no-op).
pub async fn effective_ignore_case() -> Result<bool> {
    let entry = ConfigKv::get_var_case_insensitive("core.", "ignorecase")
        .await
        .map_err(|error| anyhow!("failed to read core.ignorecase: {error}"))?;
    if let Some(entry) = entry {
        return parse_ignore_case_value(&entry.value);
    }
    Ok(probe_workdir_ignore_case())
}

/// Synchronous counterpart for status helpers that are intentionally sync.
///
/// It honors the explicit `core.ignorecase` override first and falls back to an
/// uncached probe of the supplied workdir, so callers do not accidentally reuse
/// the process-wide probe for a different repository.
pub fn effective_ignore_case_for_dir_sync(dir: &Path) -> Result<bool> {
    let value = core_ignorecase_value_sync(dir)?;
    match value {
        Some(value) => parse_ignore_case_value(&value),
        None => Ok(probe_dir_ignore_case(dir)),
    }
}

fn core_ignorecase_value_sync(dir: &Path) -> Result<Option<String>> {
    let storage = util::try_get_storage_path(Some(dir.to_path_buf())).map_err(|error| {
        anyhow!(
            "failed to resolve repository storage for {}: {error}",
            dir.display()
        )
    })?;
    let backend = crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(|error| anyhow!("failed to detect repository backend: {error}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<Option<String>> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| anyhow!("failed to create tokio runtime: {err}"))?;
            runtime.block_on(async {
                match backend {
                    crate::storage::StorageBackendKind::Redb => {
                        let store =
                            crate::storage::runtime::open_repo_config_store_read_only(&storage)
                                .await
                                .map_err(|error| {
                                    anyhow!(
                                        "failed to open repository config store {}: {error}",
                                        storage.display()
                                    )
                                })?;
                        ConfigKv::get_var_case_insensitive_with_store(
                            &*store,
                            "core.",
                            "ignorecase",
                        )
                        .await
                        .map(|entry| entry.map(|entry| entry.value))
                    }
                    crate::storage::StorageBackendKind::Sqlite => {
                        let db_path = storage.join(util::DATABASE);
                        if !db_path.try_exists().map_err(|error| {
                            anyhow!(
                                "failed to inspect repository database {}: {error}",
                                db_path.display()
                            )
                        })? {
                            return Ok(None);
                        }
                        let metadata = std::fs::metadata(&db_path).map_err(|error| {
                            anyhow!(
                                "failed to inspect repository database {}: {error}",
                                db_path.display()
                            )
                        })?;
                        if metadata.len() == 0 {
                            return Ok(None);
                        }

                        let db = crate::internal::db::schema::open_readonly_connection_for_role(
                            &db_path,
                            std::time::Duration::from_secs(30),
                            crate::internal::db::schema::DatabaseRole::Repository,
                        )
                        .await
                        .map_err(|error| {
                            anyhow!(
                                "failed to open repository database {}: {error}",
                                db_path.display()
                            )
                        })?;
                        let value = read_core_ignorecase_from_readonly_connection(&db).await;
                        let close_result = db.close().await.map_err(|error| {
                            anyhow!(
                                "failed to close repository database {}: {error}",
                                db_path.display()
                            )
                        });
                        match (value, close_result) {
                            (Err(error), _) => Err(error),
                            (Ok(_), Err(error)) => Err(error),
                            (Ok(value), Ok(())) => Ok(value),
                        }
                    }
                }
            })
        })();
        let _ = tx.send(result);
    });
    rx.recv()
        .map_err(|_| anyhow!("core.ignorecase sync worker exited unexpectedly"))?
        .map_err(|error| anyhow!("failed to read core.ignorecase: {error}"))
}

async fn read_core_ignorecase_from_readonly_connection(
    db: &sea_orm::DatabaseConnection,
) -> Result<Option<String>> {
    let mut value = None;
    if crate::internal::db::sqlite_schema_contains(db, "table", "config_kv")
        .await
        .map_err(|error| anyhow!("failed to inspect repository config_kv table: {error}"))?
    {
        value = ConfigKv::get_var_case_insensitive_with_conn(db, "core.", "ignorecase")
            .await
            .map(|entry| entry.map(|entry| entry.value))?;
    }

    if value.is_none()
        && crate::internal::db::sqlite_schema_contains(db, "table", "config")
            .await
            .map_err(|error| anyhow!("failed to inspect legacy repository config table: {error}"))?
    {
        let rows = crate::internal::model::config::Entity::find()
            .order_by_desc(crate::internal::model::config::Column::Id)
            .all(db)
            .await
            .map_err(|error| anyhow!("failed to query legacy repository config table: {error}"))?;
        value = rows.into_iter().find_map(|row| {
            (row.name.is_none()
                && row.configuration.eq_ignore_ascii_case("core")
                && row.key.eq_ignore_ascii_case("ignorecase"))
            .then_some(row.value)
        });
    }

    Ok(value)
}

/// Runtime probe (UNCACHED, W0 §C.4.1.1 process-cache rules): does this
/// invocation's worktree filesystem resolve a case-swapped `.libra` spelling
/// to the same entry?
///
/// This used to latch a single process-global `OnceLock<bool>` — in a
/// multi-worktree host process (service, code runtime) that handed worktree
/// A's filesystem verdict to worktree B on a different mount. The probe is
/// two `lstat` calls plus an identity check, far below any caller's own
/// cost, so the sanctioned fix is no cache at all. The workdir comes from
/// the request pin when one is installed (§C.4.2), falling back to the
/// ambient cwd walk.
pub fn probe_workdir_ignore_case() -> bool {
    let workdir = match crate::internal::worktree_scope::WorktreeScope::request_scope() {
        Some(pinned) => pinned.worktree_root.clone(),
        None => match crate::utils::util::try_working_dir() {
            Ok(dir) => dir,
            Err(_) => return false,
        },
    };
    probe_dir_ignore_case(&workdir)
}

/// Uncached probe for a specific directory (init-time use): stat the
/// case-swapped `.libra` spelling and confirm identity.
pub fn probe_dir_ignore_case(dir: &Path) -> bool {
    let lower = dir.join(".libra");
    let swapped = dir.join(".LIBRA");
    if std::fs::symlink_metadata(&lower).is_err() {
        return false;
    }
    if std::fs::symlink_metadata(&swapped).is_err() {
        return false;
    }
    // A hit could be a GENUINE `.LIBRA` sibling on a case-sensitive FS —
    // confirm both spellings resolve to the same entry.
    same_file_entry(&lower, &swapped)
}

/// Tree-materialization collision guard (checkout/switch, lore.md 1.14): on
/// a case-insensitive view, refuse (policy `error`) or warn before writing a
/// tree whose paths collide under the fold — a partial write IS the data
/// loss, so the refusal is atomic and lists every colliding GROUP.
pub async fn guard_tree_case_collisions(
    tree_paths: &[String],
) -> Result<(), crate::utils::error::CliError> {
    use crate::utils::error::{CliError, StableErrorCode};
    let ignore_case = effective_ignore_case().await.map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if !ignore_case {
        return Ok(());
    }
    let groups = find_case_collision_groups(tree_paths.iter().map(String::as_str));
    if groups.is_empty() {
        return Ok(());
    }
    let policy = case_handling_from_config().await.map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoStateInvalid)
    })?;
    let listing = groups
        .iter()
        .map(|group| group.join(" / "))
        .collect::<Vec<_>>()
        .join("; ");
    match policy {
        CaseHandling::Error => Err(CliError::failure(format!(
            "target tree contains paths that collide on this case-insensitive filesystem: \
             {listing}"
        ))
        .with_stable_code(StableErrorCode::ConflictCaseCollision)
        .with_hint("set core.casehandling=warn to proceed (later-written paths win, like git)")),
        CaseHandling::Warn => {
            for group in &groups {
                crate::utils::error::emit_warning(format!(
                    "case-fold collision in the target tree: {} (later-written paths win)",
                    group.join(" / ")
                ));
            }
            Ok(())
        }
        CaseHandling::Allow => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use serial_test::serial;

    use super::*;

    #[test]
    fn fold_and_pair_semantics() {
        assert!(is_case_only_pair("Foo.txt", "foo.txt"));
        assert!(is_case_only_pair("src/Über.rs", "src/über.rs"));
        assert!(
            !is_case_only_pair("foo.txt", "foo.txt"),
            "byte-equal is not a pair"
        );
        assert!(!is_case_only_pair("foo.txt", "bar.txt"));
    }

    #[test]
    fn casefold_prefix_check_is_component_aware() {
        assert!(path_starts_with_casefold(
            Path::new("Slides/Deck.md"),
            Path::new("slides")
        ));
        assert!(path_starts_with_casefold(
            Path::new("Slides"),
            Path::new("slides")
        ));
        assert!(!path_starts_with_casefold(
            Path::new("SlidesExtra/Deck.md"),
            Path::new("slides")
        ));
    }

    #[test]
    fn collision_groups_not_pairs() {
        let paths = ["Foo", "foo", "FOO", "bar", "Baz", "baz"];
        let groups = find_case_collision_groups(paths);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], vec!["Foo", "foo", "FOO"]);
        assert_eq!(groups[1], vec!["Baz", "baz"]);
    }

    #[test]
    fn case_handling_parse_matrix() {
        assert_eq!(CaseHandling::parse("error").unwrap(), CaseHandling::Error);
        assert_eq!(CaseHandling::parse("WARN").unwrap(), CaseHandling::Warn);
        assert_eq!(CaseHandling::parse(" allow ").unwrap(), CaseHandling::Allow);
        assert!(
            CaseHandling::parse("bogus").is_err(),
            "typo is a hard error"
        );
    }

    #[test]
    fn probe_is_honest_on_this_fs() {
        // On the (case-sensitive) CI filesystem a temp dir with `.libra`
        // must probe false; creating a REAL `.LIBRA` sibling must still
        // probe false (different entries).
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".libra")).unwrap();
        // (On a genuinely case-insensitive FS this assert flips — the probe
        // is answering the question correctly either way.)
        let insensitive = probe_dir_ignore_case(dir.path());
        if !insensitive {
            std::fs::create_dir(dir.path().join(".LIBRA")).unwrap();
            assert!(
                !probe_dir_ignore_case(dir.path()),
                "a genuine .LIBRA sibling is not case-insensitivity"
            );
        }
    }

    /// W0 §C.4.1.1: the workdir probe answers for THIS invocation's worktree,
    /// not for whichever directory the process touched first. Two request
    /// pins with different probe answers must both get their own — under the
    /// retired `OnceLock<bool>` the second pin received the first pin's
    /// latched verdict.
    #[test]
    #[serial_test::serial(cwd)]
    fn workdir_probe_is_not_latched_across_worktrees() {
        use crate::internal::worktree_scope::WorktreeScope;

        // A repo-shaped dir (probes true on a case-insensitive FS)...
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".libra")).unwrap();
        std::fs::write(repo.path().join(".libra/libra.db"), b"").unwrap();
        // ...and a bare dir with no `.libra` (always probes false).
        let bare = tempfile::tempdir().unwrap();

        let repo_expected = probe_dir_ignore_case(repo.path());
        if !repo_expected {
            eprintln!(
                "skipped (case-sensitive filesystem: both probes answer false, \
                 the latch would be indistinguishable)"
            );
            return;
        }

        // FIRST probe from a non-repo cwd: answers false (and would LATCH
        // false under the retired OnceLock).
        {
            let _cd = crate::utils::test::ChangeDirGuard::new(bare.path());
            assert!(
                !probe_workdir_ignore_case(),
                "no repository around the cwd probes false"
            );
        }
        // SECOND probe, pinned to the repo worktree: must answer the repo's
        // own filesystem (true here), not the first invocation's latched
        // false — the exact staleness the OnceLock produced.
        let _pin = WorktreeScope::pin_request_scope(repo.path().to_path_buf());
        assert!(
            probe_workdir_ignore_case(),
            "a later invocation re-probes its OWN workdir instead of \
             replaying the first invocation's cached verdict"
        );
    }

    #[test]
    fn same_file_case_alias_requires_same_entry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".libra")).unwrap();
        let lower = dir.path().join("slides.txt");
        std::fs::write(&lower, "content").unwrap();

        if probe_dir_ignore_case(dir.path()) {
            assert!(is_same_file_case_alias(
                dir.path(),
                Path::new("Slides.txt"),
                Path::new("slides.txt")
            ));
            return;
        }

        std::fs::write(dir.path().join("Slides.txt"), "other").unwrap();
        assert!(!is_same_file_case_alias(
            dir.path(),
            Path::new("Slides.txt"),
            Path::new("slides.txt")
        ));

        #[cfg(unix)]
        {
            std::fs::remove_file(dir.path().join("Slides.txt")).unwrap();
            std::fs::hard_link(&lower, dir.path().join("Slides.txt")).unwrap();
            assert!(is_same_file_case_alias(
                dir.path(),
                Path::new("Slides.txt"),
                Path::new("slides.txt")
            ));
        }
    }

    #[test]
    fn zero_byte_sqlite_stub_is_not_mutated_and_falls_back_to_probe() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".libra")).unwrap();
        let db_path = repo.path().join(".libra").join("libra.db");
        std::fs::write(&db_path, b"").unwrap();

        let started = std::time::Instant::now();
        let effective = effective_ignore_case_for_dir_sync(repo.path()).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(effective, probe_dir_ignore_case(repo.path()));
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().len(),
            0,
            "zero-byte SQLite stub must not be initialized or migrated"
        );
        assert!(
            !repo.path().join(".libra").join("libra.db-wal").exists(),
            "read-only lookup must not create a WAL sidecar"
        );
        assert!(
            !repo.path().join(".libra").join("libra.db-shm").exists(),
            "read-only lookup must not create an SHM sidecar"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "zero-byte SQLite stub lookup took {elapsed:?}; it must skip SQLite open/migrations"
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn sync_ignore_case_uses_supplied_repo_dir_not_process_cwd() {
        let repo = tempfile::tempdir().unwrap();
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;

        let outside = tempfile::tempdir().unwrap();
        let _outside_guard = crate::utils::test::ChangeDirGuard::new(outside.path());

        for (raw, expected) in [("false", false), ("true", true)] {
            {
                let _repo_guard = crate::utils::test::ChangeDirGuard::new(repo.path());
                ConfigKv::set("core.ignorecase", raw, false).await.unwrap();
            }
            assert_eq!(
                effective_ignore_case_for_dir_sync(repo.path()).unwrap(),
                expected,
                "sync lookup must use the explicit repo dir and honor core.ignorecase={raw}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_file_entry_matches_hard_links_and_case_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Data.txt");
        let hard_link = dir.path().join("hard.txt");
        let case_alias = dir.path().join("data.txt");
        std::fs::write(&original, b"content").unwrap();
        std::fs::hard_link(&original, &hard_link).unwrap();

        assert!(same_file_entry(&original, &original));
        assert!(same_file_entry(&original, &hard_link));
        assert!(
            std::fs::symlink_metadata(&case_alias).is_ok(),
            "test temp directory must be case-insensitive on Windows"
        );
        assert!(same_file_entry(&original, &case_alias));
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_file_entry_keeps_distinct_symlinks_distinct_without_following() {
        use std::os::windows::fs::symlink_file;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let dangling_target = dir.path().join("missing-target.txt");
        let first = dir.path().join("first-link");
        let second = dir.path().join("second-link");
        let dangling_first = dir.path().join("dangling-first");
        let dangling_second = dir.path().join("dangling-second");
        std::fs::write(&target, b"content").unwrap();
        if let Err(error) = symlink_file(&target, &first) {
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314)
            {
                eprintln!("skipping Windows symlink identity test: {error}");
                return;
            }
            panic!("create first symlink: {error}");
        }
        symlink_file(&target, &second).expect("create second symlink");
        symlink_file(&dangling_target, &dangling_first).expect("create first dangling symlink");
        symlink_file(&dangling_target, &dangling_second).expect("create second dangling symlink");

        assert!(same_file_entry(&first, &first));
        assert!(
            !same_file_entry(&first, &second),
            "two directory entries pointing at the same target are not one entry"
        );
        assert!(
            !same_file_entry(&first, &target),
            "a symlink and its target have different file identities"
        );
        assert!(same_file_entry(&dangling_first, &dangling_first));
        assert!(
            !same_file_entry(&dangling_first, &dangling_second),
            "distinct dangling symlinks must remain distinct without canonicalize"
        );
        assert!(
            std::fs::canonicalize(&dangling_first).is_err(),
            "fixture must remain dangling"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_file_entry_keeps_distinct_junctions_distinct_without_following() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target-dir");
        std::fs::create_dir(&target).unwrap();
        let first = dir.path().join("first-junction");
        let second = dir.path().join("second-junction");
        for link in [&first, &second] {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(&target)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "create junction {}", link.display());
        }

        assert!(same_file_entry(&first, &first));
        assert!(
            !same_file_entry(&first, &second),
            "two junctions pointing at one directory are distinct reparse entries"
        );
        assert!(
            !same_file_entry(&first, &target),
            "a junction and its target have different file identities"
        );
        std::fs::remove_dir(&first).unwrap();
        std::fs::remove_dir(&second).unwrap();
        std::fs::remove_dir(&target).unwrap();
    }
}
