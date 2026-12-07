//! Process-level `LIBRA_TRACE` and `GIT_TRACE` compatibility tracing.
//!
//! Design decisions (`docs/development/plan/issues/663.md`):
//! - **ADR-TR-01:** `LIBRA_TRACE` takes precedence over `GIT_TRACE`. When both
//!   are set and `LIBRA_TRACE` selects an active sink, a single precedence line
//!   (`trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE`) is emitted
//!   to that sink. When `LIBRA_TRACE` is `0` or `false`, tracing is silently
//!   disabled even if `GIT_TRACE` is set.
//! - **ADR-TR-02:** Trace lines emit only static command/subcommand names and
//!   action verbs (`trace: built-in: [<ISO8601> ]<command>[ <subcommand>] invoke`),
//!   never arbitrary argv values. Any URL passed to [`redact_trace_url`] is
//!   sanitized through [`crate::utils::redact::redact_url_credentials`].
//! - **ADR-TR-03:** Zero overhead (no allocation, no I/O) when neither env var
//!   is set. Sink open/write failures warn once on stderr and disable tracing
//!   without changing the command exit code.
//! - **ADR-TR-04:** Numeric file descriptors (`0..=1023`) are Unix-only and
//!   written via `libc::write` without duplicating or closing the caller's fd.

use std::{
    ffi::OsStr,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};

/// Environment variable for Libra-native built-in command tracing.
pub const LIBRA_TRACE_ENV: &str = "LIBRA_TRACE";
/// Git-compatible fallback tracing environment variable.
pub const GIT_TRACE_ENV: &str = "GIT_TRACE";

/// Highest Unix file descriptor number accepted by `LIBRA_TRACE` / `GIT_TRACE`.
pub const MAX_TRACE_FD: u32 = 1023;

/// Fixed warning printed when a trace file or fd cannot be opened/written.
pub const WARN_CANNOT_OPEN: &str = "warning: LIBRA_TRACE disabled: cannot open trace target";
/// Fixed warning printed when a numeric fd exceeds [`MAX_TRACE_FD`].
pub const WARN_FD_OUT_OF_RANGE: &str = "warning: LIBRA_TRACE disabled: fd out of range";
/// Fixed warning printed when a numeric fd is requested on a non-Unix platform.
pub const WARN_FD_UNSUPPORTED: &str =
    "warning: LIBRA_TRACE disabled: fd unsupported on this platform";

/// Precedence marker line emitted when `LIBRA_TRACE` overrides `GIT_TRACE`.
pub const PRECEDENCE_LINE: &str = "trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE";

/// Static allowlist of Libra top-level commands and aliases. Only strings from
/// this table (or `"version"` / `"help"` / `"cli"`) may appear as the command
/// field in a trace line, preventing arbitrary argument values from leaking.
const KNOWN_COMMANDS: &[&str] = &[
    "add",
    "alternates",
    "am",
    "apply",
    "archive",
    "auth",
    "automation",
    "bisect",
    "blame",
    "branch",
    "bundle",
    "cache",
    "cat-file",
    "cfg",
    "check-attr",
    "check-ignore",
    "check-mailmap",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "cloud",
    "commit",
    "commit-tree",
    "completions",
    "config",
    "count-objects",
    "credential",
    "delete",
    "deps",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "dirty",
    "fast-export",
    "fast-import",
    "fetch",
    "file",
    "fmt-merge-msg",
    "for-each-ref",
    "format-patch",
    "fsck",
    "gc",
    "grep",
    "hash-object",
    "help",
    "hist",
    "history",
    "hydrate",
    "init",
    "investigate",
    "layer",
    "lfs",
    "log",
    "logfile",
    "login",
    "logout",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "mailinfo",
    "maintenance",
    "media",
    "mega2",
    "memory",
    "merge",
    "merge-base",
    "merge-file",
    "mergetool",
    "metadata",
    "mv",
    "notes",
    "open",
    "pull",
    "push",
    "read-tree",
    "rebase",
    "receive-pack",
    "reflog",
    "remote",
    "remove",
    "repack",
    "replace",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "review",
    "revision",
    "rm",
    "sandbox",
    "service",
    "shortlog",
    "show",
    "show-ref",
    "sparse-view",
    "st",
    "stash",
    "status",
    "switch",
    "symbolic-ref",
    "tag",
    "ui",
    "unstage",
    "update-index",
    "update-ref",
    "upgrade",
    "upload-pack",
    "var",
    "verify-pack",
    "whoami",
    "worktree",
    "write-tree",
    "wt",
];

/// Static allowlist of safe subcommand names for multi-subcommand top-level
/// commands. Any token outside this allowlist is omitted.
fn known_subcommand(command: &str, candidate: &str) -> Option<&'static str> {
    let allowed: &[&str] = match command {
        "logfile" => &["info"],
        "memory" => &["status", "list", "show", "rebuild", "recall", "search"],
        "stash" => &[
            "push", "pop", "apply", "list", "drop", "clear", "show", "branch",
        ],
        "remote" => &[
            "add", "remove", "rm", "rename", "show", "get-url", "set-url", "prune",
        ],
        "worktree" | "wt" => &[
            "add", "list", "remove", "prune", "lock", "unlock", "move", "repair",
        ],
        "lfs" => &["track", "untrack", "ls-files", "locks", "lock", "unlock"],
        "notes" => &["add", "append", "copy", "edit", "list", "remove", "show"],
        "bisect" => &["start", "good", "bad", "reset", "skip", "log", "run"],
        "reflog" => &["show", "expire", "delete", "exists"],
        _ => return None,
    };
    allowed.iter().copied().find(|&sub| sub == candidate)
}

/// Trace formatting verbosity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceLevel {
    /// Level 1 (`1` / `true` / file / fd): `trace: built-in: <command>[ <sub>] invoke`
    Standard,
    /// Level 2 (`2`): `trace: built-in: <ISO8601> <command>[ <sub>] invoke`
    Timestamped,
}

/// Classification of a raw string as a Unix file descriptor (`ADR-TR-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdClassification {
    /// Valid Unix file descriptor in `0..=1023`.
    Fd(u32),
    /// Pure ASCII digits representing an integer greater than `1023`.
    OutOfRange,
    /// Pure ASCII digits on a non-Unix target (`unix == false`).
    Unsupported,
    /// Not a non-negative ASCII integer descriptor.
    Invalid,
}

/// Classify a raw string as a Unix file descriptor for `LIBRA_TRACE` / `GIT_TRACE`.
///
/// Pure function so non-Unix `Unsupported` handling can be unit-tested on any
/// host (`ADR-TR-04`, `I663-04` AC6/AC7).
pub fn classify_fd(raw: &str, unix: bool) -> FdClassification {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return FdClassification::Invalid;
    }
    if !unix {
        return FdClassification::Unsupported;
    }
    match raw.parse::<u32>() {
        Ok(fd) if fd <= MAX_TRACE_FD => FdClassification::Fd(fd),
        _ => FdClassification::OutOfRange,
    }
}

/// Output target selected by a trace environment value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceTarget {
    /// Emit trace lines to process stderr at the given level.
    Stderr(TraceLevel),
    /// Create or append trace lines to an absolute filesystem path.
    File(PathBuf),
    /// Write trace lines directly to an inherited Unix file descriptor (`3..=1023`).
    Fd(u32),
}

/// Result of resolving `LIBRA_TRACE` and `GIT_TRACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceResolution {
    /// Neither variable is set, or the winning variable explicitly disables tracing.
    Off,
    /// Active tracing target. `overrides_git_trace` is `true` when both
    /// `LIBRA_TRACE` and a non-empty `GIT_TRACE` were set.
    Enabled {
        target: TraceTarget,
        overrides_git_trace: bool,
    },
    /// Invalid or unsupported target; warn once on stderr and disable tracing.
    DisabledWithWarning(&'static str),
}

/// Parse a single trace env value (from `LIBRA_TRACE` or `GIT_TRACE`).
pub fn parse_trace_value(raw: &OsStr, unix: bool) -> TraceResolution {
    if raw.is_empty() {
        return TraceResolution::Off;
    }
    if let Some(s) = raw.to_str() {
        if s == "0" || s.eq_ignore_ascii_case("false") {
            return TraceResolution::Off;
        }
        if s == "1" || s.eq_ignore_ascii_case("true") {
            return TraceResolution::Enabled {
                target: TraceTarget::Stderr(TraceLevel::Standard),
                overrides_git_trace: false,
            };
        }
        if s == "2" {
            return TraceResolution::Enabled {
                target: TraceTarget::Stderr(TraceLevel::Timestamped),
                overrides_git_trace: false,
            };
        }
    }

    let path = Path::new(raw);
    if path.is_absolute() {
        return TraceResolution::Enabled {
            target: TraceTarget::File(path.to_path_buf()),
            overrides_git_trace: false,
        };
    }

    let Some(s) = raw.to_str() else {
        return TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN);
    };

    match classify_fd(s, unix) {
        FdClassification::Fd(2) => TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        },
        // Never write trace lines to stdin (0) or stdout (1).
        FdClassification::Fd(0 | 1) => TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN),
        FdClassification::Fd(fd) => TraceResolution::Enabled {
            target: TraceTarget::Fd(fd),
            overrides_git_trace: false,
        },
        FdClassification::OutOfRange => TraceResolution::DisabledWithWarning(WARN_FD_OUT_OF_RANGE),
        FdClassification::Unsupported => TraceResolution::DisabledWithWarning(WARN_FD_UNSUPPORTED),
        FdClassification::Invalid => TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN),
    }
}

/// Resolve effective trace configuration from `LIBRA_TRACE` and `GIT_TRACE`
/// values (`ADR-TR-01`).
pub fn resolve_trace_env(
    libra_trace: Option<&OsStr>,
    git_trace: Option<&OsStr>,
    unix: bool,
) -> TraceResolution {
    if let Some(libra_val) = libra_trace {
        let git_is_set = git_trace.is_some_and(|v| !v.is_empty());
        return match parse_trace_value(libra_val, unix) {
            TraceResolution::Enabled { target, .. } => TraceResolution::Enabled {
                target,
                overrides_git_trace: git_is_set,
            },
            other => other,
        };
    }
    match git_trace {
        Some(git_val) => parse_trace_value(git_val, unix),
        None => TraceResolution::Off,
    }
}

/// Redact any credentials embedded in a URL before trace formatting (`ADR-TR-02`).
pub fn redact_trace_url(raw: &str) -> String {
    crate::utils::redact::redact_url_credentials(raw)
}

/// Returns `true` when `flag` is a root Libra global option that consumes the
/// immediately following argv token as its value.
fn global_flag_takes_separate_value(flag: &str) -> bool {
    matches!(
        flag,
        "-C" | "-c"
            | "--git-dir"
            | "--work-tree"
            | "--progress"
            | "--max-connections"
            | "--namespace"
    )
}

/// Extract a static allowlisted `(command, optional subcommand)` pair from raw
/// process `argv` (with `argv[0]` as the program name). Never returns arbitrary
/// argument values.
pub fn extract_command_tokens<S: AsRef<OsStr>>(argv: &[S]) -> (&'static str, Option<&'static str>) {
    let mut saw_version = false;
    let mut saw_help = false;
    let mut skip_next = false;
    let mut found_command: Option<&'static str> = None;

    for raw in argv.iter().skip(1) {
        let Some(token) = raw.as_ref().to_str() else {
            if skip_next {
                skip_next = false;
            }
            continue;
        };

        if let Some(cmd) = found_command {
            if !token.starts_with('-')
                && let Some(sub) = known_subcommand(cmd, token)
            {
                return (cmd, Some(sub));
            }
            // Stop after the first token following the command so positional
            // arguments or flag values are never misread as subcommands.
            return (cmd, None);
        }

        if skip_next {
            skip_next = false;
            continue;
        }

        if token == "--" {
            break;
        }

        if token == "--version" || token == "-V" {
            saw_version = true;
            continue;
        }
        if token == "--help" || token == "-h" {
            saw_help = true;
            continue;
        }

        if token.starts_with('-') {
            if global_flag_takes_separate_value(token) {
                skip_next = true;
            }
            continue;
        }

        if let Some(&cmd) = KNOWN_COMMANDS.iter().find(|&&known| known == token) {
            found_command = Some(cmd);
        }
    }

    if let Some(cmd) = found_command {
        return (cmd, None);
    }
    if saw_version {
        return ("version", None);
    }
    if saw_help {
        return ("help", None);
    }
    ("cli", None)
}

/// Format a single built-in trace line without trailing newline (`ADR-TR-02`).
///
/// - `TraceLevel::Standard`: `trace: built-in: <command>[ <subcommand>] invoke`
/// - `TraceLevel::Timestamped`: `trace: built-in: <ISO8601-UTC> <command>[ <subcommand>] invoke`
pub fn format_trace_line<S: AsRef<OsStr>>(
    argv: &[S],
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let (command, subcommand) = extract_command_tokens(argv);
    match level {
        TraceLevel::Standard => match subcommand {
            Some(sub) => format!("trace: built-in: {command} {sub} invoke"),
            None => format!("trace: built-in: {command} invoke"),
        },
        TraceLevel::Timestamped => {
            let owned_ts;
            let ts = match timestamp_utc {
                Some(ts) => ts,
                None => {
                    owned_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
                    owned_ts.as_str()
                }
            };
            match subcommand {
                Some(sub) => format!("trace: built-in: {ts} {command} {sub} invoke"),
                None => format!("trace: built-in: {ts} {command} invoke"),
            }
        }
    }
}

/// Build the payload (one or two newline-terminated lines) for an enabled trace
/// resolution.
fn build_trace_payload<S: AsRef<OsStr>>(
    argv: &[S],
    level: TraceLevel,
    overrides_git_trace: bool,
) -> String {
    let invoke = format_trace_line(argv, level, None);
    if overrides_git_trace {
        format!("{PRECEDENCE_LINE}\n{invoke}\n")
    } else {
        format!("{invoke}\n")
    }
}

fn write_warning(warning: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{warning}");
}

#[cfg(unix)]
fn write_all_to_unix_fd(fd: u32, mut bytes: &[u8]) -> Result<(), &'static str> {
    if !(3..=MAX_TRACE_FD).contains(&fd) {
        return Err(WARN_CANNOT_OPEN);
    }
    let raw_fd = fd as libc::c_int;
    while !bytes.is_empty() {
        // SAFETY: `libc::write` on an arbitrary non-negative integer fd has
        // well-defined POSIX behavior (returning `-1` with `EBADF` if closed)
        // and does not duplicate, take ownership of, or close `raw_fd`.
        let written =
            unsafe { libc::write(raw_fd, bytes.as_ptr().cast::<libc::c_void>(), bytes.len()) };
        if written < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(WARN_CANNOT_OPEN);
        }
        let n = written as usize;
        if n == 0 {
            return Err(WARN_CANNOT_OPEN);
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all_to_unix_fd(_fd: u32, _bytes: &[u8]) -> Result<(), &'static str> {
    Err(WARN_FD_UNSUPPORTED)
}

fn emit_to_target(target: &TraceTarget, payload: &str) -> Result<(), &'static str> {
    match target {
        TraceTarget::Stderr(_) => {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(payload.as_bytes());
            let _ = stderr.flush();
            Ok(())
        }
        TraceTarget::File(path) => {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|_| WARN_CANNOT_OPEN)?;
            file.write_all(payload.as_bytes())
                .map_err(|_| WARN_CANNOT_OPEN)?;
            file.flush().map_err(|_| WARN_CANNOT_OPEN)?;
            Ok(())
        }
        TraceTarget::Fd(fd) => write_all_to_unix_fd(*fd, payload.as_bytes()),
    }
}

/// Format a Git-compatible `run_command: git pack-objects ... --filter=<spec>`
/// trace line without a trailing newline (`CFP-10` / `TC-0623` / `t5616#24`).
pub fn format_pack_objects_filter_trace_line(
    filter_spec: &str,
    level: TraceLevel,
    timestamp_utc: Option<&str>,
) -> String {
    let sanitized: String = redact_trace_url(filter_spec)
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    match level {
        TraceLevel::Standard => {
            format!(
                "trace: run_command: git pack-objects --revs --thin --stdout --filter={sanitized}"
            )
        }
        TraceLevel::Timestamped => {
            let owned_ts;
            let ts = match timestamp_utc {
                Some(ts) => ts,
                None => {
                    owned_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
                    owned_ts.as_str()
                }
            };
            format!(
                "{ts} trace: run_command: git pack-objects --revs --thin --stdout --filter={sanitized}"
            )
        }
    }
}

/// Emit a `trace: run_command: git pack-objects ... --filter=<spec>` line to
/// the active `LIBRA_TRACE` / `GIT_TRACE` sink when tracing is enabled.
///
/// Fast path (`ADR-TR-03`): returns immediately with zero allocation and zero
/// I/O when neither environment variable is set.
pub fn emit_pack_objects_filter_trace(filter_spec: &str) {
    let libra_val = std::env::var_os(LIBRA_TRACE_ENV);
    let git_val = std::env::var_os(GIT_TRACE_ENV);
    if libra_val.is_none() && git_val.is_none() {
        return;
    }

    if let TraceResolution::Enabled { target, .. } =
        resolve_trace_env(libra_val.as_deref(), git_val.as_deref(), cfg!(unix))
    {
        let level = match &target {
            TraceTarget::Stderr(level) => *level,
            TraceTarget::File(_) | TraceTarget::Fd(_) => TraceLevel::Standard,
        };
        let line = format_pack_objects_filter_trace_line(filter_spec, level, None);
        let payload = format!("{line}\n");
        let _ = emit_to_target(&target, &payload);
    }
}

/// Emit the startup built-in trace line if `LIBRA_TRACE` or `GIT_TRACE` is set.
///
/// Fast path (`ADR-TR-03`): returns immediately with zero allocation and zero
/// I/O when neither environment variable is set. Any sink failure writes a
/// single fixed warning to stderr and leaves the process exit code untouched.
pub fn emit_startup_trace<S: AsRef<OsStr>>(argv: &[S]) {
    let libra_val = std::env::var_os(LIBRA_TRACE_ENV);
    let git_val = std::env::var_os(GIT_TRACE_ENV);
    if libra_val.is_none() && git_val.is_none() {
        return;
    }

    match resolve_trace_env(libra_val.as_deref(), git_val.as_deref(), cfg!(unix)) {
        TraceResolution::Off => {}
        TraceResolution::DisabledWithWarning(warning) => write_warning(warning),
        TraceResolution::Enabled {
            target,
            overrides_git_trace,
        } => {
            let level = match &target {
                TraceTarget::Stderr(level) => *level,
                TraceTarget::File(_) | TraceTarget::Fd(_) => TraceLevel::Standard,
            };
            let payload = build_trace_payload(argv, level, overrides_git_trace);
            if let Err(warning) = emit_to_target(&target, &payload) {
                write_warning(warning);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn stderr_card() {
    // Unset -> Off
    assert_eq!(resolve_trace_env(None, None, true), TraceResolution::Off);

    // Level 1 (`1` and `true`)
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("true")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("TRUE")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );

    // Level 2 (`2`)
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("2")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: false,
        }
    );

    let line_l1 = format_trace_line(&["libra", "--version"], TraceLevel::Standard, None);
    assert_eq!(line_l1, "trace: built-in: version invoke");
    assert!(
        line_l1
            .strip_prefix("trace: built-in: ")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    );

    let line_l2 = format_trace_line(&["libra", "--version"], TraceLevel::Timestamped, None);
    let ts_re =
        regex::Regex::new(r"^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T").expect("valid regex");
    assert!(
        ts_re.is_match(&line_l2),
        "unexpected level-2 line: {line_l2}"
    );

    // AC5: argv containing `--token` and `SECRET` must never leak `SECRET`
    let secret_after = format_trace_line(
        &["libra", "status", "--token", "SECRET"],
        TraceLevel::Standard,
        None,
    );
    assert!(
        !secret_after.contains("SECRET"),
        "leaked secret: {secret_after}"
    );
    assert_eq!(secret_after, "trace: built-in: status invoke");

    let secret_before = format_trace_line(
        &["libra", "--token", "SECRET", "--version"],
        TraceLevel::Standard,
        None,
    );
    assert!(
        !secret_before.contains("SECRET"),
        "leaked secret: {secret_before}"
    );
    assert_eq!(secret_before, "trace: built-in: version invoke");

    let secret_only =
        format_trace_line(&["libra", "--token", "SECRET"], TraceLevel::Standard, None);
    assert!(
        !secret_only.contains("SECRET"),
        "leaked secret: {secret_only}"
    );
    assert_eq!(secret_only, "trace: built-in: cli invoke");

    // URL credential redaction helper (ADR-TR-02)
    let redacted = redact_trace_url("https://alice:SECRET@example.com/repo.git");
    assert!(
        !redacted.contains("SECRET"),
        "URL secret leaked: {redacted}"
    );
    assert!(!line_l1.contains("not-changed"));
}

#[cfg(test)]
#[test]
fn off_card() {
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("false")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("FALSE")), None, true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("")), None, true),
        TraceResolution::Off
    );
}

#[cfg(test)]
#[test]
fn file_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("trace.out");
    let resolved = resolve_trace_env(Some(trace_path.as_os_str()), None, true);
    assert_eq!(
        resolved,
        TraceResolution::Enabled {
            target: TraceTarget::File(trace_path.clone()),
            overrides_git_trace: false,
        }
    );

    let target = TraceTarget::File(trace_path.clone());
    let payload = build_trace_payload(&["libra", "--version"], TraceLevel::Standard, false);
    assert_eq!(emit_to_target(&target, &payload), Ok(()));
    assert_eq!(emit_to_target(&target, &payload), Ok(()));

    let content = std::fs::read_to_string(&trace_path).expect("read trace file");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 appended trace lines: {content}");
    assert!(lines.iter().all(|l| l.starts_with("trace: built-in: ")));

    // Directory target fails with fixed warning
    let dir_target = TraceTarget::File(dir.path().to_path_buf());
    assert_eq!(emit_to_target(&dir_target, &payload), Err(WARN_CANNOT_OPEN));

    // Relative path is rejected with fixed warning
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("relative/trace.out")), None, true),
        TraceResolution::DisabledWithWarning(WARN_CANNOT_OPEN)
    );
}

#[cfg(test)]
#[test]
fn fd_card() {
    // I663-04 AC6 & AC7
    assert_eq!(classify_fd("3", false), FdClassification::Unsupported);
    assert_eq!(classify_fd("3", true), FdClassification::Fd(3));

    // Boundary values
    assert_eq!(classify_fd("0", true), FdClassification::Fd(0));
    assert_eq!(classify_fd("1023", true), FdClassification::Fd(1023));
    assert_eq!(classify_fd("1024", true), FdClassification::OutOfRange);
    assert_eq!(
        classify_fd("99999999999999999999", true),
        FdClassification::OutOfRange
    );
    assert_eq!(classify_fd("not-a-fd", true), FdClassification::Invalid);
    assert_eq!(classify_fd("-1", true), FdClassification::Invalid);

    // Env resolution warnings
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1024")), None, true),
        TraceResolution::DisabledWithWarning(WARN_FD_OUT_OF_RANGE)
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("3")), None, false),
        TraceResolution::DisabledWithWarning(WARN_FD_UNSUPPORTED)
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("3")), None, true),
        TraceResolution::Enabled {
            target: TraceTarget::Fd(3),
            overrides_git_trace: false,
        }
    );
}

#[cfg(test)]
#[test]
fn git_trace_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("git-trace.out");
    assert_eq!(
        resolve_trace_env(None, Some(trace_path.as_os_str()), true),
        TraceResolution::Enabled {
            target: TraceTarget::File(trace_path),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("1")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("2")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: false,
        }
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("0")), true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(None, Some(OsStr::new("false")), true),
        TraceResolution::Off
    );
}

#[cfg(test)]
#[test]
fn precedence_card() {
    let dir = tempfile::tempdir().expect("tempdir");
    let git_path = dir.path().join("unused-git-trace.out");

    // LIBRA_TRACE=1 overrides GIT_TRACE=<path>
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("1")), Some(git_path.as_os_str()), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Standard),
            overrides_git_trace: true,
        }
    );
    let payload = build_trace_payload(&["libra", "--version"], TraceLevel::Standard, true);
    assert!(payload.contains(PRECEDENCE_LINE));
    assert!(payload.contains("trace: built-in: version invoke"));

    // LIBRA_TRACE=0 overrides GIT_TRACE=1 and GIT_TRACE=<path>
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), Some(OsStr::new("1")), true),
        TraceResolution::Off
    );
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("0")), Some(git_path.as_os_str()), true),
        TraceResolution::Off
    );
    assert!(!git_path.exists());

    // LIBRA_TRACE=2 overrides GIT_TRACE=1
    assert_eq!(
        resolve_trace_env(Some(OsStr::new("2")), Some(OsStr::new("1")), true),
        TraceResolution::Enabled {
            target: TraceTarget::Stderr(TraceLevel::Timestamped),
            overrides_git_trace: true,
        }
    );
    let payload_l2 = build_trace_payload(&["libra", "--version"], TraceLevel::Timestamped, true);
    let ts_re = regex::Regex::new(r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T")
        .expect("valid regex");
    assert!(ts_re.is_match(&payload_l2), "payload: {payload_l2}");
    assert!(payload_l2.contains(PRECEDENCE_LINE));
}

#[cfg(test)]
#[test]
fn pack_objects_filter_trace_line_matches_git_pattern() {
    let line = format_pack_objects_filter_trace_line(
        "combine:blob:none+tree:1",
        TraceLevel::Standard,
        None,
    );
    assert_eq!(
        line,
        "trace: run_command: git pack-objects --revs --thin --stdout --filter=combine:blob:none+tree:1"
    );
    let git_re =
        regex::Regex::new(r"trace:.* git pack-objects .*--filter=combine:blob:none\+tree:1")
            .expect("valid regex");
    assert!(git_re.is_match(&line), "line={line}");

    let ts_line = format_pack_objects_filter_trace_line(
        "combine:blob:none+tree:1",
        TraceLevel::Timestamped,
        Some("2026-12-07T00:00:00.000Z"),
    );
    assert!(ts_line.starts_with("2026-12-07T00:00:00.000Z trace: run_command: git pack-objects "));
    assert!(git_re.is_match(&ts_line), "ts_line={ts_line}");

    let sanitized =
        format_pack_objects_filter_trace_line("blob:none\ninjected", TraceLevel::Standard, None);
    assert!(
        !sanitized.contains('\n'),
        "must strip newlines: {sanitized:?}"
    );
}
