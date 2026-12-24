//! Shared pager policy for CLI commands.
//!
//! Commands that want paged output should go through this module instead of
//! spawning `less` directly. That keeps test runs non-interactive by default
//! while still allowing explicit pager-path coverage via `LIBRA_PAGER=always`.

#[cfg(any(unix, windows))]
use std::process::{Child, Command, Stdio};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::Path,
};

use crate::{
    internal::{
        config::{
            read_config_entry_from_db_path_case_insensitive, skip_global_scope_if_schema_future,
        },
        db::DatabaseRole,
        scoped_config::ConfigScope,
    },
    storage::runtime::open_repo_config_store_read_only,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        util,
    },
};

pub const LIBRA_PAGER_ENV: &str = "LIBRA_PAGER";
pub const LIBRA_TEST_ENV: &str = "LIBRA_TEST";
pub const DEFAULT_PAGER: &str = "less";
pub const DEFAULT_LESS_ENV: &str = "FRX";
pub const DEFAULT_LV_ENV: &str = "-c";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PagerMode {
    Auto,
    Always,
    Never,
}

impl PagerMode {
    fn from_env() -> Self {
        match env::var(LIBRA_PAGER_ENV) {
            Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
                "always" => Self::Always,
                "never" => Self::Never,
                _ => Self::Auto,
            },
            Err(_) => Self::Auto,
        }
    }
}

#[derive(Debug)]
enum OutputTarget {
    Stdout(io::Stdout),
    #[cfg(any(unix, windows))]
    Pager(Child),
    Finished,
}

/// Resolve the effective pager command following Git's precedence:
/// `LIBRA_PAGER=never` override -> `GIT_PAGER` env -> CLI `-c core.pager` ->
/// cascaded `core.pager` config (worktree -> local -> global -> system, on both
/// SQLite & Redb) -> `PAGER` env -> [`DEFAULT_PAGER`] (`less`). Explicitly
/// empty values return `"cat"`, matching `git var GIT_PAGER`.
///
/// Real configuration read/corruption errors in worktree, local, or global
/// scopes fail closed with [`StableErrorCode::IoReadFailed`] instead of
/// silently falling back to `PAGER`/`less`.
pub async fn resolve_pager_command() -> CliResult<String> {
    if PagerMode::from_env() == PagerMode::Never {
        return Ok("cat".to_string());
    }
    if let Ok(value) = env::var("GIT_PAGER") {
        return Ok(normalize_pager_value(value));
    }
    if let Some(entry) = crate::internal::config::current_cli_config_override_last("core.pager") {
        return Ok(normalize_pager_value(entry.value));
    }
    let core_pager = read_core_pager_fresh_conn().await?;
    Ok(resolve_pager_after_git_pager(core_pager))
}

fn normalize_pager_value(value: String) -> String {
    if value.is_empty() {
        "cat".to_string()
    } else {
        value
    }
}

fn resolve_pager_after_git_pager(core_pager: Option<String>) -> String {
    if let Some(value) = core_pager {
        return normalize_pager_value(value);
    }
    if let Ok(value) = env::var("PAGER") {
        return normalize_pager_value(value);
    }
    DEFAULT_PAGER.to_string()
}

/// Synchronous pager command resolver safe to invoke from inside both sync
/// callers and single-threaded tokio runtimes without touching cached SQLite
/// connection pools.
fn resolve_pager_command_sync() -> CliResult<String> {
    if PagerMode::from_env() == PagerMode::Never {
        return Ok("cat".to_string());
    }
    if let Ok(value) = env::var("GIT_PAGER") {
        return Ok(normalize_pager_value(value));
    }
    let core_pager = read_core_pager_sync()?;
    Ok(resolve_pager_after_git_pager(core_pager))
}

fn read_core_pager_sync() -> CliResult<Option<String>> {
    if let Some(entry) = crate::internal::config::current_cli_config_override_last("core.pager") {
        return Ok(Some(entry.value));
    }
    let override_lease = crate::internal::config::capture_cli_config_override_lease();
    let request_scope = crate::internal::worktree_scope::WorktreeScope::request_scope();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                CliError::fatal(format!(
                    "failed to initialize runtime to read 'core.pager': {err}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let read_fut = crate::internal::config::with_cli_config_override_lease(
            override_lease,
            read_core_pager_fresh_conn(),
        );
        match request_scope {
            Some(scope) => runtime.block_on(crate::internal::worktree_scope::with_request_scope(
                Some(scope),
                read_fut,
            )),
            None => runtime.block_on(read_fut),
        }
    })
    .join()
    .map_err(|_| {
        CliError::fatal("failed to read 'core.pager': config reader thread panicked")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?
}

fn pager_config_read_error(scope_label: &str, err: impl std::fmt::Display) -> CliError {
    CliError::fatal(format!(
        "failed to read {scope_label} config 'core.pager': {err}"
    ))
    .with_stable_code(StableErrorCode::IoReadFailed)
}

fn git_config_global_disabled() -> bool {
    env::var_os("GIT_CONFIG_GLOBAL").is_some_and(|v| v.is_empty())
}

fn git_config_system_disabled() -> bool {
    env::var_os("GIT_CONFIG_SYSTEM").is_some_and(|v| v.is_empty())
        || env::var("GIT_CONFIG_NOSYSTEM")
            .ok()
            .and_then(|raw| crate::internal::config::parse_git_config_bool(&raw))
            .unwrap_or(false)
}

async fn read_worktree_core_pager_fresh() -> CliResult<Option<String>> {
    let Some(worktree_path) = ConfigScope::Worktree.get_config_path() else {
        return Ok(None);
    };
    read_scope_config_key_fresh(
        &worktree_path,
        ConfigScope::Worktree.database_role(),
        "core.pager",
        "worktree",
    )
    .await
}

async fn read_core_pager_fresh_conn() -> CliResult<Option<String>> {
    if let Some(value) = read_worktree_core_pager_fresh().await? {
        return Ok(Some(value));
    }

    if let Ok(storage) = util::try_get_storage_path(None) {
        let store = open_repo_config_store_read_only(&storage)
            .await
            .map_err(|err| pager_config_read_error("local", err))?;
        let entries = store
            .list_all()
            .await
            .map_err(|err| pager_config_read_error("local", err))?;
        if let Some(entry) = entries
            .into_iter()
            .rev()
            .find(|entry| entry.key.eq_ignore_ascii_case("core.pager"))
        {
            return Ok((!entry.encrypted).then_some(entry.value));
        }
    }

    if !git_config_global_disabled() {
        let global_path = crate::internal::config::global_config_path_without_creation()
            .map_err(|err| pager_config_read_error("global", format!("{err:#}")))?;
        if let Some(global_path) = global_path {
            match read_config_entry_from_db_path_case_insensitive(
                &global_path,
                "core.pager",
                DatabaseRole::GlobalConfig,
            )
            .await
            {
                Ok(Some(entry)) => return Ok((!entry.encrypted).then_some(entry.value)),
                Ok(None) => {}
                Err(error) => {
                    skip_global_scope_if_schema_future(&global_path, error)
                        .await
                        .map_err(|err| pager_config_read_error("global", format!("{err:#}")))?;
                }
            }
        }
    }

    if !git_config_system_disabled()
        && let Some(system_path) = ConfigScope::System.get_config_path()
        && let Some(value) = read_scope_config_key_fresh(
            &system_path,
            DatabaseRole::SystemConfig,
            "core.pager",
            "system",
        )
        .await?
    {
        return Ok(Some(value));
    }

    Ok(None)
}

async fn read_scope_config_key_fresh(
    config_path: &Path,
    role: DatabaseRole,
    key: &str,
    scope_label: &str,
) -> CliResult<Option<String>> {
    let entry = read_config_entry_from_db_path_case_insensitive(config_path, key, role)
        .await
        .map_err(|err| pager_config_read_error(scope_label, format!("{err:#}")))?;
    Ok(entry.and_then(|e| (!e.encrypted).then_some(e.value)))
}

#[cfg(unix)]
fn pager_needs_shell(command_str: &str) -> bool {
    command_str.chars().any(|ch| {
        matches!(
            ch,
            ' ' | '\t'
                | '\n'
                | '\r'
                | '|'
                | '&'
                | ';'
                | '<'
                | '>'
                | '('
                | ')'
                | '$'
                | '`'
                | '\\'
                | '"'
                | '\''
                | '*'
                | '?'
                | '['
                | '#'
                | '~'
                | '='
                | '%'
        )
    })
}

#[cfg(any(unix, windows))]
fn apply_pager_environment(cmd: &mut Command) {
    if env::var_os("LESS").is_none() {
        cmd.env("LESS", DEFAULT_LESS_ENV);
    }
    if env::var_os("LV").is_none() {
        cmd.env("LV", DEFAULT_LV_ENV);
    }
}

#[cfg(unix)]
fn build_pager_command(command_str: &str) -> Command {
    let mut cmd = if pager_needs_shell(command_str) {
        let mut sh = Command::new("/bin/sh");
        sh.arg("-c").arg(command_str);
        sh
    } else {
        Command::new(command_str)
    };
    apply_pager_environment(&mut cmd);
    cmd
}

/// Build a Windows pager command without involving `sh` or `cmd.exe`.
/// The configured command line is split with MSVCRT/`CommandLineToArgvW`
/// rules, then the executable is resolved through `PATH` and `PATHEXT`.
#[cfg(windows)]
pub fn build_pager_command(command_str: &str) -> CliResult<Command> {
    let parts = crate::utils::command_line::split_windows_command_line(command_str)
        .map_err(|error| pager_spawn_error(io::Error::new(io::ErrorKind::InvalidInput, error)))?;
    let Some((program, args)) = parts.split_first() else {
        return Err(pager_spawn_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pager command is empty",
        )));
    };
    let resolved =
        crate::utils::command_line::resolve_windows_executable(program).ok_or_else(|| {
            pager_spawn_error(io::Error::new(
                io::ErrorKind::NotFound,
                format!("pager executable '{program}' was not found on PATH (PATHEXT)"),
            ))
        })?;
    let mut cmd = Command::new(resolved);
    cmd.args(args);
    apply_pager_environment(&mut cmd);
    Ok(cmd)
}

/// On Windows, `less` is commonly absent while the built-in `more.com`
/// pager is always available. Fall back to `more` only when the configured
/// pager itself is `less`; explicit custom pagers keep their own failure
/// semantics.
#[cfg(any(windows, test))]
fn windows_pager_fallback_command(command: &str) -> Option<&'static str> {
    let parts = crate::utils::command_line::split_windows_command_line(command).ok()?;
    let program = parts.first()?.replace('\\', "/");
    let stem = Path::new(&program).file_stem()?.to_str()?;
    stem.eq_ignore_ascii_case("less").then_some("more")
}

/// Writer that targets either stdout or a pager process.
#[derive(Debug)]
pub struct Pager {
    target: OutputTarget,
    closed: bool,
}

impl Pager {
    /// Create a writer that pages output when policy allows it.
    pub fn new() -> CliResult<Self> {
        let mode = PagerMode::from_env();

        match mode {
            PagerMode::Never => Ok(Self::stdout()),
            PagerMode::Always => {
                let resolved = resolve_pager_command_sync()?;
                Self::spawn_pager_resolved(&resolved)
            }
            PagerMode::Auto => {
                if should_use_pager() {
                    let resolved = resolve_pager_command_sync()?;
                    Ok(Self::spawn_pager_resolved(&resolved).unwrap_or_else(|_| Self::stdout()))
                } else {
                    Ok(Self::stdout())
                }
            }
        }
    }

    /// Create a writer that respects the global [`OutputConfig`].
    ///
    /// Returns plain stdout when the config disables paging (`--no-pager`,
    /// `--machine`, or `--json` mode).  Otherwise delegates to `Pager::new()`.
    pub fn with_config(config: &OutputConfig) -> CliResult<Self> {
        if !config.pager || config.is_json() {
            Ok(Self::stdout())
        } else {
            Self::new()
        }
    }

    fn stdout() -> Self {
        Self {
            target: OutputTarget::Stdout(io::stdout()),
            closed: false,
        }
    }

    #[cfg(unix)]
    fn spawn_pager_resolved(resolved: &str) -> CliResult<Self> {
        if resolved.is_empty() || resolved == "cat" {
            return Ok(Self::stdout());
        }
        let mut cmd = build_pager_command(resolved);
        cmd.stdin(Stdio::piped()).stdout(Stdio::inherit());
        let child = cmd.spawn().map_err(pager_spawn_error)?;
        Ok(Self {
            target: OutputTarget::Pager(child),
            closed: false,
        })
    }

    #[cfg(windows)]
    fn spawn_pager_resolved(resolved: &str) -> CliResult<Self> {
        let command = resolved.trim();
        if command.is_empty() || command.eq_ignore_ascii_case("cat") {
            return Ok(Self::stdout());
        }
        match spawn_windows_pager(command) {
            Ok(child) => Ok(Self {
                target: OutputTarget::Pager(child),
                closed: false,
            }),
            Err(primary_error) => {
                if let Some(fallback) = windows_pager_fallback_command(command)
                    && let Ok(child) = spawn_windows_pager(fallback)
                {
                    tracing::debug!(
                        fallback,
                        "Windows pager 'less' is unavailable; using 'more'"
                    );
                    return Ok(Self {
                        target: OutputTarget::Pager(child),
                        closed: false,
                    });
                }
                Err(primary_error)
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn spawn_pager_resolved(_resolved: &str) -> CliResult<Self> {
        Ok(Self::stdout())
    }

    pub fn write_str(&mut self, text: &str) -> CliResult<()> {
        self.write_all(text.as_bytes())
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> CliResult<()> {
        self.write_all(bytes)
    }

    pub fn write_line(&mut self, line: &str) -> CliResult<()> {
        self.write_str(line)?;
        self.write_all(b"\n")
    }

    pub fn finish(mut self) -> CliResult<()> {
        let target = std::mem::replace(&mut self.target, OutputTarget::Finished);

        if self.closed {
            #[cfg(any(unix, windows))]
            if let OutputTarget::Pager(mut child) = target {
                let _ = child.stdin.take();
                let _ = child.wait();
            }
            return Ok(());
        }

        match target {
            OutputTarget::Stdout(mut stdout) => match stdout.flush() {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                Err(err) => Err(pager_io_error("flush stdout", err)),
            },
            #[cfg(any(unix, windows))]
            OutputTarget::Pager(mut child) => {
                let _ = child.stdin.take();
                child
                    .wait()
                    .map(|_| ())
                    .map_err(|err| pager_io_error("wait for pager", err))
            }
            OutputTarget::Finished => Ok(()),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> CliResult<()> {
        if self.closed {
            return Ok(());
        }

        let result = match &mut self.target {
            OutputTarget::Stdout(stdout) => stdout.write_all(bytes),
            #[cfg(any(unix, windows))]
            OutputTarget::Pager(child) => {
                let stdin = child
                    .stdin
                    .as_mut()
                    .ok_or_else(|| CliError::fatal("failed to capture pager stdin"))?;
                stdin.write_all(bytes)
            }
            OutputTarget::Finished => Ok(()),
        };

        match result {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(())
            }
            Err(err) => Err(pager_io_error("write output", err)),
        }
    }
}

#[cfg(windows)]
fn spawn_windows_pager(command: &str) -> CliResult<Child> {
    let mut cmd = build_pager_command(command)?;
    cmd.stdin(Stdio::piped()).stdout(Stdio::inherit());
    cmd.spawn().map_err(pager_spawn_error)
}

fn should_use_pager() -> bool {
    // This terminal check runs before we spawn the pager process. Once paging is
    // enabled, the command writes to the pager's stdin pipe instead of directly
    // to the user's terminal.
    io::stdout().is_terminal() && env::var_os(LIBRA_TEST_ENV).is_none()
}

#[cfg(any(unix, windows))]
fn pager_spawn_error(err: io::Error) -> CliError {
    CliError::fatal(format!("failed to execute pager: {err}"))
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

fn pager_io_error(action: &str, err: io::Error) -> CliError {
    CliError::fatal(format!("failed to {action}: {err}"))
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

impl Drop for Pager {
    fn drop(&mut self) {
        #[cfg(any(unix, windows))]
        if let OutputTarget::Pager(child) = &mut self.target {
            let _ = child.stdin.take();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use serial_test::serial;

    #[cfg(unix)]
    use super::{DEFAULT_LESS_ENV, DEFAULT_LV_ENV};
    use super::{
        DEFAULT_PAGER, LIBRA_PAGER_ENV, LIBRA_TEST_ENV, PagerMode, resolve_pager_command_sync,
        should_use_pager,
    };

    struct EnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: these tests run under `serial` and do not share env access.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: these tests run under `serial` and do not share env access.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: these tests run under `serial` and restore the prior env.
            unsafe {
                if let Some(value) = &self.previous {
                    std::env::set_var(self.key, value);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    #[test]
    #[serial(env)]
    fn pager_mode_defaults_to_auto() {
        let _pager = EnvGuard::set(LIBRA_PAGER_ENV, "unexpected-value");
        assert_eq!(PagerMode::from_env(), PagerMode::Auto);
    }

    #[test]
    #[serial(env)]
    fn libra_test_disables_auto_pager() {
        let _test = EnvGuard::set(LIBRA_TEST_ENV, "1");
        let _pager = EnvGuard::set(LIBRA_PAGER_ENV, "auto");
        assert!(!should_use_pager());
    }

    #[test]
    #[serial(env)]
    fn resolve_pager_precedence_respects_git_env_and_libra_override() {
        let _libra_pager = EnvGuard::remove(LIBRA_PAGER_ENV);
        let _git_pager = EnvGuard::remove("GIT_PAGER");
        let _pager = EnvGuard::remove("PAGER");

        // GIT_PAGER beats PAGER.
        {
            let _g = EnvGuard::set("GIT_PAGER", "most");
            let _p = EnvGuard::set("PAGER", "more");
            assert_eq!(
                resolve_pager_command_sync().expect("resolve GIT_PAGER"),
                "most"
            );
        }

        // Empty GIT_PAGER returns "cat" without falling through to PAGER.
        {
            let _g = EnvGuard::set("GIT_PAGER", "");
            let _p = EnvGuard::set("PAGER", "more");
            assert_eq!(
                resolve_pager_command_sync().expect("resolve empty GIT_PAGER"),
                "cat"
            );
        }

        // LIBRA_PAGER=never overrides GIT_PAGER.
        {
            let _l = EnvGuard::set(LIBRA_PAGER_ENV, "never");
            let _g = EnvGuard::set("GIT_PAGER", "most");
            assert_eq!(
                resolve_pager_command_sync().expect("resolve LIBRA_PAGER=never"),
                "cat"
            );
        }

        // Default pager is `less` when neither env nor core.pager is set.
        assert_eq!(DEFAULT_PAGER, "less");
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn resolve_pager_honors_cli_core_pager_and_pager_fallback() {
        use std::sync::Arc;

        use super::resolve_pager_command;
        use crate::internal::config::{CliConfigOverrides, with_cli_config_overrides};

        let empty_dir = tempfile::tempdir().expect("tempdir");
        let _cwd = crate::utils::test::ChangeDirGuard::new(empty_dir.path());
        let missing_global = empty_dir.path().join("missing-global.db");
        let missing_system = empty_dir.path().join("missing-system.db");
        let _global_db = EnvGuard::set(
            "LIBRA_CONFIG_GLOBAL_DB",
            missing_global.to_str().expect("utf8 global path"),
        );
        let _system_db = EnvGuard::set(
            "LIBRA_CONFIG_SYSTEM_DB",
            missing_system.to_str().expect("utf8 system path"),
        );
        let _libra_pager = EnvGuard::remove(LIBRA_PAGER_ENV);
        let _git_pager = EnvGuard::remove("GIT_PAGER");
        let _pager = EnvGuard::set("PAGER", "more");

        // `-c core.pager=...` beats `PAGER`.
        let overrides =
            Arc::new(CliConfigOverrides::parse_all(["core.pager=custom-pager -x"]).expect("parse"));
        let resolved = with_cli_config_overrides(overrides, resolve_pager_command())
            .await
            .expect("resolve -c core.pager");
        assert_eq!(resolved, "custom-pager -x");

        // Empty `-c core.pager=` disables paging -> `"cat"`.
        let empty_overrides =
            Arc::new(CliConfigOverrides::parse_all(["core.pager="]).expect("parse"));
        let resolved_empty = with_cli_config_overrides(empty_overrides, resolve_pager_command())
            .await
            .expect("resolve empty -c core.pager");
        assert_eq!(resolved_empty, "cat");

        // `GIT_PAGER` beats `-c core.pager`.
        {
            let _g = EnvGuard::set("GIT_PAGER", "env-pager");
            let cli_overrides =
                Arc::new(CliConfigOverrides::parse_all(["core.pager=cli-pager"]).expect("parse"));
            let resolved_git = with_cli_config_overrides(cli_overrides, resolve_pager_command())
                .await
                .expect("resolve GIT_PAGER over -c core.pager");
            assert_eq!(resolved_git, "env-pager");
        }

        // Without `GIT_PAGER` or `core.pager`, `PAGER` is used.
        assert_eq!(
            resolve_pager_command().await.expect("resolve PAGER"),
            "more"
        );

        // `LIBRA_PAGER=always` / `never` / `auto` mode parsing.
        {
            let _always = EnvGuard::set(LIBRA_PAGER_ENV, "always");
            assert_eq!(PagerMode::from_env(), PagerMode::Always);
        }
        {
            let _never = EnvGuard::set(LIBRA_PAGER_ENV, "never");
            assert_eq!(PagerMode::from_env(), PagerMode::Never);
        }
        {
            let _auto = EnvGuard::set(LIBRA_PAGER_ENV, "auto");
            assert_eq!(PagerMode::from_env(), PagerMode::Auto);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial(env)]
    fn pager_spawn_injects_default_less_and_lv_without_overwriting_user_values() {
        use super::Pager;

        let dir = tempfile::tempdir().expect("tempdir");
        let out_file = dir.path().join("env.txt");
        let capture_cmd = format!(
            "cat >/dev/null; printf 'LESS=%s LV=%s' \"$LESS\" \"$LV\" > \"{}\"",
            out_file.display()
        );

        let _libra_pager = EnvGuard::set(LIBRA_PAGER_ENV, "always");
        let _git_pager = EnvGuard::set("GIT_PAGER", &capture_cmd);

        {
            let _less = EnvGuard::remove("LESS");
            let _lv = EnvGuard::remove("LV");
            let mut pager = Pager::new().expect("spawn pager with defaults");
            pager.write_line("hello").expect("write");
            pager.finish().expect("finish");
            let content = std::fs::read_to_string(&out_file).expect("read captured env");
            assert_eq!(
                content,
                format!("LESS={DEFAULT_LESS_ENV} LV={DEFAULT_LV_ENV}")
            );
        }

        {
            let _less = EnvGuard::set("LESS", "S");
            let _lv = EnvGuard::set("LV", "-x");
            let mut pager = Pager::new().expect("spawn pager with preset env");
            pager.write_line("hello").expect("write");
            pager.finish().expect("finish");
            let content = std::fs::read_to_string(&out_file).expect("read captured env");
            assert_eq!(content, "LESS=S LV=-x");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial(cwd, env)]
    fn forced_pager_preserves_cat_and_empty_git_pager() {
        use super::{OutputTarget, Pager, StableErrorCode};

        let empty_dir = tempfile::tempdir().expect("tempdir");
        let _cwd = crate::utils::test::ChangeDirGuard::new(empty_dir.path());
        let missing_global = empty_dir.path().join("missing-global.db");
        let missing_system = empty_dir.path().join("missing-system.db");
        let _global_db = EnvGuard::set(
            "LIBRA_CONFIG_GLOBAL_DB",
            missing_global.to_str().expect("utf8 global path"),
        );
        let _system_db = EnvGuard::set(
            "LIBRA_CONFIG_SYSTEM_DB",
            missing_system.to_str().expect("utf8 system path"),
        );
        let _path = EnvGuard::set("PATH", empty_dir.path().to_str().expect("utf8 empty path"));
        let _libra_pager = EnvGuard::set(LIBRA_PAGER_ENV, "always");

        // Explicit GIT_PAGER=cat must stay stdout and never fall back to `less`.
        {
            let _git_pager = EnvGuard::set("GIT_PAGER", "cat");
            let _pager = EnvGuard::set("PAGER", "less");
            assert_eq!(resolve_pager_command_sync().expect("resolve cat"), "cat");
            let pager = Pager::new().expect("forced pager with GIT_PAGER=cat must not spawn less");
            assert!(
                matches!(pager.target, OutputTarget::Stdout(_)),
                "GIT_PAGER=cat should resolve to stdout target"
            );
            pager.finish().expect("finish stdout pager");
        }

        // Empty GIT_PAGER disables paging -> resolves to `cat` and must not fall back to `less`.
        {
            let _git_pager = EnvGuard::set("GIT_PAGER", "");
            let _pager = EnvGuard::set("PAGER", "less");
            assert_eq!(resolve_pager_command_sync().expect("resolve empty"), "cat");
            let pager =
                Pager::new().expect("forced pager with empty GIT_PAGER must not spawn less");
            assert!(
                matches!(pager.target, OutputTarget::Stdout(_)),
                "empty GIT_PAGER should resolve to stdout target"
            );
            pager.finish().expect("finish stdout pager");
        }

        // With GIT_PAGER and PAGER unset (and no core.pager), LIBRA_PAGER=always
        // still resolves to DEFAULT_PAGER (`less`) and fails closed on empty PATH.
        {
            let _git_pager = EnvGuard::remove("GIT_PAGER");
            let _pager = EnvGuard::remove("PAGER");
            assert_eq!(
                resolve_pager_command_sync().expect("resolve default"),
                DEFAULT_PAGER
            );
            let err = Pager::new().expect_err("forced default pager must fail on empty PATH");
            assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
            assert!(
                err.message().contains("failed to execute pager"),
                "unexpected pager error: {}",
                err.message()
            );
        }
    }

    #[test]
    fn windows_less_pager_selects_more_fallback_only_for_less() {
        assert_eq!(super::windows_pager_fallback_command("less"), Some("more"));
        assert_eq!(
            super::windows_pager_fallback_command("less -R"),
            Some("more")
        );
        assert_eq!(
            super::windows_pager_fallback_command(r"C:\Tools\less.exe"),
            Some("more")
        );
        assert_eq!(super::windows_pager_fallback_command("more"), None);
        assert_eq!(super::windows_pager_fallback_command("missing-pager"), None);
    }

    #[cfg(windows)]
    #[test]
    #[serial(env)]
    fn windows_missing_pager_and_piped_auto_mode_fall_back_to_stdout() {
        use super::{OutputTarget, Pager, StableErrorCode};

        let empty_dir = tempfile::tempdir().expect("tempdir");
        let _path = EnvGuard::set("PATH", empty_dir.path().to_str().expect("utf8 path"));
        let _git_pager = EnvGuard::set("GIT_PAGER", "missing-libra-pager --flag");
        let _pager = EnvGuard::set("PAGER", "missing-libra-pager");

        // LIBRA_PAGER=always surfaces a missing configured pager instead of
        // silently writing to stdout.
        let _always = EnvGuard::set(LIBRA_PAGER_ENV, "always");
        let err = Pager::new().expect_err("forced missing pager must fail");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            err.message().contains("failed to execute pager"),
            "unexpected pager error: {}",
            err.message()
        );

        // Auto mode with captured (non-TTY) stdout must write directly
        // without attempting to launch a pager.
        let _auto = EnvGuard::set(LIBRA_PAGER_ENV, "auto");
        let pager = Pager::new().expect("non-TTY auto pager must not fail");
        assert!(
            matches!(pager.target, OutputTarget::Stdout(_)),
            "non-TTY auto mode must use stdout"
        );
        pager.finish().expect("finish non-TTY output");
    }
}
