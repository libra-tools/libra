//! Minimal Git-compatible `GIT_TRACE2_EVENT` (JSONL) and `GIT_TRACE2_PERF`
//! (pipe-delimited perf) telemetry subsystem (`CS-24`, `GAW-06`, `CSR2-07`).
//!
//! When `GIT_TRACE2_EVENT` is set to an absolute filesystem path, Libra appends
//! newline-delimited JSON objects matching Git's `trace2` event format:
//! - Command lifecycle: `version`, `start`, `cmd_name`, `exit`
//! - Structured data: `data` (`category`, `key`, `value`)
//! - Controlled subprocesses and parallel checkout workers: `child_start` (with
//!   caller-specified argv, e.g. leading `"git"` for compatibility with Git's
//!   `test_subcommand` and `test_checkout_workers`) and `child_exit` (recording
//!   the matched `child_id`, `pid`, and waited `code`).
//!
//! When `GIT_TRACE2_PERF` is set to an absolute filesystem path, Libra appends
//! pipe-delimited Git `trace2` perf lines (`version`, `start`, `cmd_name`,
//! `data`, `child_start`, `child_exit`, `exit`), including
//! `read_directory` / `..directories-visited:<N>` telemetry for `libra clean`.
//!
//! When both environment variables are unset, empty, `"0"`, `"false"`, or not
//! absolute paths, this subsystem performs zero I/O and zero heap allocation.
//! If a target file cannot be opened or written (or is a FIFO/non-regular
//! file), that sink silently disables itself without altering the command's
//! exit code or output.

use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;

/// Environment variable selecting the `trace2` JSONL event target file.
pub const GIT_TRACE2_EVENT_ENV: &str = "GIT_TRACE2_EVENT";

/// Environment variable selecting the `trace2` pipe-delimited perf target file.
pub const GIT_TRACE2_PERF_ENV: &str = "GIT_TRACE2_PERF";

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
    parse_trace2_target(raw)
}

/// Resolve an environment value for `GIT_TRACE2_PERF` into an output path.
///
/// Returns `None` when the variable is unset, empty, explicitly disabled
/// (`"0"` or case-insensitive `"false"`), or not an absolute path.
pub fn parse_trace2_perf_target(raw: Option<&OsStr>) -> Option<PathBuf> {
    parse_trace2_target(raw)
}

fn parse_trace2_target(raw: Option<&OsStr>) -> Option<PathBuf> {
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

struct Trace2Sink {
    path: PathBuf,
    disabled: AtomicBool,
}

impl Trace2Sink {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            disabled: AtomicBool::new(false),
        }
    }

    fn is_enabled(&self) -> bool {
        !self.disabled.load(Ordering::Relaxed)
    }

    fn write_line(&self, line: &str) {
        if self.disabled.load(Ordering::Relaxed) {
            return;
        }
        let result = open_trace2_file(&self.path).and_then(|mut file| {
            file.write_all(line.as_bytes())?;
            file.flush()
        });
        if result.is_err() {
            self.disabled.store(true, Ordering::Relaxed);
        }
    }
}

struct Trace2State {
    event: Option<Trace2Sink>,
    perf: Option<Trace2Sink>,
    sid: String,
    started_at: Instant,
    next_child_id: AtomicU64,
    active_promisor_fetches: Arc<AtomicUsize>,
}

impl Trace2State {
    fn new(event_path: Option<PathBuf>, perf_path: Option<PathBuf>) -> Option<Self> {
        if event_path.is_none() && perf_path.is_none() {
            return None;
        }
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = Utc::now().format("%Y%m%dT%H%M%S%.6fZ");
        let pid = std::process::id();
        Some(Self {
            event: event_path.map(Trace2Sink::new),
            perf: perf_path.map(Trace2Sink::new),
            sid: format!("{ts}-P{pid:08x}-{seq}"),
            started_at: Instant::now(),
            next_child_id: AtomicU64::new(0),
            active_promisor_fetches: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn emit_event<T: Serialize>(&self, payload: &T) {
        let Some(sink) = &self.event else {
            return;
        };
        if !sink.is_enabled() {
            return;
        }
        let Ok(mut line) = serde_json::to_string(payload) else {
            sink.disabled.store(true, Ordering::Relaxed);
            return;
        };
        line.push('\n');
        sink.write_line(&line);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_perf(
        &self,
        line_no: u32,
        event: &str,
        repo: &str,
        t_abs: Option<f64>,
        t_rel: Option<f64>,
        category: &str,
        msg: &str,
    ) {
        let Some(sink) = &self.perf else {
            return;
        };
        if !sink.is_enabled() {
            return;
        }
        let time = Utc::now().format("%H:%M:%S%.6f");
        let loc = format!("src/utils/trace2.rs:{line_no}");
        let t_abs_str = t_abs.map(|v| format!("{v:.6}")).unwrap_or_default();
        let t_rel_str = t_rel.map(|v| format!("{v:.6}")).unwrap_or_default();
        let formatted = format!(
            "{time} {loc:<28} | d0 | {thread:<24} | {event:<12} | {repo:<3} | {t_abs_str:>9} | {t_rel_str:>9} | {category:<12} | {msg}\n",
            thread = "main",
        );
        sink.write_line(&formatted);
    }

    fn now_rfc3339() -> String {
        Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
    }
}

#[derive(Serialize)]
struct VersionEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    evt: &'static str,
    exe: &'static str,
}

#[derive(Serialize)]
struct StartEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    t_abs: f64,
    argv: &'a [String],
}

#[derive(Serialize)]
struct CmdNameEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    name: &'a str,
    hierarchy: &'a str,
}

#[derive(Serialize)]
struct ExitEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    t_abs: f64,
    code: i32,
}

#[derive(Serialize)]
struct DataEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    repo: u32,
    t_abs: f64,
    t_rel: f64,
    nesting: u32,
    category: &'a str,
    key: &'a str,
    value: &'a str,
}

#[derive(Serialize)]
struct ChildStartEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    child_id: u64,
    child_class: &'static str,
    use_shell: bool,
    argv: &'a [&'a str],
}

#[derive(Serialize)]
struct ChildExitEvent<'a> {
    event: &'static str,
    sid: &'a str,
    thread: &'static str,
    time: String,
    file: &'static str,
    line: u32,
    child_id: u64,
    pid: u32,
    code: i32,
    t_rel: f64,
}

/// Open a `GIT_TRACE2_*` target without blocking on FIFOs and verify the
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
            "trace2 target must be a regular file",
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

/// Open a `GIT_TRACE2_*` target and verify it refers to a regular file.
#[cfg(not(unix))]
fn open_trace2_file(path: &Path) -> std::io::Result<std::fs::File> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "trace2 target must be a regular file",
        ));
    }
    Ok(file)
}

/// Handle representing an in-flight virtual child (e.g. an in-process parallel
/// checkout worker thread) that emits a paired `child_exit` when finished.
pub struct VirtualChildHandle {
    session: Arc<Trace2Session>,
    child_id: u64,
    started_at: Instant,
    finished: bool,
}

impl VirtualChildHandle {
    /// Emit `child_exit` with the specified exit `code`.
    pub fn finish(mut self, code: i32) {
        self.finished = true;
        self.session.emit_virtual_child_exit(
            self.child_id,
            code,
            self.started_at.elapsed().as_secs_f64(),
        );
    }
}

impl Drop for VirtualChildHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.session.emit_virtual_child_exit(
                self.child_id,
                -1,
                self.started_at.elapsed().as_secs_f64(),
            );
        }
    }
}

/// Scoped guard for an in-process promisor lazy-fetch transfer (`GAW-08` / `TC-0733`).
///
/// Emits Git-compatible `child_start` (with `fetch.negotiationAlgorithm=noop`),
/// `promisor` / `fetch_count:<N>` data event, and paired `child_exit` when
/// finished or dropped. Performs zero allocation and zero I/O when trace2 is inactive.
pub struct PromisorFetchGuard {
    child: Option<VirtualChildHandle>,
    active_counter: Option<Arc<AtomicUsize>>,
}

impl PromisorFetchGuard {
    /// Complete the traced promisor fetch with exit status `code`.
    pub fn finish(mut self, code: i32) {
        if let Some(child) = self.child.take() {
            child.finish(code);
        }
    }
}

impl Drop for PromisorFetchGuard {
    fn drop(&mut self) {
        if let Some(counter) = self.active_counter.take() {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Active or no-op `GIT_TRACE2_EVENT` / `GIT_TRACE2_PERF` session.
pub struct Trace2Session {
    state: Option<Trace2State>,
}

impl Trace2Session {
    /// Construct a session from `GIT_TRACE2_EVENT` and `GIT_TRACE2_PERF`.
    ///
    /// Performs zero I/O and zero heap allocation when both are disabled.
    pub fn from_env() -> Self {
        let event_target =
            parse_trace2_event_target(std::env::var_os(GIT_TRACE2_EVENT_ENV).as_deref());
        let perf_target =
            parse_trace2_perf_target(std::env::var_os(GIT_TRACE2_PERF_ENV).as_deref());
        Self {
            state: Trace2State::new(event_target, perf_target),
        }
    }

    /// Construct a session writing `GIT_TRACE2_EVENT` JSONL directly to `path`.
    ///
    /// Primarily useful for deterministic isolated tests or explicit tracing
    /// without mutating process-wide environment variables.
    pub fn for_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_absolute() {
            Self {
                state: Trace2State::new(Some(path), None),
            }
        } else {
            Self::disabled()
        }
    }

    /// Construct a session writing `GIT_TRACE2_PERF` directly to `path`.
    pub fn for_perf_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_absolute() {
            Self {
                state: Trace2State::new(None, Some(path)),
            }
        } else {
            Self::disabled()
        }
    }

    /// Construct a session writing to optional event and perf paths.
    pub fn for_paths(event_path: Option<PathBuf>, perf_path: Option<PathBuf>) -> Self {
        let event_path = event_path.filter(|p| p.is_absolute());
        let perf_path = perf_path.filter(|p| p.is_absolute());
        Self {
            state: Trace2State::new(event_path, perf_path),
        }
    }

    /// Construct a permanently disabled no-op session.
    pub const fn disabled() -> Self {
        Self { state: None }
    }

    /// Returns `true` if either event or perf tracing is active and has not
    /// been disabled by an I/O failure.
    pub fn is_enabled(&self) -> bool {
        self.is_event_enabled() || self.is_perf_enabled()
    }

    /// Returns `true` if the `GIT_TRACE2_EVENT` sink is active.
    pub fn is_event_enabled(&self) -> bool {
        self.state
            .as_ref()
            .and_then(|s| s.event.as_ref())
            .is_some_and(Trace2Sink::is_enabled)
    }

    /// Returns `true` if the `GIT_TRACE2_PERF` sink is active.
    pub fn is_perf_enabled(&self) -> bool {
        self.state
            .as_ref()
            .and_then(|s| s.perf.as_ref())
            .is_some_and(Trace2Sink::is_enabled)
    }

    /// Emit the `version` lifecycle event.
    pub fn emit_version(&self) {
        let Some(state) = &self.state else {
            return;
        };
        let line_no = line!();
        state.emit_event(&VersionEvent {
            event: "version",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            evt: TRACE2_EVENT_VERSION,
            exe: env!("CARGO_PKG_VERSION"),
        });
        state.emit_perf(
            line_no,
            "version",
            "",
            None,
            None,
            "",
            env!("CARGO_PKG_VERSION"),
        );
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
        let t_abs = state.started_at.elapsed().as_secs_f64();
        let line_no = line!();
        state.emit_event(&StartEvent {
            event: "start",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            t_abs,
            argv: &argv_strings,
        });
        let joined = argv_strings.join(" ");
        state.emit_perf(line_no, "start", "", Some(t_abs), None, "", &joined);
    }

    /// Emit the `cmd_name` lifecycle event for canonical command `name`.
    pub fn emit_cmd_name(&self, name: &str) {
        let Some(state) = &self.state else {
            return;
        };
        let line_no = line!();
        state.emit_event(&CmdNameEvent {
            event: "cmd_name",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            name,
            hierarchy: name,
        });
        let perf_msg = format!("{name} ({name})");
        state.emit_perf(line_no, "cmd_name", "", None, None, "", &perf_msg);
    }

    /// Emit the `exit` lifecycle event with process exit status `code`.
    pub fn emit_exit(&self, code: i32) {
        let Some(state) = &self.state else {
            return;
        };
        let t_abs = state.started_at.elapsed().as_secs_f64();
        let line_no = line!();
        state.emit_event(&ExitEvent {
            event: "exit",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            t_abs,
            code,
        });
        let perf_msg = format!("code:{code}");
        state.emit_perf(line_no, "exit", "", Some(t_abs), None, "", &perf_msg);
    }

    /// Emit a structured integer `data` record (`data_intmax`) to active trace2
    /// sinks. In `GIT_TRACE2_PERF`, formats as `..{key}:{value}`.
    pub fn emit_data_intmax(&self, category: &str, key: &str, value: u64) {
        let value_str = value.to_string();
        self.emit_data_str(category, key, &value_str);
    }

    /// Emit a structured string `data` record to active trace2 sinks.
    /// In `GIT_TRACE2_PERF`, formats as `..{key}:{value}`.
    pub fn emit_data_str(&self, category: &str, key: &str, value: &str) {
        let Some(state) = &self.state else {
            return;
        };
        let t_abs = state.started_at.elapsed().as_secs_f64();
        let line_no = line!();
        state.emit_event(&DataEvent {
            event: "data",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            repo: 1,
            t_abs,
            t_rel: t_abs,
            nesting: 2,
            category,
            key,
            value,
        });
        let perf_msg = format!("..{key}:{value}");
        state.emit_perf(
            line_no,
            "data",
            "r1",
            Some(t_abs),
            Some(t_abs),
            category,
            &perf_msg,
        );
    }

    /// Emit a `child_start` event for an in-process worker and return a
    /// [`VirtualChildHandle`] that emits the paired `child_exit` when finished.
    pub fn start_virtual_child(
        self: &Arc<Self>,
        trace_argv: &[&str],
    ) -> Option<VirtualChildHandle> {
        let state = self.state.as_ref()?;
        if !self.is_enabled() {
            return None;
        }
        let child_id = state.next_child_id.fetch_add(1, Ordering::Relaxed);
        let started_at = Instant::now();
        let line_no = line!();
        state.emit_event(&ChildStartEvent {
            event: "child_start",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            child_id,
            child_class: "?",
            use_shell: false,
            argv: trace_argv,
        });
        let perf_msg = format!("[ch{child_id}] class:? argv:[{}]", trace_argv.join(" "));
        state.emit_perf(
            line_no,
            "child_start",
            "",
            Some(state.started_at.elapsed().as_secs_f64()),
            None,
            "",
            &perf_msg,
        );
        Some(VirtualChildHandle {
            session: Arc::clone(self),
            child_id,
            started_at,
            finished: false,
        })
    }

    fn emit_virtual_child_exit(&self, child_id: u64, code: i32, t_rel: f64) {
        let Some(state) = &self.state else {
            return;
        };
        let pid = std::process::id();
        let line_no = line!();
        state.emit_event(&ChildExitEvent {
            event: "child_exit",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: line_no,
            child_id,
            pid,
            code,
            t_rel,
        });
        let perf_msg = format!("[ch{child_id}] pid:{pid} code:{code}");
        state.emit_perf(
            line_no,
            "child_exit",
            "",
            Some(state.started_at.elapsed().as_secs_f64()),
            Some(t_rel),
            "",
            &perf_msg,
        );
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
        // Inherit `LIBRA_TRACE`/`GIT_TRACE` across child spawns (`DEFER-I663-05`)
        // and emit a `trace: run_command:` line when tracing is active (`GIC-06`).
        crate::utils::trace::propagate_trace_env(command);
        if let Some((program, rest)) = trace_argv.split_first() {
            crate::utils::trace::emit_run_command_trace(program, rest);
        }

        let Some(state) = &self.state else {
            return command.status();
        };

        let child_id = state.next_child_id.fetch_add(1, Ordering::Relaxed);
        let child_started = Instant::now();
        let start_line = line!();
        state.emit_event(&ChildStartEvent {
            event: "child_start",
            sid: &state.sid,
            thread: "main",
            time: Trace2State::now_rfc3339(),
            file: "src/utils/trace2.rs",
            line: start_line,
            child_id,
            child_class: "?",
            use_shell: false,
            argv: trace_argv,
        });
        let start_perf_msg = format!("[ch{child_id}] class:? argv:[{}]", trace_argv.join(" "));
        state.emit_perf(
            start_line,
            "child_start",
            "",
            Some(state.started_at.elapsed().as_secs_f64()),
            None,
            "",
            &start_perf_msg,
        );

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let t_rel = child_started.elapsed().as_secs_f64();
                let exit_line = line!();
                state.emit_event(&ChildExitEvent {
                    event: "child_exit",
                    sid: &state.sid,
                    thread: "main",
                    time: Trace2State::now_rfc3339(),
                    file: "src/utils/trace2.rs",
                    line: exit_line,
                    child_id,
                    pid: 0,
                    code: -1,
                    t_rel,
                });
                let perf_msg = format!("[ch{child_id}] pid:0 code:-1");
                state.emit_perf(
                    exit_line,
                    "child_exit",
                    "",
                    Some(state.started_at.elapsed().as_secs_f64()),
                    Some(t_rel),
                    "",
                    &perf_msg,
                );
                return Err(err);
            }
        };

        let pid = child.id();
        match child.wait() {
            Ok(status) => {
                let code = exit_status_code(&status);
                let t_rel = child_started.elapsed().as_secs_f64();
                let exit_line = line!();
                state.emit_event(&ChildExitEvent {
                    event: "child_exit",
                    sid: &state.sid,
                    thread: "main",
                    time: Trace2State::now_rfc3339(),
                    file: "src/utils/trace2.rs",
                    line: exit_line,
                    child_id,
                    pid,
                    code,
                    t_rel,
                });
                let perf_msg = format!("[ch{child_id}] pid:{pid} code:{code}");
                state.emit_perf(
                    exit_line,
                    "child_exit",
                    "",
                    Some(state.started_at.elapsed().as_secs_f64()),
                    Some(t_rel),
                    "",
                    &perf_msg,
                );
                Ok(status)
            }
            Err(err) => {
                let t_rel = child_started.elapsed().as_secs_f64();
                let exit_line = line!();
                state.emit_event(&ChildExitEvent {
                    event: "child_exit",
                    sid: &state.sid,
                    thread: "main",
                    time: Trace2State::now_rfc3339(),
                    file: "src/utils/trace2.rs",
                    line: exit_line,
                    child_id,
                    pid,
                    code: -1,
                    t_rel,
                });
                let perf_msg = format!("[ch{child_id}] pid:{pid} code:-1");
                state.emit_perf(
                    exit_line,
                    "child_exit",
                    "",
                    Some(state.started_at.elapsed().as_secs_f64()),
                    Some(t_rel),
                    "",
                    &perf_msg,
                );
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

/// Record an integer telemetry datum (`data_intmax`) on the active task-local
/// trace2 session (or `Trace2Session::from_env()` when called outside CLI scope).
pub fn record_perf_data(category: &str, key: &str, value: u64) {
    if let Some(session) = current_session() {
        session.emit_data_intmax(category, key, value);
    } else {
        Trace2Session::from_env().emit_data_intmax(category, key, value);
    }
}

/// Emit a structured integer `data` record (`..{key}:{value}` in
/// `GIT_TRACE2_PERF` and `{"event":"data",...}` in `GIT_TRACE2_EVENT`) on the
/// active task-local trace2 session (`CFP-17`).
#[allow(dead_code)]
pub(crate) fn emit_data_int(category: &str, key: &str, value: u64) {
    record_perf_data(category, key, value);
}

/// Emit a `promisor` / `fetch_count:<count>` `data` record to active trace2
/// sinks (`CFP-17` / `t6421`).
#[allow(dead_code)]
pub(crate) fn emit_fetch_count(count: u64) {
    emit_data_int("promisor", "fetch_count", count);
}

/// Record a string telemetry datum on the active task-local trace2 session
/// (or `Trace2Session::from_env()` when called outside CLI scope).
pub fn record_data_str(category: &str, key: &str, value: &str) {
    if let Some(session) = current_session() {
        session.emit_data_str(category, key, value);
    } else {
        Trace2Session::from_env().emit_data_str(category, key, value);
    }
}

/// Start a virtual child whose `child_start` argv begins with `"git"` followed
/// by `git_args` (used by parallel checkout workers to match Git's
/// `["git", "checkout--worker"]` telemetry).
pub fn start_virtual_git_child(git_args: &[&str]) -> Option<VirtualChildHandle> {
    let session = current_session().unwrap_or_else(|| Arc::new(Trace2Session::from_env()));
    if !session.is_enabled() {
        return None;
    }
    let mut trace_argv = Vec::with_capacity(git_args.len() + 1);
    trace_argv.push("git");
    trace_argv.extend_from_slice(git_args);
    session.start_virtual_child(&trace_argv)
}

/// Begin tracing a promisor lazy-fetch transfer of `object_count` objects from
/// `remote_name` to active `GIT_TRACE2_EVENT` / `GIT_TRACE2_PERF` sinks.
///
/// Matches Git's `promisor-remote.c` telemetry shape (`child_start` with
/// `fetch.negotiationAlgorithm=noop` + `promisor` / `fetch_count:<N>` data line).
pub fn start_promisor_fetch(remote_name: &str, object_count: u64) -> PromisorFetchGuard {
    let session = current_session().unwrap_or_else(|| Arc::new(Trace2Session::from_env()));
    let Some(state) = session.state.as_ref() else {
        return PromisorFetchGuard {
            child: None,
            active_counter: None,
        };
    };
    if !session.is_enabled() {
        return PromisorFetchGuard {
            child: None,
            active_counter: None,
        };
    }
    let counter = Arc::clone(&state.active_promisor_fetches);
    if counter.fetch_add(1, Ordering::AcqRel) > 0 {
        counter.fetch_sub(1, Ordering::AcqRel);
        return PromisorFetchGuard {
            child: None,
            active_counter: None,
        };
    }
    let trace_argv = [
        "git",
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "fetch",
        remote_name,
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--filter=blob:none",
        "--stdin",
    ];
    let child = session.start_virtual_child(&trace_argv);
    session.emit_data_intmax("promisor", "fetch_count", object_count);
    PromisorFetchGuard {
        child,
        active_counter: Some(counter),
    }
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
    use serde_json::{Value, json};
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

        assert_eq!(parse_trace2_perf_target(None), None);
        assert_eq!(parse_trace2_perf_target(Some(OsStr::new(""))), None);
        assert_eq!(parse_trace2_perf_target(Some(OsStr::new("0"))), None);
        assert_eq!(parse_trace2_perf_target(Some(OsStr::new("false"))), None);
        assert_eq!(
            parse_trace2_perf_target(Some(OsStr::new("relative.perf"))),
            None
        );
        let perf_abs = dir.path().join("trace.perf");
        assert_eq!(
            parse_trace2_perf_target(Some(perf_abs.as_os_str())),
            Some(perf_abs)
        );
    }

    #[test]
    fn disabled_session_performs_no_io() {
        let session = Trace2Session::disabled();
        assert!(!session.is_enabled());
        assert!(!session.is_event_enabled());
        assert!(!session.is_perf_enabled());
        session.emit_version();
        session.emit_start(&["libra", "status"]);
        session.emit_cmd_name("status");
        session.emit_data_intmax("read_directory", "directories-visited", 1);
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

        let perf_session = Trace2Session::for_perf_path(dir.path());
        assert!(perf_session.is_perf_enabled());
        perf_session.emit_version();
        assert!(!perf_session.is_perf_enabled());
        perf_session.emit_exit(0);
    }

    #[test]
    fn perf_session_emits_pipe_delimited_lifecycle_and_data() {
        let dir = tempdir().expect("tempdir");
        let perf_path = dir.path().join("trace.perf");
        let session = Trace2Session::for_perf_path(&perf_path);
        assert!(session.is_perf_enabled());
        assert!(!session.is_event_enabled());

        session.emit_version();
        session.emit_start(&["libra", "clean", "-ffdxn", "-e", "untracked"]);
        session.emit_cmd_name("clean");
        session.emit_data_intmax("read_directory", "directories-visited", 1);
        session.emit_exit(0);

        let content = std::fs::read_to_string(&perf_path).expect("read perf trace");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 5, "perf lines: {content}");
        assert!(lines[0].contains("| version"));
        assert!(lines[1].contains("| start"));
        assert!(lines[1].contains("libra clean -ffdxn -e untracked"));
        assert!(lines[2].contains("| cmd_name"));
        assert!(lines[2].contains("clean (clean)"));
        assert!(lines[3].contains("| data"));
        assert!(lines[3].contains("read_directory"));
        assert!(lines[3].contains("..directories-visited:1"));
        assert!(lines[4].contains("| exit"));
        assert!(lines[4].contains("code:0"));
    }

    #[test]
    fn virtual_child_emits_git_ordered_event_fields() {
        let dir = tempdir().expect("tempdir");
        let event_path = dir.path().join("workers.jsonl");
        let session = Arc::new(Trace2Session::for_path(&event_path));

        let guard = session
            .start_virtual_child(&["git", "checkout--worker"])
            .expect("virtual child handle");
        guard.finish(0);

        let content = std::fs::read_to_string(&event_path).expect("read event file");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        // Verify Git-compatible key ordering ("event" precedes "argv").
        assert!(
            lines[0].starts_with("{\"event\":\"child_start\","),
            "unexpected line order: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("\"argv\":[\"git\",\"checkout--worker\"]"),
            "missing worker argv: {}",
            lines[0]
        );
        let start_val: Value = serde_json::from_str(lines[0]).expect("valid json");
        let exit_val: Value = serde_json::from_str(lines[1]).expect("valid json");
        assert_eq!(start_val["event"], "child_start");
        assert_eq!(start_val["argv"], json!(["git", "checkout--worker"]));
        assert_eq!(exit_val["event"], "child_exit");
        assert_eq!(exit_val["child_id"], start_val["child_id"]);
        assert_eq!(exit_val["code"], 0);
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

        let perf_no_reader = Trace2Session::for_perf_path(&fifo_path);
        assert!(perf_no_reader.is_perf_enabled());
        perf_no_reader.emit_version();
        assert!(
            !perf_no_reader.is_perf_enabled(),
            "FIFO without reader must disable trace2 perf session"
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

    #[tokio::test]
    async fn start_promisor_fetch_emits_perf_and_event_records() {
        let dir = tempdir().expect("tempdir");
        let event_path = dir.path().join("promisor.jsonl");
        let perf_path = dir.path().join("promisor.perf");
        let session = Arc::new(Trace2Session {
            state: Trace2State::new(Some(event_path.clone()), Some(perf_path.clone())),
        });

        with_session(Arc::clone(&session), async {
            let guard = start_promisor_fetch("origin", 3);
            guard.finish(0);
        })
        .await;

        let perf = std::fs::read_to_string(&perf_path).expect("read perf trace");
        assert!(
            perf.lines().any(|line| {
                line.contains("| d0 |")
                    && line.contains("| child_start")
                    && line.contains("fetch.negotiationAlgorithm=noop")
                    && line.contains("fetch origin")
            }),
            "missing promisor child_start perf line:\n{perf}"
        );
        assert!(
            perf.lines().any(|line| {
                line.contains("| d0 |")
                    && line.contains("| data")
                    && line.contains("| promisor")
                    && line.contains("..fetch_count:3")
            }),
            "missing promisor fetch_count perf line:\n{perf}"
        );
        assert!(
            perf.lines().any(|line| line.contains("| d0 |")
                && line.contains("| child_exit")
                && line.contains("code:0")),
            "missing promisor child_exit perf line:\n{perf}"
        );

        let event_text = std::fs::read_to_string(&event_path).expect("read event trace");
        let events: Vec<Value> = event_text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid json line"))
            .collect();
        assert_eq!(events.len(), 3, "expected child_start + data + child_exit");
        assert_eq!(events[0]["event"], "child_start");
        assert_eq!(events[1]["event"], "data");
        assert_eq!(events[1]["category"], "promisor");
        assert_eq!(events[1]["key"], "fetch_count");
        assert_eq!(events[1]["value"], "3");
        assert_eq!(events[2]["event"], "child_exit");
        assert_eq!(events[2]["code"], 0);
    }

    #[tokio::test]
    async fn emit_data_int_and_fetch_count_record_perf_and_event_data() {
        let dir = tempdir().expect("tempdir");
        let event_path = dir.path().join("data.jsonl");
        let perf_path = dir.path().join("data.perf");
        let session = Arc::new(Trace2Session::for_paths(
            Some(event_path.clone()),
            Some(perf_path.clone()),
        ));

        with_session(Arc::clone(&session), async {
            emit_data_int("fetch", "total-rounds", 2);
            emit_fetch_count(12);
        })
        .await;

        let perf = std::fs::read_to_string(&perf_path).expect("read perf trace");
        assert!(
            perf.lines()
                .any(|line| line.contains("| fetch") && line.contains("..total-rounds:2")),
            "missing fetch total-rounds perf line:\n{perf}"
        );
        assert!(
            perf.lines()
                .any(|line| line.contains("| promisor") && line.contains("..fetch_count:12")),
            "missing promisor fetch_count perf line:\n{perf}"
        );

        let event_text = std::fs::read_to_string(&event_path).expect("read event trace");
        let events: Vec<Value> = event_text
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid json line"))
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["category"], "fetch");
        assert_eq!(events[0]["key"], "total-rounds");
        assert_eq!(events[0]["value"], "2");
        assert_eq!(events[1]["category"], "promisor");
        assert_eq!(events[1]["key"], "fetch_count");
        assert_eq!(events[1]["value"], "12");
    }
}
