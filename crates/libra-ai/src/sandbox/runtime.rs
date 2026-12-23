//! Runtime enforcement for sandboxed AI tool execution.
//!
//! Boundary: this module applies parsed policy to concrete process/file operations and
//! must preserve explicit denial reasons for user-facing diagnostics. Hardening tests
//! cover denied commands, allowed commands, and path escape attempts.

use std::{
    collections::HashMap,
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[cfg(target_os = "macos")]
use super::sensitive_read_paths;
use super::{
    NetworkAccessMode, NetworkProxy, NetworkProxySelection, NetworkService, ProxyEnforcement,
    SandboxEnforcement, SandboxPermissions, SandboxPolicy, SandboxPolicyError,
    allowlist_proxy_from_policy, select_network_proxy,
};
use crate::internal::ai::workspace_isolation::{
    TaskWorkspaceDescriptor, validated_task_attempt_root, verify_task_workspace,
};
#[cfg(unix)]
use crate::utils::fuse;

pub const LIBRA_SANDBOX_NETWORK_DISABLED_ENV_VAR: &str = "LIBRA_SANDBOX_NETWORK_DISABLED";
const CARGO_TARGET_DIR_ENV_VAR: &str = "CARGO_TARGET_DIR";
const CARGO_HOME_ENV_VAR: &str = "CARGO_HOME";
const HOME_ENV_VAR: &str = "HOME";
const RUSTUP_HOME_ENV_VAR: &str = "RUSTUP_HOME";
const LIBRA_LOG_FILE_ENV_VAR: &str = "LIBRA_LOG_FILE";
const XDG_CACHE_HOME_ENV_VAR: &str = "XDG_CACHE_HOME";
const XDG_CONFIG_HOME_ENV_VAR: &str = "XDG_CONFIG_HOME";
#[cfg(target_os = "macos")]
const MACOS_PATH_TO_SEATBELT_EXECUTABLE: &str = "/usr/bin/sandbox-exec";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxType {
    None,
    MacosSeatbelt,
    LinuxSeccomp,
    WindowsRestrictedToken,
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    /// Clear the ambient process environment before applying `env`. Use this
    /// for repository-controlled programs so caller secrets are not inherited.
    pub clear_env: bool,
    /// Exact bytes supplied on stdin. `None` preserves the caller's ambient
    /// stdin; `Some` uses an anonymous seekable file so a child that does not
    /// read stdin cannot deadlock its parent on a full pipe.
    pub stdin: Option<Vec<u8>>,
    pub timeout_ms: Option<u64>,
    pub sandbox_permissions: SandboxPermissions,
    pub justification: Option<String>,
}

impl CommandSpec {
    /// Bind task-local environment paths to an explicitly verified attempt.
    /// This does not widen sandbox policy; the caller must grant only this
    /// workspace and its own cache directories.
    pub fn with_task_workspace(mut self, descriptor: &TaskWorkspaceDescriptor) -> io::Result<Self> {
        let run_dir = descriptor
            .common_storage()
            .join("sessions")
            .join("agent-runs")
            .join(descriptor.run_id.to_string());
        verify_task_workspace(descriptor.common_storage(), &run_dir, descriptor)?;
        let cwd = self.cwd.canonicalize()?;
        if !cwd.starts_with(&descriptor.canonical_path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "command working directory is outside the explicitly bound task workspace",
            ));
        }
        let attempt = descriptor.attempt_root();
        for name in [
            "home",
            "xdg-config",
            "xdg-cache",
            "cargo-home",
            "logs",
            "target",
        ] {
            crate::utils::worktree_layout::open_managed_directory(
                descriptor.common_storage(),
                &attempt.join(name),
            )?;
        }
        apply_explicit_task_environment(
            &attempt,
            &mut self.env,
            std::env::var_os(RUSTUP_HOME_ENV_VAR).is_some(),
            crate::utils::util::home_dir().as_deref(),
        );
        Ok(self)
    }

    /// Build a shell invocation for `command`. On Windows this is
    /// `cmd.exe /V:OFF /S /C` (using `COMSPEC`, with `LIBRA_TEST_SHELL`
    /// honored under `cfg(test)`), and the working directory is carried by the
    /// spawned process; Unix keeps the configured shell with `-c`.
    pub fn shell(
        command: impl Into<String>,
        cwd: PathBuf,
        timeout_ms: Option<u64>,
        sandbox_permissions: SandboxPermissions,
        justification: Option<String>,
    ) -> Self {
        Self::shell_inner(
            command,
            cwd,
            timeout_ms,
            sandbox_permissions,
            justification,
            std::env::var_os(CARGO_TARGET_DIR_ENV_VAR).is_some(),
        )
    }

    /// Inner constructor that accepts the ambient-env flag explicitly so tests
    /// can pin the FUSE-injection branch without relying on whatever
    /// `CARGO_TARGET_DIR` happens to be exported by the surrounding shell or
    /// CI runner.
    fn shell_inner(
        command: impl Into<String>,
        cwd: PathBuf,
        timeout_ms: Option<u64>,
        sandbox_permissions: SandboxPermissions,
        justification: Option<String>,
        ambient_cargo_target_dir_is_set: bool,
    ) -> Self {
        let shell = default_shell();
        let command = command.into();
        let mut env = HashMap::new();
        apply_task_worktree_env_overrides(&cwd, &mut env);
        apply_fuse_workspace_env_overrides(&cwd, &mut env, ambient_cargo_target_dir_is_set);

        #[cfg(target_os = "windows")]
        let args = vec![
            "/V:OFF".to_string(),
            "/S".to_string(),
            "/C".to_string(),
            command,
        ];
        #[cfg(not(target_os = "windows"))]
        let args = vec!["-c".to_string(), command_for_shell_cwd(command, &cwd)];

        Self {
            program: shell,
            args,
            cwd,
            env,
            clear_env: false,
            stdin: None,
            timeout_ms,
            sandbox_permissions,
            justification,
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn command_for_shell_cwd(command: String, cwd: &Path) -> String {
    #[cfg(test)]
    {
        format!(
            "cd {} && {command}",
            shell_quote(cwd.to_string_lossy().as_ref())
        )
    }

    #[cfg(not(test))]
    {
        let _ = cwd;
        command
    }
}

#[cfg(all(test, not(target_os = "windows")))]
fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }

    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(target_os = "windows")]
fn default_shell() -> String {
    #[cfg(test)]
    if let Ok(shell) = std::env::var("LIBRA_TEST_SHELL")
        && !shell.trim().is_empty()
    {
        return shell;
    }
    windows_cmd_shell()
}

#[cfg(target_os = "windows")]
fn windows_cmd_shell() -> String {
    if let Ok(comspec) = std::env::var("COMSPEC")
        && !comspec.trim().is_empty()
    {
        return comspec;
    }
    if let Ok(root) = std::env::var("SystemRoot") {
        let candidate = Path::new(&root).join("System32").join("cmd.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    "cmd.exe".to_string()
}

#[cfg(not(target_os = "windows"))]
fn default_shell() -> String {
    #[cfg(test)]
    {
        std::env::var("LIBRA_TEST_SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
    }

    #[cfg(not(test))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
    }
}

#[cfg(target_os = "windows")]
fn windows_cmd_payload_arg_index(program: &str, args: &[String]) -> Option<usize> {
    let is_cmd = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
        });
    if !is_cmd {
        return None;
    }
    args.iter()
        .enumerate()
        .find_map(|(index, arg)| {
            (arg.eq_ignore_ascii_case("/C") || arg.eq_ignore_ascii_case("/K")).then_some(index + 1)
        })
        .filter(|index| *index < args.len())
}

fn apply_task_worktree_env_overrides(cwd: &Path, env: &mut HashMap<String, String>) {
    apply_task_worktree_env_overrides_from_home(
        cwd,
        env,
        std::env::var_os(RUSTUP_HOME_ENV_VAR).is_some(),
        crate::utils::util::home_dir().as_deref(),
    );
}

fn apply_task_worktree_env_overrides_from_home(
    cwd: &Path,
    env: &mut HashMap<String, String>,
    rustup_home_is_set: bool,
    original_home: Option<&Path>,
) {
    let Some(worktree_root) = enclosing_task_worktree_root(cwd) else {
        return;
    };
    apply_explicit_task_environment(&worktree_root, env, rustup_home_is_set, original_home);
}

fn apply_explicit_task_environment(
    worktree_root: &Path,
    env: &mut HashMap<String, String>,
    rustup_home_is_set: bool,
    original_home: Option<&Path>,
) {
    // Unix rustup otherwise follows the task-local HOME and loses the installed
    // toolchains. Keep the original root without selecting a toolchain or
    // changing sandbox permissions; Cargo's writable cache stays task-local.
    // Windows rustup uses USERPROFILE, which this override does not change.
    if cfg!(unix)
        && !rustup_home_is_set
        && !env.contains_key(RUSTUP_HOME_ENV_VAR)
        && let Some(rustup_home) = original_home.and_then(rustup_home_candidate)
        && Path::new(&rustup_home).is_dir()
    {
        env.insert(RUSTUP_HOME_ENV_VAR.to_string(), rustup_home);
    }

    insert_path_env(env, HOME_ENV_VAR, worktree_root.join("home"));
    insert_path_env(
        env,
        XDG_CONFIG_HOME_ENV_VAR,
        worktree_root.join("xdg-config"),
    );
    insert_path_env(env, XDG_CACHE_HOME_ENV_VAR, worktree_root.join("xdg-cache"));
    insert_path_env(env, CARGO_HOME_ENV_VAR, worktree_root.join("cargo-home"));
    insert_path_env(env, CARGO_TARGET_DIR_ENV_VAR, worktree_root.join("target"));
    insert_path_env(
        env,
        LIBRA_LOG_FILE_ENV_VAR,
        worktree_root.join("logs").join("libra.log"),
    );
}

fn rustup_home_candidate(original_home: &Path) -> Option<String> {
    let root = original_home.join(".rustup");
    if !root.is_absolute() {
        return None;
    }
    root.into_os_string().into_string().ok()
}

fn insert_path_env(env: &mut HashMap<String, String>, key: &str, path: PathBuf) {
    env.insert(key.to_string(), path.to_string_lossy().into_owned());
}

fn enclosing_task_worktree_root(path: &Path) -> Option<PathBuf> {
    // The implicit shell constructor cannot return an ownership error. It only
    // injects paths when durable proof succeeds; explicit task execution uses
    // with_task_workspace and propagates validation errors before spawn.
    validated_task_attempt_root(path).ok().flatten()
}

/// Inject env-var overrides for commands launched inside FUSE-backed task
/// worktrees.
///
/// The libfuse-fs overlay rejects some directory-creation calls with `EPERM`,
/// which breaks `cargo` (it cannot create `./target` inside the worktree).
/// Pointing `CARGO_TARGET_DIR` to a stable path outside the FUSE mount lets
/// builds and gate checks succeed without modifying workspace contents.
///
/// Existing values are preserved: if the caller has already set
/// `CARGO_TARGET_DIR` in `env` or the ambient process environment exposes one
/// (per `ambient_cargo_target_dir_is_set`), we leave the choice to the
/// user/operator.
fn apply_fuse_workspace_env_overrides(
    cwd: &Path,
    env: &mut HashMap<String, String>,
    ambient_cargo_target_dir_is_set: bool,
) {
    #[cfg(not(unix))]
    {
        let _ = (cwd, env, ambient_cargo_target_dir_is_set);
    }

    #[cfg(unix)]
    {
        if env.contains_key(CARGO_TARGET_DIR_ENV_VAR) || ambient_cargo_target_dir_is_set {
            return;
        }
        let Some(target_dir) = fuse::fuse_workspace_cargo_target_dir(cwd) else {
            return;
        };
        env.insert(
            CARGO_TARGET_DIR_ENV_VAR.to_string(),
            target_dir.to_string_lossy().into_owned(),
        );
    }
}

#[derive(Debug, Clone)]
pub struct ExecEnv {
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub spawn_cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub clear_env: bool,
    pub stdin: Option<Vec<u8>>,
    pub timeout_ms: Option<u64>,
    pub sandbox: SandboxType,
    pub sandbox_permissions: SandboxPermissions,
    pub justification: Option<String>,
    pub arg0: Option<String>,
    pub new_session: bool,
    pub allowlist_proxy_services: Option<Vec<NetworkService>>,
    /// Host paths that the built-in Bubblewrap command will create solely as
    /// mountpoints for absent protected metadata. The caller must remove only
    /// the mountpoints it prepared after the child exits.
    pub protected_mount_cleanup_paths: Vec<PathBuf>,
    /// Optional seccomp BPF policy file. When `Some`, the
    /// command's `pre_exec` hook opens this file inside the child
    /// (just before exec) and dups it to [`SECCOMP_POLICY_FD`].
    /// The bwrap arg vector includes `--seccomp <fd>` pointing at
    /// the same FD number so bwrap finds the policy after exec.
    /// See `docs/development/commands/sandbox.md` line 19 ("seccomp 注入")
    /// for the doc contract this satisfies.
    pub seccomp_policy_path: Option<PathBuf>,
}

/// Fixed file-descriptor number used to hand a seccomp BPF policy
/// to a bwrap child. Stable across runs so the bwrap arg vector
/// can include `--seccomp 200` literally. 200 is well above the
/// stdin/stdout/stderr (0/1/2) range and any rust-stdlib-internal
/// FDs.
pub const SECCOMP_POLICY_FD: i32 = 200;

impl ExecEnv {
    pub fn into_command(self) -> Result<(Command, Option<u64>), String> {
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| "missing command program".to_string())?;

        if self.sandbox == SandboxType::WindowsRestrictedToken {
            return Err(
                "refusing to run a Windows restricted-token sandbox command through the unsandboxed process API"
                    .to_string(),
            );
        }

        let mut command = Command::new(program);
        #[cfg(target_os = "windows")]
        if let Some(payload_index) = windows_cmd_payload_arg_index(program, args) {
            command.args(&args[..payload_index]);
            command.raw_arg(format!("\"{}\"", args[payload_index]));
        } else {
            command.args(args);
        }
        #[cfg(not(target_os = "windows"))]
        command.args(args);
        let canonical_cwd = self
            .spawn_cwd
            .canonicalize()
            .unwrap_or_else(|_| self.spawn_cwd.clone());
        command.current_dir(crate::utils::util::strip_verbatim_prefix(&canonical_cwd));
        if self.clear_env {
            command.env_clear();
        }
        command.envs(self.env);
        if let Some(stdin) = self.stdin {
            let mut file = tempfile::tempfile()
                .map_err(|error| format!("failed to create command stdin file: {error}"))?;
            file.write_all(&stdin)
                .map_err(|error| format!("failed to write command stdin: {error}"))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| format!("failed to rewind command stdin: {error}"))?;
            command.stdin(Stdio::from(file));
        }
        if self.new_session {
            configure_new_session(&mut command);
        }
        if let Some(path) = self.seccomp_policy_path {
            install_seccomp_policy_pre_exec(&mut command, path);
        }
        Ok((command, self.timeout_ms))
    }
}

/// Install a `pre_exec` hook that opens the seccomp BPF policy
/// file inside the child (between fork and exec) and dups it to
/// [`SECCOMP_POLICY_FD`]. The FD is opened without `O_CLOEXEC` so
/// it survives the exec, and bwrap picks it up via the
/// `--seccomp <fd>` argument the parent already baked into the
/// command vector.
///
/// On non-unix platforms this is a no-op: the seccomp wire-up is
/// a Linux-only feature and the bwrap path itself never selects
/// on non-Linux. The function is compiled but inert so the
/// `into_command` call site doesn't need to platform-gate.
#[cfg(unix)]
fn install_seccomp_policy_pre_exec(command: &mut Command, policy_path: PathBuf) {
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: `pre_exec` runs in the child after fork and before
    // exec. The closure performs only async-signal-safe libc
    // calls (`open`, `dup2`, `close`, `fcntl`) and converts errno
    // into owned `std::io::Error` values. No allocator calls in
    // the hot path beyond the `CString` constructed in the
    // parent before fork.
    let path_bytes = policy_path.as_os_str().as_bytes().to_vec();
    let path_cstr = match std::ffi::CString::new(path_bytes) {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(
                path = %policy_path.display(),
                "seccomp policy path contains interior NUL; ignoring pre_exec hook"
            );
            return;
        }
    };
    unsafe {
        command.pre_exec(move || {
            let raw = libc::open(path_cstr.as_ptr(), libc::O_RDONLY);
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if raw != SECCOMP_POLICY_FD {
                if libc::dup2(raw, SECCOMP_POLICY_FD) < 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(raw);
                    return Err(err);
                }
                libc::close(raw);
            }
            // Ensure the FD survives exec by stripping CLOEXEC.
            // `dup2` already returns a CLOEXEC-cleared FD per
            // POSIX, but be explicit so the contract is robust
            // against future kernel changes.
            let flags = libc::fcntl(SECCOMP_POLICY_FD, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(SECCOMP_POLICY_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn install_seccomp_policy_pre_exec(_command: &mut Command, _policy_path: PathBuf) {
    // Seccomp is a Linux feature; non-unix platforms never set
    // `seccomp_policy_path`, so this branch is unreachable in
    // practice. The stub exists so callers don't need
    // platform-gating.
}

#[cfg(unix)]
fn configure_new_session(command: &mut Command) {
    // SAFETY: `pre_exec` runs in the child after fork and before exec. The
    // closure only invokes the async-signal-safe `setsid(2)` syscall and
    // converts its errno into an owned `std::io::Error`.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(not(any(unix, windows)))]
fn configure_new_session(_command: &mut Command) {}

#[cfg(windows)]
fn configure_new_session(command: &mut Command) {
    command.creation_flags(0x0800_0000 | 0x0000_0200);
}

/// Native Windows sandbox backend using a restricted primary token and a
/// kill-on-close JobObject.
///
/// `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` strips administrative
/// privileges and groups, producing a non-elevated token. The child is created
/// suspended via `CreateProcessAsUserW` with an explicit Unicode environment
/// block, working directory, and redirected stdin/stdout/stderr pipes. It is
/// assigned to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` job before the primary
/// thread is resumed, so timeout, normal exit, cancellation, or a failed setup
/// step tears down the whole process tree and all owned Win32 handles.
///
/// This enforces privilege stripping, non-elevated execution, clean environment
/// isolation, and process-tree teardown. It is not a kernel network namespace:
/// kernel-level network isolation requires AppContainer/WFP and is not implied
/// by this backend.
#[cfg(target_os = "windows")]
pub(crate) mod windows_sandbox {
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString, c_void},
        fs::File,
        io,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
        ptr::{null, null_mut},
        time::Duration,
    };

    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_FAILED,
            WAIT_OBJECT_0,
        },
        Security::{
            CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, SECURITY_ATTRIBUTES,
            TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
            TOKEN_QUERY,
        },
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Pipes::CreatePipe,
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
                CreateProcessAsUserW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetCurrentProcess, GetExitCodeProcess, InitializeProcThreadAttributeList,
                OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
                ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
        },
    };

    use super::{ExecEnv, windows_cmd_payload_arg_index};

    const SANDBOX_TIMEOUT_EXIT_CODE: u32 = 124;

    /// Owned handle to the sandbox leader process. Until `mark_running` is
    /// called the child is still suspended, so a setup failure terminates it
    /// instead of leaking a suspended process.
    struct WindowsProcessHandle {
        handle: OwnedHandle,
        terminate_on_drop: bool,
    }

    impl WindowsProcessHandle {
        fn new(handle: OwnedHandle) -> Self {
            Self {
                handle,
                terminate_on_drop: true,
            }
        }

        fn raw(&self) -> HANDLE {
            self.handle.as_raw_handle()
        }

        fn mark_running(&mut self) {
            self.terminate_on_drop = false;
        }
    }

    impl Drop for WindowsProcessHandle {
        fn drop(&mut self) {
            if self.terminate_on_drop {
                // SAFETY: `handle` is an owned process handle returned by
                // CreateProcessAsUserW; terminating a never-resumed child on
                // setup failure prevents a suspended-process leak.
                unsafe {
                    TerminateProcess(self.handle.as_raw_handle(), 1);
                }
            }
        }
    }

    /// Attribute list buffer that removes itself from the process heap on drop.
    struct ProcThreadAttributeList {
        storage: Vec<usize>,
        initialized: bool,
    }

    impl ProcThreadAttributeList {
        fn new(handles: &[HANDLE]) -> io::Result<Self> {
            let mut size = 0usize;
            // SAFETY: the first call intentionally passes a null list to query
            // the required allocation size; `size` is a valid out pointer.
            unsafe {
                InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            }
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            let words = size.div_ceil(size_of::<usize>());
            let mut storage = vec![0usize; words];
            let pointer = storage.as_mut_ptr().cast::<c_void>();
            // SAFETY: `storage` is aligned for the attribute list and has at
            // least `size` bytes as requested by the first call.
            if unsafe { InitializeProcThreadAttributeList(pointer, 1, 0, &mut size) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut list = Self {
                storage,
                initialized: true,
            };
            // SAFETY: `list` was initialized above, `handles` remains live
            // through CreateProcessAsUserW, and the attribute id/size match
            // PROC_THREAD_ATTRIBUTE_HANDLE_LIST's HANDLE-array contract.
            let updated = unsafe {
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    null_mut(),
                    null(),
                )
            };
            if updated == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(list)
        }

        fn as_mut_ptr(&mut self) -> *mut c_void {
            self.storage.as_mut_ptr().cast()
        }
    }

    impl Drop for ProcThreadAttributeList {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: `initialized` is true only after the Win32 API
                // accepted `storage`, and Delete is its matching teardown.
                unsafe {
                    DeleteProcThreadAttributeList(self.as_mut_ptr());
                }
            }
        }
    }

    /// Handle surface for one launched restricted-token command.
    pub(crate) struct WindowsSandboxChild {
        process: WindowsProcessHandle,
        job: Option<OwnedHandle>,
        stdin: Option<File>,
        stdout: Option<File>,
        stderr: Option<File>,
    }

    impl WindowsSandboxChild {
        pub(crate) fn take_stdio(&mut self) -> Option<(File, File, File)> {
            Some((self.stdin.take()?, self.stdout.take()?, self.stderr.take()?))
        }

        pub(crate) fn try_wait(&mut self) -> io::Result<Option<i32>> {
            // SAFETY: `process` is an owned process handle and a zero timeout
            // only queries whether it has entered the signaled state.
            let status = unsafe { WaitForSingleObject(self.process.raw(), 0) };
            if status == WAIT_OBJECT_0 {
                let code = self.exit_code()?;
                self.close_job();
                return Ok(Some(code));
            }
            if status == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(None)
        }

        fn exit_code(&self) -> io::Result<i32> {
            let mut code = 0u32;
            // SAFETY: `process` is a live owned handle and `code` is an
            // initialized out pointer for GetExitCodeProcess.
            if unsafe { GetExitCodeProcess(self.process.raw(), &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(code as i32)
        }

        pub(crate) fn terminate(&mut self) {
            let mut terminated = false;
            if let Some(job) = self.job.as_ref() {
                // SAFETY: `job` is the live JobObject that owns this process
                // tree; TerminateJobObject kills every member.
                if unsafe { TerminateJobObject(job.as_raw_handle(), SANDBOX_TIMEOUT_EXIT_CODE) }
                    != 0
                {
                    terminated = true;
                }
            }
            if !terminated {
                // SAFETY: `process` remains owned and valid until this sandbox
                // child is dropped.
                unsafe {
                    TerminateProcess(self.process.raw(), SANDBOX_TIMEOUT_EXIT_CODE);
                }
            }
            self.close_job();
        }

        /// Terminate any descendants left in the job and close the job handle.
        /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is the final kernel backstop.
        pub(crate) fn close_job(&mut self) {
            if let Some(job) = self.job.take() {
                // SAFETY: `job` is an owned JobObject handle. Killing its
                // residual members before closing guarantees descendants
                // cannot keep inherited stdio pipes open.
                unsafe {
                    TerminateJobObject(job.as_raw_handle(), 1);
                }
                drop(job);
            }
        }

        pub(crate) async fn wait(&mut self) -> io::Result<i32> {
            loop {
                if let Some(code) = self.try_wait()? {
                    return Ok(code);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    struct WindowsEnvironment {
        entries: BTreeMap<String, (OsString, OsString)>,
    }

    impl WindowsEnvironment {
        fn collect(exec_env: &ExecEnv) -> io::Result<Self> {
            let mut entries = BTreeMap::new();
            if !exec_env.clear_env {
                for (key, value) in std::env::vars_os() {
                    let key_text = key.to_string_lossy();
                    // Skip the CRT's hidden `=C:` drive-cwd variables and any
                    // malformed ambient entry instead of failing the launch.
                    if key_text.is_empty() || key_text.starts_with('=') || key_text.contains('\0') {
                        continue;
                    }
                    entries.insert(key_text.to_uppercase(), (key, value));
                }
            }
            for (key, value) in &exec_env.env {
                if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid Windows environment entry '{key}'"),
                    ));
                }
                entries.insert(
                    key.to_uppercase(),
                    (OsString::from(key), OsString::from(value)),
                );
            }
            Ok(Self { entries })
        }

        fn get(&self, name: &str) -> Option<&OsStr> {
            self.entries
                .get(&name.to_uppercase())
                .map(|(_, value)| value.as_os_str())
        }

        fn to_block(&self) -> io::Result<Vec<u16>> {
            let mut block = Vec::new();
            for (key, value) in self.entries.values() {
                let key_units: Vec<u16> = key.encode_wide().collect();
                let value_units: Vec<u16> = value.encode_wide().collect();
                if key_units.contains(&0) || value_units.contains(&0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Windows environment entry contains an embedded NUL",
                    ));
                }
                block.extend(key_units);
                block.push(u16::from(b'='));
                block.extend(value_units);
                block.push(0);
            }
            // The block ends with an extra NUL after the final string. An
            // empty block therefore still needs two NULs so it is a
            // well-formed (zero-entry) Unicode environment block.
            if block.is_empty() {
                block.push(0);
            }
            block.push(0);
            Ok(block)
        }
    }

    fn own_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: callers obtained `handle` from a successful Win32 creation
        // call and transfer sole ownership to the returned RAII guard.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn close_raw_handle(handle: HANDLE) {
        if !handle.is_null() {
            // SAFETY: `handle` was returned by a Win32 creation call and is
            // not wrapped elsewhere on this error-only cleanup path.
            unsafe {
                CloseHandle(handle);
            }
        }
    }

    fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let mut read: HANDLE = null_mut();
        let mut write: HANDLE = null_mut();
        // SAFETY: `attributes` is initialized and both out pointers are valid;
        // bInheritHandle makes the child ends inheritable for CreateProcess.
        if unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if read.is_null() || write.is_null() {
            close_raw_handle(read);
            close_raw_handle(write);
            return Err(io::Error::other(
                "CreatePipe succeeded without returning both handles",
            ));
        }
        // SAFETY: CreatePipe returned two valid, independently owned handles.
        let read = unsafe { OwnedHandle::from_raw_handle(read) };
        // SAFETY: same as above for the write end.
        let write = unsafe { OwnedHandle::from_raw_handle(write) };
        Ok((read, write))
    }

    fn set_non_inheritable(handle: &OwnedHandle) -> io::Result<()> {
        // SAFETY: `handle` is a live owned pipe handle; clearing only the
        // inheritance bit does not affect its validity.
        if unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn canonical_cwd(exec_env: &ExecEnv) -> io::Result<PathBuf> {
        let cwd = exec_env
            .spawn_cwd
            .canonicalize()
            .unwrap_or_else(|_| exec_env.spawn_cwd.clone());
        let cwd = crate::utils::util::strip_verbatim_prefix(&cwd);
        let absolute = if cwd.is_absolute() {
            cwd
        } else {
            std::env::current_dir()?.join(cwd)
        };
        if !absolute.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Windows sandbox working directory '{}' does not exist",
                    absolute.display()
                ),
            ));
        }
        Ok(absolute)
    }

    fn is_windows_batch_program(program: &Path) -> bool {
        program
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
            })
    }

    fn windows_cmd_program(environment: &WindowsEnvironment) -> PathBuf {
        let from_environment = environment
            .get("COMSPEC")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                environment
                    .get("SystemRoot")
                    .or_else(|| environment.get("WINDIR"))
                    .filter(|value| !value.is_empty())
                    .map(|root| Path::new(root).join("System32").join("cmd.exe"))
            });
        let from_host = std::env::var_os("COMSPEC")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("SystemRoot")
                    .or_else(|| std::env::var_os("WINDIR"))
                    .filter(|value| !value.is_empty())
                    .map(|root| Path::new(&root).join("System32").join("cmd.exe"))
            });
        from_environment
            .into_iter()
            .chain(from_host)
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| PathBuf::from("cmd.exe"))
    }

    fn prepare_windows_program(
        program: PathBuf,
        args: &[String],
        cwd: &Path,
        environment: &WindowsEnvironment,
    ) -> io::Result<(PathBuf, Vec<String>)> {
        if !is_windows_batch_program(&program) {
            return Ok((program, args.to_vec()));
        }
        let command_program = windows_cmd_program(environment);
        let command_text = command_program.to_string_lossy();
        let resolved_cmd = resolve_windows_program(&command_text, cwd, environment)?;
        let program_text = program.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows batch program path is not valid UTF-8",
            )
        })?;
        let escaped_program = crate::utils::shell_cmd::escape_windows_cmd_arg(program_text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let forwarded: Vec<OsString> = args.iter().map(OsString::from).collect();
        let batch_command =
            crate::utils::shell_cmd::format_windows_shell_command(&escaped_program, &forwarded)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        Ok((
            resolved_cmd,
            vec![
                "/V:OFF".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                batch_command,
            ],
        ))
    }

    fn resolve_windows_program(
        program: &str,
        cwd: &Path,
        environment: &WindowsEnvironment,
    ) -> io::Result<PathBuf> {
        let candidate = crate::utils::util::strip_verbatim_prefix(Path::new(program));
        if candidate.is_absolute() || program.contains(['\\', '/']) || program.contains(':') {
            let path = if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            };
            if path.is_file() {
                return absolute_program_path(path);
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Windows sandbox program '{}' was not found at '{}'",
                    program,
                    path.display()
                ),
            ));
        }

        let mut directories = Vec::new();
        // Prefer Windows' own system directories before PATH, matching the
        // safe part of CreateProcess search order and preventing a PATH shim
        // from shadowing cmd.exe/OS helpers.
        if let Some(root) = environment
            .get("SystemRoot")
            .or_else(|| environment.get("WINDIR"))
        {
            let root = PathBuf::from(root);
            directories.push(root.join("System32"));
            directories.push(root);
        }
        // A clean environment may omit SystemRoot/PATH. Executable lookup in
        // the host's standard OS directories does not leak secrets into the
        // child environment block.
        if let Some(root) = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .filter(|value| !value.is_empty())
        {
            let root = PathBuf::from(root);
            directories.push(root.join("System32"));
            directories.push(root);
        }
        if let Some(path_value) = environment.get("PATH") {
            directories.extend(std::env::split_paths(path_value));
        }

        let path_ext = environment
            .get("PATHEXT")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
        let extensions: Vec<String> = path_ext
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(str::to_string)
            .collect();
        let has_extension = Path::new(program).extension().is_some();

        for directory in directories {
            let direct = directory.join(program);
            if direct.is_file() {
                return absolute_program_path(direct);
            }
            if !has_extension {
                for extension in &extensions {
                    let candidate = directory.join(format!("{program}{extension}"));
                    if candidate.is_file() {
                        return absolute_program_path(candidate);
                    }
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Windows sandbox program '{program}' was not found on PATH"),
        ))
    }

    fn absolute_program_path(path: PathBuf) -> io::Result<PathBuf> {
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        let path = path.canonicalize().unwrap_or(path);
        Ok(crate::utils::util::strip_verbatim_prefix(&path))
    }

    fn wide_nul(value: &OsStr) -> io::Result<Vec<u16>> {
        let mut units: Vec<u16> = value.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows sandbox path contains an embedded NUL",
            ));
        }
        units.push(0);
        Ok(units)
    }

    fn push_quoted_arg(output: &mut Vec<u16>, arg: &OsStr) {
        let units: Vec<u16> = arg.encode_wide().collect();
        let needs_quotes =
            units.is_empty() || units.iter().any(|unit| matches!(*unit, 0x20 | 0x09 | 0x22));
        if !needs_quotes {
            output.extend_from_slice(&units);
            return;
        }

        output.push(u16::from(b'"'));
        let mut backslashes = 0usize;
        for unit in units {
            if unit == u16::from(b'\\') {
                backslashes += 1;
            } else if unit == u16::from(b'"') {
                for _ in 0..(backslashes * 2 + 1) {
                    output.push(u16::from(b'\\'));
                }
                output.push(unit);
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    output.push(u16::from(b'\\'));
                }
                output.push(unit);
                backslashes = 0;
            }
        }
        for _ in 0..(backslashes * 2) {
            output.push(u16::from(b'\\'));
        }
        output.push(u16::from(b'"'));
    }

    fn build_windows_command_line(program: &Path, args: &[String]) -> io::Result<Vec<u16>> {
        let mut line = Vec::new();
        push_quoted_arg(&mut line, program.as_os_str());
        let program_text = program.to_string_lossy();
        let raw_cmd_payload = windows_cmd_payload_arg_index(&program_text, args);
        for (index, arg) in args.iter().enumerate() {
            if arg.contains('\0') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Windows sandbox argument contains an embedded NUL",
                ));
            }
            line.push(u16::from(b' '));
            if raw_cmd_payload == Some(index) {
                // cmd.exe does not use CommandLineToArgvW quoting. `/S`
                // strips one outer quote pair around the `/C` payload, so
                // append the payload raw without MSVCRT backslash escaping.
                line.push(u16::from(b'"'));
                line.extend(arg.encode_utf16());
                line.push(u16::from(b'"'));
            } else {
                push_quoted_arg(&mut line, OsStr::new(arg));
            }
        }
        line.push(0);
        Ok(line)
    }

    /// Launch one command in a restricted-token, kill-on-close JobObject
    /// sandbox. Every setup failure returns an error before an unsandboxed
    /// launch can occur.
    pub(crate) fn spawn_windows_restricted_sandbox(
        exec_env: &ExecEnv,
    ) -> io::Result<WindowsSandboxChild> {
        let (program, args) = exec_env.command.split_first().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "missing command program")
        })?;
        let environment = WindowsEnvironment::collect(exec_env)?;
        let cwd = canonical_cwd(exec_env)?;
        let resolved_program = resolve_windows_program(program, &cwd, &environment)?;
        let (resolved_program, command_args) =
            prepare_windows_program(resolved_program, args, &cwd, &environment)?;
        let mut command_line = build_windows_command_line(&resolved_program, &command_args)?;
        let application_name = wide_nul(resolved_program.as_os_str())?;
        let current_directory = wide_nul(cwd.as_os_str())?;
        let environment_block = environment.to_block()?;

        // SAFETY: GetCurrentProcess returns a valid pseudo-handle that must not
        // be closed; OpenProcessToken writes a real token handle on success.
        let current_process = unsafe { GetCurrentProcess() };
        let mut raw_token: HANDLE = null_mut();
        // SAFETY: `current_process` is the current process pseudo-handle,
        // `raw_token` is a valid out pointer, and the requested access is what
        // CreateProcessAsUser needs to derive a restricted primary token.
        if unsafe {
            OpenProcessToken(
                current_process,
                TOKEN_ASSIGN_PRIMARY
                    | TOKEN_DUPLICATE
                    | TOKEN_QUERY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID,
                &mut raw_token,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let current_token = own_handle(raw_token)?;

        let mut raw_restricted: HANDLE = null_mut();
        // SAFETY: `current_token` is a live primary token; all optional arrays
        // are empty and `raw_restricted` is a valid out pointer.
        if unsafe {
            CreateRestrictedToken(
                current_token.as_raw_handle(),
                DISABLE_MAX_PRIVILEGE,
                0,
                null(),
                0,
                null(),
                0,
                null(),
                &mut raw_restricted,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let restricted_token = own_handle(raw_restricted)?;

        // SAFETY: null attributes/name create an anonymous JobObject and return
        // a new owned handle (or null on failure).
        let job = own_handle(unsafe { CreateJobObjectW(null(), null()) })?;
        let job_limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation:
                windows_sys::Win32::System::JobObjects::JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
            ..Default::default()
        };
        // SAFETY: `job` is live and `job_limits` is fully initialized for the
        // JobObjectExtendedLimitInformation class.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(job_limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let (stdin_child, stdin_parent) = create_pipe()?;
        set_non_inheritable(&stdin_parent)?;
        let (stdout_parent, stdout_child) = create_pipe()?;
        set_non_inheritable(&stdout_parent)?;
        let (stderr_parent, stderr_child) = create_pipe()?;
        set_non_inheritable(&stderr_parent)?;

        let inheritable_handles = [
            stdin_child.as_raw_handle(),
            stdout_child.as_raw_handle(),
            stderr_child.as_raw_handle(),
        ];
        let mut attributes = ProcThreadAttributeList::new(&inheritable_handles)?;
        let startup = STARTUPINFOEXW {
            StartupInfo: windows_sys::Win32::System::Threading::STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: stdin_child.as_raw_handle(),
                hStdOutput: stdout_child.as_raw_handle(),
                hStdError: stderr_child.as_raw_handle(),
                ..Default::default()
            },
            lpAttributeList: attributes.as_mut_ptr(),
        };

        let mut process_info = PROCESS_INFORMATION::default();
        // SAFETY: all pointers refer to live, NUL-terminated buffers for the
        // duration of the call; the handle-list attribute and its referenced
        // HANDLE array stay alive until CreateProcessAsUserW returns.
        let created = unsafe {
            CreateProcessAsUserW(
                restricted_token.as_raw_handle(),
                application_name.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment_block.as_ptr().cast(),
                current_directory.as_ptr(),
                std::ptr::addr_of!(startup.StartupInfo),
                &mut process_info,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        if process_info.hProcess.is_null() || process_info.hThread.is_null() {
            close_raw_handle(process_info.hProcess);
            close_raw_handle(process_info.hThread);
            return Err(io::Error::other(
                "CreateProcessAsUserW succeeded without returning process and thread handles",
            ));
        }
        // SAFETY: CreateProcessAsUserW succeeded and transferred ownership of
        // both handles to this function.
        let mut process = WindowsProcessHandle::new(unsafe {
            OwnedHandle::from_raw_handle(process_info.hProcess)
        });
        // SAFETY: same as above for the primary thread handle.
        let thread = unsafe { OwnedHandle::from_raw_handle(process_info.hThread) };

        // The child has already inherited these handles; close our copies so
        // parent-side pipe EOF follows child/process-tree exit.
        drop(attributes);
        drop(stdin_child);
        drop(stdout_child);
        drop(stderr_child);
        drop(restricted_token);
        drop(current_token);

        // SAFETY: `process` is suspended and both process/job handles are live.
        // Assignment before ResumeThread closes the fork-before-assign escape.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.raw()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `thread` is the owned primary thread handle of the suspended
        // child; ResumeThread returns the previous suspend count or u32::MAX.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        process.mark_running();
        drop(thread);

        Ok(WindowsSandboxChild {
            process,
            job: Some(job),
            stdin: Some(File::from(stdin_parent)),
            stdout: Some(File::from(stdout_parent)),
            stderr: Some(File::from(stderr_parent)),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn render(program: &str, args: &[&str]) -> String {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            let line = build_windows_command_line(Path::new(program), &args)
                .expect("build Windows command line");
            let mut line = line;
            line.pop();
            String::from_utf16(&line).expect("UTF-16 command line")
        }

        #[test]
        fn win32_command_line_quotes_backslashes_and_quotes() {
            assert_eq!(
                render(
                    r"C:\Program Files\libra.exe",
                    &["a b", "plain", "quote\"x", "tail\\"],
                ),
                r#""C:\Program Files\libra.exe" "a b" plain "quote\"x" tail\"#
            );
        }

        #[test]
        fn cmd_payload_is_appended_raw_after_c_slash() {
            assert_eq!(
                render(
                    r"C:\Windows\System32\cmd.exe",
                    &["/V:OFF", "/S", "/C", r#"echo "hello world""#],
                ),
                r#"C:\Windows\System32\cmd.exe /V:OFF /S /C "echo "hello world"""#
            );
        }
    }
}

/// Extra writable bind for export-style FD-pinned mounts (`source` may
/// differ from `destination`, e.g. `/proc/self/fd/N` → store).
/// The caller retains any `OwnedFd`; this type is paths only so
/// [`ExecEnv`] can stay `Clone`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritableBind {
    pub source: PathBuf,
    pub destination: PathBuf,
}

pub struct SandboxTransformRequest<'a> {
    pub spec: CommandSpec,
    pub policy: Option<&'a SandboxPolicy>,
    pub sandbox_policy_cwd: &'a Path,
    pub linux_sandbox_exe: Option<&'a PathBuf>,
    pub use_linux_sandbox_bwrap: bool,
    pub enforcement: SandboxEnforcement,
    pub deny_read_paths: &'a [PathBuf],
    /// Extra host paths to `--ro-bind` (HOME / XDG / binary parent).
    /// Empty for AgentRuntime. Seatbelt ignores this (global file-read*).
    pub extra_ro_bind_paths: &'a [PathBuf],
    /// Extra writable binds; empty default. Bwrap emits `--bind src dest`;
    /// seatbelt allows `file-write*` on each destination.
    pub writable_binds: &'a [WritableBind],
    /// Explicit trusted bwrap path. When `Some`, Linux transform consumes
    /// this path only — no `LIBRA_BWRAP_BINARY` / PATH rediscovery and no
    /// `linux_sandbox_exe` helper protocol. Missing or user-writable →
    /// [`SandboxTransformError::EnforcementFailed`].
    pub trusted_bwrap_exe: Option<&'a Path>,
    /// Optional seccomp BPF policy file path. When set on Linux
    /// and the built-in bwrap path is selected,
    /// [`create_bwrap_command_args_with_seccomp`] adds
    /// `--seccomp <fd>` to the bwrap args and
    /// `install_seccomp_policy_pre_exec` opens the file in the
    /// child to populate that FD. Ignored on non-Linux and when
    /// the external helper path is taken (the helper has its own
    /// seccomp story).
    pub seccomp_policy_path: Option<&'a Path>,
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxTransformError {
    #[error("missing command program")]
    MissingProgram,
    #[error("failed to serialize sandbox policy for linux sandbox: {0}")]
    LinuxPolicySerialize(#[from] serde_json::Error),
    #[error("missing linux sandbox executable path")]
    MissingLinuxSandboxExecutable,
    /// Legacy compatibility variant retained for callers that match the
    /// error exhaustively. Windows transforms now select the native
    /// restricted-token + JobObject backend instead of returning this.
    #[error("windows restricted sandbox is not implemented yet")]
    WindowsSandboxNotImplemented,
    #[error("sandboxed command execution is not supported on this platform")]
    UnsupportedPlatform,
    #[error("sandbox enforcement failed: {reason}")]
    EnforcementFailed { reason: String },
    /// `NetworkAccess::Allowlist` was requested but the
    /// per-allowlist proxy is unavailable, and
    /// [`SandboxEnforcement::Required`] forbids degrading to
    /// `Denied`. Surfaced ahead of Phase 7's full proxy wire-up so
    /// the runtime has a stable error shape to fail closed with — see
    /// `docs/development/commands/sandbox.md` §7.4 line 341.
    ///
    /// `reason` carries an actionable hint (which proxy backend was
    /// expected, why it didn't start, etc.) so users can recover
    /// without having to re-derive the failure from the surrounding
    /// transform context. Audit consumers may surface this verbatim
    /// in the `ToolInvocation[E]` evidence record.
    #[error("network enforcement failed: {reason}")]
    NetworkEnforcementFailed { reason: String },
    #[error(transparent)]
    InvalidPolicy(#[from] SandboxPolicyError),
}

#[derive(Default)]
pub struct SandboxManager;

impl SandboxManager {
    pub fn new() -> Self {
        Self
    }

    pub fn select_initial(
        &self,
        policy: Option<&SandboxPolicy>,
        permissions: SandboxPermissions,
    ) -> SandboxType {
        if permissions.requires_escalated_permissions() {
            return SandboxType::None;
        }

        let Some(policy) = policy else {
            return SandboxType::None;
        };

        if matches!(
            policy,
            SandboxPolicy::DangerFullAccess | SandboxPolicy::ExternalSandbox { .. }
        ) {
            return SandboxType::None;
        }

        #[cfg(target_os = "macos")]
        {
            SandboxType::MacosSeatbelt
        }
        #[cfg(target_os = "linux")]
        {
            SandboxType::LinuxSeccomp
        }
        #[cfg(target_os = "windows")]
        {
            SandboxType::WindowsRestrictedToken
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            SandboxType::None
        }
    }

    pub fn transform(
        &self,
        request: SandboxTransformRequest<'_>,
    ) -> Result<ExecEnv, SandboxTransformError> {
        let SandboxTransformRequest {
            spec,
            policy,
            sandbox_policy_cwd,
            linux_sandbox_exe,
            use_linux_sandbox_bwrap,
            enforcement,
            deny_read_paths,
            extra_ro_bind_paths,
            writable_binds,
            trusted_bwrap_exe,
            seccomp_policy_path,
        } = request;
        let seccomp_policy_path_for_transform = seccomp_policy_path.map(|p| p.to_path_buf());

        #[cfg(not(target_os = "linux"))]
        let _ = use_linux_sandbox_bwrap;
        #[cfg(not(target_os = "linux"))]
        let _ = linux_sandbox_exe;
        #[cfg(not(target_os = "linux"))]
        let _ = trusted_bwrap_exe;
        #[cfg(not(target_os = "macos"))]
        let _ = deny_read_paths;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = extra_ro_bind_paths;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = writable_binds;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = sandbox_policy_cwd;

        if spec.program.is_empty() {
            return Err(SandboxTransformError::MissingProgram);
        }

        if !spec.sandbox_permissions.requires_escalated_permissions()
            && let Some(policy) = policy
        {
            policy.validate_writable_roots_with_cwd(sandbox_policy_cwd)?;
        }

        let network_access_mode = match policy {
            Some(policy) => network_access_mode_for_policy(policy),
            None => NetworkAccessMode::Full,
        };
        let (allowlist_proxy, allowlist_proxy_error) = match policy {
            Some(policy) => match allowlist_proxy_from_policy(policy) {
                Ok(proxy) => (proxy, None),
                Err(reason) => (None, Some(reason)),
            },
            None => (None, None),
        };

        let network_proxy_selection = match network_access_mode {
            NetworkAccessMode::Allowlist => {
                if let Some(reason) = allowlist_proxy_error {
                    match proxy_enforcement_from_sandbox(enforcement) {
                        ProxyEnforcement::Required => NetworkProxySelection::Reject {
                            reason: format!(
                                "NetworkAccess::Allowlist requested but the per-allowlist proxy is unavailable: {reason}; SandboxEnforcement::Required forbids degrading to Denied",
                            ),
                        },
                        ProxyEnforcement::PreferStrict => NetworkProxySelection::DegradeToDenied {
                            reason: format!(
                                "NetworkAccess::Allowlist requested but proxy unavailable: {reason}; degrading to Denied under SandboxEnforcement::PreferStrict",
                            ),
                        },
                        ProxyEnforcement::BestEffort => NetworkProxySelection::DegradeToDenied {
                            reason: format!(
                                "NetworkAccess::Allowlist requested but proxy unavailable: {reason}; silently degrading to Denied under SandboxEnforcement::BestEffort",
                            ),
                        },
                    }
                } else {
                    select_network_proxy(
                        network_access_mode,
                        allowlist_proxy
                            .as_ref()
                            .map(|proxy| proxy as &dyn NetworkProxy),
                        proxy_enforcement_from_sandbox(enforcement),
                    )
                }
            }
            _ => select_network_proxy(
                network_access_mode,
                allowlist_proxy
                    .as_ref()
                    .map(|proxy| proxy as &dyn NetworkProxy),
                proxy_enforcement_from_sandbox(enforcement),
            ),
        };

        let enable_allowlist_proxy =
            matches!(network_proxy_selection, NetworkProxySelection::Proxy(_))
                && network_access_mode == NetworkAccessMode::Allowlist;
        let allowlist_proxy_services = if enable_allowlist_proxy {
            allowlist_proxy
                .as_ref()
                .map(|proxy| proxy.services().to_vec())
        } else {
            None
        };

        let disable_network = match network_proxy_selection {
            NetworkProxySelection::Reject { reason } => {
                return Err(SandboxTransformError::NetworkEnforcementFailed { reason });
            }
            NetworkProxySelection::DegradeToDenied { reason } => {
                tracing::warn!(reason = %reason, "degraded allowlist network to denied");
                true
            }
            NetworkProxySelection::Proxy(_) => {
                matches!(network_access_mode, NetworkAccessMode::Denied)
            }
        };

        let mut env = spec.env;
        if disable_network {
            env.insert(
                LIBRA_SANDBOX_NETWORK_DISABLED_ENV_VAR.to_string(),
                "1".to_string(),
            );
        }

        let mut command = Vec::with_capacity(1 + spec.args.len());
        command.push(spec.program.clone());
        command.extend(spec.args.clone());

        let sandbox = self.select_initial(policy, spec.sandbox_permissions);
        if matches!(sandbox, SandboxType::None)
            && enforcement.requires_effective_sandbox()
            && internal_sandbox_required(policy, spec.sandbox_permissions)
        {
            return Err(SandboxTransformError::EnforcementFailed {
                reason: "sandbox enforcement is required, but this platform has no supported internal sandbox backend for the selected policy".to_string(),
            });
        }

        // Rebound only by the Linux bwrap branch below; immutable elsewhere.
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut protected_mount_cleanup_paths = Vec::new();
        let (command, arg0, effective_sandbox) = match sandbox {
            SandboxType::None => (command, None, SandboxType::None),
            SandboxType::MacosSeatbelt => {
                #[cfg(target_os = "macos")]
                {
                    let policy = policy.ok_or(SandboxTransformError::UnsupportedPlatform)?;
                    let mut seatbelt_args = create_seatbelt_command_args(
                        command,
                        network_access_mode,
                        policy,
                        sandbox_policy_cwd,
                        deny_read_paths,
                        extra_ro_bind_paths,
                        writable_binds,
                    );
                    let mut full = Vec::with_capacity(1 + seatbelt_args.len());
                    full.push(MACOS_PATH_TO_SEATBELT_EXECUTABLE.to_string());
                    full.append(&mut seatbelt_args);
                    (full, None, SandboxType::MacosSeatbelt)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    return Err(SandboxTransformError::UnsupportedPlatform);
                }
            }
            SandboxType::LinuxSeccomp => {
                #[cfg(target_os = "linux")]
                {
                    let policy = policy.ok_or(SandboxTransformError::UnsupportedPlatform)?;
                    if let Some(trusted) = trusted_bwrap_exe {
                        let bwrap_path = validate_injected_trusted_bwrap(trusted)?;
                        let seccomp_fd = if seccomp_policy_path_for_transform.is_some() {
                            Some(SECCOMP_POLICY_FD)
                        } else {
                            None
                        };
                        let mut bwrap_args = create_bwrap_command_args_with_seccomp(
                            command,
                            network_access_mode,
                            policy,
                            sandbox_policy_cwd,
                            deny_read_paths,
                            extra_ro_bind_paths,
                            writable_binds,
                            seccomp_fd,
                        );
                        protected_mount_cleanup_paths =
                            protected_mount_cleanup_paths_from_bwrap_args(&bwrap_args);
                        let mut full = Vec::with_capacity(1 + bwrap_args.len());
                        full.push(bwrap_path.to_string_lossy().into_owned());
                        full.append(&mut bwrap_args);
                        tracing::info!(
                            bwrap = %bwrap_path.display(),
                            seccomp = ?seccomp_policy_path_for_transform.as_deref(),
                            "using injected trusted_bwrap_exe (no PATH / LIBRA_BWRAP_BINARY rediscovery)",
                        );
                        (
                            full,
                            Some("libra-linux-sandbox-bwrap".to_string()),
                            SandboxType::LinuxSeccomp,
                        )
                    } else if let Some(linux_sandbox_exe) = linux_sandbox_exe {
                        let mut sandbox_args = create_linux_sandbox_command_args(
                            command,
                            policy,
                            sandbox_policy_cwd,
                            use_linux_sandbox_bwrap,
                        )?;
                        let mut full = Vec::with_capacity(1 + sandbox_args.len());
                        full.push(linux_sandbox_exe.to_string_lossy().to_string());
                        full.append(&mut sandbox_args);
                        (
                            full,
                            Some("libra-linux-sandbox".to_string()),
                            SandboxType::LinuxSeccomp,
                        )
                    } else if let Some(bwrap_path) = locate_bwrap_binary() {
                        // OC-Phase 7 P0 #2 + #3: built-in bwrap
                        // real-execution path with optional seccomp
                        // BPF policy injection. The bwrap command is
                        // constructed via
                        // `create_bwrap_command_args_with_seccomp` so
                        // `--seccomp <SECCOMP_POLICY_FD>` is appended
                        // when a policy file is configured. The
                        // matching `pre_exec` hook in
                        // `ExecEnv::into_command` opens the file in
                        // the child to populate the FD. See
                        // `docs/development/commands/sandbox.md` line 19 for
                        // the doc contract.
                        let seccomp_fd = if seccomp_policy_path_for_transform.is_some() {
                            Some(SECCOMP_POLICY_FD)
                        } else {
                            None
                        };
                        let mut bwrap_args = create_bwrap_command_args_with_seccomp(
                            command,
                            network_access_mode,
                            policy,
                            sandbox_policy_cwd,
                            deny_read_paths,
                            extra_ro_bind_paths,
                            writable_binds,
                            seccomp_fd,
                        );
                        protected_mount_cleanup_paths =
                            protected_mount_cleanup_paths_from_bwrap_args(&bwrap_args);
                        let mut full = Vec::with_capacity(1 + bwrap_args.len());
                        full.push(bwrap_path.to_string_lossy().into_owned());
                        full.append(&mut bwrap_args);
                        tracing::info!(
                            bwrap = %bwrap_path.display(),
                            seccomp = ?seccomp_policy_path_for_transform.as_deref(),
                            "using built-in bwrap sandbox (LIBRA_LINUX_SANDBOX_EXE unset; helper-less path)",
                        );
                        (
                            full,
                            Some("libra-linux-sandbox-bwrap".to_string()),
                            SandboxType::LinuxSeccomp,
                        )
                    } else {
                        if enforcement.requires_effective_sandbox() {
                            return Err(SandboxTransformError::EnforcementFailed {
                                reason: "Linux sandbox enforcement is required, but LIBRA_LINUX_SANDBOX_EXE is not configured and `bwrap` was not found on PATH; install bubblewrap (apt install bubblewrap / dnf install bubblewrap) or set LIBRA_LINUX_SANDBOX_EXE to the helper path".to_string(),
                            });
                        }
                        tracing::warn!(
                            "linux sandbox executable not configured and bwrap not on PATH; running command without linux sandbox"
                        );
                        (command, None, SandboxType::None)
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err(SandboxTransformError::UnsupportedPlatform);
                }
            }
            SandboxType::WindowsRestrictedToken => {
                #[cfg(target_os = "windows")]
                {
                    // The restricted-token + JobObject backend spawns the
                    // command itself; it does not rewrite argv through a
                    // helper executable. Failures during token/job/process
                    // setup are propagated by the spawn path below, never
                    // degraded to an unsandboxed launch.
                    (command, None, SandboxType::WindowsRestrictedToken)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    return Err(SandboxTransformError::UnsupportedPlatform);
                }
            }
        };

        let spawn_cwd = spawn_cwd_for_command(&command, &spec.cwd);

        Ok(ExecEnv {
            command,
            cwd: spec.cwd,
            spawn_cwd,
            env,
            clear_env: spec.clear_env,
            stdin: spec.stdin,
            timeout_ms: spec.timeout_ms,
            sandbox: effective_sandbox,
            sandbox_permissions: spec.sandbox_permissions,
            justification: spec.justification,
            arg0,
            new_session: matches!(
                effective_sandbox,
                SandboxType::MacosSeatbelt | SandboxType::LinuxSeccomp
            ),
            allowlist_proxy_services,
            protected_mount_cleanup_paths,
            seccomp_policy_path: seccomp_policy_path_for_transform,
        })
    }
}

fn spawn_cwd_for_command(command: &[String], cwd: &Path) -> PathBuf {
    #[cfg(test)]
    {
        if is_test_shell_command(command) {
            return PathBuf::from(env!("LIBRA_WORKSPACE_ROOT"));
        }
    }
    #[cfg(not(test))]
    {
        let _ = command;
    }

    cwd.to_path_buf()
}

#[cfg(test)]
fn is_test_shell_command(command: &[String]) -> bool {
    matches!(command, [program, flag, _] if flag == "-c" && is_test_shell_program(program))
}

#[cfg(test)]
fn is_test_shell_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "sh" | "bash" | "zsh"))
}

fn internal_sandbox_required(
    policy: Option<&SandboxPolicy>,
    permissions: SandboxPermissions,
) -> bool {
    if permissions.requires_escalated_permissions() {
        return false;
    }

    matches!(
        policy,
        Some(SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. })
    )
}

fn network_access_mode_for_policy(policy: &SandboxPolicy) -> NetworkAccessMode {
    match policy {
        SandboxPolicy::DangerFullAccess => NetworkAccessMode::Full,
        SandboxPolicy::ReadOnly => NetworkAccessMode::Denied,
        SandboxPolicy::ExternalSandbox { network_access, .. } => {
            if network_access.is_full() {
                NetworkAccessMode::Full
            } else if network_access.is_allowlist() {
                NetworkAccessMode::Allowlist
            } else {
                NetworkAccessMode::Denied
            }
        }
        SandboxPolicy::WorkspaceWrite { network_access, .. } => {
            if network_access.is_full() {
                NetworkAccessMode::Full
            } else if network_access.is_allowlist() {
                NetworkAccessMode::Allowlist
            } else {
                NetworkAccessMode::Denied
            }
        }
    }
}

fn proxy_enforcement_from_sandbox(enforcement: SandboxEnforcement) -> ProxyEnforcement {
    match enforcement {
        SandboxEnforcement::Required => ProxyEnforcement::Required,
        SandboxEnforcement::PreferStrict => ProxyEnforcement::PreferStrict,
        SandboxEnforcement::BestEffort => ProxyEnforcement::BestEffort,
    }
}

#[cfg(target_os = "linux")]
fn create_linux_sandbox_command_args(
    command: Vec<String>,
    sandbox_policy: &SandboxPolicy,
    sandbox_policy_cwd: &Path,
    use_bwrap_sandbox: bool,
) -> Result<Vec<String>, SandboxTransformError> {
    let mut args = vec![
        "--sandbox-policy-cwd".to_string(),
        sandbox_policy_cwd.to_string_lossy().to_string(),
        "--sandbox-policy".to_string(),
        serde_json::to_string(sandbox_policy)?,
    ];
    if use_bwrap_sandbox {
        args.push("--use-bwrap-sandbox".to_string());
    }
    args.push("--".to_string());
    args.extend(command);
    Ok(args)
}

pub fn create_bwrap_command_args(
    command: Vec<String>,
    network_access_mode: NetworkAccessMode,
    sandbox_policy: &SandboxPolicy,
    sandbox_policy_cwd: &Path,
    deny_read_paths: &[PathBuf],
) -> Vec<String> {
    create_bwrap_command_args_with_seccomp(
        command,
        network_access_mode,
        sandbox_policy,
        sandbox_policy_cwd,
        deny_read_paths,
        &[],
        &[],
        None,
    )
}

/// `create_bwrap_command_args` plus optional `--seccomp <fd>`
/// wiring. When `seccomp_fd` is `Some(fd)`, the argument vector
/// includes `--seccomp <fd>` so bwrap loads the BPF policy from
/// the inherited file descriptor. The caller is responsible for
/// keeping the FD open across exec — see
/// `install_seccomp_policy_pre_exec`.
#[allow(clippy::too_many_arguments)] // extra_ro_bind + writable_binds are the SBX-02 export seam
pub fn create_bwrap_command_args_with_seccomp(
    command: Vec<String>,
    network_access_mode: NetworkAccessMode,
    sandbox_policy: &SandboxPolicy,
    sandbox_policy_cwd: &Path,
    deny_read_paths: &[PathBuf],
    extra_ro_bind_paths: &[PathBuf],
    writable_binds: &[WritableBind],
    seccomp_fd: Option<i32>,
) -> Vec<String> {
    let mut args = vec![
        "--unshare-all".to_string(),
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
    ];
    if let Some(fd) = seccomp_fd {
        args.push("--seccomp".to_string());
        args.push(fd.to_string());
    }
    if matches!(
        network_access_mode,
        NetworkAccessMode::Full | NetworkAccessMode::Allowlist
    ) {
        args.push("--share-net".to_string());
    } else {
        args.push("--unshare-net".to_string());
    }

    args.extend([
        "--proc".to_string(),
        "/proc".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ]);

    for path in bwrap_read_only_host_paths() {
        push_bwrap_mount(&mut args, "--ro-bind", &path);
    }

    let writable_roots = sandbox_policy.get_writable_roots_with_cwd(sandbox_policy_cwd);
    if writable_roots.is_empty() {
        push_bwrap_mount(&mut args, "--ro-bind", sandbox_policy_cwd);
    } else {
        for writable_root in writable_roots {
            push_bwrap_tmp_mount_parents(&mut args, &writable_root.root);
            push_bwrap_mount(&mut args, "--bind", &writable_root.root);
            for read_only_subpath in writable_root.read_only_subpaths {
                push_bwrap_read_only_subpath(&mut args, &read_only_subpath);
            }
        }
    }

    for path in extra_ro_bind_paths {
        push_bwrap_mount(&mut args, "--ro-bind", path);
    }
    for bind in writable_binds {
        args.push("--bind".to_string());
        args.push(bind.source.to_string_lossy().into_owned());
        args.push(bind.destination.to_string_lossy().into_owned());
    }

    for path in deny_read_paths {
        args.push("--tmpfs".to_string());
        args.push(path.to_string_lossy().into_owned());
    }

    args.push("--".to_string());
    args.extend(command);
    args
}

/// Bubblewrap starts with an empty tmpfs at `/tmp`, so an exact writable root
/// nested below `/tmp` has no destination path for `--bind`. Recreate only the
/// directory chain needed by that mount; never bind the host's whole `/tmp`.
fn push_bwrap_tmp_mount_parents(args: &mut Vec<String>, root: &Path) {
    // Exact writable files are used for narrowly-scoped metadata exceptions
    // (for example a commit message beneath an otherwise read-only `.libra`).
    // Their parent is already provided by an earlier directory root; creating
    // the file path as a directory would make the later bind fail.
    if !root.is_dir() {
        return;
    }
    let slash_tmp = Path::new("/tmp");
    let Ok(relative) = root.strip_prefix(slash_tmp) else {
        return;
    };
    let mut destination = slash_tmp.to_path_buf();
    for component in relative.components() {
        destination.push(component.as_os_str());
        args.push("--dir".to_string());
        args.push(destination.to_string_lossy().into_owned());
    }
}

/// Keep a metadata path read-only even when it does not exist yet. Skipping an
/// absent path would let an untrusted command create it beneath the writable
/// workspace root. An empty read-only tmpfs reserves the name without exposing
/// host contents; existing paths retain their real contents through a read-only
/// bind. Unexpected metadata errors deliberately choose the bind path so bwrap
/// fails closed instead of silently dropping the protection.
fn push_bwrap_read_only_subpath(args: &mut Vec<String>, path: &Path) {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let path = path.to_string_lossy().into_owned();
            args.push("--tmpfs".to_string());
            args.push(path.clone());
            args.push("--remount-ro".to_string());
            args.push(path);
        }
        Ok(_) | Err(_) => push_bwrap_mount(args, "--ro-bind", path),
    }
}

/// Extract only the synthetic empty mounts emitted by
/// [`push_bwrap_read_only_subpath`]. Other `--tmpfs` arguments, including the
/// private `/tmp` and sensitive-read masks, are not host mountpoint artifacts.
#[cfg(target_os = "linux")]
fn protected_mount_cleanup_paths_from_bwrap_args(args: &[String]) -> Vec<PathBuf> {
    args.windows(4)
        .filter(|window| {
            window[0] == "--tmpfs" && window[2] == "--remount-ro" && window[1] == window[3]
        })
        .map(|window| PathBuf::from(&window[1]))
        .collect()
}

/// Validate an explicitly injected `trusted_bwrap_exe`: must resolve to a
/// regular file whose path components are not writable by the current user.
/// Does **not** consult `LIBRA_BWRAP_BINARY` or `PATH`.
#[cfg(target_os = "linux")]
fn validate_injected_trusted_bwrap(path: &Path) -> Result<PathBuf, SandboxTransformError> {
    let canonical =
        std::fs::canonicalize(path).map_err(|err| SandboxTransformError::EnforcementFailed {
            reason: format!(
                "trusted_bwrap_exe {} cannot be resolved: {err}",
                path.display()
            ),
        })?;
    let mut component: Option<&Path> = Some(canonical.as_path());
    while let Some(current) = component {
        let meta =
            std::fs::metadata(current).map_err(|err| SandboxTransformError::EnforcementFailed {
                reason: format!("trusted_bwrap_exe cannot stat {}: {err}", current.display()),
            })?;
        if current == canonical.as_path() && !meta.is_file() {
            return Err(SandboxTransformError::EnforcementFailed {
                reason: format!(
                    "trusted_bwrap_exe {} is not a regular file",
                    canonical.display()
                ),
            });
        }
        if injected_bwrap_modifiable_by_current_user(&meta)
            || injected_bwrap_path_writable_effective(current)
        {
            return Err(SandboxTransformError::EnforcementFailed {
                reason: format!(
                    "trusted_bwrap_exe path component {} is writable by the current user; refusing (fail-closed)",
                    current.display()
                ),
            });
        }
        component = current.parent();
    }
    Ok(canonical)
}

#[cfg(target_os = "linux")]
fn injected_bwrap_modifiable_by_current_user(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let mode = meta.mode();
    if mode & 0o022 != 0 {
        return true;
    }
    // SAFETY: geteuid is always successful.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        return meta.uid() != 0 && mode & 0o200 != 0;
    }
    meta.uid() == euid && mode & 0o200 != 0
}

/// POSIX ACL / LSM-aware writability: `faccessat(AT_EACCESS, W_OK)` uses the
/// effective credentials, so an ACL grant is not missed by mode-bit checks.
/// Errors other than EACCES/EPERM/EROFS fail **closed** (treat as writable).
#[cfg(target_os = "linux")]
fn injected_bwrap_path_writable_effective(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    loop {
        // SAFETY: `c_path` is a valid C string; AT_EACCESS consults euid.
        let rc = unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                libc::W_OK,
                libc::AT_EACCESS,
            )
        };
        if rc == 0 {
            return true;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EACCES | libc::EPERM | libc::EROFS) => return false,
            _ => return true,
        }
    }
}

/// Locate `bwrap` on the host PATH and return the resolved
/// absolute path. Used by the built-in (helper-less) Linux
/// sandbox path in [`SandboxManager::transform`] — when
/// `LIBRA_LINUX_SANDBOX_EXE` is unset, the runtime falls back to
/// constructing a `bwrap …` command directly via
/// [`create_bwrap_command_args`].
///
/// The first non-empty `PATH` entry that contains an executable
/// `bwrap` file wins. The probe is intentionally **not** cached:
/// `which`-style discovery is cheap (one stat per PATH entry,
/// typically <10 lookups) and a stale cache would mislead a user
/// that just installed bubblewrap mid-session. Tests that need a
/// deterministic answer can set `LIBRA_BWRAP_BINARY` to bypass
/// the PATH walk entirely.
///
/// Returns `None` on non-Linux platforms (the built-in bwrap
/// path is Linux-only) or when no `bwrap` is reachable. Callers
/// must handle the `None` case before deciding whether to fail
/// closed or fall back to the unsandboxed path.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn locate_bwrap_binary() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("LIBRA_BWRAP_BINARY") {
        let path = PathBuf::from(override_path);
        if path.is_absolute() && path.exists() {
            return Some(path);
        }
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let path_env = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("bwrap");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// `true` when `path` exists, is a regular file, and the
/// owner/group/world execute bit is set. Used by
/// [`locate_bwrap_binary`] to filter PATH entries that exist as
/// names but are not invocable (a hand-edited symlink, a stale
/// init artifact, etc.).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return false,
        };
        if !metadata.is_file() {
            return false;
        }
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn bwrap_read_only_host_paths() -> Vec<PathBuf> {
    [
        "/bin",
        "/usr",
        "/lib",
        "/lib64",
        "/etc/hosts",
        "/etc/resolv.conf",
        "/etc/ssl",
        "/etc/ca-certificates",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|path| path.exists())
    .collect()
}

fn push_bwrap_mount(args: &mut Vec<String>, flag: &str, path: &Path) {
    let path = path.to_string_lossy().into_owned();
    args.push(flag.to_string());
    args.push(path.clone());
    args.push(path);
}

#[cfg(target_os = "macos")]
fn create_seatbelt_command_args(
    command: Vec<String>,
    network_access_mode: NetworkAccessMode,
    sandbox_policy: &SandboxPolicy,
    sandbox_policy_cwd: &Path,
    deny_read_paths: &[PathBuf],
    extra_ro_bind_paths: &[PathBuf],
    writable_binds: &[WritableBind],
) -> Vec<String> {
    const SEATBELT_BASE_POLICY: &str = include_str!("seatbelt_base_policy.sbpl");
    const SEATBELT_NETWORK_POLICY: &str = include_str!("seatbelt_network_policy.sbpl");

    // Extra ro-bind paths are an intent record only: seatbelt already
    // allows global file-read*. Do not emit additional read segments.
    let _ = extra_ro_bind_paths;

    let extra_write_dests: Vec<PathBuf> = writable_binds
        .iter()
        .map(|bind| bind.destination.clone())
        .collect();
    let (file_write_policy, file_write_params) =
        build_macos_file_write_policy(sandbox_policy, sandbox_policy_cwd, &extra_write_dests);
    let file_read_policy = "; allow read-only file operations\n(allow file-read*)";
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let (sensitive_read_policy, sensitive_read_params) =
        build_macos_sensitive_read_policy(home.as_deref(), deny_read_paths);
    let network_policy = match network_access_mode {
        NetworkAccessMode::Full => SEATBELT_NETWORK_POLICY,
        NetworkAccessMode::Allowlist => {
            r#"
; allow sandboxed tools to reach Libra's loopback allowlist proxy only.
(allow network-outbound (remote ip "127.0.0.1:*"))
(allow network-outbound (remote ip "::1:*"))
"#
        }
        NetworkAccessMode::Denied => "",
    };
    let full_policy = format!(
        "{SEATBELT_BASE_POLICY}\n{file_read_policy}\n{sensitive_read_policy}{file_write_policy}\n{network_policy}"
    );

    let mut seatbelt_args = vec!["-p".to_string(), full_policy];
    let dir_params = [file_write_params, sensitive_read_params, macos_dir_params()].concat();
    seatbelt_args.extend(
        dir_params
            .into_iter()
            .map(|(key, value)| format!("-D{key}={}", value.to_string_lossy())),
    );
    seatbelt_args.push("--".to_string());
    seatbelt_args.extend(command);
    seatbelt_args
}

#[cfg(target_os = "macos")]
fn build_macos_sensitive_read_policy(
    home: Option<&Path>,
    deny_read_paths: &[PathBuf],
) -> (String, Vec<(String, PathBuf)>) {
    let mut paths = sensitive_read_paths(home);
    for path in deny_read_paths {
        if !paths.iter().any(|existing| existing == path) {
            paths.push(path.clone());
        }
    }
    let mut params = Vec::with_capacity(paths.len());
    let mut policy = String::from("; deny sensitive host credential reads\n");

    for (index, path) in paths.into_iter().enumerate() {
        let param = format!("SENSITIVE_READ_{index}");
        params.push((param.clone(), path));
        policy.push_str(&format!(
            "(deny file-read* (subpath (param \"{param}\")))\n"
        ));
    }

    (policy, params)
}

#[cfg(target_os = "macos")]
fn build_macos_file_write_policy(
    policy: &SandboxPolicy,
    cwd: &Path,
    extra_write_dests: &[PathBuf],
) -> (String, Vec<(String, PathBuf)>) {
    if policy.has_full_disk_write_access() {
        return (
            r#"(allow file-write* (regex #"^/"))"#.to_string(),
            Vec::new(),
        );
    }

    let writable_roots = policy.get_writable_roots_with_cwd(cwd);
    let mut writable_folder_policies = Vec::new();
    let mut file_write_params = Vec::new();

    for (index, writable_root) in writable_roots.iter().enumerate() {
        let canonical_root = writable_root
            .root
            .canonicalize()
            .unwrap_or_else(|_| writable_root.root.clone());
        let root_param = format!("WRITABLE_ROOT_{index}");
        file_write_params.push((root_param.clone(), canonical_root));

        if writable_root.read_only_subpaths.is_empty() {
            writable_folder_policies.push(format!("(subpath (param \"{root_param}\"))"));
            continue;
        }

        let mut require_parts = vec![format!("(subpath (param \"{root_param}\"))")];
        for (subpath_index, read_only_subpath) in
            writable_root.read_only_subpaths.iter().enumerate()
        {
            let canonical_read_only_subpath = read_only_subpath
                .canonicalize()
                .unwrap_or_else(|_| read_only_subpath.clone());
            let read_only_param = format!("WRITABLE_ROOT_{index}_RO_{subpath_index}");
            file_write_params.push((read_only_param.clone(), canonical_read_only_subpath));
            require_parts.push(format!(
                "(require-not (subpath (param \"{read_only_param}\")))"
            ));
        }
        writable_folder_policies.push(format!("(require-all {} )", require_parts.join(" ")));
    }

    let mut ioctl_folder_policies = Vec::new();
    for (bind_index, dest) in extra_write_dests.iter().enumerate() {
        let canonical_dest = dest.canonicalize().unwrap_or_else(|_| dest.clone());
        let dest_param = format!("WRITABLE_BIND_{bind_index}");
        file_write_params.push((dest_param.clone(), canonical_dest));
        let clause = format!("(subpath (param \"{dest_param}\"))");
        writable_folder_policies.push(clause.clone());
        // file-ioctl only on export writable-binds (SQLite F_FULLFSYNC),
        // never on WorkspaceWrite roots which may include host /tmp.
        ioctl_folder_policies.push(clause);
    }

    if writable_folder_policies.is_empty() {
        ("".to_string(), file_write_params)
    } else {
        let folders = writable_folder_policies.join(" ");
        let mut policy = format!("(allow file-write*\n{folders}\n)");
        if !ioctl_folder_policies.is_empty() {
            policy.push_str(&format!(
                "\n(allow file-ioctl\n{}\n)",
                ioctl_folder_policies.join(" ")
            ));
        }
        (policy, file_write_params)
    }
}

#[cfg(target_os = "macos")]
fn macos_dir_params() -> Vec<(String, PathBuf)> {
    if let Some(path) = std::env::var_os("DARWIN_USER_CACHE_DIR")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok().or(Some(path)))
    {
        return vec![("DARWIN_USER_CACHE_DIR".to_string(), path)];
    }

    if let Some(path) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Library").join("Caches"))
        .and_then(|path| path.canonicalize().ok().or(Some(path)))
    {
        return vec![("DARWIN_USER_CACHE_DIR".to_string(), path)];
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{super::NetworkAccess, *};
    #[cfg(target_os = "windows")]
    use crate::sandbox::{SandboxRuntimeConfig, ToolSandboxContext};

    #[cfg(target_os = "linux")]
    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(target_os = "linux")]
    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: callers are serialized with `#[serial_test::serial(sandbox_env)]`.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: callers are serialized with `#[serial_test::serial(sandbox_env)]`.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: callers are serialized with `#[serial_test::serial(sandbox_env)]`.
            unsafe {
                if let Some(previous) = &self.previous {
                    std::env::set_var(self.key, previous);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    #[test]
    fn select_initial_uses_none_for_escalated_permissions() {
        let manager = SandboxManager::new();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
            allow_metadata_writes: false,
        };

        assert_eq!(
            manager.select_initial(Some(&policy), SandboxPermissions::RequireEscalated),
            SandboxType::None
        );
    }

    #[test]
    fn select_initial_uses_none_for_external_sandbox() {
        let manager = SandboxManager::new();
        let policy = SandboxPolicy::ExternalSandbox {
            network_access: super::super::NetworkAccess::Denied,
        };
        assert_eq!(
            manager.select_initial(Some(&policy), SandboxPermissions::UseDefault),
            SandboxType::None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn select_initial_uses_linux_seccomp_when_sandboxed() {
        let manager = SandboxManager::new();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
            allow_metadata_writes: false,
        };
        assert_eq!(
            manager.select_initial(Some(&policy), SandboxPermissions::UseDefault),
            SandboxType::LinuxSeccomp
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial(sandbox_env, env)]
    fn transform_linux_seccomp_falls_back_when_helper_is_missing() {
        let _helper = EnvVarGuard::unset("LIBRA_LINUX_SANDBOX_EXE");
        let _bwrap = EnvVarGuard::set("LIBRA_BWRAP_BINARY", "/does/not/exist/bwrap");
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![],
                network_access: NetworkAccess::Denied,
                exclude_tmpdir_env_var: false,
                exclude_slash_tmp: false,
                allow_metadata_writes: false,
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::BestEffort,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let transformed = manager
            .transform(request)
            .expect("transform should fallback");
        assert_eq!(transformed.sandbox, SandboxType::None);
        assert!(!transformed.new_session);
        assert!(!transformed.command.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial(sandbox_env, env)]
    fn transform_linux_required_enforcement_rejects_missing_helper() {
        let _helper = EnvVarGuard::unset("LIBRA_LINUX_SANDBOX_EXE");
        let _bwrap = EnvVarGuard::set("LIBRA_BWRAP_BINARY", "/does/not/exist/bwrap");
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![],
                network_access: NetworkAccess::Denied,
                exclude_tmpdir_env_var: false,
                exclude_slash_tmp: false,
                allow_metadata_writes: false,
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let error = manager
            .transform(request)
            .expect_err("required enforcement must not silently fall back");
        assert!(
            error
                .to_string()
                .contains("Linux sandbox enforcement is required"),
            "unexpected error: {error}",
        );
    }

    #[test]
    fn transform_allowlist_network_required_fails_when_proxy_unavailable() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::ExternalSandbox {
                network_access: NetworkAccess::Allowlist {
                    services: Vec::new(),
                },
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let error = manager
            .transform(request)
            .expect_err("allowlist required should fail when proxy unavailable");
        let error = error.to_string();
        assert!(error.contains("network enforcement failed:"));
        assert!(error.contains(
            "NetworkAccess::Allowlist requested but the per-allowlist proxy is unavailable"
        ));
        assert!(error.contains("NetworkAccess::Allowlist has no services configured"));
    }

    #[test]
    fn transform_allowlist_network_required_fails_with_invalid_service_details() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::ExternalSandbox {
                network_access: NetworkAccess::Allowlist {
                    services: vec![crate::internal::ai::sandbox::NetworkService {
                        host: String::new(),
                        ports: vec![443],
                        protocol: None,
                    }],
                },
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let error = manager
            .transform(request)
            .expect_err("invalid allowlist service should fail before tool launch");
        let error = error.to_string();
        assert!(error.contains("network enforcement failed:"));
        assert!(error.contains("allowlist service '' is invalid"));
    }

    #[test]
    fn transform_allowlist_network_best_effort_degrades_to_disabled() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::ExternalSandbox {
                network_access: NetworkAccess::Allowlist {
                    services: Vec::new(),
                },
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::BestEffort,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let transformed = manager
            .transform(request)
            .expect("best effort allowlist should degrade to denied when proxy unavailable");
        assert_eq!(transformed.sandbox, SandboxType::None);
        assert_eq!(
            transformed.env.get(LIBRA_SANDBOX_NETWORK_DISABLED_ENV_VAR),
            Some(&"1".to_string())
        );
    }

    #[test]
    fn transform_allowlist_network_required_uses_proxy_when_services_present() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::ExternalSandbox {
                network_access: NetworkAccess::Allowlist {
                    services: vec![crate::internal::ai::sandbox::NetworkService {
                        host: "registry.npmjs.org".to_string(),
                        ports: vec![443],
                        protocol: None,
                    }],
                },
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let transformed = manager
            .transform(request)
            .expect("allowlist with explicit services should use the allowlist proxy");
        assert_eq!(
            transformed.env.get(LIBRA_SANDBOX_NETWORK_DISABLED_ENV_VAR),
            None,
        );
        let services = transformed
            .allowlist_proxy_services
            .expect("allowlist transform should carry proxy services");
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].host, "registry.npmjs.org");
    }

    #[test]
    fn create_bwrap_command_args_denies_network_by_default_with_unshare_net() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
        );

        assert!(args.iter().any(|arg| arg == "--unshare-all"));
        assert!(args.iter().any(|arg| arg == "--unshare-net"));
        assert!(!args.iter().any(|arg| arg == "--share-net"));
        assert_option_value(&args, "--tmpfs", "/tmp");
    }

    // The `/tmp`-anchored mount expectations only hold where `/tmp` is a real
    // directory: on macOS it is a symlink to `/private/tmp`, so canonicalized
    // roots never sit beneath the literal `/tmp` tmpfs. bwrap itself is
    // Linux-only, so gate the arg-shape assertions to Linux.
    #[test]
    #[cfg(target_os = "linux")]
    fn create_bwrap_command_args_creates_exact_tmp_mount_destinations() {
        let temp = tempfile::Builder::new()
            .prefix("libra-bwrap-mount-test-")
            .tempdir_in("/tmp")
            .expect("create mount-argument fixture under /tmp");
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).expect("create writable directory root");
        let message_file = root.join("message");
        std::fs::write(&message_file, b"message").expect("create exact writable file root");
        let cwd = root.as_path();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![root.clone(), message_file.clone()],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
        );

        let relative_root = root
            .strip_prefix("/tmp")
            .expect("fixture is rooted beneath /tmp");
        let mut destination = PathBuf::from("/tmp");
        for component in relative_root.components() {
            destination.push(component.as_os_str());
            let destination = destination.to_string_lossy();
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "--dir" && pair[1] == destination),
                "missing exact tmpfs mount destination {destination}: {args:?}"
            );
        }
        assert!(
            args.windows(3).any(|triple| {
                triple[0] == "--bind"
                    && triple[1] == root.to_string_lossy()
                    && triple[2] == root.to_string_lossy()
            }),
            "exact writable root must be bound without exposing host /tmp: {args:?}"
        );
        assert!(
            args.windows(3).any(|triple| {
                triple[0] == "--bind"
                    && triple[1] == message_file.to_string_lossy()
                    && triple[2] == message_file.to_string_lossy()
            }),
            "exact writable file must be rebound over its read-only parent: {args:?}"
        );
        assert!(
            !args
                .windows(2)
                .any(|pair| { pair[0] == "--dir" && pair[1] == message_file.to_string_lossy() }),
            "an exact writable file must not be created as a directory: {args:?}"
        );
    }

    #[test]
    fn create_bwrap_command_args_allows_full_network_with_share_net() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: NetworkAccess::Full,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
        );

        assert!(args.iter().any(|arg| arg == "--share-net"));
        assert!(!args.iter().any(|arg| arg == "--unshare-net"));
    }

    #[test]
    fn create_bwrap_command_args_allowlist_uses_shared_network_for_local_proxy() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: NetworkAccess::Allowlist {
                services: vec![crate::internal::ai::sandbox::NetworkService {
                    host: "registry.npmjs.org".to_string(),
                    ports: vec![443],
                    protocol: None,
                }],
            },
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
        );

        assert!(args.iter().any(|arg| arg == "--share-net"));
        assert!(!args.iter().any(|arg| arg == "--unshare-net"));
    }

    #[test]
    fn create_bwrap_command_args_includes_new_session_and_die_with_parent() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&SandboxPolicy::ReadOnly),
            &SandboxPolicy::ReadOnly,
            cwd,
            &[],
        );

        assert!(args.iter().any(|arg| arg == "--new-session"));
        assert!(args.iter().any(|arg| arg == "--die-with-parent"));
    }

    // Linux-only for the same `/tmp`-symlink reason as
    // `create_bwrap_command_args_creates_exact_tmp_mount_destinations`.
    #[test]
    #[cfg(target_os = "linux")]
    fn create_bwrap_command_args_binds_workspace_roots_and_protected_subpaths() {
        let temp = tempfile::Builder::new()
            .prefix("libra-bwrap-protected-test-")
            .tempdir_in("/tmp")
            .expect("create protected-subpath fixture under /tmp");
        let cwd = temp.path();
        let writable_root = cwd.join("src");
        std::fs::create_dir(&writable_root).expect("create writable root");
        let existing_metadata = writable_root.join(".libra");
        std::fs::create_dir(&existing_metadata).expect("create existing protected metadata");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("src")],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
        );

        assert_mount(&args, "--bind", &writable_root);
        assert_mount(&args, "--ro-bind", &existing_metadata);
        for absent_metadata in [".git", ".codex", ".agents"] {
            let absent_metadata = writable_root.join(absent_metadata);
            let absent_metadata = absent_metadata.to_string_lossy();
            assert_option_value(&args, "--tmpfs", &absent_metadata);
            assert_option_value(&args, "--remount-ro", &absent_metadata);
        }
        assert!(
            !args.iter().any(|arg| arg == "--ro-bind-try"),
            "protected paths must never be skipped when absent: {args:?}"
        );
    }

    #[test]
    fn create_bwrap_command_args_masks_sensitive_read_paths_with_tmpfs() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let ssh = PathBuf::from("/home/tester/.ssh");
        let npmrc = PathBuf::from("/home/tester/.npmrc");
        let deny_read_paths = vec![ssh.clone(), npmrc.clone()];

        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&SandboxPolicy::ReadOnly),
            &SandboxPolicy::ReadOnly,
            cwd,
            &deny_read_paths,
        );

        assert_option_value(&args, "--tmpfs", "/tmp");
        assert_option_value(&args, "--tmpfs", "/home/tester/.ssh");
        assert_option_value(&args, "--tmpfs", "/home/tester/.npmrc");
    }

    /// `create_bwrap_command_args_with_seccomp` appends
    /// `--seccomp <fd>` when a seccomp FD is supplied, and omits
    /// the arg when `None`. Pin the contract that the seccomp arg
    /// pair is contiguous and ordered (so a future refactor that
    /// splits them across other flags trips loud) and that it
    /// appears before the command delimiter `--`.
    #[test]
    fn create_bwrap_command_args_with_seccomp_appends_fd_arg_when_supplied() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };

        let with_seccomp = create_bwrap_command_args_with_seccomp(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
            &[],
            &[],
            Some(SECCOMP_POLICY_FD),
        );
        let seccomp_idx = with_seccomp
            .iter()
            .position(|arg| arg == "--seccomp")
            .expect("--seccomp must be present when fd supplied");
        assert_eq!(
            with_seccomp.get(seccomp_idx + 1),
            Some(&SECCOMP_POLICY_FD.to_string()),
        );
        let delim_idx = with_seccomp
            .iter()
            .position(|arg| arg == "--")
            .expect("command delimiter must be present");
        assert!(
            seccomp_idx < delim_idx,
            "--seccomp must precede the command delimiter; got seccomp={seccomp_idx} delim={delim_idx}",
        );

        let without_seccomp = create_bwrap_command_args_with_seccomp(
            command(),
            network_access_mode_for_policy(&policy),
            &policy,
            cwd,
            &[],
            &[],
            &[],
            None,
        );
        assert!(
            !without_seccomp.iter().any(|arg| arg == "--seccomp"),
            "--seccomp must be absent when fd is None",
        );
    }

    /// `transform` propagates the configured seccomp policy path
    /// into the returned [`ExecEnv`] so the matching `pre_exec`
    /// hook can open the file in the child. Linux-only because the
    /// built-in bwrap path is gated to that platform.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial(sandbox_env, env)]
    fn transform_threads_seccomp_policy_into_exec_env_on_linux_bwrap_path() {
        let tmpdir = tempfile::tempdir().expect("tempdir for seccomp threading test");
        let fake_bwrap = tmpdir.path().join("bwrap");
        std::fs::write(&fake_bwrap, b"#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_bwrap).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bwrap, perms).unwrap();
        let policy_file = tmpdir.path().join("seccomp.bpf");
        std::fs::write(&policy_file, b"\x00").unwrap();

        let prior_bwrap = std::env::var_os("LIBRA_BWRAP_BINARY");
        // SAFETY: test-only env mutation; restored below.
        unsafe {
            std::env::set_var("LIBRA_BWRAP_BINARY", &fake_bwrap);
        }

        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![],
                network_access: NetworkAccess::Denied,
                exclude_tmpdir_env_var: false,
                exclude_slash_tmp: false,
                allow_metadata_writes: false,
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: Some(policy_file.as_path()),
        };

        let result = manager.transform(request);
        unsafe {
            if let Some(value) = prior_bwrap {
                std::env::set_var("LIBRA_BWRAP_BINARY", value);
            } else {
                std::env::remove_var("LIBRA_BWRAP_BINARY");
            }
        }
        let env = result.expect("built-in bwrap with seccomp policy must succeed");
        assert_eq!(
            env.seccomp_policy_path.as_deref(),
            Some(policy_file.as_path())
        );
        let seccomp_idx = env
            .command
            .iter()
            .position(|arg| arg == "--seccomp")
            .expect("--seccomp must be threaded into the built-in bwrap command");
        assert_eq!(
            env.command.get(seccomp_idx + 1),
            Some(&SECCOMP_POLICY_FD.to_string()),
        );
    }

    /// `locate_bwrap_binary` honours the `LIBRA_BWRAP_BINARY`
    /// override env var: an absolute path that exists is returned
    /// verbatim; a non-existent override returns None even when
    /// `bwrap` is on PATH. Pins the test escape hatch so a CI
    /// matrix can run the built-in bwrap path without relying on
    /// host-installed bubblewrap.
    #[test]
    #[serial_test::serial(sandbox_env, env)]
    fn locate_bwrap_binary_honours_override_env_var() {
        let tmpdir = tempfile::tempdir().expect("tempdir for override probe");
        let fake_bwrap = tmpdir.path().join("bwrap");
        std::fs::write(&fake_bwrap, b"#!/bin/sh\nexit 0\n").expect("write fake bwrap");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_bwrap).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_bwrap, perms).unwrap();
        }

        // SAFETY: test-only env mutation; restored after the
        // probe so other tests in the suite remain isolated.
        let prior = std::env::var_os("LIBRA_BWRAP_BINARY");
        unsafe {
            std::env::set_var("LIBRA_BWRAP_BINARY", &fake_bwrap);
        }
        let found = locate_bwrap_binary();
        unsafe {
            if let Some(value) = prior {
                std::env::set_var("LIBRA_BWRAP_BINARY", value);
            } else {
                std::env::remove_var("LIBRA_BWRAP_BINARY");
            }
        }
        assert_eq!(found.as_deref(), Some(fake_bwrap.as_path()));

        // Non-existent override: probe returns None even though
        // bwrap might be on PATH (we explicitly opt out of PATH
        // walking when the override is set).
        let prior = std::env::var_os("LIBRA_BWRAP_BINARY");
        unsafe {
            std::env::set_var("LIBRA_BWRAP_BINARY", "/does/not/exist/bwrap");
        }
        let found = locate_bwrap_binary();
        unsafe {
            if let Some(value) = prior {
                std::env::set_var("LIBRA_BWRAP_BINARY", value);
            } else {
                std::env::remove_var("LIBRA_BWRAP_BINARY");
            }
        }
        assert!(found.is_none());
    }

    /// `is_executable_file` returns true only for regular files
    /// with the execute bit set; rejects directories and
    /// permission-less files. Pin the predicate so the probe's
    /// PATH walk doesn't accidentally accept a `bwrap` directory
    /// or a non-executable shim.
    #[cfg(unix)]
    #[test]
    fn is_executable_file_filters_directories_and_non_exec() {
        use std::os::unix::fs::PermissionsExt;

        let tmpdir = tempfile::tempdir().expect("tempdir for exec probe");

        // Directory: not executable in the sense `which` uses
        // (it's not a regular file).
        let dir = tmpdir.path().join("bwrap-dir");
        std::fs::create_dir(&dir).expect("create bwrap-dir");
        assert!(!is_executable_file(&dir));

        // Regular file without execute bit.
        let no_exec = tmpdir.path().join("bwrap-noexec");
        std::fs::write(&no_exec, b"not exec").unwrap();
        let mut perms = std::fs::metadata(&no_exec).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&no_exec, perms).unwrap();
        assert!(!is_executable_file(&no_exec));

        // Regular file with execute bit.
        let exec = tmpdir.path().join("bwrap-exec");
        std::fs::write(&exec, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&exec).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exec, perms).unwrap();
        assert!(is_executable_file(&exec));
    }

    /// Pin the built-in bwrap real-execution path: when
    /// `LIBRA_LINUX_SANDBOX_EXE` is unset and the override probe
    /// finds a `bwrap` binary, `transform` constructs the bwrap
    /// command directly (no external helper) and returns
    /// `SandboxType::LinuxSeccomp` with the bwrap path as the
    /// program. Linux-only because the bwrap fallback branch is
    /// gated behind `#[cfg(target_os = "linux")]`.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial(sandbox_env, env)]
    fn transform_uses_built_in_bwrap_when_helper_is_missing_but_bwrap_is_available() {
        let tmpdir = tempfile::tempdir().expect("tempdir for built-in bwrap test");
        let fake_bwrap = tmpdir.path().join("bwrap");
        std::fs::write(&fake_bwrap, b"#!/bin/sh\nexit 0\n").expect("write fake bwrap");
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_bwrap).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bwrap, perms).unwrap();

        let prior = std::env::var_os("LIBRA_BWRAP_BINARY");
        // SAFETY: test-only env mutation; restored below.
        unsafe {
            std::env::set_var("LIBRA_BWRAP_BINARY", &fake_bwrap);
        }

        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![],
                network_access: NetworkAccess::Denied,
                exclude_tmpdir_env_var: false,
                exclude_slash_tmp: false,
                allow_metadata_writes: false,
            }),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let result = manager.transform(request);

        unsafe {
            if let Some(value) = prior {
                std::env::set_var("LIBRA_BWRAP_BINARY", value);
            } else {
                std::env::remove_var("LIBRA_BWRAP_BINARY");
            }
        }

        let env = result.expect("built-in bwrap path must succeed");
        assert_eq!(env.sandbox, SandboxType::LinuxSeccomp);
        let program = env
            .command
            .first()
            .cloned()
            .expect("transform must yield a non-empty command vector");
        assert_eq!(program, fake_bwrap.to_string_lossy());
        assert!(
            env.command.iter().any(|arg| arg == "--unshare-all"),
            "built-in bwrap command must include --unshare-all",
        );
    }

    #[test]
    fn create_bwrap_command_args_appends_command_after_delimiter() {
        let cwd = Path::new("/tmp/libra-sandbox-workspace");
        let args = create_bwrap_command_args(
            command(),
            network_access_mode_for_policy(&SandboxPolicy::ReadOnly),
            &SandboxPolicy::ReadOnly,
            cwd,
            &[],
        );
        let delimiter = args
            .iter()
            .position(|arg| arg == "--")
            .expect("bwrap args must include command delimiter");

        assert_eq!(
            &args[(delimiter + 1)..],
            &[
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo ok".to_string()
            ]
        );
    }

    fn command() -> Vec<String> {
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo ok".to_string(),
        ]
    }

    // Only used by the Linux-gated bwrap arg-shape tests above.
    #[cfg(target_os = "linux")]
    fn assert_mount(args: &[String], flag: &str, path: &Path) {
        let value = path.to_string_lossy();
        assert!(
            args.windows(3).any(|window| {
                window[0] == flag && window[1] == value.as_ref() && window[2] == value.as_ref()
            }),
            "missing {flag} pair for {value}; args: {args:?}",
        );
    }

    fn assert_option_value(args: &[String], flag: &str, value: &str) {
        assert!(
            args.windows(2)
                .any(|window| window[0] == flag && window[1] == value),
            "missing {flag} value {value}; args: {args:?}",
        );
    }

    #[test]
    fn transform_rejects_dangerous_writable_roots_before_execution() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/var/run/docker.sock")],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&policy),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::BestEffort,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let error = manager
            .transform(request)
            .expect_err("dangerous writable roots must be rejected");

        assert!(
            error.to_string().contains("Docker socket access"),
            "unexpected error: {error}",
        );
    }

    #[test]
    fn escalated_transform_bypasses_dangerous_writable_root_validation() {
        let manager = SandboxManager::new();
        let cwd = std::env::temp_dir();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/var/run/docker.sock")],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.clone(),
                Some(1_000),
                SandboxPermissions::RequireEscalated,
                None,
            ),
            policy: Some(&policy),
            sandbox_policy_cwd: &cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };

        let transformed = manager
            .transform(request)
            .expect("explicit escalation should bypass sandbox policy validation");
        assert_eq!(transformed.sandbox, SandboxType::None);
        assert!(!transformed.new_session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_env_new_session_runs_child_as_session_leader() {
        let env = ExecEnv {
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "sleep 5".to_string(),
            ],
            cwd: std::env::temp_dir(),
            spawn_cwd: std::env::temp_dir(),
            env: HashMap::new(),
            clear_env: false,
            stdin: None,
            timeout_ms: Some(1_000),
            sandbox: SandboxType::MacosSeatbelt,
            sandbox_permissions: SandboxPermissions::UseDefault,
            justification: None,
            arg0: None,
            new_session: true,
            allowlist_proxy_services: None,
            protected_mount_cleanup_paths: Vec::new(),
            seccomp_policy_path: None,
        };
        let (mut command, _) = env.into_command().expect("exec env should build");
        let mut child = command.spawn().expect("child should spawn");
        let pid = child.id().expect("spawned child should expose a pid");
        // SAFETY: `getsid` only reads kernel process metadata for the spawned
        // child PID while it is still alive.
        let sid = unsafe { libc::getsid(pid as libc::pid_t) };
        let _ = child.kill().await;
        assert_eq!(
            sid, pid as libc::pid_t,
            "setsid should make the child its session leader; sid={sid} pid={pid}"
        );
    }

    #[test]
    fn shell_command_spec_uses_current_shell() {
        let cwd = std::env::temp_dir();
        let spec = CommandSpec::shell(
            "echo ok",
            cwd.clone(),
            Some(1_000),
            SandboxPermissions::UseDefault,
            None,
        );

        assert_eq!(spec.cwd, cwd);
        assert!(!spec.program.is_empty());
        #[cfg(target_os = "windows")]
        {
            assert!(
                Path::new(&spec.program)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe")),
                "Windows shell must resolve cmd.exe/COMSPEC, got {}",
                spec.program
            );
            assert_eq!(spec.args[0], "/V:OFF");
            assert_eq!(spec.args[1], "/S");
            assert_eq!(spec.args[2], "/C");
            assert!(spec.args[3].contains("echo ok"));
            assert!(
                !spec.args[3].contains("cd '"),
                "Windows shell must rely on process cwd instead of POSIX cd: {:?}",
                spec.args
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(spec.args[0], "-c");
            assert!(spec.args[1].contains("echo ok"));
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_transform_selects_restricted_token_backend_without_shell_rewrite() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![cwd.path().to_path_buf()],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
            allow_metadata_writes: false,
        };
        let request = SandboxTransformRequest {
            spec: CommandSpec::shell(
                "cd",
                cwd.path().to_path_buf(),
                Some(10_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(&policy),
            sandbox_policy_cwd: cwd.path(),
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: &[],
            writable_binds: &[],
            trusted_bwrap_exe: None,
            seccomp_policy_path: None,
        };
        let transformed = SandboxManager::new()
            .transform(request)
            .expect("Windows sandbox transform should select the native backend");
        assert_eq!(transformed.sandbox, SandboxType::WindowsRestrictedToken);
        assert!(transformed.command.iter().any(|arg| arg == "/S"));
        assert!(
            !transformed.command.iter().any(|arg| arg == "/bin/sh"),
            "Windows shell command must not hardcode /bin/sh: {:?}",
            transformed.command
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_restricted_sandbox_executes_with_process_cwd() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().canonicalize().expect("canonical cwd");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![cwd.clone()],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let sandbox = ToolSandboxContext {
            policy,
            permissions: SandboxPermissions::UseDefault,
        };
        let runtime = SandboxRuntimeConfig {
            enforcement: SandboxEnforcement::Required,
            ..SandboxRuntimeConfig::default()
        };
        let output = crate::sandbox::run_command_spec(
            CommandSpec::shell(
                "cd",
                cwd.clone(),
                Some(10_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            64 * 1024,
            Some(sandbox),
            Some(&runtime),
            None,
            None,
        )
        .await
        .expect("restricted-token sandbox command should launch");

        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        let expected = cwd
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_ascii_lowercase();
        assert_eq!(
            output.stdout.trim().to_ascii_lowercase(),
            expected,
            "sandbox must honor lpCurrentDirectory; stdout={:?} stderr={:?}",
            output.stdout,
            output.stderr
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn exec_env_into_command_strips_verbatim_current_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let canonical = temp.path().canonicalize().expect("canonical cwd");
        assert!(canonical.to_string_lossy().starts_with(r"\\?\"));
        let env = ExecEnv {
            command: vec!["cmd.exe".to_string()],
            cwd: canonical.clone(),
            spawn_cwd: canonical.clone(),
            env: HashMap::new(),
            clear_env: false,
            stdin: None,
            timeout_ms: Some(1_000),
            sandbox: SandboxType::None,
            sandbox_permissions: SandboxPermissions::UseDefault,
            justification: None,
            arg0: None,
            new_session: false,
            allowlist_proxy_services: None,
            protected_mount_cleanup_paths: Vec::new(),
            seccomp_policy_path: None,
        };
        let (command, _) = env.into_command().expect("exec env should build");
        let cwd = command
            .as_std()
            .get_current_dir()
            .expect("command cwd should be set");
        assert_eq!(cwd, crate::utils::util::strip_verbatim_prefix(&canonical));
        assert!(!cwd.to_string_lossy().starts_with(r"\\?\"));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_restricted_sandbox_dispatches_batch_shim() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let shim = cwd.path().join("sandbox-shim.cmd");
        std::fs::write(&shim, "@echo off\r\necho batch-shim %~1\r\nexit /b 0\r\n")
            .expect("write batch shim");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![cwd.path().to_path_buf()],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let sandbox = ToolSandboxContext {
            policy,
            permissions: SandboxPermissions::UseDefault,
        };
        let runtime = SandboxRuntimeConfig {
            enforcement: SandboxEnforcement::Required,
            ..SandboxRuntimeConfig::default()
        };
        let output = crate::sandbox::run_command_spec(
            CommandSpec {
                program: shim.to_string_lossy().into_owned(),
                args: vec!["hello world".to_string()],
                cwd: cwd.path().to_path_buf(),
                env: HashMap::new(),
                clear_env: false,
                stdin: None,
                timeout_ms: Some(10_000),
                sandbox_permissions: SandboxPermissions::UseDefault,
                justification: None,
            },
            64 * 1024,
            Some(sandbox),
            Some(&runtime),
            None,
            None,
        )
        .await
        .expect("restricted-token sandbox should dispatch .cmd programs");
        assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);
        assert_eq!(output.stdout.trim(), "batch-shim hello world");
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_restricted_sandbox_timeout_terminates_process_tree() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![cwd.path().to_path_buf()],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let sandbox = ToolSandboxContext {
            policy,
            permissions: SandboxPermissions::UseDefault,
        };
        let runtime = SandboxRuntimeConfig {
            enforcement: SandboxEnforcement::Required,
            ..SandboxRuntimeConfig::default()
        };
        let output = crate::sandbox::run_command_spec(
            CommandSpec::shell(
                "ping -n 6 127.0.0.1 >nul",
                cwd.path().to_path_buf(),
                Some(400),
                SandboxPermissions::UseDefault,
                None,
            ),
            64 * 1024,
            Some(sandbox),
            Some(&runtime),
            None,
            None,
        )
        .await
        .expect("slow sandboxed command should still return a timeout result");

        assert!(
            output.timed_out,
            "command should have timed out: {output:?}"
        );
        assert_eq!(output.exit_code, 124);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd, env)]
    fn apply_fuse_workspace_env_overrides_sets_cargo_target_dir_inside_fuse_worktree() {
        let cwd =
            Path::new("/repo/.libra/worktrees/tasks/libra-task-worktree-fuse-7-019d/workspace/src");
        let mut env = HashMap::new();
        apply_fuse_workspace_env_overrides(cwd, &mut env, false);
        let target = env
            .get(CARGO_TARGET_DIR_ENV_VAR)
            .expect("CARGO_TARGET_DIR should be set inside FUSE worktree");
        let expected = std::env::temp_dir()
            .join("libra-fuse-cargo-target")
            .join("libra-task-worktree-fuse-7-019d");
        assert_eq!(target, &expected.to_string_lossy().into_owned());
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn apply_fuse_workspace_env_overrides_skips_when_caller_already_set_target_dir() {
        let cwd =
            Path::new("/repo/.libra/worktrees/tasks/libra-task-worktree-fuse-7-019d/workspace");
        let mut env = HashMap::new();
        env.insert(
            CARGO_TARGET_DIR_ENV_VAR.to_string(),
            "/explicit/target".to_string(),
        );
        apply_fuse_workspace_env_overrides(cwd, &mut env, false);
        assert_eq!(
            env.get(CARGO_TARGET_DIR_ENV_VAR).map(String::as_str),
            Some("/explicit/target")
        );
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn apply_fuse_workspace_env_overrides_skips_when_ambient_env_has_target_dir() {
        let cwd =
            Path::new("/repo/.libra/worktrees/tasks/libra-task-worktree-fuse-7-019d/workspace");
        let mut env = HashMap::new();
        apply_fuse_workspace_env_overrides(cwd, &mut env, true);
        assert!(
            !env.contains_key(CARGO_TARGET_DIR_ENV_VAR),
            "must not override an operator-supplied CARGO_TARGET_DIR"
        );
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn apply_fuse_workspace_env_overrides_noops_outside_fuse_worktree() {
        let mut env = HashMap::new();
        apply_fuse_workspace_env_overrides(Path::new("/repo/src"), &mut env, false);
        assert!(env.is_empty());
    }

    fn owned_task_fixture() -> (tempfile::TempDir, TaskWorkspaceDescriptor) {
        use crate::internal::ai::workspace_isolation::{TaskWorkspaceKind, create_task_workspace};
        let temp = tempfile::tempdir().unwrap();
        let common = temp.path().canonicalize().unwrap().join(".libra");
        let run_id = uuid::Uuid::new_v4();
        let run = common.join("sessions/agent-runs").join(run_id.to_string());
        std::fs::create_dir_all(&run).unwrap();
        let descriptor =
            create_task_workspace(&common, &run, run_id, TaskWorkspaceKind::Workspace).unwrap();
        std::fs::create_dir(descriptor.canonical_path.join("src")).unwrap();
        (temp, descriptor)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wd_native_task_sandbox_allows_owned_write_and_denies_metadata() {
        let (_temp, descriptor) = owned_task_fixture();
        let common = descriptor.common_storage();
        let metadata = common.join("libra.db");
        std::fs::write(&metadata, b"secret sentinel").unwrap();
        let workspace_file = descriptor.canonical_path.join("owned-write.txt");
        let forbidden_file = common.join("unowned-write.txt");
        let policy = SandboxPolicy::new_workspace_write_policy()
            .for_task_workspace(&descriptor)
            .unwrap();
        let denied_reads = SandboxPolicy::task_workspace_sensitive_read_paths(&descriptor).unwrap();
        let manager = SandboxManager::new();
        let run = |script: &str, target: &Path| {
            let mut spec = CommandSpec::shell(
                script,
                descriptor.canonical_path.clone(),
                Some(5_000),
                SandboxPermissions::UseDefault,
                None,
            )
            .with_task_workspace(&descriptor)
            .unwrap();
            spec.env
                .insert("TARGET".to_string(), target.to_string_lossy().into_owned());
            let transformed = manager
                .transform(SandboxTransformRequest {
                    spec,
                    policy: Some(&policy),
                    sandbox_policy_cwd: &descriptor.canonical_path,
                    linux_sandbox_exe: None,
                    use_linux_sandbox_bwrap: false,
                    enforcement: SandboxEnforcement::Required,
                    deny_read_paths: &denied_reads,
                    extra_ro_bind_paths: &[],
                    writable_binds: &[],
                    trusted_bwrap_exe: None,
                    seccomp_policy_path: None,
                })
                .unwrap();
            assert_eq!(transformed.sandbox, SandboxType::MacosSeatbelt);
            let mut child = std::process::Command::new(&transformed.command[0]);
            child
                .args(&transformed.command[1..])
                .current_dir(&transformed.spawn_cwd)
                .envs(&transformed.env);
            if transformed.clear_env {
                child.env_clear();
                child.envs(&transformed.env);
            }
            child.output().unwrap()
        };
        let owned = run("printf owned > \"$TARGET\"", &workspace_file);
        assert!(
            owned.status.success(),
            "owned write: {}",
            String::from_utf8_lossy(&owned.stderr)
        );
        assert_eq!(std::fs::read(&workspace_file).unwrap(), b"owned");
        let forbidden = run("printf no > \"$TARGET\"", &forbidden_file);
        assert!(
            !forbidden.status.success(),
            "metadata write unexpectedly succeeded"
        );
        assert!(!forbidden_file.exists());
        let sensitive = run("cat \"$TARGET\"", &metadata);
        assert!(
            !sensitive.status.success(),
            "metadata read unexpectedly succeeded"
        );
    }

    #[test]
    fn wd_explicit_workspace_environment() {
        let (_temp, descriptor) = owned_task_fixture();
        let spec = CommandSpec::shell(
            "cargo build",
            descriptor.canonical_path.clone(),
            None,
            SandboxPermissions::UseDefault,
            None,
        )
        .with_task_workspace(&descriptor)
        .unwrap();
        assert_eq!(
            spec.env[HOME_ENV_VAR],
            descriptor.attempt_root().join("home").to_string_lossy()
        );
        assert_eq!(
            spec.env[CARGO_TARGET_DIR_ENV_VAR],
            descriptor.attempt_root().join("target").to_string_lossy()
        );
        let outside = CommandSpec::shell(
            "echo no",
            descriptor.common_storage().to_path_buf(),
            None,
            SandboxPermissions::UseDefault,
            None,
        );
        assert!(outside.with_task_workspace(&descriptor).is_err());
    }

    #[test]
    fn wd_unowned_name_does_not_inject_task_paths() {
        let temp = tempfile::tempdir().unwrap();
        let fake = temp.path().join("libra-task-worktree-copy-fake/workspace");
        std::fs::create_dir_all(&fake).unwrap();
        let spec = CommandSpec::shell("echo ok", fake, None, SandboxPermissions::UseDefault, None);
        assert!(!spec.env.contains_key(HOME_ENV_VAR));
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn shell_command_spec_uses_task_local_home_cargo_and_log_paths() {
        let (_temp, descriptor) = owned_task_fixture();
        let cwd = descriptor.canonical_path.join("src");
        let spec = CommandSpec::shell_inner(
            "libra status && cargo build",
            cwd.to_path_buf(),
            None,
            SandboxPermissions::UseDefault,
            None,
            false,
        );
        let root = descriptor.attempt_root();
        let home = root.join("home").to_string_lossy().into_owned();
        let cargo_home = root.join("cargo-home").to_string_lossy().into_owned();
        let log_file = root
            .join("logs")
            .join("libra.log")
            .to_string_lossy()
            .into_owned();
        let xdg_config_home = root.join("xdg-config").to_string_lossy().into_owned();
        let xdg_cache_home = root.join("xdg-cache").to_string_lossy().into_owned();
        assert_eq!(
            spec.env.get(HOME_ENV_VAR).map(String::as_str),
            Some(home.as_str())
        );
        assert_eq!(
            spec.env.get(CARGO_HOME_ENV_VAR).map(String::as_str),
            Some(cargo_home.as_str())
        );
        assert_eq!(
            spec.env.get(LIBRA_LOG_FILE_ENV_VAR).map(String::as_str),
            Some(log_file.as_str())
        );
        assert_eq!(
            spec.env.get(XDG_CONFIG_HOME_ENV_VAR).map(String::as_str),
            Some(xdg_config_home.as_str())
        );
        assert_eq!(
            spec.env.get(XDG_CACHE_HOME_ENV_VAR).map(String::as_str),
            Some(xdg_cache_home.as_str())
        );
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn shell_command_spec_does_not_inject_task_local_env_outside_task_worktree() {
        let spec = CommandSpec::shell_inner(
            "echo ok",
            PathBuf::from("/repo/src"),
            None,
            SandboxPermissions::UseDefault,
            None,
            false,
        );
        assert!(!spec.env.contains_key(HOME_ENV_VAR));
        assert!(!spec.env.contains_key(CARGO_HOME_ENV_VAR));
        assert!(!spec.env.contains_key(LIBRA_LOG_FILE_ENV_VAR));
        assert!(!spec.env.contains_key(RUSTUP_HOME_ENV_VAR));
    }

    #[cfg(unix)]
    #[test]
    fn task_shell_preserves_default_rustup_home() {
        let home = tempfile::tempdir().unwrap();
        let rustup_home = home.path().join(".rustup");
        std::fs::create_dir(&rustup_home).unwrap();
        let (_task, descriptor) = owned_task_fixture();
        let root = descriptor.attempt_root();
        for cwd in [root.join("workspace"), root.join("workspace/src")] {
            let mut env = HashMap::new();
            apply_task_worktree_env_overrides_from_home(&cwd, &mut env, false, Some(home.path()));
            assert_eq!(env[RUSTUP_HOME_ENV_VAR], rustup_home.to_str().unwrap());
            assert_eq!(env[HOME_ENV_VAR], root.join("home").to_str().unwrap());
            assert_eq!(
                env[CARGO_HOME_ENV_VAR],
                root.join("cargo-home").to_str().unwrap()
            );
            assert_eq!(
                env[XDG_CONFIG_HOME_ENV_VAR],
                root.join("xdg-config").to_str().unwrap()
            );
            assert_eq!(
                env[XDG_CACHE_HOME_ENV_VAR],
                root.join("xdg-cache").to_str().unwrap()
            );
            assert_eq!(
                env[LIBRA_LOG_FILE_ENV_VAR],
                root.join("logs/libra.log").to_str().unwrap()
            );
            assert!(!env.contains_key("RUSTUP_TOOLCHAIN"));
        }
        let mut env = HashMap::new();
        apply_task_worktree_env_overrides_from_home(
            Path::new("/repo/src"),
            &mut env,
            false,
            Some(home.path()),
        );
        assert!(env.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn task_shell_preserves_explicit_rustup_environment() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".rustup")).unwrap();
        let (_task, descriptor) = owned_task_fixture();
        let cwd = descriptor.canonical_path.as_path();
        for ambient_is_set in [false, true] {
            for explicit in ["/configured/toolchains", "relative/root", ""] {
                let mut env = HashMap::from([
                    (RUSTUP_HOME_ENV_VAR.to_string(), explicit.to_string()),
                    ("RUSTUP_TOOLCHAIN".to_string(), "nightly".to_string()),
                ]);
                apply_task_worktree_env_overrides_from_home(
                    cwd,
                    &mut env,
                    ambient_is_set,
                    Some(home.path()),
                );
                assert_eq!(env[RUSTUP_HOME_ENV_VAR], explicit);
                assert_eq!(env["RUSTUP_TOOLCHAIN"], "nightly");
            }
        }
        // An inherited explicit value need not be representable by this String
        // map: absence from the overrides preserves its original OS bytes.
        let mut env = HashMap::new();
        apply_task_worktree_env_overrides_from_home(cwd, &mut env, true, Some(home.path()));
        assert!(!env.contains_key(RUSTUP_HOME_ENV_VAR));
    }

    #[cfg(unix)]
    #[test]
    fn task_shell_rustup_home_derivation_is_conservative() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let home = tempfile::tempdir().unwrap();
        let file_home = home.path().join("file-home");
        std::fs::create_dir(&file_home).unwrap();
        std::fs::write(file_home.join(".rustup"), "not a directory").unwrap();
        let non_unicode_home = home.path().join(OsString::from_vec(b"home-\xff".to_vec()));
        // Test rejection before any filesystem access: APFS cannot create an
        // invalid UTF-8 filename, but its in-memory path still must be rejected.
        assert!(rustup_home_candidate(&non_unicode_home).is_none());
        assert!(rustup_home_candidate(Path::new("relative-home")).is_none());
        let (_task, descriptor) = owned_task_fixture();
        let cwd = descriptor.canonical_path.as_path();
        for original in [
            None,
            Some(Path::new("relative-home")),
            Some(home.path()),
            Some(file_home.as_path()),
            Some(non_unicode_home.as_path()),
        ] {
            let mut env = HashMap::new();
            apply_task_worktree_env_overrides_from_home(cwd, &mut env, false, original);
            assert!(!env.contains_key(RUSTUP_HOME_ENV_VAR));
            assert!(!env.contains_key("RUSTUP_TOOLCHAIN"));
            assert!(env.contains_key(HOME_ENV_VAR));
            assert!(env.contains_key(CARGO_HOME_ENV_VAR));
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd)]
    fn shell_command_spec_injects_cargo_target_dir_inside_fuse_workspace() {
        // Production wrapper test: drives the inner constructor with an
        // explicit ambient-env flag so we don't rely on whatever the test
        // runner exports for `CARGO_TARGET_DIR`. This covers the wiring from
        // `CommandSpec::shell{,_inner}` through `apply_fuse_workspace_env_overrides`.
        let cwd =
            Path::new("/repo/.libra/worktrees/tasks/libra-task-worktree-fuse-9-019e/workspace");
        let spec = CommandSpec::shell_inner(
            "cargo build",
            cwd.to_path_buf(),
            None,
            SandboxPermissions::UseDefault,
            None,
            false,
        );
        let expected = std::env::temp_dir()
            .join("libra-fuse-cargo-target")
            .join("libra-task-worktree-fuse-9-019e")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            spec.env.get(CARGO_TARGET_DIR_ENV_VAR).map(String::as_str),
            Some(expected.as_str()),
            "CommandSpec::shell must redirect cargo's target dir for FUSE workspaces"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd)]
    fn shell_command_spec_skips_injection_when_ambient_env_has_target_dir() {
        // When the operator has `CARGO_TARGET_DIR` exported the inner
        // constructor must respect that choice, even inside a FUSE worktree.
        let cwd =
            Path::new("/repo/.libra/worktrees/tasks/libra-task-worktree-fuse-9-019e/workspace");
        let spec = CommandSpec::shell_inner(
            "cargo build",
            cwd.to_path_buf(),
            None,
            SandboxPermissions::UseDefault,
            None,
            true,
        );
        assert!(
            !spec.env.contains_key(CARGO_TARGET_DIR_ENV_VAR),
            "CommandSpec::shell must defer to the ambient CARGO_TARGET_DIR"
        );
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn shell_command_spec_does_not_inject_cargo_target_dir_outside_fuse_workspace() {
        let cwd = std::env::temp_dir();
        let spec = CommandSpec::shell_inner(
            "echo ok",
            cwd,
            None,
            SandboxPermissions::UseDefault,
            None,
            false,
        );
        assert!(
            !spec.env.contains_key(CARGO_TARGET_DIR_ENV_VAR),
            "CommandSpec::shell must not redirect cargo target dir outside FUSE workspaces"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sensitive_read_policy_denies_home_credentials() {
        let extra = vec![PathBuf::from("/Users/tester/Library/Cookies")];
        let (policy, params) =
            build_macos_sensitive_read_policy(Some(Path::new("/Users/tester")), &extra);

        assert!(policy.contains("(deny file-read*"));
        assert!(policy.contains("SENSITIVE_READ_0"));
        assert!(
            params
                .iter()
                .any(|(_, path)| path == Path::new("/Users/tester/.ssh"))
        );
        assert!(
            params
                .iter()
                .any(|(_, path)| path == Path::new("/Users/tester/.aws"))
        );
        assert!(
            params
                .iter()
                .any(|(_, path)| path == Path::new("/etc/shadow"))
        );
        assert!(
            params
                .iter()
                .any(|(_, path)| path == Path::new("/Users/tester/Library/Cookies"))
        );
    }

    #[test]
    fn sandbox_transform_error_display_pins_owned_variants() {
        assert_eq!(
            SandboxTransformError::MissingProgram.to_string(),
            "missing command program",
        );
        assert_eq!(
            SandboxTransformError::MissingLinuxSandboxExecutable.to_string(),
            "missing linux sandbox executable path",
        );
        assert_eq!(
            SandboxTransformError::WindowsSandboxNotImplemented.to_string(),
            "windows restricted sandbox is not implemented yet",
        );
        assert_eq!(
            SandboxTransformError::UnsupportedPlatform.to_string(),
            "sandboxed command execution is not supported on this platform",
        );
        assert_eq!(
            SandboxTransformError::EnforcementFailed {
                reason: "process spawn refused".to_string(),
            }
            .to_string(),
            "sandbox enforcement failed: process spawn refused",
        );
        // v0.17.683: NetworkEnforcementFailed is the network-side
        // sibling of EnforcementFailed. Pin its Display so a future
        // change to the message template doesn't silently shift the
        // audit-record substring downstream consumers grep for.
        assert_eq!(
            SandboxTransformError::NetworkEnforcementFailed {
                reason: "allowlist proxy unavailable in Required mode".to_string(),
            }
            .to_string(),
            "network enforcement failed: allowlist proxy unavailable in Required mode",
        );
    }

    #[test]
    fn seatbelt_base_policy_denies_iottyclient_user_client() {
        const SEATBELT_BASE_POLICY: &str = include_str!("seatbelt_base_policy.sbpl");

        assert!(
            SEATBELT_BASE_POLICY.contains("(deny iokit-open"),
            "Seatbelt policy must carry an explicit iokit-open deny block"
        );
        assert!(
            SEATBELT_BASE_POLICY.contains("(iokit-user-client-class \"IOTTYClient\")"),
            "Seatbelt policy must deny IOTTYClient terminal user clients"
        );
    }

    fn seam_readonly_request<'a>(
        policy: &'a SandboxPolicy,
        cwd: &'a Path,
        extra: &'a [PathBuf],
        binds: &'a [WritableBind],
        trusted: Option<&'a Path>,
    ) -> SandboxTransformRequest<'a> {
        SandboxTransformRequest {
            spec: CommandSpec::shell(
                "echo ok",
                cwd.to_path_buf(),
                Some(1_000),
                SandboxPermissions::UseDefault,
                None,
            ),
            policy: Some(policy),
            sandbox_policy_cwd: cwd,
            linux_sandbox_exe: None,
            use_linux_sandbox_bwrap: false,
            enforcement: SandboxEnforcement::Required,
            deny_read_paths: &[],
            extra_ro_bind_paths: extra,
            writable_binds: binds,
            trusted_bwrap_exe: trusted,
            seccomp_policy_path: None,
        }
    }

    fn bwrap_bind_index(args: &[String], source: &str, dest: &str) -> Option<usize> {
        args.windows(3)
            .position(|w| w[0] == "--bind" && w[1] == source && w[2] == dest)
    }

    fn bwrap_ro_bind_index(args: &[String], path: &str) -> Option<usize> {
        args.windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == path && w[2] == path)
    }

    #[test]
    fn seam_builders_empty_set_byte_identical() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::ReadOnly;
        let cmd = vec!["echo".to_string(), "ok".to_string()];
        let via_wrapper = create_bwrap_command_args(
            cmd.clone(),
            NetworkAccessMode::Denied,
            &policy,
            cwd.path(),
            &[],
        );
        let via_extended = create_bwrap_command_args_with_seccomp(
            cmd,
            NetworkAccessMode::Denied,
            &policy,
            cwd.path(),
            &[],
            &[],
            &[],
            None,
        );
        assert_eq!(
            via_wrapper, via_extended,
            "empty extra_ro_bind/writable_binds must be a no-op on the bwrap builder"
        );

        let manager = SandboxManager::new();
        #[cfg(target_os = "linux")]
        let trusted = PathBuf::from("/usr/bin/true");
        #[cfg(target_os = "linux")]
        let trusted_ref = Some(trusted.as_path());
        #[cfg(not(target_os = "linux"))]
        let trusted_ref = None;
        let env_a = manager
            .transform(seam_readonly_request(
                &policy,
                cwd.path(),
                &[],
                &[],
                trusted_ref,
            ))
            .expect("empty-set transform a");
        let env_b = manager
            .transform(seam_readonly_request(
                &policy,
                cwd.path(),
                &[],
                &[],
                trusted_ref,
            ))
            .expect("empty-set transform b");
        assert_eq!(env_a.command, env_b.command);
    }

    #[test]
    fn seam_extra_ro_bind_generated() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let extra_dir = cwd.path().join("home");
        std::fs::create_dir(&extra_dir).unwrap();
        let extra_s = extra_dir.to_string_lossy().into_owned();
        let extra = [extra_dir.clone()];
        let args = create_bwrap_command_args_with_seccomp(
            vec!["echo".into(), "ok".into()],
            NetworkAccessMode::Denied,
            &SandboxPolicy::ReadOnly,
            cwd.path(),
            &[],
            &extra,
            &[],
            None,
        );
        assert!(
            bwrap_ro_bind_index(&args, &extra_s).is_some(),
            "expected --ro-bind {extra_s} {extra_s} in {args:?}"
        );
    }

    #[test]
    fn seam_seatbelt_read_unchanged() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::ReadOnly;
        let extra_dir = cwd.path().join("home");
        std::fs::create_dir(&extra_dir).unwrap();
        let extra = [extra_dir];
        let manager = SandboxManager::new();
        #[cfg(target_os = "linux")]
        let trusted = PathBuf::from("/usr/bin/true");
        #[cfg(target_os = "linux")]
        let trusted_ref = Some(trusted.as_path());
        #[cfg(not(target_os = "linux"))]
        let trusted_ref = None;
        let empty = manager
            .transform(seam_readonly_request(
                &policy,
                cwd.path(),
                &[],
                &[],
                trusted_ref,
            ))
            .expect("empty extra");
        let with_extra = manager
            .transform(seam_readonly_request(
                &policy,
                cwd.path(),
                &extra,
                &[],
                trusted_ref,
            ))
            .expect("extra ro-bind");
        let count = |cmd: &[String]| {
            cmd.iter()
                .filter(|arg| arg.contains("(allow file-read*)"))
                .count()
        };
        assert_eq!(
            count(&empty.command),
            count(&with_extra.command),
            "extra_ro_bind_paths must not add seatbelt read segments"
        );
    }

    #[test]
    fn seam_mount_order_invariant() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let home = cwd.path().join("home");
        let xdg = cwd.path().join("xdg");
        let store = cwd.path().join("store");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&xdg).unwrap();
        std::fs::create_dir(&store).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let xdg_s = xdg.to_string_lossy().into_owned();
        let store_s = store.to_string_lossy().into_owned();
        let extra = [home.clone(), xdg.clone()];
        let binds = [WritableBind {
            source: PathBuf::from("/proc/self/fd/7"),
            destination: store.clone(),
        }];
        let args = create_bwrap_command_args_with_seccomp(
            vec!["echo".into(), "ok".into()],
            NetworkAccessMode::Denied,
            &SandboxPolicy::ReadOnly,
            cwd.path(),
            &[],
            &extra,
            &binds,
            None,
        );
        let home_i = bwrap_ro_bind_index(&args, &home_s).expect("HOME ro-bind");
        let xdg_i = bwrap_ro_bind_index(&args, &xdg_s).expect("XDG ro-bind");
        let store_i = bwrap_bind_index(&args, "/proc/self/fd/7", &store_s).expect("store bind");
        assert!(
            home_i < store_i && xdg_i < store_i,
            "HOME/XDG ro-bind must precede store writable-bind; home={home_i} xdg={xdg_i} store={store_i} args={args:?}"
        );
    }

    // Stacked serial attributes lock bottom-up: `env` first, then
    // `sandbox_env`, the sorted order `serial(sandbox_env, env)` uses. The
    // reverse order deadlocked the parallel lib suite against those tests.
    #[test]
    #[cfg_attr(target_os = "linux", serial_test::serial(sandbox_env))]
    #[serial_test::serial(env)]
    fn seam_trusted_bwrap_field_consumed() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::ReadOnly;
        let manager = SandboxManager::new();
        let sentinel = cwd.path().join("sentinel-bwrap");
        std::fs::write(&sentinel, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&sentinel).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&sentinel, perms).unwrap();
            let _guard = EnvVarGuard::set(
                "LIBRA_BWRAP_BINARY",
                sentinel.to_str().expect("utf8 sentinel"),
            );
            let trusted = PathBuf::from("/usr/bin/true");
            let env = manager
                .transform(seam_readonly_request(
                    &policy,
                    cwd.path(),
                    &[],
                    &[],
                    Some(trusted.as_path()),
                ))
                .expect("injected trusted_bwrap_exe");
            let canonical = std::fs::canonicalize(&trusted).unwrap();
            assert_eq!(
                env.command.first().map(String::as_str),
                Some(canonical.to_string_lossy().as_ref()),
                "transform must exec trusted_bwrap_exe, not LIBRA_BWRAP_BINARY/PATH"
            );
            assert!(
                !env.command.iter().any(|a| a.contains("sentinel-bwrap")),
                "LIBRA_BWRAP_BINARY sentinel must not appear when trusted_bwrap_exe is set"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = sentinel;
            let env_none = manager
                .transform(seam_readonly_request(&policy, cwd.path(), &[], &[], None))
                .expect("non-linux sandbox");
            let env_some = manager
                .transform(seam_readonly_request(
                    &policy,
                    cwd.path(),
                    &[],
                    &[],
                    Some(Path::new("/usr/bin/true")),
                ))
                .expect("trusted_bwrap_exe ignored on non-linux sandbox");
            assert_eq!(
                env_none.command, env_some.command,
                "trusted_bwrap_exe must not change non-linux sandbox argv"
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                env_none.command.first().map(String::as_str),
                Some("/usr/bin/sandbox-exec")
            );
            #[cfg(target_os = "windows")]
            assert_eq!(env_none.sandbox, SandboxType::WindowsRestrictedToken);
        }
    }

    #[test]
    fn seam_write_bind_tuple_source_dest() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let dest = cwd.path().join("store");
        std::fs::create_dir(&dest).unwrap();
        let dest_s = dest.to_string_lossy().into_owned();
        let binds = [WritableBind {
            source: PathBuf::from("/proc/self/fd/9"),
            destination: dest,
        }];
        let args = create_bwrap_command_args_with_seccomp(
            vec!["echo".into(), "ok".into()],
            NetworkAccessMode::Denied,
            &SandboxPolicy::ReadOnly,
            cwd.path(),
            &[],
            &[],
            &binds,
            None,
        );
        assert!(
            bwrap_bind_index(&args, "/proc/self/fd/9", &dest_s).is_some(),
            "expected --bind /proc/self/fd/9 {dest_s} in {args:?}"
        );
        let bind_count = args.windows(3).filter(|w| w[0] == "--bind").count();
        assert_eq!(
            bind_count, 1,
            "ReadOnly + one writable-bind must emit exactly one --bind"
        );
    }

    #[test]
    fn seam_write_bind_set_exact() {
        let cwd = tempfile::tempdir().expect("tempdir");
        #[cfg(target_os = "macos")]
        let policy = SandboxPolicy::ReadOnly;
        let store = cwd.path().join("opencode-store");
        std::fs::create_dir(&store).unwrap();
        let store_s = store.to_string_lossy().into_owned();
        let binds = [WritableBind {
            source: PathBuf::from("/proc/self/fd/3"),
            destination: store.clone(),
        }];
        let args = create_bwrap_command_args_with_seccomp(
            vec!["echo".into(), "ok".into()],
            NetworkAccessMode::Denied,
            &SandboxPolicy::ReadOnly,
            cwd.path(),
            &[],
            &[],
            &binds,
            None,
        );
        let binds_found: Vec<_> = args
            .windows(3)
            .filter(|w| w[0] == "--bind")
            .map(|w| (w[1].clone(), w[2].clone()))
            .collect();
        assert_eq!(
            binds_found,
            vec![("/proc/self/fd/3".to_string(), store_s.clone())],
            "writable-bind set must be exactly {{store}}, no default /tmp"
        );
        assert!(
            !args
                .windows(3)
                .any(|w| w[0] == "--bind" && (w[1] == "/tmp" || w[2] == "/tmp")),
            "/tmp must not be a writable bind under ReadOnly+exact store"
        );

        #[cfg(target_os = "macos")]
        {
            let manager = SandboxManager::new();
            let env = manager
                .transform(seam_readonly_request(
                    &policy,
                    cwd.path(),
                    &[],
                    &binds,
                    None,
                ))
                .expect("seatbelt transform");
            let joined = env.command.join("\n");
            assert!(
                joined.contains("(allow file-write*"),
                "seatbelt must emit a write allow for the store"
            );
            assert!(
                env.command.iter().any(|a| a.contains("WRITABLE_BIND_0=")),
                "seatbelt write param for store bind missing in {:?}",
                env.command
            );
            assert!(
                !joined.contains("network-outbound"),
                "Denied network must keep the seatbelt network segment empty"
            );
        }
    }

    #[test]
    fn seam_seatbelt_store_write_segment() {
        let cwd = tempfile::tempdir().expect("tempdir");
        #[cfg(target_os = "macos")]
        let policy = SandboxPolicy::ReadOnly;
        let store = cwd.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let binds = [WritableBind {
            source: PathBuf::from("/proc/self/fd/4"),
            destination: store.clone(),
        }];
        #[cfg(target_os = "macos")]
        {
            let manager = SandboxManager::new();
            let env = manager
                .transform(seam_readonly_request(
                    &policy,
                    cwd.path(),
                    &[],
                    &binds,
                    None,
                ))
                .expect("seatbelt");
            let profile = env
                .command
                .windows(2)
                .find(|w| w[0] == "-p")
                .map(|w| w[1].as_str())
                .unwrap_or("");
            assert!(
                profile.contains("(allow file-write*"),
                "missing file-write* allow: {profile}"
            );
            assert!(
                profile.contains("(subpath (param \"WRITABLE_BIND_0\"))"),
                "missing store write subpath: {profile}"
            );
            // The newline anchor selects the generated bind-scoped section;
            // the base policy's single-line tty ioctl clauses must not
            // satisfy this (they would make the check vacuous).
            let ioctl = profile
                .split("(allow file-ioctl\n")
                .nth(1)
                .expect("generated ioctl section must exist for the store bind")
                .split("\n)")
                .next()
                .expect("generated ioctl section must close");
            assert!(
                !ioctl.contains("WRITABLE_ROOT_"),
                "file-ioctl must not cover WorkspaceWrite roots: {profile}"
            );
            assert!(
                ioctl.contains("WRITABLE_BIND_0"),
                "file-ioctl must name the writable-bind: {profile}"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            let args = create_bwrap_command_args_with_seccomp(
                vec!["echo".into(), "ok".into()],
                NetworkAccessMode::Denied,
                &SandboxPolicy::ReadOnly,
                cwd.path(),
                &[],
                &[],
                &binds,
                None,
            );
            let dest = store.to_string_lossy().into_owned();
            assert!(
                bwrap_bind_index(&args, "/proc/self/fd/4", &dest).is_some(),
                "linux stand-in for seatbelt store write: --bind src dest in {args:?}"
            );
        }
    }

    /// FIX-SBX-01 R2: with a real WorkspaceWrite root in play, file-ioctl
    /// must cover exactly the writable-binds and never the workspace roots —
    /// and with no binds at all the ioctl section must not exist, so the
    /// AgentRuntime WorkspaceWrite seatbelt profile stays byte-identical.
    #[cfg(target_os = "macos")]
    #[test]
    fn seam_seatbelt_ioctl_scoped_to_binds_only() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let root = cwd.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let store = cwd.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![root],
            network_access: NetworkAccess::Denied,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
            allow_metadata_writes: false,
        };
        let manager = SandboxManager::new();
        let profile_for = |binds: &[WritableBind]| -> String {
            let env = manager
                .transform(seam_readonly_request(&policy, cwd.path(), &[], binds, None))
                .expect("seatbelt transform");
            env.command
                .windows(2)
                .find(|w| w[0] == "-p")
                .map(|w| w[1].clone())
                .unwrap_or_default()
        };

        let binds = [WritableBind {
            source: PathBuf::from("/proc/self/fd/4"),
            destination: store,
        }];
        let with_bind = profile_for(&binds);
        assert!(
            with_bind.contains("WRITABLE_ROOT_0"),
            "workspace root param must be present (non-vacuous fixture): {with_bind}"
        );
        // "(allow file-ioctl\n" (with the newline) is the generated
        // bind-scoped section; the base policy's tty clauses are single-line
        // "(allow file-ioctl (…)" and must not satisfy these assertions.
        let ioctl = with_bind
            .split("(allow file-ioctl\n")
            .nth(1)
            .expect("generated ioctl section must exist when binds are present")
            .split("\n)")
            .next()
            .expect("generated ioctl section must close");
        assert!(
            ioctl.contains("WRITABLE_BIND_0"),
            "file-ioctl must name the writable-bind: {with_bind}"
        );
        assert!(
            !ioctl.contains("WRITABLE_ROOT_"),
            "file-ioctl must not cover WorkspaceWrite roots: {with_bind}"
        );

        let without_bind = profile_for(&[]);
        assert!(
            without_bind.contains("WRITABLE_ROOT_0"),
            "workspace root param must survive without binds: {without_bind}"
        );
        assert!(
            !without_bind.contains("(allow file-ioctl\n"),
            "no binds must mean no generated ioctl section (WorkspaceWrite \
             profile byte-unchanged): {without_bind}"
        );
    }

    #[cfg(target_os = "linux")]
    #[serial_test::serial(sandbox_env)]
    #[test]
    fn seam_trusted_bwrap_rejects_user_writable() {
        // The planted binary lives under a user-writable parent (tempdir).
        // Walking ancestors is the replace-binary attack: even a 0755 leaf
        // is untrusted if the caller can unlink/recreate it.
        let cwd = tempfile::tempdir().expect("tempdir");
        let policy = SandboxPolicy::ReadOnly;
        let fake = cwd.path().join("bwrap");
        std::fs::write(&fake, b"#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();
        let manager = SandboxManager::new();
        let err = manager
            .transform(seam_readonly_request(
                &policy,
                cwd.path(),
                &[],
                &[],
                Some(fake.as_path()),
            ))
            .expect_err("user-writable trusted_bwrap_exe must fail closed");
        match err {
            SandboxTransformError::EnforcementFailed { reason } => {
                assert!(
                    reason.contains("writable") || reason.contains("fail-closed"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected EnforcementFailed, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn seam_trusted_bwrap_effective_access_uses_faccessat() {
        // Named-user ACLs for the file owner are ignored (owner class uses
        // owner bits). We cannot chown to another uid here, so the kernel
        // `faccessat(AT_EACCESS, W_OK)` is pinned against known directories:
        // world-writable `/tmp` must report writable; `/usr/bin` (0755 root)
        // must not, unless this process is actually allowed to write it.
        assert!(
            injected_bwrap_path_writable_effective(Path::new("/tmp")),
            "faccessat must report /tmp writable (covers ACL-aware W_OK)"
        );
        let usr_bin = Path::new("/usr/bin");
        if usr_bin.is_dir() {
            let euid = unsafe { libc::geteuid() };
            if euid != 0 {
                assert!(
                    !injected_bwrap_path_writable_effective(usr_bin),
                    "non-root must not have W_OK on /usr/bin"
                );
            }
        }
        assert!(
            injected_bwrap_path_writable_effective(Path::new("/no/such/libra-sbx02-faccessat")),
            "ENOENT and other probe errors must fail closed (treat writable)"
        );
        assert!(
            injected_bwrap_path_writable_effective(Path::new("nul\0path")),
            "interior NUL must fail closed"
        );
    }
}
