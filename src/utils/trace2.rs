//! Minimal Git-compatible `GIT_TRACE2_EVENT` JSONL event subsystem (`CS-24`).
//!
//! When `GIT_TRACE2_EVENT` is set to an absolute filesystem path, Libra appends
//! newline-delimited JSON objects matching Git's `trace2` event format:
//! - Command lifecycle: `version`, `start`, `cmd_name`, `exit`
//! - Controlled subprocesses: `child_start` (with caller-specified argv, e.g.
//!   leading `"git"` for compatibility with Git's `test_subcommand`) and
//!   `child_exit` (recording the matched `child_id`, `pid`, and waited `code`).
//!
//! When `GIT_TRACE2_EVENT` is unset, empty, `"0"`, `"false"`, or not an
//! absolute path, this subsystem performs zero I/O and zero heap allocation.
//! If the target file cannot be opened or written, tracing silently disables
//! itself without altering the command's exit code or output.

use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

/// Environment variable selecting the `trace2` JSONL event target file.
pub const GIT_TRACE2_EVENT_ENV: &str = "GIT_TRACE2_EVENT";

/// Git trace2 event schema version string.
pub const TRACE2_EVENT_VERSION: &str = "4";

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    static ACTIVE_SESSION: Arc<Trace2Session>;
}

/// Resolve an environment value for `GIT_TRACE2_EVENT` into an output path.
///
/// Returns `None` when the variable is unset, empty, explicitly disabled
/// (`"0"` or case-insensitive `"false"`), or not an absolute path.
pub fn parse_trace2_event_target(raw: Option<&OsStr>) -> Option<PathBuf> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    if let Some(s) = raw.to_str()
        && (s == "0" || s.eq_ignore_ascii_case("false"))
    {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

struct Trace2State {
    path: PathBuf,
    sid: String,
    started_at: Instant,
    next_child_id: AtomicU64,
    disabled: AtomicBool,
}

impl Trace2State {
    fn new(path: PathBuf) -> Self {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = Utc::now().format("%Y%m%dT%H%M%S%.6fZ");
        let pid = std::process::id();
        Self {
            path,
            sid: format!("{ts}-P{pid:08x}-{seq}"),
            started_at: Instant::now(),
            next_child_id: AtomicU64::new(0),
            disabled: AtomicBool::new(false),
        }
    }

    fn emit(&self, event: Value) {
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut line) = serde_json::to_string(&event) else {
            self.disabled.store(true, Ordering::Relaxed);
            return;
        };
        line.push('\n');
        let result = open_trace2_file(&self.path).and_then(|mut file| {
            file.write_all(line.as_bytes())?;
            file.flush()
        });
        if result.is_err() {
            self.disabled.store(true, Ordering::Relaxed);
        }
    }

    fn now_rfc3339() -> String {
        Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
    }
}

/// Open the `GIT_TRACE2_EVENT` target without blocking on FIFOs and verify the
/// opened descriptor refers to a regular file before writing.
#[cfg(unix)]
fn open_trace2_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "trace2 event target must be a regular file",
        ));
    }
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (flags & libc::O_NONBLOCK) != 0
        && unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

/// Open the `GIT_TRACE2_EVENT` target and verify it refers to a regular file.
#[cfg(not(unix))]
fn open_trace2_file(path: &Path) -> std::io::Result<std::fs::File> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "trace2 event target must be a regular file",
        ));
    }
    Ok(file)
}

/// Active or no-op `GIT_TRACE2_EVENT` session.
pub struct Trace2Session {
    state: Option<Trace2State>,
}

impl Trace2Session {
    /// Construct a session from the `GIT_TRACE2_EVENT` environment variable.
    ///
    /// Performs zero I/O and zero heap allocation when disabled.
    pub fn from_env() -> Self {
        let target = parse_trace2_event_target(std::env::var_os(GIT_TRACE2_EVENT_ENV).as_deref());
        Self {
            state: target.map(Trace2State::new),
        }
    }

    /// Construct a session writing directly to `path`.
    ///
    /// Primarily useful for deterministic isolated tests or explicit tracing
    /// without mutating process-wide environment variables.
    pub fn for_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_absolute() {
            Self {
                state: Some(Trace2State::new(path)),
            }
        } else {
            Self::disabled()
        }
    }

    /// Construct a permanently disabled no-op session.
    pub const fn disabled() -> Self {
        Self { state: None }
    }

    /// Returns `true` if this session is configured to emit events and has not
    /// been disabled by an I/O failure.
    pub fn is_enabled(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| !s.disabled.load(Ordering::Relaxed))
    }

    /// Emit the `version` lifecycle event.
    pub fn emit_version(&self) {
        let Some(state) = &self.state else {
            return;
        };
        state.emit(json!({
            "event": "version",
            "sid": state.sid,
            "thread": "main",
            "time": Trace2State::now_rfc3339(),
            "file": "src/utils/trace2.rs",
            "line": line!(),
            "evt": TRACE2_EVENT_VERSION,
            "exe": env!("CARGO_PKG_VERSION"),
        }));
    }

    /// Emit the `start` lifecycle event with the invocation `argv`.
    pub fn emit_start<S: AsRef<OsStr>>(&self, argv: &[S]) {
        let Some(state) = &self.state else {
            return;
        };
        let argv_strings: Vec<String> = argv
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect();
        state.emit(json!({
            "event": "start",
            "sid": state.sid,
            "thread": "main",
            "time": Trace2State::now_rfc3339(),
            "file": "src/utils/trace2.rs",
            "line": line!(),
            "t_abs": state.started_at.elapsed().as_secs_f64(),
            "argv": argv_strings,
        }));
    }

    /// Emit the `cmd_name` lifecycle event for canonical command `name`.
    pub fn emit_cmd_name(&self, name: &str) {
        let Some(state) = &self.state else {
            return;
        };
        state.emit(json!({
            "event": "cmd_name",
            "sid": state.sid,
            "thread": "main",
            "time": Trace2State::now_rfc3339(),
            "file": "src/utils/trace2.rs",
            "line": line!(),
            "name": name,
            "hierarchy": name,
        }));
    }

    /// Emit the `exit` lifecycle event with process exit status `code`.
    pub fn emit_exit(&self, code: i32) {
        let Some(state) = &self.state else {
            return;
        };
        state.emit(json!({
            "event": "exit",
            "sid": state.sid,
            "thread": "main",
            "time": Trace2State::now_rfc3339(),
            "file": "src/utils/trace2.rs",
            "line": line!(),
            "t_abs": state.started_at.elapsed().as_secs_f64(),
            "code": code,
        }));
    }

    /// Spawn `command` and wait for it to finish, emitting paired `child_start`
    /// and `child_exit` trace2 events.
    ///
    /// `trace_argv` is recorded as the `argv` field of `child_start` (allowing
    /// callers to set `trace_argv[0] = "git"` for compatibility with Git's
    /// `test_subcommand`). If spawning fails, `child_exit` is still emitted
    /// with `code: -1` and `pid: 0` (matching Git `run-command.c:740,965-967`).
    pub fn run_child(
        &self,
        command: &mut Command,
        trace_argv: &[&str],
    ) -> std::io::Result<ExitStatus> {
        let Some(state) = &self.state else {
            return command.status();
        };

        let child_id = state.next_child_id.fetch_add(1, Ordering::Relaxed);
        let child_started = Instant::now();
        state.emit(json!({
            "event": "child_start",
            "sid": state.sid,
            "thread": "main",
            "time": Trace2State::now_rfc3339(),
            "file": "src/utils/trace2.rs",
            "line": line!(),
            "child_id": child_id,
            "child_class": "?",
            "use_shell": false,
            "argv": trace_argv,
        }));

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                state.emit(json!({
                    "event": "child_exit",
                    "sid": state.sid,
                    "thread": "main",
                    "time": Trace2State::now_rfc3339(),
                    "file": "src/utils/trace2.rs",
                    "line": line!(),
                    "child_id": child_id,
                    "pid": 0,
                    "code": -1,
                    "t_rel": child_started.elapsed().as_secs_f64(),
                }));
                return Err(err);
            }
        };

        let pid = child.id();
        match child.wait() {
            Ok(status) => {
                let code = exit_status_code(&status);
                state.emit(json!({
                    "event": "child_exit",
                    "sid": state.sid,
                    "thread": "main",
                    "time": Trace2State::now_rfc3339(),
                    "file": "src/utils/trace2.rs",
                    "line": line!(),
                    "child_id": child_id,
                    "pid": pid,
                    "code": code,
                    "t_rel": child_started.elapsed().as_secs_f64(),
                }));
                Ok(status)
            }
            Err(err) => {
                state.emit(json!({
                    "event": "child_exit",
                    "sid": state.sid,
                    "thread": "main",
                    "time": Trace2State::now_rfc3339(),
                    "file": "src/utils/trace2.rs",
                    "line": line!(),
                    "child_id": child_id,
                    "pid": pid,
                    "code": -1,
                    "t_rel": child_started.elapsed().as_secs_f64(),
                }));
                Err(err)
            }
        }
    }

    /// Spawn `command` and wait for completion, recording `child_start` with
    /// `"git"` as `argv[0]` followed by `git_args`.
    pub fn run_git_child(
        &self,
        command: &mut Command,
        git_args: &[&str],
    ) -> std::io::Result<ExitStatus> {
        let mut trace_argv = Vec::with_capacity(git_args.len() + 1);
        trace_argv.push("git");
        trace_argv.extend_from_slice(git_args);
        self.run_child(command, &trace_argv)
    }
}

fn exit_status_code(status: &ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

/// Execute `fut` with `session` bound as the active task-local trace2 session.
pub async fn with_session<F>(session: Arc<Trace2Session>, fut: F) -> F::Output
where
    F: std::future::Future,
{
    ACTIVE_SESSION.scope(session, fut).await
}

/// Return the currently active task-local trace2 session, if any.
pub fn current_session() -> Option<Arc<Trace2Session>> {
    ACTIVE_SESSION.try_with(Arc::clone).ok()
}

/// Run a traced subprocess using the active task-local session if present,
/// otherwise falling back to `GIT_TRACE2_EVENT` from the process environment.
pub fn run_traced_child(command: &mut Command, trace_argv: &[&str]) -> std::io::Result<ExitStatus> {
    if let Some(session) = current_session() {
        session.run_child(command, trace_argv)
    } else {
        Trace2Session::from_env().run_child(command, trace_argv)
    }
}

/// Run a traced subprocess whose `child_start` argv begins with `"git"`
/// followed by `git_args`.
pub fn run_traced_git_child(
    command: &mut Command,
    git_args: &[&str],
) -> std::io::Result<ExitStatus> {
    if let Some(session) = current_session() {
        session.run_git_child(command, git_args)
    } else {
        Trace2Session::from_env().run_git_child(command, git_args)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn parse_target_rejects_disabled_and_relative_values() {
        assert_eq!(parse_trace2_event_target(None), None);
        assert_eq!(parse_trace2_event_target(Some(OsStr::new(""))), None);
        assert_eq!(parse_trace2_event_target(Some(OsStr::new("0"))), None);
        assert_eq!(parse_trace2_event_target(Some(OsStr::new("false"))), None);
        assert_eq!(parse_trace2_event_target(Some(OsStr::new("FALSE"))), None);
        assert_eq!(
            parse_trace2_event_target(Some(OsStr::new("relative/trace.jsonl"))),
            None
        );
        assert_eq!(parse_trace2_event_target(Some(OsStr::new("1"))), None);

        let dir = tempdir().expect("tempdir");
        let abs = dir.path().join("events.jsonl");
        assert_eq!(parse_trace2_event_target(Some(abs.as_os_str())), Some(abs));
    }

    #[test]
    fn disabled_session_performs_no_io() {
        let session = Trace2Session::disabled();
        assert!(!session.is_enabled());
        session.emit_version();
        session.emit_start(&["libra", "status"]);
        session.emit_cmd_name("status");
        session.emit_exit(0);
    }

    #[test]
    fn unwritable_target_disables_silently() {
        let dir = tempdir().expect("tempdir");
        // An existing directory cannot be opened for append.
        let session = Trace2Session::for_path(dir.path());
        assert!(session.is_enabled());
        session.emit_version();
        assert!(!session.is_enabled());
        // Subsequent emits remain silent no-ops.
        session.emit_exit(0);
    }

    #[test]
    fn spawn_failure_emits_child_start_and_negative_one_exit() {
        let dir = tempdir().expect("tempdir");
        let trace_path = dir.path().join("spawn-fail.jsonl");
        let session = Trace2Session::for_path(&trace_path);

        let missing = dir.path().join("definitely-missing-binary");
        let err = session
            .run_git_child(&mut Command::new(&missing), &["maintenance", "run"])
            .expect_err("spawning nonexistent binary should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let content = std::fs::read_to_string(&trace_path).expect("read trace file");
        let events: Vec<Value> = content
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid json line"))
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "child_start");
        assert_eq!(events[0]["argv"], json!(["git", "maintenance", "run"]));
        assert_eq!(events[1]["event"], "child_exit");
        assert_eq!(events[1]["child_id"], events[0]["child_id"]);
        assert_eq!(events[1]["code"], -1);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_trace2_target_disables_without_blocking() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
            time::Duration,
        };

        let dir = tempdir().expect("tempdir");
        let fifo_path = dir.path().join("events.fifo");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstring fifo path");
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        // 1. FIFO with no reader must return immediately (ENXIO) and disable tracing.
        let started = Instant::now();
        let session_no_reader = Trace2Session::for_path(&fifo_path);
        assert!(session_no_reader.is_enabled());
        session_no_reader.emit_version();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "emit_version blocked on FIFO without reader"
        );
        assert!(
            !session_no_reader.is_enabled(),
            "FIFO without reader must disable trace2 session"
        );

        // 2. FIFO with an open reader must still be rejected as a non-regular file.
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_path)
            .expect("open nonblocking fifo reader");
        let session_with_reader = Trace2Session::for_path(&fifo_path);
        assert!(session_with_reader.is_enabled());
        session_with_reader.emit_version();
        assert!(
            !session_with_reader.is_enabled(),
            "FIFO with reader must be rejected because it is not a regular file"
        );
    }
}
