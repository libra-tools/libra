//! Cross-process cache for relocatable CLI fixtures. Callers always own their
//! working copy, including the paired `.libra/vault.db` and `.libra-test-home`
//! (which contains the unseal key) for vault-backed fixtures, or the validated
//! single/multi-repo backend databases (with `.libra/vault.db` absent) for
//! `--vault false` fixtures. A builder must finish all writes and close its
//! database handles before returning. It must not depend on the clone path,
//! a fresh identity or a fresh filesystem timestamp.

use std::{
    env,
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
    thread,
    time::{Duration, Instant, SystemTime},
};

use blake3::{Hash, Hasher};
use libra::storage::backend::StorageBackendKind;
use serde::{Deserialize, Serialize};
use tempfile::{Builder, TempDir};

const FORMAT: &[u8] = b"libra-cli-fixture-v1";
const READY: &str = ".ready";
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const LOCK_WAIT: Duration = Duration::from_secs(30);
const SHARED_HELPER: &[u8] = include_bytes!("mod.rs");
const CACHE_SOURCE: &[u8] = include_bytes!("fixture_cache.rs");

static CACHE: LazyLock<io::Result<(Cache, Hash)>> = LazyLock::new(|| {
    let root = match env::var_os("LIBRA_TEST_FIXTURE_CACHE_DIR") {
        Some(root) => PathBuf::from(root),
        None => local_root()?,
    };
    let cache = Cache::open(root)?;
    cache.sweep();
    let binary = binary_digest(Path::new(env!("CARGO_BIN_EXE_libra")))?;
    Ok((cache, binary))
});

#[derive(Clone, Copy)]
pub(super) struct FixtureStorage {
    pub(super) backend: StorageBackendKind,
    pub(super) repo: &'static str,
    pub(super) home: &'static str,
}

impl From<StorageBackendKind> for FixtureStorage {
    fn from(backend: StorageBackendKind) -> Self {
        Self {
            backend,
            repo: "",
            home: ".libra-test-home",
        }
    }
}

pub(super) fn standard_fixture(name: &str, source: &[u8], build: impl Fn() -> TempDir) -> TempDir {
    fixture(
        name,
        &[source],
        StorageBackendKind::compiled_default(),
        build,
    )
}

/// Shared cached single-commit CLI repo (`create_committed_repo_via_cli`).
/// Do not call inside another `fixture_cache` builder closure to avoid taking
/// a nested stripe lock during cache publication.
pub(super) fn committed_repo() -> TempDir {
    fixture(
        "shared-committed-repo",
        &[],
        StorageBackendKind::compiled_default(),
        crate::command::create_committed_repo_via_cli,
    )
}

/// Shared cached empty initialized CLI repo with configured test identity.
/// Do not call inside another `fixture_cache` builder closure to avoid taking
/// a nested stripe lock during cache publication.
pub(super) fn initialized_repo() -> TempDir {
    fixture(
        "shared-initialized-repo",
        &[],
        StorageBackendKind::compiled_default(),
        || {
            let repo = tempfile::tempdir().expect("failed to create repository root");
            crate::command::init_repo_via_cli(repo.path());
            crate::command::configure_identity_via_cli(repo.path());
            repo
        },
    )
}

fn is_true(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str).is_some_and(|value| {
        ["1", "true", "yes", "on"]
            .iter()
            .any(|truth| value.trim().eq_ignore_ascii_case(truth))
    })
}

fn trace(event: &str, fixture: &str, error: Option<&io::Error>) {
    if is_true(env::var_os("LIBRA_TEST_FIXTURE_CACHE_TRACE").as_deref()) {
        match error {
            Some(error) => eprintln!("fixture cache {event}: {fixture}: {error}"),
            None => eprintln!("fixture cache {event}: {fixture}"),
        }
    }
}

#[derive(Clone, Copy)]
struct LayoutSpec {
    storage: FixtureStorage,
    extra_repos: &'static [&'static str],
    require_vault: bool,
}

impl LayoutSpec {
    fn new(
        storage: impl Into<FixtureStorage>,
        extra_repos: &'static [&'static str],
        require_vault: bool,
    ) -> Self {
        Self {
            storage: storage.into(),
            extra_repos,
            require_vault,
        }
    }

    fn repo_paths(self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.storage.repo).chain(self.extra_repos.iter().copied())
    }
}

/// `sources` contains compile-time bytes of the builder family and every
/// fixture input it reads. A derived builder can call its parent's fresh
/// builder to avoid taking a second cache lock during publication.
pub(super) fn fixture(
    name: &str,
    sources: &[&[u8]],
    storage: impl Into<FixtureStorage>,
    build: impl Fn() -> TempDir,
) -> TempDir {
    fixture_with_spec(name, sources, LayoutSpec::new(storage, &[], true), build)
}

/// Cache a relocatable CLI fixture whose repository was initialized with
/// `--vault false` (no `.libra/vault.db` or vault unseal keys).
/// `validate_layout_spec` still checks the storage backend and rejects
/// any tree that unexpectedly contains `vault.db`.
pub(super) fn fixture_without_vault(
    name: &str,
    sources: &[&[u8]],
    storage: impl Into<FixtureStorage>,
    build: impl Fn() -> TempDir,
) -> TempDir {
    fixture_without_vault_repos(name, sources, storage, &[], build)
}

/// Cache a relocatable multi-repository CLI fixture initialized with
/// `--vault false`. Every repository subpath in `storage.repo` and
/// `extra_repos` is framed into the cache key and validated for storage
/// backend files and absence of `.libra/vault.db`.
pub(super) fn fixture_without_vault_repos(
    name: &str,
    sources: &[&[u8]],
    storage: impl Into<FixtureStorage>,
    extra_repos: &'static [&'static str],
    build: impl Fn() -> TempDir,
) -> TempDir {
    fixture_with_spec(
        name,
        sources,
        LayoutSpec::new(storage, extra_repos, false),
        build,
    )
}

fn fixture_with_spec(
    name: &str,
    sources: &[&[u8]],
    spec: LayoutSpec,
    build: impl Fn() -> TempDir,
) -> TempDir {
    if is_true(env::var_os("LIBRA_TEST_DISABLE_FIXTURE_CACHE").as_deref()) {
        return build();
    }
    let result = match &*CACHE {
        Ok((cache, binary)) => {
            let key = fixture_key_spec(name, sources, spec, *binary);
            cache.materialize_spec(name, &key, spec, &build)
        }
        Err(error) => {
            trace("fallback", name, Some(error));
            return build();
        }
    };
    result.unwrap_or_else(|error| {
        trace("fallback", name, Some(&error));
        build()
    })
}

fn frame(hash: &mut Hasher, data: &[u8]) {
    hash.update(&(data.len() as u64).to_le_bytes());
    hash.update(data);
}

#[cfg_attr(not(test), allow(dead_code))]
fn fixture_key(
    name: &str,
    sources: &[&[u8]],
    storage: impl Into<FixtureStorage>,
    binary: Hash,
) -> Hash {
    fixture_key_spec(name, sources, LayoutSpec::new(storage, &[], true), binary)
}

#[cfg_attr(not(test), allow(dead_code))]
fn fixture_key_with_vault(
    name: &str,
    sources: &[&[u8]],
    storage: impl Into<FixtureStorage>,
    require_vault: bool,
    binary: Hash,
) -> Hash {
    fixture_key_spec(
        name,
        sources,
        LayoutSpec::new(storage, &[], require_vault),
        binary,
    )
}

fn fixture_key_spec(name: &str, sources: &[&[u8]], spec: LayoutSpec, binary: Hash) -> Hash {
    let storage = spec.storage;
    let extra_count = (spec.extra_repos.len() as u64).to_le_bytes();
    let mut hash = Hasher::new();
    for part in [
        FORMAT,
        name.as_bytes(),
        storage.backend.as_str().as_bytes(),
        storage.repo.as_bytes(),
        storage.home.as_bytes(),
        &[u8::from(spec.require_vault)],
        &extra_count,
    ] {
        frame(&mut hash, part);
    }
    for extra_repo in spec.extra_repos {
        frame(&mut hash, extra_repo.as_bytes());
    }
    for part in [
        binary.as_bytes().as_slice(),
        &[
            u8::from(cfg!(feature = "storage-sqlite")),
            u8::from(cfg!(feature = "storage-redb")),
        ],
        SHARED_HELPER,
        CACHE_SOURCE,
    ] {
        frame(&mut hash, part);
    }
    for source in sources {
        frame(&mut hash, source);
    }
    hash.finalize()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn local_root() -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no arguments and returns the process effective uid.
        let uid = unsafe { libc::geteuid() };
        let parent = dirs::cache_dir()
            .filter(|path| path.is_dir())
            .map_or_else(|| env::temp_dir().canonicalize(), Ok)?;
        Ok(parent.join(format!("libra-cli-fixtures-{uid}")))
    }
    #[cfg(windows)]
    {
        dirs::cache_dir()
            .map(|parent| parent.join("libra-cli-fixtures"))
            .ok_or_else(|| invalid("no Windows user cache directory"))
    }
    #[cfg(not(any(unix, windows)))]
    Err(invalid("fixture caching requires Unix or Windows"))
}

struct Cache {
    root: PathBuf,
    #[cfg(windows)]
    _ancestry: Vec<File>,
}

impl Cache {
    fn open(root: PathBuf) -> io::Result<Self> {
        if !root.is_absolute()
            || root.file_name().is_none()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(invalid("fixture cache needs an absolute directory path"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};

            // SAFETY: geteuid has no arguments and returns the process effective uid.
            let uid = unsafe { libc::geteuid() };
            for path in root
                .ancestors()
                .skip(1)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                let info = fs::symlink_metadata(path)?;
                let sticky_root = info.uid() == 0 && info.mode() & 0o1000 != 0;
                if !info.is_dir()
                    || (info.uid() != uid && info.uid() != 0)
                    || (info.mode() & 0o022 != 0 && !sticky_root)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("untrusted fixture cache ancestor {}", path.display()),
                    ));
                }
            }
            match fs::DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
            let info = fs::symlink_metadata(&root)?;
            if !info.is_dir() || info.uid() != uid || info.mode() & 0o7777 != 0o700 {
                return Err(invalid(
                    "fixture cache must be owned by the user with mode 0700",
                ));
            }
            Ok(Self { root })
        }
        #[cfg(windows)]
        {
            use libra_core::utils::windows_fs;

            sharing_retry(|| {
                let parent = root
                    .parent()
                    .ok_or_else(|| invalid("cache root has no parent"))?;
                let mut ancestry = windows_fs::pin_tree(parent)?;
                let directory = ancestry
                    .last()
                    .ok_or_else(|| invalid("cache parent is missing"))?;
                if !windows_fs::directory_entries_private(directory)? {
                    return Err(invalid("untrusted fixture cache parent"));
                }
                match windows_fs::create_private_directory(&root) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
                ancestry.push(windows_fs::open_private_directory(&root)?);
                Ok(Self {
                    root: root.clone(),
                    _ancestry: ancestry,
                })
            })
        }
        #[cfg(not(any(unix, windows)))]
        Err(invalid("fixture caching requires Unix or Windows"))
    }

    fn lock_file(&self, name: &str) -> io::Result<File> {
        let path = self.root.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = sharing_retry(|| options.open(&path))?;
        check_file(&file.metadata()?)?;
        Ok(file)
    }

    // Fixed stripes bound lock-file growth. Files stay put for the entire root
    // lifetime, including while corrupt/expired templates are replaced.
    fn entry_lock(&self, key: &str) -> io::Result<File> {
        self.lock_file(&format!("lock-{}", &key[..2]))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn materialize(
        &self,
        name: &str,
        key: &Hash,
        storage: impl Into<FixtureStorage>,
        build: impl FnOnce() -> TempDir,
    ) -> io::Result<TempDir> {
        self.materialize_spec(name, key, LayoutSpec::new(storage, &[], true), build)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn materialize_with_vault(
        &self,
        name: &str,
        key: &Hash,
        storage: impl Into<FixtureStorage>,
        require_vault: bool,
        build: impl FnOnce() -> TempDir,
    ) -> io::Result<TempDir> {
        self.materialize_spec(
            name,
            key,
            LayoutSpec::new(storage, &[], require_vault),
            build,
        )
    }

    fn materialize_spec(
        &self,
        name: &str,
        key: &Hash,
        spec: LayoutSpec,
        build: impl FnOnce() -> TempDir,
    ) -> io::Result<TempDir> {
        let key = key.to_hex();
        let entry = self.root.join(key.as_str());
        if fs::symlink_metadata(&entry).is_ok() {
            let lock = self.entry_lock(&key)?;
            acquire(&lock, true)?;
            if let Ok(repo) = clone_entry(&entry, &key, spec) {
                trace("hit", name, None);
                return Ok(repo);
            }
        }

        let lock = self.entry_lock(&key)?;
        acquire(&lock, false)?;
        match clone_entry(&entry, &key, spec) {
            Ok(repo) => {
                trace("hit", name, None);
                return Ok(repo);
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && matches!(fs::symlink_metadata(&entry), Err(error) if error.kind() == io::ErrorKind::NotFound) =>
                {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::InvalidData
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                trace("repair", name, Some(&error));
                remove_entry(&entry)?;
            }
            Err(error) => return Err(error),
        }

        let stage_prefix = format!("stage-{key}-");
        for item in fs::read_dir(&self.root)?.flatten() {
            if item
                .file_name()
                .as_encoded_bytes()
                .starts_with(stage_prefix.as_bytes())
            {
                remove_entry(&item.path())?;
            }
        }
        let repo = build();
        match self.publish(&entry, &key, &stage_prefix, spec, repo.path()) {
            Ok(()) => trace("built", name, None),
            Err(error) => trace("unpublished", name, Some(&error)),
        }
        Ok(repo)
    }

    fn publish(
        &self,
        entry: &Path,
        key: &str,
        stage_prefix: &str,
        spec: LayoutSpec,
        repo: &Path,
    ) -> io::Result<()> {
        let stage = Builder::new().prefix(stage_prefix).tempdir_in(&self.root)?;
        let tree = stage.path().join("repo");
        fs::create_dir(&tree)?;
        let digest = copy_tree(repo, &tree, true)?;
        validate_layout_spec(&tree, spec)?;
        let ready = Manifest {
            key: key.to_owned(),
            tree: digest.to_hex().to_string(),
        };
        let mut file = File::create(stage.path().join(READY))?;
        serde_json::to_writer(&mut file, &ready)?;
        file.sync_all()?;
        drop(file);
        sync_directory(stage.path())?;
        sharing_retry(|| fs::rename(stage.path(), entry))?;
        sync_directory(&self.root)
    }

    fn sweep(&self) {
        let Ok(lock) = self.lock_file("sweep-lock") else {
            return;
        };
        if lock.try_lock().is_err() {
            return;
        }
        let stamp = self.root.join("sweep-stamp");
        if let Ok(info) = fs::symlink_metadata(&stamp)
            && (!info.is_file() || !older_than(&info, SWEEP_INTERVAL))
        {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let key = name
                .strip_prefix("stage-")
                .and_then(|rest| rest.split_once('-').map(|(key, _)| key))
                .unwrap_or(name);
            if !is_digest(key) {
                continue;
            }
            let Ok(entry_lock) = self.entry_lock(key) else {
                continue;
            };
            if entry_lock.try_lock().is_ok()
                && let Ok(info) = fs::symlink_metadata(entry.path())
                && older_than(&info, RETENTION)
            {
                let _ = remove_entry(&entry.path());
            }
        }
        if let Ok(file) = tempfile::NamedTempFile::new_in(&self.root) {
            let _ = file.persist(stamp);
        }
    }
}

fn binary_digest(path: &Path) -> io::Result<Hash> {
    let mut hash = Hasher::new();
    hash.update_reader(sharing_retry(|| File::open(path))?)?;
    Ok(hash.finalize())
}

fn older_than(info: &Metadata, age: Duration) -> bool {
    info.modified()
        .ok()
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .is_some_and(|elapsed| elapsed > age)
}

fn is_digest(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn acquire(file: &File, shared: bool) -> io::Result<()> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match result {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "fixture cache lock is busy",
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn sharing_retry<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    for delay in [5, 10, 20, 40, 80] {
        match operation() {
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    operation()
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    key: String,
    tree: String,
}

fn read_small(path: &Path) -> io::Result<Vec<u8>> {
    check_file(&fs::symlink_metadata(path)?)?;
    let mut bytes = Vec::new();
    sharing_retry(|| File::open(path))?
        .take(1025)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 {
        return Err(invalid("fixture cache metadata is too large"));
    }
    Ok(bytes)
}

fn private_tempdir() -> io::Result<TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    }
    #[cfg(not(unix))]
    tempfile::tempdir()
}

fn clone_entry(entry: &Path, key: &str, spec: LayoutSpec) -> io::Result<TempDir> {
    check_directory(&fs::symlink_metadata(entry)?)?;
    let manifest: Manifest = serde_json::from_slice(&read_small(&entry.join(READY))?)?;
    if manifest.key != key {
        return Err(invalid("fixture cache key does not match manifest"));
    }
    let copy = private_tempdir()?;
    let tree = copy_tree(&entry.join("repo"), copy.path(), false)?;
    if tree.to_hex().as_str() != manifest.tree {
        return Err(invalid("fixture cache contents do not match manifest"));
    }
    validate_layout_spec(copy.path(), spec)?;
    Ok(copy)
}

fn remove_entry(path: &Path) -> io::Result<()> {
    let info = fs::symlink_metadata(path)?;
    if info.is_dir() && !is_link(&info) {
        sharing_retry(|| fs::remove_dir_all(path))
    } else if link_is_directory(&info) {
        sharing_retry(|| fs::remove_dir(path))
    } else {
        sharing_retry(|| fs::remove_file(path))
    }
}

#[cfg(windows)]
fn link_is_directory(info: &Metadata) -> bool {
    use std::os::windows::fs::{FileTypeExt, MetadataExt};

    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

    info.file_type().is_symlink_dir() || info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}

#[cfg(not(windows))]
fn link_is_directory(_: &Metadata) -> bool {
    false
}

fn is_link(info: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    info.is_symlink()
}

fn check_directory(info: &Metadata) -> io::Result<()> {
    if info.is_dir() && !is_link(info) {
        Ok(())
    } else {
        Err(invalid("fixture path is not a plain directory"))
    }
}

fn check_file(info: &Metadata) -> io::Result<()> {
    if !info.is_file() || is_link(info) {
        return Err(invalid("fixture path is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if info.nlink() != 1 || info.mode() & 0o7000 != 0 {
            return Err(invalid("fixture file has hard links or special mode bits"));
        }
    }
    Ok(())
}

fn copy_tree(source: &Path, target: &Path, durable: bool) -> io::Result<Hash> {
    let mut hash = Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    copy_directory(source, target, durable, &mut hash, &mut buffer)?;
    Ok(hash.finalize())
}

fn copy_directory(
    source: &Path,
    target: &Path,
    durable: bool,
    hash: &mut Hasher,
    buffer: &mut [u8],
) -> io::Result<()> {
    check_directory(&fs::symlink_metadata(source)?)?;
    let mut children = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
    children.sort_unstable_by_key(fs::DirEntry::file_name);
    hash.update(&(children.len() as u64).to_le_bytes());
    for child in children {
        let name = child.file_name();
        let source = child.path();
        let target = target.join(&name);
        let info = fs::symlink_metadata(&source)?;
        frame(hash, name.as_encoded_bytes());
        if info.is_dir() && !is_link(&info) {
            hash.update(b"d");
            hash_permissions(hash, &info);
            fs::create_dir(&target)?;
            copy_directory(&source, &target, durable, hash, buffer)?;
            fs::set_permissions(&target, info.permissions())?;
        } else {
            check_file(&info)?;
            if name.as_encoded_bytes().ends_with(b"-wal")
                || name.as_encoded_bytes().ends_with(b"-shm")
                || name.as_encoded_bytes().ends_with(b"-journal")
            {
                return Err(invalid("fixture contains a SQLite journal or WAL sidecar"));
            }
            hash.update(b"f");
            hash.update(&info.len().to_le_bytes());
            hash_permissions(hash, &info);
            let mut input = sharing_retry(|| File::open(&source))?;
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)?;
            let mut size = 0;
            loop {
                let read = input.read(buffer)?;
                if read == 0 {
                    break;
                }
                let chunk = &buffer[..read];
                output.write_all(chunk)?;
                hash.update(chunk);
                size += read as u64;
            }
            if size != info.len() {
                return Err(invalid("fixture file changed while copying"));
            }
            output.set_permissions(info.permissions())?;
            if durable {
                output.sync_all()?;
            }
        }
    }
    if durable {
        sync_directory(target)?;
    }
    Ok(())
}

fn hash_permissions(hash: &mut Hasher, info: &Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        hash.update(&(info.permissions().mode() & 0o7777).to_le_bytes());
    }
    #[cfg(not(unix))]
    hash.update(&[u8::from(info.permissions().readonly())]);
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn validate_layout(root: &Path, storage: impl Into<FixtureStorage>) -> io::Result<()> {
    validate_layout_spec(root, LayoutSpec::new(storage, &[], true))
}

#[cfg_attr(not(test), allow(dead_code))]
fn validate_layout_with_vault(
    root: &Path,
    storage: impl Into<FixtureStorage>,
    require_vault: bool,
) -> io::Result<()> {
    validate_layout_spec(root, LayoutSpec::new(storage, &[], require_vault))
}

fn validate_layout_spec(root: &Path, spec: LayoutSpec) -> io::Result<()> {
    use libra::storage::runtime;

    let layout = spec.storage;
    if std::iter::once(layout.home)
        .chain(spec.repo_paths())
        .any(|path| {
            Path::new(path)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        })
    {
        return Err(invalid(
            "fixture storage paths must be relative to the copied tree",
        ));
    }
    let backend = layout.backend;
    if spec.require_vault {
        let keys = root.join(layout.home).join(".libra/vault-keys");
        check_directory(&fs::symlink_metadata(&keys)?)?;
        let mut keys = fs::read_dir(keys)?;
        check_file(
            &keys
                .next()
                .ok_or_else(|| invalid("fixture is missing its vault unseal key"))??
                .metadata()?,
        )?;
    }
    for repo_subpath in spec.repo_paths() {
        let storage = root.join(repo_subpath).join(".libra");
        if spec.require_vault {
            check_file(&fs::symlink_metadata(storage.join("vault.db"))?)?;
        } else if fs::symlink_metadata(storage.join("vault.db")).is_ok() {
            return Err(invalid(
                "vaultless fixture unexpectedly contains .libra/vault.db",
            ));
        }
        if runtime::detect_repo_backend(&storage).map_err(io::Error::other)? != backend {
            return Err(invalid(
                "fixture storage backend does not match its cache key",
            ));
        }
        match backend {
            StorageBackendKind::Sqlite => {
                check_file(&fs::symlink_metadata(storage.join("libra.db"))?)?;
            }
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    let git =
                        runtime::resolve_repo_git_redb_path(&storage).map_err(io::Error::other)?;
                    let capture = runtime::resolve_repo_capture_redb_path(&storage)
                        .map_err(io::Error::other)?;
                    check_file(&fs::symlink_metadata(git)?)?;
                    check_file(&fs::symlink_metadata(capture)?)?;
                }
                #[cfg(not(feature = "storage-redb"))]
                return Err(invalid(
                    "Redb fixture cache requires the storage-redb feature",
                ));
            }
        }
    }
    Ok(())
}

#[path = "fixture_cache_tests.rs"]
mod tests;
