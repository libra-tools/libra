//! PI-35: bounded selection and reading of one Pi session source.
//!
//! The hook receiver only knows the Pi session id and the verified repository
//! cwd. This module turns those into the one matching
//! `<timestamp>_<session-id>.jsonl` file under the default Pi session
//! directory, opening the directory and the file through pinned descriptors
//! and never re-opening by path. Directory listing, candidate opens, header
//! validation and the body read all run inside the shared killable helper
//! process, so a stalled filesystem call cannot outlive the capture deadline.
//!
//! Only the default layout `<agent-dir>/sessions/--<encoded-cwd>--/` is
//! consulted here; an explicit Pi session directory is not granted a root and
//! yields no source (the caller degrades to a metadata-only checkpoint).

#[cfg(any(unix, windows))]
use std::{io::Write, time::Duration};
use std::{
    path::{Component, Path},
    time::Instant,
};

use serde::{Deserialize, Serialize};

#[cfg(any(unix, windows))]
use super::builtin::pi::open_pi_provider_directory_for_source;
#[cfg(any(unix, windows))]
use super::transcript_source::{
    PinnedEntryType, open_file_beneath_pinned_provider_directory,
    read_dir_pinned_provider_directory,
};
use super::{
    AgentKind,
    builtin::pi::{PiDiscoveryLimits, pi_session_id_is_valid},
};
#[cfg(any(unix, windows))]
use crate::internal::ai::authorized_read::{
    AUTHORIZED_READ_HELPER_ARG, AUTHORIZED_READ_HELPER_CAP_ENV, AUTHORIZED_READ_HELPER_MAX_CAP,
    AUTHORIZED_READ_HELPER_MODE_ENV, RegisteredHelperOutput, StrictBoundedRead,
    read_strictly_bounded, registered_helper_command, run_registered_bounded_helper_until,
};

/// Private helper protocol mode for one Pi session source.
pub(crate) const PI_SESSION_SOURCE_MODE: &str = "pi-session-source-v1";

const PI_SOURCE_COMPLETE: u8 = 0;
const PI_SOURCE_OVERSIZE: u8 = 1;
const PI_SOURCE_READ_ERROR: u8 = 2;
const PI_SOURCE_ABSENT: u8 = 3;
const PI_SOURCE_UNTRUSTED: u8 = 4;

/// One request to the helper. The directory is absolute and inside the
/// configured Pi provider root; every other field is data the hook receiver
/// already verified.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiSourceControl {
    pub(crate) mode: String,
    /// Absolute default session directory for the repository cwd.
    pub(crate) directory: String,
    pub(crate) session_id: String,
    /// Verified repository cwd recorded in the session header.
    pub(crate) cwd: String,
    pub(crate) remaining_ms: u64,
    pub(crate) max_entries: u64,
    pub(crate) max_header_bytes: u64,
    pub(crate) max_total_bytes: u64,
}

/// Result of one bounded session-source read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiSessionSourceRead {
    Bytes(Vec<u8>),
    /// No unique usable session file exists (missing, ambiguous, wrong cwd).
    Absent,
    /// A limit was exceeded, at the directory, header or source level.
    Oversize,
    /// The directory is outside the configured provider root.
    Untrusted,
    /// The helper did not finish before the capture deadline.
    DeadlineExceeded,
    /// The helper or its protocol failed.
    Failed,
}

impl PiSessionSourceRead {
    pub(crate) fn bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }
}

/// Build the default Pi session directory for `cwd` under:
/// 1. `PI_CODING_AGENT_SESSION_DIR` (flat directory containing `.jsonl` files),
/// 2. `$PI_CODING_AGENT_DIR/sessions/--<encoded-cwd>--`, or
/// 3. `<root>/agent/sessions/--<encoded-cwd>--` under the default `.pi` root,
///
/// where the leading separator is dropped and `/`, `\` and `:` become `-`
/// (Pi `session-manager.ts:589-595`).
pub fn default_pi_session_directory(cwd: &Path) -> Option<std::path::PathBuf> {
    if let Some(session_dir) =
        super::transcript_source::env_provider_dir("PI_CODING_AGENT_SESSION_DIR")
    {
        return Some(session_dir);
    }
    let cwd = crate::utils::util::strip_verbatim_prefix(cwd);
    let cwd = cwd.to_str()?;
    let trimmed = cwd.trim_start_matches(['/', '\\']);
    let encoded: String = trimmed
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    if let Some(agent_dir) = super::transcript_source::env_provider_dir("PI_CODING_AGENT_DIR") {
        return Some(agent_dir.join("sessions").join(format!("--{encoded}--")));
    }
    let root = super::transcript_source::configured_provider_roots(super::agent_for(AgentKind::Pi))
        .into_iter()
        .next()?;
    Some(
        root.join("agent")
            .join("sessions")
            .join(format!("--{encoded}--")),
    )
}

/// Read one Pi session source through the bounded helper. Inputs are absolute
/// and `..`-free; an invalid input reports `Absent` rather than spawning.
pub async fn read_pi_session_source_until(
    directory: &Path,
    session_id: &str,
    verified_cwd: &Path,
    limits: PiDiscoveryLimits,
    deadline: Instant,
) -> PiSessionSourceRead {
    let Some(control) = source_control(directory, session_id, verified_cwd, limits, deadline)
    else {
        return PiSessionSourceRead::Absent;
    };
    #[cfg(not(any(unix, windows)))]
    {
        let _ = control;
        PiSessionSourceRead::Failed
    }
    #[cfg(any(unix, windows))]
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return PiSessionSourceRead::DeadlineExceeded;
        }
        let cap = limits
            .max_total_bytes
            .clamp(1, AUTHORIZED_READ_HELPER_MAX_CAP);
        let Ok(encoded) = serde_json::to_string(&control) else {
            return PiSessionSourceRead::Failed;
        };
        if let Some(mut command) = pi_helper_command() {
            command
                .env(AUTHORIZED_READ_HELPER_CAP_ENV, cap.to_string())
                .env(AUTHORIZED_READ_HELPER_MODE_ENV, encoded);
            match run_registered_bounded_helper_until(command, &[], cap.saturating_add(9), deadline)
                .await
            {
                RegisteredHelperOutput::Output(frame) => decode_source_frame(&frame, cap),
                RegisteredHelperOutput::DeadlineExceeded => PiSessionSourceRead::DeadlineExceeded,
                RegisteredHelperOutput::Failed => PiSessionSourceRead::Failed,
            }
        } else {
            #[cfg(windows)]
            {
                let selection = select_pi_session_source(&control, cap);
                if Instant::now() >= deadline {
                    PiSessionSourceRead::DeadlineExceeded
                } else {
                    decode_source_status(selection.status, selection.bytes)
                }
            }
            #[cfg(not(windows))]
            {
                PiSessionSourceRead::Failed
            }
        }
    }
}

fn source_control(
    directory: &Path,
    session_id: &str,
    verified_cwd: &Path,
    limits: PiDiscoveryLimits,
    deadline: Instant,
) -> Option<PiSourceControl> {
    if !safe_absolute(directory)
        || !safe_absolute(verified_cwd)
        || !pi_session_id_is_valid(session_id)
    {
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let remaining_ms = u64::try_from(remaining.as_millis()).ok()?.clamp(1, 60_000);
    Some(PiSourceControl {
        mode: PI_SESSION_SOURCE_MODE.to_string(),
        directory: directory.to_str()?.to_string(),
        session_id: session_id.to_string(),
        cwd: verified_cwd.to_str()?.to_string(),
        remaining_ms,
        max_entries: limits.max_entries as u64,
        max_header_bytes: limits.max_header_bytes,
        max_total_bytes: limits.max_total_bytes,
    })
}

/// The built libra binary for integration tests. Production resolves the
/// helper through `registered_helper_command` or the running executable.
#[cfg(any(unix, windows))]
fn pi_helper_program() -> Option<std::path::PathBuf> {
    std::env::var_os("LIBRA_TEST")?;
    std::env::var_os("LIBRA_TEST_PI_SOURCE_HELPER").map(std::path::PathBuf::from)
}

#[cfg(any(unix, windows))]
fn pi_helper_command() -> Option<tokio::process::Command> {
    if let Some(program) = pi_helper_program() {
        let mut command = tokio::process::Command::new(program);
        command.arg(AUTHORIZED_READ_HELPER_ARG);
        return Some(command);
    }
    if let Some(command) = registered_helper_command(AUTHORIZED_READ_HELPER_ARG) {
        return Some(command);
    }
    #[cfg(unix)]
    {
        let executable = std::env::current_exe().ok()?;
        let mut command = tokio::process::Command::new(executable);
        command.arg(AUTHORIZED_READ_HELPER_ARG);
        Some(command)
    }
    #[cfg(windows)]
    {
        None
    }
}

fn safe_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

#[cfg(any(unix, windows))]
fn decode_source_frame(frame: &[u8], cap: u64) -> PiSessionSourceRead {
    if frame.len() < 9 {
        return PiSessionSourceRead::Failed;
    }
    let status = frame[0];
    let Ok(length) = <[u8; 8]>::try_from(&frame[1..9]) else {
        return PiSessionSourceRead::Failed;
    };
    let length = u64::from_be_bytes(length);
    if length > cap || frame.len() as u64 != length.saturating_add(9) {
        return PiSessionSourceRead::Failed;
    }
    decode_source_status(status, frame[9..].to_vec())
}

#[cfg(any(unix, windows))]
fn decode_source_status(status: u8, bytes: Vec<u8>) -> PiSessionSourceRead {
    match status {
        PI_SOURCE_COMPLETE => PiSessionSourceRead::Bytes(bytes),
        PI_SOURCE_OVERSIZE => PiSessionSourceRead::Oversize,
        PI_SOURCE_READ_ERROR => PiSessionSourceRead::Failed,
        PI_SOURCE_ABSENT => PiSessionSourceRead::Absent,
        PI_SOURCE_UNTRUSTED => PiSessionSourceRead::Untrusted,
        _ => PiSessionSourceRead::Failed,
    }
}

/// Helper entry point: decode one control and answer with one frame. Called
/// from the shared helper dispatcher before the ordinary CLI starts.
#[cfg(any(unix, windows))]
pub(crate) fn run_pi_session_source_helper_if_requested(cap: u64, mode: &str) -> Option<i32> {
    if !mode.starts_with('{') {
        return None;
    }
    let control = serde_json::from_str::<PiSourceControl>(mode).ok()?;
    if control.mode != PI_SESSION_SOURCE_MODE {
        return None;
    }
    Some(run_pi_session_source_helper(cap, control))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn run_pi_session_source_helper_if_requested(_cap: u64, _mode: &str) -> Option<i32> {
    None
}

#[cfg(any(unix, windows))]
fn run_pi_session_source_helper(cap: u64, control: PiSourceControl) -> i32 {
    let selection = select_pi_session_source(&control, cap);
    if write_source_frame(selection.status, &selection.bytes) {
        0
    } else {
        1
    }
}

struct SourceSelection {
    status: u8,
    bytes: Vec<u8>,
}

fn failure(status: u8) -> SourceSelection {
    SourceSelection {
        status,
        bytes: Vec::new(),
    }
}

#[cfg(any(unix, windows))]
fn select_pi_session_source(control: &PiSourceControl, cap: u64) -> SourceSelection {
    if control.mode != PI_SESSION_SOURCE_MODE
        || !pi_session_id_is_valid(&control.session_id)
        || !safe_absolute(Path::new(&control.cwd))
        || control.remaining_ms == 0
        || control.max_entries == 0
        || control.max_header_bytes == 0
        || control.max_total_bytes == 0
    {
        return failure(PI_SOURCE_READ_ERROR);
    }
    let directory = Path::new(&control.directory);
    if !safe_absolute(directory) {
        return failure(PI_SOURCE_UNTRUSTED);
    }
    let deadline = Instant::now() + Duration::from_millis(control.remaining_ms);
    let Ok(Some(directory)) = open_pi_provider_directory_for_source(directory) else {
        return failure(PI_SOURCE_UNTRUSTED);
    };
    test_stall("list");
    let Ok(entries) = read_dir_pinned_provider_directory(&directory) else {
        return failure(PI_SOURCE_READ_ERROR);
    };
    let suffix = format!("_{}.jsonl", control.session_id);
    let mut candidates = Vec::new();
    let mut inspected: u64 = 0;
    for entry in entries {
        let Ok(entry) = entry else {
            return failure(PI_SOURCE_READ_ERROR);
        };
        if Instant::now() >= deadline {
            return failure(PI_SOURCE_OVERSIZE);
        }
        inspected = inspected.saturating_add(1);
        if inspected > control.max_entries {
            return failure(PI_SOURCE_OVERSIZE);
        }
        if entry.file_type != PinnedEntryType::File {
            continue;
        }
        let Some(name) = entry.file_name.to_str() else {
            continue;
        };
        if !name.ends_with(&suffix) {
            continue;
        }
        let Ok(mut file) =
            open_file_beneath_pinned_provider_directory(&directory, Path::new(&entry.file_name))
        else {
            return failure(PI_SOURCE_READ_ERROR);
        };
        #[cfg(any(test, debug_assertions))]
        pi_live_counters::opened();
        test_stall("header");
        let header = match read_session_header_bounded(&mut file, control.max_header_bytes) {
            StrictBoundedRead::Complete(bytes) => bytes,
            StrictBoundedRead::Oversize { .. } => return failure(PI_SOURCE_OVERSIZE),
            StrictBoundedRead::Failed { .. } => return failure(PI_SOURCE_READ_ERROR),
        };
        if !header_matches(&header, &control.session_id, &control.cwd) {
            continue;
        }
        candidates.push((entry.file_name, file));
    }
    if candidates.len() != 1 {
        return failure(PI_SOURCE_ABSENT);
    }
    let Some((_, mut file)) = candidates.pop() else {
        return failure(PI_SOURCE_ABSENT);
    };
    use std::io::{Seek, SeekFrom};
    if file.seek(SeekFrom::Start(0)).is_err() {
        return failure(PI_SOURCE_READ_ERROR);
    }
    test_stall("body");
    match read_strictly_bounded(&mut file, cap) {
        StrictBoundedRead::Complete(bytes) => SourceSelection {
            status: PI_SOURCE_COMPLETE,
            bytes,
        },
        StrictBoundedRead::Oversize { .. } => failure(PI_SOURCE_OVERSIZE),
        StrictBoundedRead::Failed { .. } => failure(PI_SOURCE_READ_ERROR),
    }
}

#[cfg(not(any(unix, windows)))]
fn select_pi_session_source(_control: &PiSourceControl, _cap: u64) -> SourceSelection {
    failure(PI_SOURCE_READ_ERROR)
}

/// In-process selection entry for tests: returns `(status, bytes)` without a
/// helper subprocess, so open counters and limit outcomes can be asserted.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn select_pi_session_source_for_test(control_json: &str, cap: u64) -> (u8, Vec<u8>) {
    let Ok(control) = serde_json::from_str::<PiSourceControl>(control_json) else {
        return (PI_SOURCE_READ_ERROR, Vec::new());
    };
    let selection = select_pi_session_source(&control, cap);
    (selection.status, selection.bytes)
}

/// A control JSON builder for the in-process tests.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn pi_source_control_for_test(
    directory: &Path,
    session_id: &str,
    cwd: &Path,
    limits: PiDiscoveryLimits,
    remaining_ms: u64,
) -> String {
    serde_json::to_string(&PiSourceControl {
        mode: PI_SESSION_SOURCE_MODE.to_string(),
        directory: directory.display().to_string(),
        session_id: session_id.to_string(),
        cwd: cwd.display().to_string(),
        remaining_ms,
        max_entries: limits.max_entries as u64,
        max_header_bytes: limits.max_header_bytes,
        max_total_bytes: limits.max_total_bytes,
    })
    .unwrap_or_default()
}

/// Status byte constants for the in-process tests.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub mod pi_source_status {
    pub const COMPLETE: u8 = super::PI_SOURCE_COMPLETE;
    pub const OVERSIZE: u8 = super::PI_SOURCE_OVERSIZE;
    pub const ABSENT: u8 = super::PI_SOURCE_ABSENT;
    pub const UNTRUSTED: u8 = super::PI_SOURCE_UNTRUSTED;
}

/// First parsed line must be Pi's session header for this id and cwd.
#[cfg(any(unix, windows))]
fn header_matches(bytes: &[u8], session_id: &str, cwd: &str) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Some(line) = text.lines().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    let Some(recorded_cwd) = value.get("cwd").and_then(serde_json::Value::as_str) else {
        return false;
    };
    value.get("type").and_then(serde_json::Value::as_str) == Some("session")
        && value.get("id").and_then(serde_json::Value::as_str) == Some(session_id)
        && pi_cwds_match(recorded_cwd, cwd)
}

/// Read the session header, stopping after the first non-empty line.
///
/// [`read_strictly_bounded`] reads a reader to EOF, so using it for the header
/// probe required the *whole session file* to fit `max_header_bytes`: every
/// real transcript is larger than its header line, so it was rejected as
/// oversize before the body was ever read and the checkpoint degraded to
/// metadata-only. [`header_matches`] inspects the first non-empty line, so
/// bound exactly those bytes instead and leave the total-size cap to the body
/// read below. The file is rewound to the start before the body read, so
/// stopping early here cannot truncate the captured transcript.
#[cfg(any(unix, windows))]
fn read_session_header_bounded<R: std::io::Read>(reader: &mut R, cap: u64) -> StrictBoundedRead {
    let Ok(capacity) = usize::try_from(cap) else {
        return StrictBoundedRead::Failed {
            bytes_read: 0,
            error: std::io::Error::other("bounded header cap exceeds address space"),
        };
    };
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        if bytes.len() >= capacity {
            // No newline within the cap: the header line itself is oversize.
            return StrictBoundedRead::Oversize {
                observed_bytes: cap.saturating_add(1),
            };
        }
        let read_len = (capacity - bytes.len()).min(chunk.len());
        match reader.read(&mut chunk[..read_len]) {
            Ok(0) => return StrictBoundedRead::Complete(bytes),
            Ok(read) => {
                // `read_len` is capped by the remaining budget, so the whole
                // chunk fits. Consume it line by line: bytes after a newline
                // belong to the next line and must not be dropped.
                let consumed = &chunk[..read];
                let mut offset = 0;
                while offset < consumed.len() {
                    let slice = &consumed[offset..];
                    match slice.iter().position(|byte| *byte == b'\n') {
                        Some(newline) => {
                            bytes.extend_from_slice(&slice[..=newline]);
                            offset += newline + 1;
                            // `header_matches` skips leading blank lines, so
                            // stop only after a line that carries content.
                            if bytes.iter().any(|byte| !byte.is_ascii_whitespace()) {
                                return StrictBoundedRead::Complete(bytes);
                            }
                        }
                        None => {
                            bytes.extend_from_slice(slice);
                            break;
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return StrictBoundedRead::Failed {
                    bytes_read: bytes.len() as u64,
                    error,
                };
            }
        }
    }
}

#[cfg(not(windows))]
fn pi_cwds_match(recorded: &str, verified: &str) -> bool {
    recorded == verified
}

#[cfg(windows)]
fn pi_cwds_match(recorded: &str, verified: &str) -> bool {
    if recorded == verified {
        return true;
    }
    let recorded = crate::utils::util::strip_verbatim_prefix(Path::new(recorded));
    let verified = crate::utils::util::strip_verbatim_prefix(Path::new(verified));
    recorded.is_absolute()
        && verified.is_absolute()
        && windows_pi_components_eq(&recorded, &verified)
}

#[cfg(windows)]
fn windows_pi_components_eq(left: &Path, right: &Path) -> bool {
    use std::{ffi::OsStr, path::Component};

    fn case_insensitive_eq(left: &OsStr, right: &OsStr) -> bool {
        crate::utils::path_case::fold_path_key(&left.to_string_lossy())
            == crate::utils::path_case::fold_path_key(&right.to_string_lossy())
    }

    fn component_eq(left: Component<'_>, right: Component<'_>) -> bool {
        match (left, right) {
            (Component::Prefix(left), Component::Prefix(right)) => {
                case_insensitive_eq(left.as_os_str(), right.as_os_str())
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(left), Component::Normal(right)) => case_insensitive_eq(left, right),
            _ => false,
        }
    }

    let mut left = left.components();
    let mut right = right.components();
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) if component_eq(left, right) => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(any(unix, windows))]
fn write_source_frame(status: u8, bytes: &[u8]) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(&[status]).is_ok()
        && out.write_all(&(bytes.len() as u64).to_be_bytes()).is_ok()
        && out.write_all(bytes).is_ok()
        && out.flush().is_ok()
}

#[cfg(any(unix, windows))]
fn test_stall(stage: &str) {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return;
    }
    if std::env::var("LIBRA_TEST_PI_SOURCE_STALL").ok().as_deref() == Some(stage) {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub mod pi_live_counters {
    use std::sync::atomic::{AtomicU64, Ordering};

    static OPENED: AtomicU64 = AtomicU64::new(0);

    pub fn reset() {
        OPENED.store(0, Ordering::SeqCst);
    }

    pub fn opened() {
        OPENED.fetch_add(1, Ordering::SeqCst);
    }

    pub fn opened_count() -> u64 {
        OPENED.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PiEnvGuard {
        vars: [(&'static str, Option<std::ffi::OsString>); 3],
    }

    impl PiEnvGuard {
        fn clear(home: &Path) -> Self {
            let vars = [
                ("LIBRA_TEST_HOME", std::env::var_os("LIBRA_TEST_HOME")),
                (
                    "PI_CODING_AGENT_DIR",
                    std::env::var_os("PI_CODING_AGENT_DIR"),
                ),
                (
                    "PI_CODING_AGENT_SESSION_DIR",
                    std::env::var_os("PI_CODING_AGENT_SESSION_DIR"),
                ),
            ];
            // SAFETY: test-only env mutation guarded by #[serial(env)].
            unsafe {
                std::env::set_var("LIBRA_TEST_HOME", home);
                std::env::remove_var("PI_CODING_AGENT_DIR");
                std::env::remove_var("PI_CODING_AGENT_SESSION_DIR");
            }
            Self { vars }
        }
    }

    impl Drop for PiEnvGuard {
        fn drop(&mut self) {
            for (key, val) in &self.vars {
                // SAFETY: restore saved test env inside #[serial(env)].
                unsafe {
                    match val {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn pi_env_dir_overrides_resolve_and_reject_traversal() {
        let home = tempfile::tempdir().unwrap();
        let _guard = PiEnvGuard::clear(home.path());
        let cwd = Path::new("/tmp/repo-pi");

        let default_dir = default_pi_session_directory(cwd).expect("default resolves");
        assert!(
            default_dir.ends_with(".pi/agent/sessions/--tmp-repo-pi--"),
            "unexpected default: {default_dir:?}"
        );

        // `PI_CODING_AGENT_DIR` stores sessions directly at `<dir>/sessions/--<encoded>--`.
        let agent_dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe { std::env::set_var("PI_CODING_AGENT_DIR", agent_dir.path()) };
        let expected_agent_sessions = agent_dir.path().join("sessions").join("--tmp-repo-pi--");
        assert_eq!(
            default_pi_session_directory(cwd),
            Some(expected_agent_sessions.clone())
        );

        #[cfg(unix)]
        {
            std::fs::create_dir_all(&expected_agent_sessions).unwrap();
            let sid = "019d0000-0000-7000-8000-000000000001";
            let payload = format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"{sid}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp/repo-pi\"}}\n"
            );
            std::fs::write(
                expected_agent_sessions.join(format!("2026-01-01T00-00-00Z_{sid}.jsonl")),
                &payload,
            )
            .unwrap();
            let ctrl = pi_source_control_for_test(
                &expected_agent_sessions,
                sid,
                cwd,
                PiDiscoveryLimits::default(),
                5_000,
            );
            let (status, bytes) = select_pi_session_source_for_test(&ctrl, 64 * 1024);
            assert_eq!(status, pi_source_status::COMPLETE);
            assert_eq!(bytes, payload.as_bytes());
        }

        // `PI_CODING_AGENT_SESSION_DIR` overrides to flat `.jsonl` files directly in `<dir>`.
        let session_dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe { std::env::set_var("PI_CODING_AGENT_SESSION_DIR", session_dir.path()) };
        assert_eq!(
            default_pi_session_directory(cwd),
            Some(session_dir.path().to_path_buf())
        );

        #[cfg(unix)]
        {
            let sid = "019d0000-0000-7000-8000-000000000002";
            let payload = format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"{sid}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp/repo-pi\"}}\n"
            );
            std::fs::write(
                session_dir
                    .path()
                    .join(format!("2026-01-01T00-00-00Z_{sid}.jsonl")),
                &payload,
            )
            .unwrap();
            let ctrl = pi_source_control_for_test(
                session_dir.path(),
                sid,
                cwd,
                PiDiscoveryLimits::default(),
                5_000,
            );
            let (status, bytes) = select_pi_session_source_for_test(&ctrl, 64 * 1024);
            assert_eq!(status, pi_source_status::COMPLETE);
            assert_eq!(bytes, payload.as_bytes());
        }

        // Relative or `..` env values are ignored rather than trusted.
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe {
            std::env::set_var("PI_CODING_AGENT_SESSION_DIR", "relative/pi-sessions");
            std::env::set_var("PI_CODING_AGENT_DIR", "/tmp/../escape/pi-agent");
        }
        assert_eq!(default_pi_session_directory(cwd), Some(default_dir));
    }

    #[test]
    fn session_header_reader_bounds_the_line_not_the_file() {
        // A short header followed by a large body yields only the header line.
        let mut payload = b"{\"type\":\"session\"}\n".to_vec();
        payload.extend_from_slice("x".repeat(200_000).as_bytes());
        let mut cursor = std::io::Cursor::new(payload);
        match read_session_header_bounded(&mut cursor, 64 * 1024) {
            StrictBoundedRead::Complete(bytes) => assert_eq!(bytes, b"{\"type\":\"session\"}\n"),
            _ => panic!("a short header in a large session file must be readable"),
        }

        // A header line of exactly cap bytes, newline included, still fits.
        let exact = format!("{}\n", "h".repeat(15));
        let mut cursor = std::io::Cursor::new(exact.clone().into_bytes());
        match read_session_header_bounded(&mut cursor, 16) {
            StrictBoundedRead::Complete(bytes) => assert_eq!(bytes, exact.as_bytes()),
            _ => panic!("a header line of exactly cap bytes must be accepted"),
        }

        // One more byte without a newline is an oversize header line.
        let mut cursor = std::io::Cursor::new(vec![b'h'; 17]);
        assert!(matches!(
            read_session_header_bounded(&mut cursor, 16),
            StrictBoundedRead::Oversize { .. }
        ));

        // A single line without a trailing newline ends at EOF.
        let mut cursor = std::io::Cursor::new(b"{\"type\":\"session\"}".to_vec());
        match read_session_header_bounded(&mut cursor, 64 * 1024) {
            StrictBoundedRead::Complete(bytes) => assert_eq!(bytes, b"{\"type\":\"session\"}"),
            _ => panic!("an unterminated final header line ends at EOF"),
        }

        // Leading blank lines are part of the returned prefix, matching the
        // first-non-empty-line rule `header_matches` applies.
        let mut cursor = std::io::Cursor::new(b"\n  \n{\"type\":\"session\"}\nrest".to_vec());
        match read_session_header_bounded(&mut cursor, 64 * 1024) {
            StrictBoundedRead::Complete(bytes) => {
                assert_eq!(bytes, b"\n  \n{\"type\":\"session\"}\n")
            }
            _ => panic!("leading blank lines must not hide the session header"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn pi_session_source_reads_body_beyond_header_cap() {
        let home = tempfile::tempdir().unwrap();
        let _guard = PiEnvGuard::clear(home.path());
        let session_dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe { std::env::set_var("PI_CODING_AGENT_SESSION_DIR", session_dir.path()) };
        let cwd = Path::new("/tmp/repo-pi");
        let sid = "019d0000-0000-7000-8000-000000000003";

        // Both candidates share the session-id suffix and exceed the header
        // cap. The one recorded for another cwd is skipped by the header
        // check, not failed as oversize, so selection still finds exactly one.
        let mut other = format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{sid}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp/other-repo\"}}\n"
        )
        .into_bytes();
        other.extend_from_slice("y".repeat(150_000).as_bytes());
        std::fs::write(
            session_dir
                .path()
                .join(format!("2025-01-01T00-00-00Z_{sid}.jsonl")),
            &other,
        )
        .unwrap();

        let header = format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{sid}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp/repo-pi\"}}\n"
        );
        let thinking = format!(
            "{{\"type\":\"message\",\"id\":\"a1\",\"parentId\":null,\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"{}\",\"thinkingSignature\":\"reasoning_content\"}}]}}}}\n",
            "t".repeat(150_000)
        );
        let payload = format!("{header}{thinking}");
        assert!(payload.len() > 64 * 1024);
        std::fs::write(
            session_dir
                .path()
                .join(format!("2026-01-01T00-00-00Z_{sid}.jsonl")),
            &payload,
        )
        .unwrap();

        let ctrl = pi_source_control_for_test(
            session_dir.path(),
            sid,
            cwd,
            PiDiscoveryLimits::default(),
            5_000,
        );
        let (status, bytes) = select_pi_session_source_for_test(&ctrl, 4 * 1024 * 1024);
        assert_eq!(status, pi_source_status::COMPLETE);
        assert_eq!(bytes, payload.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn pi_session_source_rejects_body_beyond_total_cap() {
        let home = tempfile::tempdir().unwrap();
        let _guard = PiEnvGuard::clear(home.path());
        let session_dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe { std::env::set_var("PI_CODING_AGENT_SESSION_DIR", session_dir.path()) };
        let cwd = Path::new("/tmp/repo-pi");
        let sid = "019d0000-0000-7000-8000-000000000005";

        let header = format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{sid}\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp/repo-pi\"}}\n"
        );
        let thinking = format!(
            "{{\"type\":\"message\",\"id\":\"a1\",\"parentId\":null,\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"{}\",\"thinkingSignature\":\"reasoning_content\"}}]}}}}\n",
            "t".repeat(17 * 1024 * 1024)
        );
        let payload = format!("{header}{thinking}");
        assert!(payload.len() > 16 * 1024 * 1024);
        std::fs::write(
            session_dir
                .path()
                .join(format!("2026-01-01T00-00-00Z_{sid}.jsonl")),
            &payload,
        )
        .unwrap();

        let ctrl = pi_source_control_for_test(
            session_dir.path(),
            sid,
            cwd,
            PiDiscoveryLimits::default(),
            30_000,
        );
        // The header line is short enough to read, but the body exceeds the
        // 16 MiB total cap, so the source is refused as oversize.
        let cap = PiDiscoveryLimits::default().max_total_bytes;
        let (status, _) = select_pi_session_source_for_test(&ctrl, cap);
        assert_eq!(status, pi_source_status::OVERSIZE);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn pi_session_source_rejects_oversize_header_line() {
        let home = tempfile::tempdir().unwrap();
        let _guard = PiEnvGuard::clear(home.path());
        let session_dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env mutation guarded by #[serial(env)].
        unsafe { std::env::set_var("PI_CODING_AGENT_SESSION_DIR", session_dir.path()) };
        let cwd = Path::new("/tmp/repo-pi");
        let sid = "019d0000-0000-7000-8000-000000000004";

        // The header line itself exceeds the cap, so a small body cap is not
        // what fails this source: the header probe reports oversize.
        let mut payload = vec![b'h'; 100_000];
        payload.extend_from_slice(b"\n{}\n");
        std::fs::write(
            session_dir
                .path()
                .join(format!("2026-01-01T00-00-00Z_{sid}.jsonl")),
            &payload,
        )
        .unwrap();

        let ctrl = pi_source_control_for_test(
            session_dir.path(),
            sid,
            cwd,
            PiDiscoveryLimits::default(),
            5_000,
        );
        let (status, _) = select_pi_session_source_for_test(&ctrl, 4 * 1024 * 1024);
        assert_eq!(status, pi_source_status::OVERSIZE);
    }

    #[cfg(windows)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn windows_pi_session_directory_and_source_roundtrip() {
        let home = tempfile::tempdir().expect("home");
        let _guard = PiEnvGuard::clear(home.path());
        let repo = tempfile::tempdir().expect("repo");
        let cwd = repo.path().canonicalize().expect("canonical cwd");
        assert!(cwd.to_string_lossy().starts_with(r"\\?\"));

        let directory = default_pi_session_directory(&cwd).expect("default Windows session dir");
        let folder = directory
            .file_name()
            .and_then(|name| name.to_str())
            .expect("session folder name");
        assert!(
            !folder.contains('?'),
            "verbatim prefix leaked into {folder}"
        );
        let plain = crate::utils::util::strip_verbatim_prefix(&cwd);
        let encoded: String = plain
            .to_string_lossy()
            .trim_start_matches(['/', '\\'])
            .chars()
            .map(|ch| match ch {
                '/' | '\\' | ':' => '-',
                other => other,
            })
            .collect();
        assert_eq!(folder, format!("--{encoded}--"));

        let session_id = "019d0000-0000-7000-8000-000000000001";
        std::fs::create_dir_all(&directory).expect("create session directory");
        let payload = format!(
            "{}\n",
            serde_json::json!({
                "type": "session",
                "version": 3,
                "id": session_id,
                "timestamp": "2026-01-01T00:00:00Z",
                "cwd": plain.to_string_lossy().to_ascii_lowercase(),
            })
        );
        std::fs::write(
            directory.join(format!("2026-01-01T00-00-00Z_{session_id}.jsonl")),
            &payload,
        )
        .expect("write session source");

        let read = read_pi_session_source_until(
            &directory,
            session_id,
            &cwd,
            PiDiscoveryLimits::default(),
            Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert_eq!(read, PiSessionSourceRead::Bytes(payload.into_bytes()));

        let expired = read_pi_session_source_until(
            &directory,
            session_id,
            &cwd,
            PiDiscoveryLimits::default(),
            Instant::now(),
        )
        .await;
        assert_eq!(expired, PiSessionSourceRead::DeadlineExceeded);
    }
}
