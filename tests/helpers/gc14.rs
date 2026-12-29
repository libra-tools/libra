//! Isolated CLI identities for synthetic repositories and empty-directory probes.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, LazyLock, Mutex, Once},
};

use tempfile::TempDir;

pub fn libra_bin() -> &'static Path {
    let bin = Path::new(env!("CARGO_BIN_EXE_libra"));
    assert!(
        bin.is_absolute(),
        "Cargo must supply an absolute Libra executable path"
    );
    bin
}

pub struct Gc14TestEnv {
    root: TempDir,
    pub home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub xdg_cache_home: PathBuf,
    pub global_config_db: PathBuf,
    pub system_config_db: PathBuf,
    pub probe_cwd: PathBuf,
    tmp: PathBuf,
}

fn private_dir(root: &Path, name: &str) -> io::Result<PathBuf> {
    let path = root.join(name);
    #[cfg(unix)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("create {}: {e}", path.display())))?;
    Ok(path)
}

impl Gc14TestEnv {
    pub fn new() -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = std::env::temp_dir().canonicalize()?;
        for ancestor in temp.ancestors() {
            for marker in [".libra", ".git"] {
                if ancestor.join(marker).try_exists()? {
                    return Err(io::Error::other(format!(
                        "choose a temporary directory outside repository {}",
                        ancestor.display()
                    )));
                }
            }
        }
        let root = builder.prefix("gc14-").tempdir_in(temp)?;
        let base = root.path();
        Ok(Self {
            home: private_dir(base, "home")?,
            xdg_config_home: private_dir(base, "config")?,
            xdg_data_home: private_dir(base, "data")?,
            xdg_cache_home: private_dir(base, "cache")?,
            global_config_db: private_dir(base, "global")?.join("config.db"),
            system_config_db: private_dir(base, "system")?.join("config.db"),
            probe_cwd: private_dir(base, "probe")?,
            tmp: private_dir(base, "tmp")?,
            root,
        })
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn apply_isolated_env(&self, cmd: &mut Command) {
        cmd.env_clear();
        #[cfg(windows)]
        for key in [
            "SYSTEMROOT",
            "SYSTEMDRIVE",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "PATH",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        // Keep the controller's storage denylist and coverage destination.
        for key in ["LIBRA_PROTECTED_REPO_STORAGE", "LLVM_PROFILE_FILE"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", &self.xdg_config_home)
            .env("LOCALAPPDATA", &self.xdg_data_home)
            .env("PROGRAMDATA", &self.xdg_data_home)
            .env("XDG_CONFIG_HOME", &self.xdg_config_home)
            .env("XDG_DATA_HOME", &self.xdg_data_home)
            .env("XDG_CACHE_HOME", &self.xdg_cache_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_config_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_config_db)
            .env("TMPDIR", &self.tmp)
            .env("TMP", &self.tmp)
            .env("TEMP", &self.tmp)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1")
            .env("LIBRA_NO_AUTO_MAINTENANCE", "1");
    }

    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(libra_bin());
        self.apply_isolated_env(&mut cmd);
        cmd.current_dir(cwd).args(args);
        cmd
    }

    pub fn probe(&self, args: &[&str]) -> io::Result<Output> {
        if self.probe_cwd.read_dir()?.next().is_some() {
            return Err(io::Error::other(
                "GC-14 probe requires an empty working directory",
            ));
        }
        self.command(&self.probe_cwd, args).output()
    }
}

// Legacy test helpers return Command and need the same vault and configuration
// from init through the last child across scoped worker threads.
static FIXTURES: LazyLock<Mutex<HashMap<PathBuf, Arc<Gc14TestEnv>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static CLEANUP_REGISTERED: Once = Once::new();

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
}

extern "C" fn cleanup_fixtures_on_exit() {
    FIXTURES.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn register_cleanup() {
    CLEANUP_REGISTERED.call_once(|| {
        // SAFETY: the callback has C ABI and only accesses process-lifetime statics.
        assert_eq!(
            unsafe { atexit(cleanup_fixtures_on_exit) },
            0,
            "register GC-14 cleanup"
        );
    });
}

/// Own the registration for a new fixture. Keep the guard or an Arc alive
/// until all commands using this identity have finished.
pub struct Gc14IdentityGuard {
    key: PathBuf,
    env: Arc<Gc14TestEnv>,
}

pub fn scoped_repo_identity(cwd: &Path) -> io::Result<Gc14IdentityGuard> {
    let key = cwd.canonicalize()?;
    let env = register_fresh_repo_identity(&key)?;
    Ok(Gc14IdentityGuard { key, env })
}

impl Gc14IdentityGuard {
    pub fn env(&self) -> &Arc<Gc14TestEnv> {
        &self.env
    }

    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        self.env.command(cwd, args)
    }
}

impl Drop for Gc14IdentityGuard {
    fn drop(&mut self) {
        let mut fixtures = FIXTURES.lock().unwrap_or_else(|e| e.into_inner());
        // A replacement fixture may already own this path.
        if fixtures
            .get(&self.key)
            .is_some_and(|env| Arc::ptr_eq(env, &self.env))
        {
            fixtures.remove(&self.key);
        }
    }
}

fn prune_dead_locked(fixtures: &mut HashMap<PathBuf, Arc<Gc14TestEnv>>) {
    fixtures.retain(|path, _| path.exists());
}

fn read_non_symlink_text(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn resolve_worktree_main_repo(ancestor: &Path, temp_root: &Path) -> Option<PathBuf> {
    let dot_libra = ancestor.join(".libra");
    let dot_meta = fs::symlink_metadata(&dot_libra).ok()?;
    if dot_meta.file_type().is_symlink() {
        return None;
    }
    let common_dir = if dot_meta.file_type().is_dir() {
        let rel = read_non_symlink_text(&dot_libra.join("commondir"))?;
        let trimmed = rel.trim();
        if trimmed.is_empty() {
            return None;
        }
        dot_libra.join(trimmed).canonicalize().ok()?
    } else if dot_meta.file_type().is_file() {
        let text = read_non_symlink_text(&dot_libra)?;
        let raw = text.lines().find_map(|line| {
            let line = line.trim();
            line.strip_prefix("libra_dir:")
                .or_else(|| line.strip_prefix("gitdir:"))
                .map(str::trim)
        })?;
        let target = ancestor.join(raw).canonicalize().ok()?;
        if let Some(rel) = read_non_symlink_text(&target.join("commondir")) {
            let trimmed = rel.trim();
            if !trimmed.is_empty() {
                target.join(trimmed).canonicalize().ok()?
            } else {
                target
            }
        } else {
            target
        }
    } else {
        return None;
    };

    let main_repo = common_dir.parent()?.to_path_buf();
    if temp_root.starts_with(&main_repo) {
        return None;
    }
    Some(main_repo)
}

fn find_registered_env_locked(
    key: &Path,
    fixtures: &mut HashMap<PathBuf, Arc<Gc14TestEnv>>,
) -> Option<Arc<Gc14TestEnv>> {
    if let Some(env) = fixtures.get(key) {
        return Some(Arc::clone(env));
    }
    let temp_root = std::env::temp_dir().canonicalize().ok()?;
    for ancestor in key.ancestors().skip(1) {
        if temp_root.starts_with(ancestor) {
            break;
        }
        if let Some(env) = fixtures.get(ancestor)
            && (ancestor.join(".libra").exists() || ancestor.join(".git").exists())
        {
            return Some(Arc::clone(env));
        }
    }
    for ancestor in key.ancestors() {
        if temp_root.starts_with(ancestor) {
            break;
        }
        if let Some(main_repo) = resolve_worktree_main_repo(ancestor, &temp_root)
            && let Some(env) = fixtures.get(&main_repo).cloned()
        {
            fixtures.insert(ancestor.to_path_buf(), Arc::clone(&env));
            return Some(env);
        }
    }
    None
}

pub fn repo_identity(cwd: &Path) -> io::Result<Arc<Gc14TestEnv>> {
    let key = cwd.canonicalize()?;
    register_cleanup();
    let mut fixtures = FIXTURES
        .lock()
        .map_err(|_| io::Error::other("gc14 fixture registry lock poisoned"))?;
    prune_dead_locked(&mut fixtures);
    if let Some(env) = find_registered_env_locked(&key, &mut fixtures) {
        return Ok(env);
    }
    if std::env::temp_dir().canonicalize()?.starts_with(&key) {
        return Err(io::Error::other(format!(
            "temporary root must be outside {}",
            key.display()
        )));
    }
    let env = Arc::new(Gc14TestEnv::new()?);
    fixtures.insert(key, Arc::clone(&env));
    Ok(env)
}

pub fn register_fresh_repo_identity(cwd: &Path) -> io::Result<Arc<Gc14TestEnv>> {
    let key = cwd.canonicalize()?;
    register_cleanup();
    let mut fixtures = FIXTURES
        .lock()
        .map_err(|_| io::Error::other("gc14 fixture registry lock poisoned"))?;
    prune_dead_locked(&mut fixtures);
    if std::env::temp_dir().canonicalize()?.starts_with(&key) {
        return Err(io::Error::other(format!(
            "temporary root must be outside {}",
            key.display()
        )));
    }
    fixtures.remove(&key);
    let env = Arc::new(Gc14TestEnv::new()?);
    fixtures.insert(key, Arc::clone(&env));
    Ok(env)
}

pub fn unregister_repo_identity(cwd: &Path) {
    let Ok(key) = cwd.canonicalize() else {
        if let Ok(mut fixtures) = FIXTURES.lock() {
            prune_dead_locked(&mut fixtures);
        }
        return;
    };
    if let Ok(mut fixtures) = FIXTURES.lock() {
        fixtures.retain(|path, _| path != &key && !path.starts_with(&key));
        prune_dead_locked(&mut fixtures);
    }
}

pub fn prune_dead_identities() -> usize {
    let Ok(mut fixtures) = FIXTURES.lock() else {
        return 0;
    };
    prune_dead_locked(&mut fixtures);
    fixtures.len()
}

pub fn try_existing_repo_identity(cwd: &Path) -> Option<Arc<Gc14TestEnv>> {
    let key = cwd.canonicalize().ok()?;
    let mut fixtures = FIXTURES.lock().ok()?;
    prune_dead_locked(&mut fixtures);
    find_registered_env_locked(&key, &mut fixtures)
}

/// For launchers that must preserve the rest of the child environment.
pub fn repo_home(cwd: &Path) -> PathBuf {
    repo_identity(cwd)
        .expect("allocate private CLI identity")
        .home
        .clone()
}

pub fn repo_command(cwd: &Path, args: &[&str]) -> Command {
    repo_identity(cwd)
        .expect("allocate synthetic repository identity")
        .command(cwd, args)
}

pub fn run_probe(args: &[&str]) -> Output {
    Gc14TestEnv::new()
        .and_then(|env| env.probe(args))
        .expect("run Libra probe in an isolated empty directory")
}
