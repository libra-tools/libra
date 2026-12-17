//! SSH protocol client that spawns an `ssh` subprocess for Git transport.
//!
//! Supports both `ssh://[user@]host[:port]/path` and `user@host:path` URL formats.
//! Uses the vault-generated SSH private key for authentication when available.

use std::{
    io::{self, BufRead, Error as IoError, ErrorKind},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::stream::StreamExt;
use git_internal::errors::GitError;
use sha2::Digest;
use tempfile::NamedTempFile;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_stream::wrappers::ReceiverStream;
use tracing::instrument::WithSubscriber;

use super::{
    DiscoveryResult, FetchStream, current_active_network_filter,
    generate_upload_pack_content_with_capabilities_and_filter, is_missing_shallow_capability,
    is_shallow_advertisement_changed, parse_discovered_references,
    verify_shallow_advertisement_unchanged,
};
use crate::git_protocol::{
    PktLineError, ServiceType, decode_pkt_line_header, is_pkt_line_io_error, pkt_frame_payload_len,
    pkt_line_read_error,
};

const DEFAULT_SSH_PORT: u16 = 22;

const SSH_STDERR_LIMIT: usize = 64 * 1024;
const SSH_PROTOCOL_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
pub(crate) const SSH_HOST_KEY_UNCONFIRMED_SIGNAL: &str = "SSH host trust needs confirmation: ";
pub(crate) const SSH_HOST_KEY_GUIDANCE: &str = "verify the host fingerprint through a trusted provider console or another trusted channel before manually updating ~/.ssh/known_hosts; alternatively make a separate interactive SSH connection using the repository SSH user, host and port, and compare the displayed fingerprint before accepting it; review ssh.strictHostKeyChecking";
pub(crate) const SSH_HOST_KEY_CHANGED_SIGNAL: &str = "SSH host identity changed: ";
pub(crate) const SSH_HOST_KEY_CHANGED_GUIDANCE: &str = "the SSH host identity has changed, which may indicate interception or a legitimate key rotation; verify the new fingerprint through a trusted channel before replacing any existing entry in ~/.ssh/known_hosts; do not bypass host-key checking";
pub(crate) const SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE: &str =
    "SSH public-key authentication failed: Permission denied (publickey)";
pub(crate) const SSH_PUBLIC_KEY_AUTHENTICATION_HINT: &str = "Check the public key selected by Libra (inside a repository: libra config list --ssh-keys), your SSH agent, and repository access; for clone or URL-only ls-remote, inspect SSH configuration directly. Setup: https://libra.tools/en/docs/getting-started/ssh";

struct SshCapturedBytes {
    bytes: Vec<u8>,
    total: u64,
    digest: [u8; 32],
}

impl SshCapturedBytes {
    // Inert placeholder for stdout already consumed by the protocol reader.
    // Its metadata is never used for diagnostics; only stderr metadata is logged.
    fn empty() -> Self {
        Self {
            bytes: Vec::new(),
            total: 0,
            digest: sha2::Sha256::digest([]).into(),
        }
    }

    #[cfg(test)]
    fn from_fixture(bytes: &[u8], limit: usize) -> Self {
        Self {
            bytes: bytes[..bytes.len().min(limit)].to_vec(),
            total: bytes.len() as u64,
            digest: sha2::Sha256::digest(bytes).into(),
        }
    }
}

// Deliberately omit retained bytes, including from Debug and task error paths.
impl std::fmt::Debug for SshCapturedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshCapturedBytes")
            .field("total", &self.total)
            .field("retained", &self.bytes.len())
            .field("sha256", &hex::encode(self.digest))
            .finish()
    }
}

struct SshCaptureTask {
    task: tokio::task::JoinHandle<Result<SshCapturedBytes, IoError>>,
}

impl SshCaptureTask {
    fn start<R>(mut reader: R, limit: usize) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let task = tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut total = 0u64;
            let mut digest = sha2::Sha256::new();
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let count = reader.read(&mut chunk).await.map_err(|error| {
                    IoError::new(error.kind(), "unable to read captured SSH output")
                })?;
                if count == 0 {
                    break;
                }
                total = total.saturating_add(count as u64);
                digest.update(&chunk[..count]);
                let keep = count.min(limit.saturating_sub(bytes.len()));
                bytes.extend_from_slice(&chunk[..keep]);
            }
            Ok(SshCapturedBytes {
                bytes,
                total,
                digest: digest.finalize().into(),
            })
        });
        Self { task }
    }

    async fn finish(mut self, deadline: tokio::time::Instant) -> Result<SshCapturedBytes, IoError> {
        tokio::time::timeout_at(deadline, &mut self.task)
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::TimedOut,
                    "captured SSH output did not close before the cleanup deadline",
                )
            })?
            .map_err(|_| IoError::other("SSH output collection task failed"))?
    }
}

impl Drop for SshCaptureTask {
    fn drop(&mut self) {
        // Dropping an owned JoinHandle alone detaches it. Abort explicitly so
        // cancellation or a descendant-held pipe cannot leak a collector task.
        self.task.abort();
    }
}

#[derive(Debug)]
struct SshProcessOutput {
    stdout_observed: bool,
    status: std::process::ExitStatus,
    stdout: SshCapturedBytes,
    stderr: Option<SshCapturedBytes>,
}

struct SshProcess {
    stdout_observed: bool,
    child: tokio::process::Child,
    stderr_capture: SshCaptureTask,
}

impl std::ops::Deref for SshProcess {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}
impl std::ops::DerefMut for SshProcess {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl SshProcess {
    fn new(mut child: tokio::process::Child) -> Result<Self, IoError> {
        let stderr = child.stderr.take().ok_or_else(|| {
            IoError::other("SSH child stderr was not captured; restart the operation")
        })?;
        // Drain immediately, before advertisement reads and potentially blocked
        // pack writes. The retained prefix is bounded; the digest covers all bytes.
        let stderr_capture = SshCaptureTask::start(stderr, SSH_STDERR_LIMIT);
        Ok(Self {
            child,
            stderr_capture,
            stdout_observed: false,
        })
    }

    async fn collect_output(
        mut self,
        deadline: tokio::time::Instant,
        stdout_limit: usize,
    ) -> Result<SshProcessOutput, IoError> {
        drop(self.child.stdin.take());
        let stdout = self
            .child
            .stdout
            .take()
            .map(|pipe| SshCaptureTask::start(pipe, stdout_limit));
        let status = tokio::time::timeout_at(deadline, self.child.wait())
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::TimedOut,
                    "SSH process did not exit before the cleanup deadline",
                )
            })?
            .map_err(|_| IoError::other("unable to collect SSH process exit status"))?;
        let stderr = finish_stderr_capture(self.stderr_capture, deadline).await;
        let stdout = match stdout {
            Some(task) => task.finish(deadline).await?,
            None => SshCapturedBytes::empty(),
        };
        Ok(SshProcessOutput {
            stdout_observed: self.stdout_observed,
            status,
            stdout,
            stderr,
        })
    }
}

// Stderr is diagnostic metadata. A completed payload and observed exit status
// remain usable if a descendant-held stderr pipe outlives bounded collection.
// None deliberately carries no fabricated empty-stream digest or byte count.
async fn finish_stderr_capture(
    capture: SshCaptureTask,
    deadline: tokio::time::Instant,
) -> Option<SshCapturedBytes> {
    match capture.finish(deadline).await {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            tracing::debug!("SSH stderr diagnostics unavailable after bounded collection");
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SshHostKeyUnconfirmed {
    Untrusted,
    Changed,
}
impl SshHostKeyUnconfirmed {
    fn message(self) -> &'static str {
        match self {
            Self::Untrusted => "SSH host key could not be verified",
            Self::Changed => "SSH host identity has changed",
        }
    }
    fn guidance(self) -> &'static str {
        match self {
            Self::Untrusted => SSH_HOST_KEY_GUIDANCE,
            Self::Changed => SSH_HOST_KEY_CHANGED_GUIDANCE,
        }
    }
    fn signal(self) -> &'static str {
        match self {
            Self::Untrusted => SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
            Self::Changed => SSH_HOST_KEY_CHANGED_SIGNAL,
        }
    }
}
impl std::fmt::Display for SshHostKeyUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; {}", self.message(), self.guidance())
    }
}
impl std::error::Error for SshHostKeyUnconfirmed {}

#[derive(Debug)]
pub(crate) struct SshPublicKeyAuthenticationFailed;

impl std::fmt::Display for SshPublicKeyAuthenticationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE)
    }
}

impl std::error::Error for SshPublicKeyAuthenticationFailed {}

pub(crate) fn is_ssh_public_key_authentication_failed(error: &IoError) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<SshPublicKeyAuthenticationFailed>())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SshConnectionFailureKind {
    TimedOut,
    ConnectionClosed,
    ConnectionRefused,
    HostResolutionFailed,
    NetworkUnreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SshConnectionFailed {
    kind: SshConnectionFailureKind,
}

impl SshConnectionFailed {
    #[cfg(test)]
    pub(crate) const fn new(kind: SshConnectionFailureKind) -> Self {
        Self { kind }
    }

    pub(crate) const fn message(self) -> &'static str {
        match self.kind {
            SshConnectionFailureKind::TimedOut => "SSH connection failed: connection timed out",
            SshConnectionFailureKind::ConnectionClosed => {
                "SSH connection failed: connection closed or reset before Git negotiation"
            }
            SshConnectionFailureKind::ConnectionRefused => {
                "SSH connection failed: connection refused"
            }
            SshConnectionFailureKind::HostResolutionFailed => {
                "SSH connection failed: could not resolve hostname"
            }
            SshConnectionFailureKind::NetworkUnreachable => {
                "SSH connection failed: network or host unreachable"
            }
        }
    }

    pub(crate) const fn hint(self) -> &'static str {
        match self.kind {
            SshConnectionFailureKind::TimedOut => {
                "Check network connectivity, proxy/firewall settings for SSH, and SSH ConnectTimeout, then retry"
            }
            SshConnectionFailureKind::ConnectionClosed => {
                "Check network connectivity, VPN/proxy stability, and SSH port access (for GitHub, try ssh.github.com on port 443), then retry"
            }
            SshConnectionFailureKind::ConnectionRefused => {
                "Verify the remote SSH host, port, and firewall/proxy settings, then retry"
            }
            SshConnectionFailureKind::HostResolutionFailed => {
                "Check the remote hostname, DNS configuration, and network/VPN connectivity, then retry"
            }
            SshConnectionFailureKind::NetworkUnreachable => {
                "Check network connectivity, routing, and VPN/proxy settings, then retry"
            }
        }
    }

    /// Whether the TCP path to the SSH port itself was cut, refused or timed
    /// out — the failures an alternate SSH port can work around. A DNS or
    /// routing failure would hit the alternate endpoint just the same.
    const fn may_be_port_blocked(self) -> bool {
        matches!(
            self.kind,
            SshConnectionFailureKind::ConnectionClosed
                | SshConnectionFailureKind::TimedOut
                | SshConnectionFailureKind::ConnectionRefused
        )
    }

    const fn io_error_kind(self) -> ErrorKind {
        match self.kind {
            SshConnectionFailureKind::TimedOut => ErrorKind::TimedOut,
            SshConnectionFailureKind::ConnectionClosed => ErrorKind::ConnectionReset,
            SshConnectionFailureKind::ConnectionRefused => ErrorKind::ConnectionRefused,
            SshConnectionFailureKind::HostResolutionFailed
            | SshConnectionFailureKind::NetworkUnreachable => ErrorKind::NotConnected,
        }
    }
}

impl std::fmt::Display for SshConnectionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SshConnectionFailed {}

pub(crate) fn ssh_connection_failed(error: &IoError) -> Option<SshConnectionFailed> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SshConnectionFailed>())
        .copied()
}

pub(crate) fn is_ssh_connection_failed(error: &IoError) -> bool {
    ssh_connection_failed(error).is_some()
}

fn ssh_host_key_unconfirmed(
    status: &std::process::ExitStatus,
    stderr: Option<&SshCapturedBytes>,
) -> Option<SshHostKeyUnconfirmed> {
    if status.code() != Some(255) {
        return None;
    }
    let stderr = stderr?;
    // Prefer the changed-key warning when OpenSSH emits both diagnostics.
    for (pattern, kind) in [
        (
            b"remote host identification has changed".as_slice(),
            SshHostKeyUnconfirmed::Changed,
        ),
        (
            b"host key verification failed".as_slice(),
            SshHostKeyUnconfirmed::Untrusted,
        ),
    ] {
        if stderr
            .bytes
            .windows(pattern.len())
            .any(|part| part.eq_ignore_ascii_case(pattern))
        {
            return Some(kind);
        }
    }
    None
}

fn ssh_public_key_authentication_rejected(
    status: &std::process::ExitStatus,
    stderr: Option<&SshCapturedBytes>,
) -> bool {
    if status.code() != Some(255) {
        return false;
    }
    let Some(stderr) = stderr else {
        return false;
    };
    for line in stderr.bytes.split(|byte| matches!(*byte, b'\n' | b'\r')) {
        let Some(methods) = ssh_permission_denied_methods(line) else {
            continue;
        };
        if methods
            .split(|byte| *byte == b',')
            .map(trim_ascii_whitespace)
            .any(|method| method == b"publickey")
        {
            return true;
        }
    }
    false
}

fn ssh_permission_denied_methods(line: &[u8]) -> Option<&[u8]> {
    let line = trim_ascii_whitespace(line);
    let needle = b"Permission denied (";
    let methods = if let Some(methods) = line.strip_prefix(needle) {
        methods
    } else {
        let offset = line
            .windows(needle.len())
            .position(|candidate| candidate == needle)?;
        let authority = line[..offset].strip_suffix(b": ")?;
        if authority.is_empty()
            || !authority.contains(&b'@')
            || authority.iter().any(u8::is_ascii_whitespace)
        {
            return None;
        }
        &line[offset + needle.len()..]
    };
    let close = methods.iter().position(|byte| *byte == b')')?;
    Some(&methods[..close])
}

fn trim_ascii_whitespace(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if value.len() < prefix.len() {
        return None;
    }
    let (head, tail) = value.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|part| part.eq_ignore_ascii_case(needle))
}

fn ssh_connection_failure(
    status: &std::process::ExitStatus,
    stderr: Option<&SshCapturedBytes>,
) -> Option<SshConnectionFailed> {
    if status.code() != Some(255) {
        return None;
    }
    let stderr = stderr?;
    // Prefer the last matching transport diagnostic so a dual-stack fallback
    // (for example IPv6 unreachable followed by IPv4 timeout) reports the
    // final failure that aborted SSH.
    let mut matched = None;
    for raw_line in stderr.bytes.split(|byte| matches!(*byte, b'\n' | b'\r')) {
        let line = trim_ascii_whitespace(raw_line);
        if let Some(kind) = ssh_connection_failure_line(line) {
            matched = Some(SshConnectionFailed { kind });
        }
    }
    matched
}

fn ssh_connection_failure_line(line: &[u8]) -> Option<SshConnectionFailureKind> {
    if let Some(rest) = strip_prefix_ignore_ascii_case(line, b"ssh: Could not resolve hostname ") {
        return (!trim_ascii_whitespace(rest).is_empty())
            .then_some(SshConnectionFailureKind::HostResolutionFailed);
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(line, b"ssh: connect to host ") {
        let port_sep = rest
            .windows(b" port ".len())
            .position(|window| window.eq_ignore_ascii_case(b" port "))?;
        let after_port = &rest[port_sep + b" port ".len()..];
        let colon = after_port
            .windows(b": ".len())
            .position(|window| window == b": ")?;
        let reason = trim_ascii_whitespace(&after_port[colon + b": ".len()..]);
        if contains_ignore_ascii_case(reason, b"connection timed out")
            || contains_ignore_ascii_case(reason, b"operation timed out")
        {
            return Some(SshConnectionFailureKind::TimedOut);
        }
        if contains_ignore_ascii_case(reason, b"connection refused") {
            return Some(SshConnectionFailureKind::ConnectionRefused);
        }
        if contains_ignore_ascii_case(reason, b"connection reset by peer")
            || contains_ignore_ascii_case(reason, b"broken pipe")
        {
            return Some(SshConnectionFailureKind::ConnectionClosed);
        }
        if contains_ignore_ascii_case(reason, b"network is unreachable")
            || contains_ignore_ascii_case(reason, b"no route to host")
            || contains_ignore_ascii_case(reason, b"host is unreachable")
            || contains_ignore_ascii_case(reason, b"software caused connection abort")
        {
            return Some(SshConnectionFailureKind::NetworkUnreachable);
        }
        return None;
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(line, b"kex_exchange_identification: ") {
        let rest = trim_ascii_whitespace(rest);
        if contains_ignore_ascii_case(rest, b"connection timed out")
            || contains_ignore_ascii_case(rest, b"operation timed out")
        {
            return Some(SshConnectionFailureKind::TimedOut);
        }
        if strip_prefix_ignore_ascii_case(rest, b"Connection closed by ").is_some()
            || contains_ignore_ascii_case(rest, b"connection reset by peer")
        {
            return Some(SshConnectionFailureKind::ConnectionClosed);
        }
        return None;
    }
    if strip_prefix_ignore_ascii_case(line, b"Connection timed out during banner exchange")
        .is_some()
    {
        return Some(SshConnectionFailureKind::TimedOut);
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(line, b"Connection closed by ") {
        return (!trim_ascii_whitespace(rest).is_empty())
            .then_some(SshConnectionFailureKind::ConnectionClosed);
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(line, b"Connection reset by ") {
        return (!trim_ascii_whitespace(rest).is_empty())
            .then_some(SshConnectionFailureKind::ConnectionClosed);
    }
    None
}

fn ssh_discovery_read_error(error: IoError) -> GitError {
    if let Some(kind) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SshHostKeyUnconfirmed>())
    {
        GitError::NetworkError(format!("{}{kind}", kind.signal()))
    } else if is_ssh_public_key_authentication_failed(&error) || is_ssh_connection_failed(&error) {
        GitError::IOError(error)
    } else {
        GitError::NetworkError(error.to_string())
    }
}

/// Default idle timeout for SSH I/O operations. Read/write loops reset this
/// timeout after each successful I/O operation; process-wait phases use it as
/// the maximum silent processing window.
const DEFAULT_SSH_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const SSH_SEND_PACK_CHUNK_SIZE: usize = 64 * 1024;
/// Maximum wait for the direct SSH child after an advertisement read fails.
const SSH_READ_ERROR_REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// Give an SSH process which closed stdout a short chance to report its exit
/// status. This window is included in the total read-error cleanup budget.
const SSH_HEADER_EOF_STATUS_TIMEOUT: Duration = Duration::from_millis(100);

fn default_ssh_idle_timeout() -> Duration {
    #[cfg(test)]
    if let Ok(raw) = std::env::var("LIBRA_TEST_SSH_IDLE_TIMEOUT_MS")
        && let Ok(ms) = raw.parse::<u64>()
        && ms > 0
    {
        return Duration::from_millis(ms);
    }

    DEFAULT_SSH_IDLE_TIMEOUT
}

/// Decision returned by an interactive host-key confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostKeyDecision {
    /// The user explicitly accepted; trust was written and the transport may be retried.
    Accepted,
    /// The user rejected, EOF/empty answer, or a non-fatal confirmation failure.
    Rejected,
    /// `ssh-keyscan` produced no host key; proceed without writing trust.
    NoHostKeys,
}

/// Interactive host-key confirmation policy (ADR-HKT-01, HKT-02).
///
/// Only constructed when the caller has already determined that interactive
/// confirmation is eligible (human output, TTY, effective `ask` policy). The
/// prompt is built locally from verified host-key metadata; no remote stderr,
/// banner, ANSI sequence or protocol byte is replayed. On an explicit
/// accept, the host-key entries are written to `known_hosts_path` and the
/// original batch transport is retried once.
/// Read one answer line from the interactive prompt.
type HostKeyAnswerReader = Box<dyn Fn() -> io::Result<String> + Send + Sync>;
/// Write one prompt line to the interactive output.
type HostKeyPromptWriter = Box<dyn Fn(&str) -> io::Result<()> + Send + Sync>;
/// Append accepted host-key lines to the known-hosts destination.
type KnownHostsWriter = Box<dyn Fn(&std::path::Path, &[String]) -> io::Result<()> + Send + Sync>;

pub(crate) struct HostKeyConfirmation {
    /// Destination for the accepted trust entries (resolved from the user's
    /// ssh_config `UserKnownHostsFile`, defaulting to `~/.ssh/known_hosts`).
    pub(crate) known_hosts_path: std::path::PathBuf,
    /// Override the `ssh-keyscan` binary; `None` uses `LIBRA_SSH_KEYSCAN_COMMAND`
    /// or `ssh-keyscan`.
    pub(crate) keyscan_command: Option<std::path::PathBuf>,
    /// Read one answer line; default reads from stdin.
    pub(crate) read_answer: HostKeyAnswerReader,
    /// Write one prompt line; default writes to stderr.
    pub(crate) write_prompt: HostKeyPromptWriter,
    /// Persist accepted trust lines; default appends to `known_hosts_path`.
    pub(crate) write_known_hosts: KnownHostsWriter,
}

impl HostKeyConfirmation {
    /// A confirmation with default stdin/stdout I/O and a host-resolved
    /// known-hosts destination.
    pub(crate) fn with_path(known_hosts_path: std::path::PathBuf) -> Self {
        Self {
            known_hosts_path,
            keyscan_command: None,
            read_answer: Box::new(default_read_answer),
            write_prompt: Box::new(default_write_prompt),
            write_known_hosts: Box::new(append_known_hosts_entries),
        }
    }
}

impl Default for HostKeyConfirmation {
    fn default() -> Self {
        Self::with_path(default_known_hosts_path())
    }
}

fn default_read_answer() -> io::Result<String> {
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line)?;
    if n == 0 {
        // EOF (e.g. closed stdin) is treated as reject.
        return Ok(String::new());
    }
    Ok(line)
}

fn default_write_prompt(text: &str) -> io::Result<()> {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    stderr.write_all(text.as_bytes())?;
    stderr.flush()
}

/// Best-effort fallback resolution of the known-hosts destination.
///
/// The interactive confirmation prefers the `userknownhostsfile` reported by
/// `ssh -G`; this parser is only used when `ssh -G` is unavailable or does not
/// report a destination. It honors the first `UserKnownHostsFile` found in
/// `~/.ssh/config`; otherwise it falls back to `~/.ssh/known_hosts`.
pub(crate) fn default_known_hosts_path() -> std::path::PathBuf {
    if let Some(path) = user_known_hosts_file_from_ssh_config() {
        return path;
    }
    home_ssh_known_hosts()
}

fn home_directory() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(std::path::PathBuf::from)
        .or_else(dirs::home_dir)
}

fn home_ssh_known_hosts() -> std::path::PathBuf {
    home_directory()
        .unwrap_or_default()
        .join(".ssh")
        .join("known_hosts")
}

/// Extract the first path token from an OpenSSH configuration value.
///
/// OpenSSH's `-G` output prints values such as
/// `userknownhostsfile C:\Users\Jane Doe/.ssh/known_hosts C:\Users\Jane Doe/.ssh/known_hosts2`
/// without quoting the first path. Splitting naively on whitespace truncates
/// any path containing spaces. Honor explicit quotes when present, and for
/// unquoted multi-path output split only where the next token starts another
/// path (an absolute/drive/UNC path or a tilde path).
fn first_ssh_config_path_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if first == '"' || first == '\'' {
        let quote = first;
        let mut out = String::new();
        let mut escaped = false;
        for ch in chars {
            if escaped {
                if ch == quote || ch == '\\' {
                    out.push(ch);
                } else {
                    out.push('\\');
                    out.push(ch);
                }
                escaped = false;
                continue;
            }
            if ch == '\\' && quote == '"' {
                escaped = true;
                continue;
            }
            if ch == quote {
                return out;
            }
            out.push(ch);
        }
        if escaped {
            out.push('\\');
        }
        return out;
    }

    fn looks_like_path_start(value: &str) -> bool {
        let value = value.trim_start();
        let bytes = value.as_bytes();
        value.starts_with('/')
            || value.starts_with('\\')
            || value.starts_with("~/")
            || value.starts_with("~\\")
            || value == "~"
            || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    }

    let mut end = trimmed.len();
    for (index, ch) in trimmed.char_indices() {
        if ch == ' ' || ch == '\t' {
            let rest = &trimmed[index + ch.len_utf8()..];
            if looks_like_path_start(rest) {
                end = index;
                break;
            }
        }
    }
    trimmed[..end].trim_end_matches([' ', '\t']).to_string()
}

/// Scan `~/.ssh/config` for the first `UserKnownHostsFile` option, relative
/// paths expanded against the user home directory. Returns `None` when absent
/// or unreadable.
fn user_known_hosts_file_from_ssh_config() -> Option<std::path::PathBuf> {
    let home = home_directory().unwrap_or_default();
    let config = home.join(".ssh").join("config");
    let text = std::fs::read_to_string(&config).ok()?;
    let mut in_matching_host = true;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(value) = line
            .strip_prefix("Host")
            .or_else(|| line.strip_prefix("host"))
        {
            let patterns = value.trim();
            in_matching_host = !patterns.is_empty();
        } else if in_matching_host
            && line
                .get(.."userknownhostsfile".len())
                .is_some_and(|keyword| keyword.eq_ignore_ascii_case("userknownhostsfile"))
        {
            let value = line["userknownhostsfile".len()..].trim_start();
            let value = value
                .strip_prefix('=')
                .map(str::trim_start)
                .unwrap_or(value);
            if !value.is_empty() {
                let first = first_ssh_config_path_value(value);
                if !first.is_empty() {
                    return Some(expand_tilde(&first, &home));
                }
            }
        }
    }
    None
}

fn expand_tilde(value: &str, home: &std::path::Path) -> std::path::PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        };
    }
    std::path::PathBuf::from(value)
}

/// Parsed SSH command invocation: executable plus any leading arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshCommandInvocation {
    pub(crate) program: std::ffi::OsString,
    pub(crate) args: Vec<std::ffi::OsString>,
}

fn env_non_empty_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

#[cfg(windows)]
fn split_ssh_command_line(input: &str) -> Result<Vec<String>, String> {
    crate::utils::command_line::split_windows_command_line(input)
}

#[cfg(not(windows))]
fn split_ssh_command_line(input: &str) -> Result<Vec<String>, String> {
    if input.contains(['\0', '\r', '\n']) {
        return Err("command line contains an unsupported control character".to_string());
    }
    shlex::split(input).ok_or_else(|| "unterminated quote or escape".to_string())
}

/// Resolve `GIT_SSH_COMMAND` (shell-style command plus args) or `GIT_SSH`
/// (executable path only) using Git's precedence. Missing/blank variables
/// return `Ok(None)` so callers can fall back to `ssh`.
pub(crate) fn configured_git_ssh_invocation() -> io::Result<Option<SshCommandInvocation>> {
    if let Some(raw) = env_non_empty_os("GIT_SSH_COMMAND") {
        let raw = raw.to_string_lossy();
        if !raw.trim().is_empty() {
            let parts = split_ssh_command_line(&raw).map_err(|error| {
                IoError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid GIT_SSH_COMMAND: {error}"),
                )
            })?;
            let mut parts = parts.into_iter();
            let Some(program) = parts.next() else {
                return Ok(None);
            };
            let args = parts.map(std::ffi::OsString::from).collect();
            return Ok(Some(SshCommandInvocation {
                program: std::ffi::OsString::from(program),
                args,
            }));
        }
    }
    if let Some(program) = env_non_empty_os("GIT_SSH")
        && !program.to_string_lossy().trim().is_empty()
    {
        return Ok(Some(SshCommandInvocation {
            program,
            args: Vec::new(),
        }));
    }
    Ok(None)
}

/// Pure truth-table check for interactive host-key confirmation eligibility
/// (GC-SHK-03, SHK-03).
///
/// Interactive host-key confirmation is eligible ONLY for human output
/// (`!output.is_json()`, which excludes both `--json` and `--machine`) when
/// stdin, stdout, and stderr are all attached to a terminal.
pub(crate) fn host_key_confirmation_eligible(
    output: &crate::utils::output::OutputConfig,
    stdin_is_tty: bool,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
) -> bool {
    !output.is_json() && stdin_is_tty && stdout_is_tty && stderr_is_tty
}

/// Resolve whether interactive host-key confirmation is eligible for a command.
///
/// Returns `Some(confirmation)` only when the command is in human output mode
/// (not `--json` or `--machine`) and stdin, stdout, and stderr are all real
/// terminals. No environment variable override is honored. The `ask` policy
/// requirement and OpenSSH effective strict policy are enforced separately
/// inside [`SshClient`], which also refuses to prompt for changed keys
/// (ADR-HKT-03, ADR-SHK-01).
pub(crate) fn host_key_confirmation_for_output(
    output: &crate::utils::output::OutputConfig,
) -> Option<HostKeyConfirmation> {
    use std::io::IsTerminal;
    if host_key_confirmation_eligible(
        output,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
    ) {
        Some(HostKeyConfirmation::default())
    } else {
        None
    }
}

/// The `ssh-keyscan` binary, honoring `LIBRA_SSH_KEYSCAN_COMMAND`.
fn ssh_keyscan_command(override_path: Option<&std::path::Path>) -> String {
    if let Some(path) = override_path {
        return path.to_string_lossy().to_string();
    }
    std::env::var("LIBRA_SSH_KEYSCAN_COMMAND").unwrap_or_else(|_| "ssh-keyscan".to_string())
}

/// Effective OpenSSH `StrictHostKeyChecking` reported by `ssh -G` (ADR-SHK-01, SHK-02).
///
/// Modern OpenSSH reports `yes`/`no` config inputs as `true`/`false`; both
/// boolean spellings and literal `yes`/`no`/`accept-new` or any unknown string
/// are modeled as [`Self::Other`] so ONLY explicit `ask` grants Libra
/// confirmation eligibility.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenSshStrictHostKeyChecking {
    Ask,
    Other(String),
}

/// Destination resolved from `ssh -G`'s `userknownhostsfile` (ADR-SHK-01, SHK-02).
#[derive(Debug, Clone, PartialEq, Eq)]
enum KnownHostsDestination {
    /// `userknownhostsfile` was not reported by `ssh -G`.
    Unconfigured,
    /// Explicit writable path selected as OpenSSH's primary user known-hosts file.
    Path(std::path::PathBuf),
    /// Explicitly disabled (`none` or `/dev/null`) — must fail closed and never
    /// fall back to `confirmation.known_hosts_path`.
    Disabled,
}

/// Effective SSH connection target after `ssh_config` resolution (HKT-02, SHK-02).
///
/// OpenSSH verifies the host key against the resolved `HostName`/`Port` (for
/// example `Host github.com` may map to `HostName ssh.github.com`,
/// `Port 443`), not against the URL host/port. Trust entries must therefore
/// use that same identity or the post-accept retry keeps failing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedSshTarget {
    host: String,
    port: u16,
    host_key_alias: Option<String>,
    known_hosts: KnownHostsDestination,
    strict_host_key_checking: Option<OpenSshStrictHostKeyChecking>,
    proxy_active: bool,
}

/// Validate that a host token can be safely displayed in a local terminal
/// prompt and written as a single OpenSSH `known_hosts` host field without
/// terminal escape or host-pattern/marker injection (ADR-SHK-04, SHK-05).
fn is_safe_known_hosts_token(token: &str) -> bool {
    if token.is_empty() || token.starts_with('-') {
        return false;
    }
    if token.chars().any(|c| {
        !c.is_ascii()
            || c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '*' | '?' | ',' | '!' | '@' | '#' | '|' | '\'' | '"' | '\\'
            )
    }) {
        return false;
    }
    if token.contains('[') || token.contains(']') {
        let Some(rest) = token.strip_prefix('[') else {
            return false;
        };
        let Some((inner, port_str)) = rest.split_once("]:") else {
            return false;
        };
        if inner.is_empty() || inner.contains('[') || inner.contains(']') {
            return false;
        }
        if port_str.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
            return false;
        }
    }
    true
}

fn strip_matching_quotes(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

impl ResolvedSshTarget {
    /// The host token OpenSSH uses for `known_hosts` lookups and writes:
    /// `HostKeyAlias` when configured, otherwise `host` on the default port or
    /// `[host]:port` elsewhere.
    fn known_hosts_token(&self) -> String {
        if let Some(alias) = self
            .host_key_alias
            .as_deref()
            .map(str::trim)
            .filter(|alias| !alias.is_empty() && !alias.eq_ignore_ascii_case("none"))
        {
            return alias.to_string();
        }
        if self.port == DEFAULT_SSH_PORT {
            return self.host.clone();
        }
        if self.host.starts_with('[') && self.host.ends_with(']') {
            return format!("{}:{}", self.host, self.port);
        }
        format!("[{}]:{}", self.host, self.port)
    }

    /// Return the `known_hosts` host token only when both the resolved host
    /// and token can be represented safely without rewriting the OpenSSH identity.
    fn safe_known_hosts_token(&self) -> Option<String> {
        if !is_safe_known_hosts_token(&self.host) {
            return None;
        }
        let token = self.known_hosts_token();
        is_safe_known_hosts_token(&token).then_some(token)
    }

    /// Whether OpenSSH's effective config allows Libra's own unknown-host
    /// confirmation path (ADR-SHK-01, SHK-02):
    /// - effective `stricthostkeychecking` must be explicitly `ask`
    /// - `userknownhostsfile` must not be explicitly disabled (`none`/`/dev/null`)
    /// - neither `proxycommand` nor `proxyjump` may be active (non-`none`)
    fn allows_interactive_host_key_confirmation(&self) -> bool {
        matches!(
            self.strict_host_key_checking,
            Some(OpenSshStrictHostKeyChecking::Ask)
        ) && !matches!(self.known_hosts, KnownHostsDestination::Disabled)
            && !self.proxy_active
    }
}

/// Parse the subset of `ssh -G` output that determines where OpenSSH looks up
/// and stores host keys and whether Libra's unknown-host confirmation may run.
/// `ssh -G` is local-only (no network) and applies the user's `Host`/`Match`/
/// wildcard resolution. Returns `None` when no `hostname` line is present.
fn parse_ssh_g_output(output: &str, fallback_port: u16) -> Option<ResolvedSshTarget> {
    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut host_key_alias: Option<String> = None;
    let mut known_hosts = KnownHostsDestination::Unconfigured;
    let mut known_hosts_seen = false;
    let mut strict_host_key_checking: Option<OpenSshStrictHostKeyChecking> = None;
    let mut proxy_command_seen = false;
    let mut proxy_jump_seen = false;
    let mut proxy_active = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((keyword, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match keyword.to_ascii_lowercase().as_str() {
            "hostname" if host.is_none() => host = Some(value.to_string()),
            "port" if port.is_none() => {
                port = value.parse::<u16>().ok().filter(|port| *port > 0);
            }
            "hostkeyalias" if host_key_alias.is_none() => {
                if !value.eq_ignore_ascii_case("none") {
                    host_key_alias = Some(value.to_string());
                }
            }
            "stricthostkeychecking" if strict_host_key_checking.is_none() => {
                if value.eq_ignore_ascii_case("ask") {
                    strict_host_key_checking = Some(OpenSshStrictHostKeyChecking::Ask);
                } else {
                    strict_host_key_checking =
                        Some(OpenSshStrictHostKeyChecking::Other(value.to_string()));
                }
            }
            "userknownhostsfile" if !known_hosts_seen => {
                known_hosts_seen = true;
                let first = first_ssh_config_path_value(value);
                if first.eq_ignore_ascii_case("none") || first == "/dev/null" {
                    known_hosts = KnownHostsDestination::Disabled;
                } else if !first.is_empty() {
                    let home = home_directory().unwrap_or_default();
                    known_hosts = KnownHostsDestination::Path(expand_tilde(&first, &home));
                }
            }
            "proxycommand" if !proxy_command_seen => {
                proxy_command_seen = true;
                if !strip_matching_quotes(value).eq_ignore_ascii_case("none") {
                    proxy_active = true;
                }
            }
            "proxyjump" if !proxy_jump_seen => {
                proxy_jump_seen = true;
                if !strip_matching_quotes(value).eq_ignore_ascii_case("none") {
                    proxy_active = true;
                }
            }
            _ => {}
        }
    }
    Some(ResolvedSshTarget {
        host: host?,
        port: port.unwrap_or(fallback_port),
        host_key_alias,
        known_hosts,
        strict_host_key_checking,
        proxy_active,
    })
}

/// Cryptographically wire-validated SSH host-key candidate (ADR-SHK-04, SHK-05/06).
///
/// The canonical algorithm, canonical base64 wire blob, and computed SHA-256
/// fingerprint are bound together at validation time. Both the local prompt
/// lines and any written `known_hosts` lines are generated strictly from this
/// immutable tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedHostKey {
    algorithm: &'static str,
    blob_b64: String,
    fingerprint: String,
}

impl ValidatedHostKey {
    fn known_hosts_line(&self, host_label: &str) -> String {
        format!("{host_label} {} {}", self.algorithm, self.blob_b64)
    }
}

/// Map a parsed `ssh_key::public::KeyData` to one of the five ADR-SHK-04
/// allowed canonical host-key algorithm identifiers, rejecting unsupported key
/// types (DSA, FIDO/SK, certificates, opaque/unknown algorithms).
fn allowed_host_key_algorithm(key_data: &ssh_key::public::KeyData) -> Option<&'static str> {
    match key_data {
        ssh_key::public::KeyData::Ed25519(_) => Some("ssh-ed25519"),
        ssh_key::public::KeyData::Rsa(_) => Some("ssh-rsa"),
        ssh_key::public::KeyData::Ecdsa(ssh_key::public::EcdsaPublicKey::NistP256(_)) => {
            Some("ecdsa-sha2-nistp256")
        }
        ssh_key::public::KeyData::Ecdsa(ssh_key::public::EcdsaPublicKey::NistP384(_)) => {
            Some("ecdsa-sha2-nistp384")
        }
        ssh_key::public::KeyData::Ecdsa(ssh_key::public::EcdsaPublicKey::NistP521(_)) => {
            Some("ecdsa-sha2-nistp521")
        }
        _ => None,
    }
}

/// Parse and strictly validate one `ssh-keyscan` output line into an immutable
/// [`ValidatedHostKey`] record (ADR-SHK-04, SHK-05).
///
/// Rejects comments, blank lines, lines containing control characters,
/// malformed/non-canonical Base64, truncated blobs, trailing extra wire bytes,
/// unsupported algorithms, and outer/inner key-type mismatches.
fn parse_validated_keyscan_line(line: &str) -> Option<ValidatedHostKey> {
    use base64::{
        Engine,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };

    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let _host_token = parts.next()?;
    let raw_key_type = parts.next()?;
    let raw_blob_b64 = parts.next()?;
    if raw_blob_b64.is_empty() || parts.next().is_some() {
        return None;
    }

    let raw_blob = STANDARD.decode(raw_blob_b64).ok()?;
    let public_key = ssh_key::PublicKey::from_bytes(&raw_blob).ok()?;
    let canonical_alg = allowed_host_key_algorithm(public_key.key_data())?;
    if raw_key_type != canonical_alg {
        return None;
    }
    let roundtrip = public_key.to_bytes().ok()?;
    if roundtrip != raw_blob {
        return None;
    }

    let digest = sha2::Sha256::digest(&raw_blob);
    let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(digest));
    let blob_b64 = STANDARD.encode(&raw_blob);
    if blob_b64 != raw_blob_b64 {
        return None;
    }
    Some(ValidatedHostKey {
        algorithm: canonical_alg,
        blob_b64,
        fingerprint,
    })
}

/// Parse and deduplicate validated host-key candidates from raw `ssh-keyscan`
/// output, preserving first-seen order.
fn parse_validated_keyscan_output(output: &str) -> Vec<ValidatedHostKey> {
    let mut candidates: Vec<ValidatedHostKey> = Vec::new();
    for line in output.lines() {
        if let Some(candidate) = parse_validated_keyscan_line(line)
            && !candidates.iter().any(|existing| {
                existing.algorithm == candidate.algorithm && existing.blob_b64 == candidate.blob_b64
            })
        {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Compute the OpenSSH `SHA256:<base64>` fingerprint of a base64-encoded key
/// blob. Matches `ssh-keygen -E sha256 -lf` output.
#[cfg(test)]
fn ssh_fingerprint(blob_b64: &str) -> Option<String> {
    use base64::{
        Engine,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };
    let blob = STANDARD.decode(blob_b64).ok()?;
    let digest = sha2::Sha256::digest(&blob);
    Some(format!("SHA256:{}", STANDARD_NO_PAD.encode(digest)))
}

/// Explicit trust authorization produced by the host-key confirmation prompt
/// (ADR-SHK-04, SHK-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostKeySelection {
    /// `yes`: authorize every displayed validated candidate key.
    All,
    /// Exact unique fingerprint match: authorize ONLY this single candidate.
    Single(usize),
    /// `no` or empty/EOF: reject without writing trust.
    Reject,
    /// Distinct candidates shared the same fingerprint: fail closed without selecting.
    Ambiguous,
    /// Unrecognized answer: re-prompt up to bounded limit.
    Retry,
}

/// Resolve a user answer against the deduplicated validated candidates
/// (ADR-SHK-04, SHK-06).
///
/// - `yes` (ASCII case-insensitive) authorizes all displayed validated keys.
/// - `no` or empty/whitespace (EOF) rejects without writing trust.
/// - A single SHA-256 fingerprint accepts an optional ASCII case-insensitive
///   `SHA256:` prefix while matching the Base64 body **byte-for-byte
///   case-sensitively**, authorizing ONLY the uniquely matched candidate.
/// - If multiple distinct candidates share the same fingerprint, returns
///   [`HostKeySelection::Ambiguous`] (fail closed, no key selected).
fn resolve_host_key_answer(answer: &str, candidates: &[ValidatedHostKey]) -> HostKeySelection {
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return HostKeySelection::Reject;
    }
    if trimmed.eq_ignore_ascii_case("yes") {
        return HostKeySelection::All;
    }
    if trimmed.eq_ignore_ascii_case("no") {
        return HostKeySelection::Reject;
    }
    let input_body = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sha256:"))
    {
        trimmed.get(7..).unwrap_or("")
    } else {
        trimmed
    };
    if input_body.is_empty() {
        return HostKeySelection::Retry;
    }

    let mut matched_idx: Option<usize> = None;
    for (idx, candidate) in candidates.iter().enumerate() {
        let fp_body = candidate
            .fingerprint
            .strip_prefix("SHA256:")
            .unwrap_or(candidate.fingerprint.as_str());
        if input_body == fp_body {
            if matched_idx.is_some() {
                return HostKeySelection::Ambiguous;
            }
            matched_idx = Some(idx);
        }
    }
    match matched_idx {
        Some(idx) => HostKeySelection::Single(idx),
        None => HostKeySelection::Retry,
    }
}

/// Append accepted host-key entries (in `known_hosts` line format) to the
/// destination, creating parent directories as needed and preserving all
/// existing bytes intact.
fn append_known_hosts_entries(path: &std::path::Path, entries: &[String]) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let needs_leading_newline = match std::fs::File::open(path) {
        Ok(mut existing) => {
            let len = existing.metadata()?.len();
            if len == 0 {
                false
            } else {
                existing.seek(SeekFrom::End(-1))?;
                let mut last = [0u8; 1];
                existing.read_exact(&mut last)?;
                last[0] != b'\n'
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if needs_leading_newline {
        file.write_all(b"\n")?;
    }
    for entry in entries {
        writeln!(file, "{entry}")?;
    }
    Ok(())
}

/// Read an async stream up to `limit` bytes, returning `Err(())` as soon as
/// `limit + 1` bytes are observed (GC-SHK-07).
async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    retain: bool,
) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await.map_err(|_| ())?;
        if n == 0 {
            return Ok(buf);
        }
        total = total.saturating_add(n);
        if total > limit {
            return Err(());
        }
        if retain {
            buf.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Execute a local helper command (`ssh -G` or `ssh-keyscan`) with strict
/// per-stream byte caps (`limit` bytes for stdout and `limit` bytes for stderr)
/// and bounded timeout; kills and explicitly reaps the child on overflow,
/// timeout, or I/O error (GC-SHK-07).
async fn run_bounded_command(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    limit: usize,
) -> Option<Vec<u8>> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = {
        let mut attempts = 0u8;
        loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(err) if err.kind() == ErrorKind::ExecutableFileBusy && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(_) => return None,
            }
        }
    };
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;

    let read_result = tokio::time::timeout(timeout, async move {
        tokio::try_join!(
            read_bounded_stream(stdout, limit, true),
            read_bounded_stream(stderr, limit, false),
        )
    })
    .await;

    let (stdout_bytes, _) = match read_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(())) | Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(SSH_READ_ERROR_REAP_TIMEOUT, child.wait()).await;
            return None;
        }
    };

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(_)) | Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(SSH_READ_ERROR_REAP_TIMEOUT, child.wait()).await;
            return None;
        }
    };
    if !status.success() {
        return None;
    }
    Some(stdout_bytes)
}

pub struct SshClient {
    user: String,
    host: String,
    port: u16,
    repo_path: String,
    key_path: Option<String>,
    temp_key_file: Option<NamedTempFile>,
    strict_host_key_checking: String,
    idle_timeout: Duration,
    host_key_confirmation: Option<Box<HostKeyConfirmation>>,
    /// Optional explicit SSH binary override (used by isolated unit tests to
    /// avoid process-global `LIBRA_SSH_COMMAND` mutation).
    ssh_command_override: Option<std::path::PathBuf>,
    /// Set once the SSH-over-443 repair has been offered, so one command asks
    /// at most once whatever the answer was.
    github_port_443_offered: std::sync::atomic::AtomicBool,
    /// When `Some`, spawn the expanded `ext::` command vector directly instead
    /// of invoking `ssh` (issues/1048, ADR-I1048-03).
    ext_spec: Option<String>,
    /// Optional custom remote receive-pack executable (`--receive-pack`/`--exec`
    /// or `remote.<name>.receivepack`).
    receive_pack: Option<String>,
    /// Optional custom remote upload-pack executable (`--upload-pack`/`-u`
    /// or `remote.<name>.uploadpack`).
    upload_pack: Option<String>,
}

impl SshClient {
    /// Parse an SSH URL in either `ssh://[user@]host[:port]/path` or `user@host:path` format.
    pub fn from_ssh_spec(spec: &str) -> Result<Self, String> {
        if spec.starts_with("ssh://") {
            Self::from_ssh_url(spec)
        } else {
            Self::from_scp_style(spec)
        }
    }

    /// Construct an `ext::` transport client backed by a `git-remote-ext`
    /// command template (ADR-I1048-03). Validates the template upfront without
    /// spawning any child process or invoking a shell.
    pub fn from_ext_spec(spec: &str) -> Result<Self, String> {
        super::ext_template::parse_ext_template(spec, ServiceType::UploadPack)
            .map_err(|err| err.to_string())?;
        super::ext_template::parse_ext_template(spec, ServiceType::ReceivePack)
            .map_err(|err| err.to_string())?;
        Ok(Self {
            user: String::new(),
            host: String::new(),
            port: DEFAULT_SSH_PORT,
            repo_path: String::new(),
            key_path: None,
            temp_key_file: None,
            strict_host_key_checking: "ask".to_string(),
            idle_timeout: default_ssh_idle_timeout(),
            host_key_confirmation: None,
            ssh_command_override: None,
            github_port_443_offered: std::sync::atomic::AtomicBool::new(false),
            ext_spec: Some(spec.to_string()),
            receive_pack: None,
            upload_pack: None,
        })
    }

    /// Override the remote `git-receive-pack` executable for SSH pushes.
    pub fn with_receive_pack(mut self, receive_pack: Option<String>) -> Self {
        self.receive_pack = receive_pack.filter(|s| !s.trim().is_empty());
        self
    }

    /// Override the remote `git-upload-pack` executable for SSH fetches/clones.
    pub fn with_upload_pack(mut self, upload_pack: Option<String>) -> Self {
        self.upload_pack = upload_pack.filter(|s| !s.trim().is_empty());
        self
    }

    /// Set the path to the SSH private key for authentication.
    pub fn with_key_path(mut self, key_path: String) -> Self {
        self.key_path = Some(key_path);
        self
    }

    /// Use `path` verbatim as the remote repository argument.
    ///
    /// URL parsing strips the leading `/` of an ordinary repository path.
    /// A Mega2 traces locator must keep it: the server only resolves
    /// `/.traces/...` and refuses the relative spelling.
    pub(crate) fn with_literal_repo_path(mut self, path: String) -> Self {
        self.repo_path = path;
        self
    }

    /// Hold a temporary SSH private key file for the lifetime of the client.
    pub fn with_temp_key_file(mut self, temp_key_file: NamedTempFile) -> Self {
        self.temp_key_file = Some(temp_key_file);
        self.key_path = None;
        self
    }

    /// Override the SSH per-operation idle timeout for callers that need a
    /// longer-lived transport, such as push send-pack.
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Configure StrictHostKeyChecking mode.
    ///
    /// Supported values: `ask` (default), `yes`, `accept-new`, `no` — the same
    /// four policies OpenSSH/Git expose. In `ask` mode the option is not passed
    /// to `ssh` at all, so the user's `~/.ssh/config` governs the policy.
    /// BatchMode still prevents interactive trust and passphrase prompts.
    pub fn with_strict_host_key_checking(mut self, mode: String) -> Result<Self, String> {
        let normalized = normalize_host_key_checking_mode(&mode).ok_or_else(|| {
            format!(
                "invalid ssh.strictHostKeyChecking value '{mode}', \
                 expected 'ask', 'yes', 'accept-new', or 'no'"
            )
        })?;
        self.strict_host_key_checking = normalized.to_string();
        Ok(self)
    }

    #[cfg(test)]
    fn with_ssh_command(mut self, ssh_command: std::path::PathBuf) -> Self {
        self.ssh_command_override = Some(ssh_command);
        self
    }

    fn ssh_invocation(&self) -> io::Result<SshCommandInvocation> {
        if let Some(ref path) = self.ssh_command_override {
            return Ok(SshCommandInvocation {
                program: path.as_os_str().to_os_string(),
                args: Vec::new(),
            });
        }
        if let Some(program) = env_non_empty_os("LIBRA_SSH_COMMAND") {
            return Ok(SshCommandInvocation {
                program,
                args: Vec::new(),
            });
        }
        if let Some(invocation) = configured_git_ssh_invocation()? {
            return Ok(invocation);
        }
        Ok(SshCommandInvocation {
            program: std::ffi::OsString::from("ssh"),
            args: Vec::new(),
        })
    }

    /// Build the SSH options shared identically by real transport invocations
    /// and `ssh -G` config resolution (ADR-SHK-01, SHK-02).
    fn build_transport_ssh_options(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec!["-o".into(), "BatchMode=yes".into()];
        // In `ask` mode defer only the host-key policy to ssh_config; BatchMode
        // still disables interactive trust and passphrase prompts.
        if self.strict_host_key_checking != "ask" {
            args.push("-o".into());
            args.push(format!("StrictHostKeyChecking={}", self.strict_host_key_checking).into());
        }
        if let Some(ref key_file) = self.temp_key_file {
            args.push("-i".into());
            args.push(key_file.path().as_os_str().to_os_string());
        } else if let Some(ref key) = self.key_path {
            args.push("-i".into());
            args.push(key.into());
        }
        if self.port != DEFAULT_SSH_PORT {
            args.push("-p".into());
            args.push(self.port.to_string().into());
        }
        args
    }

    /// Build the exact argument vector passed to `ssh -G`, matching the real
    /// transport's binary, target, port, and config-affecting options.
    fn build_ssh_g_args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec!["-G".into()];
        args.extend(self.build_transport_ssh_options());
        args.push(format!("{}@{}", self.user, self.host).into());
        args
    }

    /// Enable interactive host-key confirmation (HKT-02).
    ///
    /// Only effective when the effective policy is `ask` and the transport
    /// reports a typed `Untrusted` host key. The confirmation is built locally
    /// from `ssh-keyscan` metadata and writes trust on explicit accept.
    pub(crate) fn with_host_key_confirmation(mut self, confirmation: HostKeyConfirmation) -> Self {
        self.host_key_confirmation = Some(Box::new(confirmation));
        self
    }

    /// Whether the interactive host-key path may run. Confirmation requires an
    /// `ask` policy and an explicitly enabled confirmation.
    fn host_key_confirmation_enabled(&self) -> bool {
        self.ext_spec.is_none()
            && self.strict_host_key_checking == "ask"
            && self.host_key_confirmation.is_some()
    }

    fn from_ssh_url(spec: &str) -> Result<Self, String> {
        let url = url::Url::parse(spec).map_err(|e| format!("invalid SSH URL: {e}"))?;
        let user = if url.username().is_empty() {
            "git".to_string()
        } else {
            url.username().to_string()
        };
        let host = url.host_str().ok_or("missing host in SSH URL")?.to_string();
        let port = url.port().unwrap_or(DEFAULT_SSH_PORT);
        let mut repo_path = url.path().to_string();
        if repo_path.starts_with('/') {
            repo_path = repo_path[1..].to_string();
        }
        if repo_path.ends_with('/') && repo_path.len() > 1 {
            repo_path.pop();
        }
        Ok(Self {
            user,
            host,
            port,
            repo_path,
            key_path: None,
            temp_key_file: None,
            strict_host_key_checking: "ask".to_string(),
            idle_timeout: default_ssh_idle_timeout(),
            host_key_confirmation: None,
            ssh_command_override: None,
            github_port_443_offered: std::sync::atomic::AtomicBool::new(false),
            ext_spec: None,
            receive_pack: None,
            upload_pack: None,
        })
    }

    /// Parse SCP-style `user@host:path` format.
    fn from_scp_style(spec: &str) -> Result<Self, String> {
        let (user_host, path) = spec
            .split_once(':')
            .ok_or_else(|| format!("invalid SCP-style SSH spec: {spec}"))?;
        let (user, host) = if let Some((u, h)) = user_host.split_once('@') {
            (u.to_string(), h.to_string())
        } else {
            ("git".to_string(), user_host.to_string())
        };
        let repo_path = path.trim_end_matches('/').to_string();
        Ok(Self {
            user,
            host,
            port: DEFAULT_SSH_PORT,
            repo_path,
            key_path: None,
            temp_key_file: None,
            strict_host_key_checking: "ask".to_string(),
            idle_timeout: default_ssh_idle_timeout(),
            host_key_confirmation: None,
            ssh_command_override: None,
            github_port_443_offered: std::sync::atomic::AtomicBool::new(false),
            ext_spec: None,
            receive_pack: None,
            upload_pack: None,
        })
    }

    /// Spawn SSH with BatchMode enabled and captured stderr in every context.
    /// Default host-key policy still follows ssh_config, but new trust decisions
    /// and passphrase prompts must be handled separately by the user.
    async fn spawn_service(&self, service: ServiceType) -> Result<SshProcess, IoError> {
        if let Some(ref ext_spec) = self.ext_spec {
            let parsed = super::ext_template::parse_ext_template(ext_spec, service)
                .map_err(|err| IoError::new(ErrorKind::InvalidInput, err.to_string()))?;
            let (short_service, full_service) = match service {
                ServiceType::UploadPack => ("upload-pack", "git-upload-pack"),
                ServiceType::ReceivePack => ("receive-pack", "git-receive-pack"),
            };
            let mut cmd = tokio::process::Command::new(&parsed.program);
            cmd.args(&parsed.args);
            // Inherit environment (including GIT_NAMESPACE) and working directory,
            // and export git-remote-ext service variables (ADR-I1048-03).
            cmd.env("GIT_EXT_SERVICE", full_service);
            cmd.env("GIT_EXT_SERVICE_NOPREFIX", short_service);
            cmd.stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            return SshProcess::new(cmd.kill_on_drop(true).spawn()?);
        }

        let custom_service_cmd = match service {
            ServiceType::UploadPack => self.upload_pack.as_deref(),
            ServiceType::ReceivePack => self.receive_pack.as_deref(),
        };
        let remote_command =
            format_ssh_remote_command(service, custom_service_cmd, &self.repo_path)?;
        // Build: ssh [configured args] [opts] user@host "git-upload-pack '/repo/path'"
        let invocation = self.ssh_invocation()?;
        let mut cmd = tokio::process::Command::new(&invocation.program);
        cmd.args(&invocation.args);
        cmd.args(self.build_transport_ssh_options());
        cmd.arg(format!("{}@{}", self.user, self.host));
        cmd.arg(remote_command);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        // The local `ssh` process can outlive the remote service (GitHub in
        // particular keeps the channel open briefly, and ControlMaster
        // setups can keep the client process alive even longer). Killing
        // on drop ensures `fetch_objects`'s background task cannot leave
        // an orphaned subprocess blocking shutdown.
        cmd.kill_on_drop(true);
        let mut attempts = 0u8;
        let child = loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(err) if err.kind() == ErrorKind::ExecutableFileBusy && attempts < 10 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => return Err(err),
            }
        };
        SshProcess::new(child)
    }

    /// Read pkt-line advertisement from the SSH child's stdout.
    ///
    /// Each header or payload read has the configured idle timeout. Record even
    /// a partial first header: once stdout arrives, remote stderr must not be
    /// interpreted as a local host-key verification failure.
    async fn read_advertisement<R: AsyncRead + Unpin>(
        &self,
        stdout: &mut R,
        stdout_observed: &mut bool,
    ) -> Result<Bytes, IoError> {
        let mut buf = BytesMut::new();
        loop {
            let mut len_buf = [0u8; 4];
            let timeout = self.idle_timeout;
            tokio::time::timeout(timeout, async {
                let mut received = 0;
                while received < len_buf.len() {
                    let count = stdout.read(&mut len_buf[received..]).await?;
                    if count == 0 {
                        return Err(IoError::from(ErrorKind::UnexpectedEof));
                    }
                    *stdout_observed = true;
                    received += count;
                }
                Ok::<(), IoError>(())
            })
            .await
            .map_err(|_| {
                IoError::other(format!(
                    "SSH read timed out after {}s (idle)",
                    timeout.as_secs()
                ))
            })?
            .map_err(|error| {
                wrap_ssh_read_error(
                    pkt_line_read_error(error, PktLineError::TruncatedHeader),
                    "SSH read failed",
                    None,
                )
            })?;
            let len = decode_pkt_line_header(&len_buf)
                .map_err(|error| IoError::new(std::io::ErrorKind::InvalidData, error))?
                as usize;
            if buf.len().saturating_add(len.max(4)) > SSH_PROTOCOL_OUTPUT_LIMIT {
                return Err(IoError::other(
                    "SSH advertisement exceeded the 16 MiB limit; use the repository's HTTPS URL if available, or ask its maintainer to reduce refs",
                ));
            }
            buf.extend_from_slice(&len_buf);
            if len == 0 {
                break;
            }
            let payload_len = pkt_frame_payload_len(len as u32)
                .map_err(|error| IoError::new(ErrorKind::InvalidData, PktLineError::from(error)))?;
            let mut data = vec![0u8; payload_len];
            let timeout = self.idle_timeout;
            tokio::time::timeout(timeout, stdout.read_exact(&mut data))
                .await
                .map_err(|_| {
                    IoError::other(format!(
                        "SSH read timed out after {}s (idle)",
                        timeout.as_secs()
                    ))
                })?
                .map_err(|error| {
                    wrap_ssh_read_error(
                        pkt_line_read_error(error, PktLineError::TruncatedPayload),
                        "SSH read failed",
                        None,
                    )
                })?;
            // A service that refuses the request answers with one `ERR`
            // packet instead of an advertisement (Git reports it as a
            // remote error). Surface its text rather than a truncated read.
            if buf.len() == 4
                && let Some(message) = data.strip_prefix(b"ERR ")
            {
                return Err(IoError::other(format!(
                    "remote error: {}",
                    String::from_utf8_lossy(message).trim_end()
                )));
            }
            buf.extend_from_slice(&data);
        }
        Ok(buf.freeze())
    }

    pub async fn discovery_reference(
        &self,
        service: ServiceType,
    ) -> Result<DiscoveryResult, GitError> {
        let mut result = self.discovery_reference_inner(service).await;
        // Discovery is the first connection of every fetch, push and
        // ls-remote, and nothing has been negotiated yet, so one retry over the
        // repaired route is safe. The retry result then flows through the
        // host-key confirmation below: the alternate endpoint is verified under
        // its own `known_hosts` token.
        if let Err(error) = &result
            && let Some(failure) = git_error_ssh_connection_failed(error)
            && self.offer_github_ssh_over_443(failure).await
        {
            result = self.discovery_reference_inner(service).await;
        }
        match result {
            Err(error)
                if self.host_key_confirmation_enabled()
                    && git_error_is_host_key_untrusted(&error) =>
            {
                match self.confirm_host_key().await {
                    HostKeyDecision::Accepted => self.discovery_reference_inner(service).await,
                    _ => Err(error),
                }
            }
            other => other,
        }
    }

    /// Offer to route `github.com` through `ssh.github.com:443` after the
    /// connection failed before Git negotiation.
    ///
    /// Asks only when the command is interactive, the URL targets `github.com`
    /// on the default port, and `ssh -G` shows the user has not already mapped
    /// that host elsewhere. Returns `true` only when the user accepted, the
    /// block was written to the user's `ssh_config` and `ssh -G` confirms the
    /// new target; the caller may then retry once. An edit that another
    /// `ssh_config` entry overrides is rolled back.
    async fn offer_github_ssh_over_443(&self, failure: SshConnectionFailed) -> bool {
        use std::sync::atomic::Ordering;

        use super::ssh_github_port443 as repair;

        if self.ext_spec.is_some() {
            return false;
        }

        let Some(interaction) = &self.host_key_confirmation else {
            return false;
        };
        if !failure.may_be_port_blocked()
            || !self.host.eq_ignore_ascii_case(repair::GITHUB_SSH_HOST)
            || self.port != DEFAULT_SSH_PORT
        {
            return false;
        }
        // Without `ssh -G` the effective target is unknown; do not guess.
        let Some(resolved) = self.run_ssh_g().await else {
            return false;
        };
        if !resolved.host.eq_ignore_ascii_case(repair::GITHUB_SSH_HOST)
            || resolved.port != DEFAULT_SSH_PORT
        {
            return false;
        }
        let Some(config_path) = repair::user_ssh_config_path() else {
            return false;
        };
        if self.github_port_443_offered.swap(true, Ordering::SeqCst) {
            return false;
        }

        let prompt = repair::prompt(&config_path, failure.message());
        let mut accepted = false;
        for _ in 0..repair::MAX_PROMPT_ATTEMPTS {
            if (interaction.write_prompt)(&prompt).is_err() {
                return false;
            }
            let Ok(answer) = (interaction.read_answer)() else {
                return false;
            };
            match repair::resolve_answer(&answer) {
                Some(true) => {
                    accepted = true;
                    break;
                }
                Some(false) => return false,
                None => {}
            }
        }
        if !accepted {
            return false;
        }

        let receipt = match repair::append_block(&config_path) {
            Ok(receipt) => receipt,
            Err(error) => {
                let _ = (interaction.write_prompt)(&format!(
                    "Could not update {}: {error}\n",
                    config_path.display()
                ));
                return false;
            }
        };
        let applied = self.run_ssh_g().await.is_some_and(|resolved| {
            resolved
                .host
                .eq_ignore_ascii_case(repair::GITHUB_SSH_ALT_HOST)
                && resolved.port == repair::GITHUB_SSH_ALT_PORT
        });
        if !applied {
            let note = match receipt.roll_back() {
                Ok(()) => format!(
                    "Another ssh_config entry overrides the new block, so {} was left unchanged; set Hostname {} and Port {} for github.com manually.\n",
                    config_path.display(),
                    repair::GITHUB_SSH_ALT_HOST,
                    repair::GITHUB_SSH_ALT_PORT
                ),
                Err(error) => format!(
                    "Another ssh_config entry overrides the new block, and removing it from {} failed: {error}\n",
                    config_path.display()
                ),
            };
            let _ = (interaction.write_prompt)(&note);
            return false;
        }
        let _ = (interaction.write_prompt)(&format!(
            "Updated {}; retrying through {}:{} ...\n",
            config_path.display(),
            repair::GITHUB_SSH_ALT_HOST,
            repair::GITHUB_SSH_ALT_PORT
        ));
        true
    }

    async fn discovery_reference_inner(
        &self,
        service: ServiceType,
    ) -> Result<DiscoveryResult, GitError> {
        let mut child = self
            .spawn_service(service)
            .await
            .map_err(|e| GitError::NetworkError(format!("SSH spawn failed: {e}")))?;
        let response = {
            let stdout = child.child.stdout.as_mut().ok_or_else(|| {
                GitError::NetworkError("SSH child stdout not captured".to_string())
            })?;
            self.read_advertisement(stdout, &mut child.stdout_observed)
                .await
        };
        let response = match response {
            Ok(response) => response,
            Err(read_err) => {
                let error =
                    finish_ssh_discovery_read_error(child, read_err, "SSH read failed").await;
                return Err(ssh_discovery_read_error(error));
            }
        };
        // Discovery only needs the advertisement packet. Kill and reap the child
        // to avoid leaving an unreaped process around.
        let deadline = tokio::time::Instant::now() + SSH_READ_ERROR_REAP_TIMEOUT;
        let status_deadline =
            (tokio::time::Instant::now() + SSH_HEADER_EOF_STATUS_TIMEOUT).min(deadline);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Err(_) => {
                    return Err(GitError::NetworkError(
                        "unable to read SSH discovery exit status".to_string(),
                    ));
                }
                Ok(None) if tokio::time::Instant::now() >= status_deadline => {
                    child.start_kill().map_err(|_| {
                        GitError::NetworkError(
                            "unable to stop the SSH discovery process".to_string(),
                        )
                    })?;
                    break;
                }
                Ok(None) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
        drop(child.stdout.take());
        let output = child
            .collect_output(deadline, 0)
            .await
            .map_err(|e| GitError::NetworkError(format!("SSH wait failed: {e}")))?;
        // If the process was not killed by signal and exited non-zero, surface diagnostics.
        if !output.status.success() && output.status.code().is_some() {
            return Err(GitError::NetworkError(format!(
                "SSH discovery command failed: {}",
                describe_process_output(&output)
            )));
        }
        parse_discovered_references(response, service)
    }

    pub async fn fetch_objects(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
    ) -> Result<FetchStream, IoError> {
        self.fetch_objects_with_expected_shallow_boundaries(have, want, shallow, depth, None)
            .await
    }

    pub(crate) async fn fetch_objects_with_expected_shallow_boundaries(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        expected_boundaries: Option<&[String]>,
    ) -> Result<FetchStream, IoError> {
        let active_filter = current_active_network_filter();
        self.fetch_objects_with_expected_shallow_boundaries_and_filter(
            have,
            want,
            shallow,
            depth,
            expected_boundaries,
            active_filter.as_deref(),
        )
        .await
    }

    pub(crate) async fn fetch_objects_with_expected_shallow_boundaries_and_filter(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        expected_boundaries: Option<&[String]>,
        filter: Option<&str>,
    ) -> Result<FetchStream, IoError> {
        match self
            .fetch_objects_with_expected_shallow_boundaries_inner(
                have,
                want,
                shallow,
                depth,
                expected_boundaries,
                filter,
            )
            .await
        {
            Err(error)
                if self.host_key_confirmation_enabled()
                    && io_error_is_host_key_untrusted(&error) =>
            {
                match self.confirm_host_key().await {
                    HostKeyDecision::Accepted => {
                        self.fetch_objects_with_expected_shallow_boundaries_inner(
                            have,
                            want,
                            shallow,
                            depth,
                            expected_boundaries,
                            filter,
                        )
                        .await
                    }
                    _ => Err(error),
                }
            }
            other => other,
        }
    }

    async fn fetch_objects_with_expected_shallow_boundaries_inner(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        expected_boundaries: Option<&[String]>,
        filter: Option<&str>,
    ) -> Result<FetchStream, IoError> {
        self.upload_pack_exchange(expected_boundaries, |discovery| {
            generate_upload_pack_content_with_capabilities_and_filter(
                have,
                want,
                shallow,
                depth,
                &discovery.capabilities,
                filter,
            )
        })
        .await
    }

    /// Send a caller-built upload-pack request after the advertisement and
    /// stream the raw response. The Mega2 traces fetch uses this because the
    /// TraceRepo accepts only the capabilities it advertised.
    pub(crate) async fn upload_pack_raw(&self, body: Bytes) -> Result<FetchStream, IoError> {
        self.upload_pack_exchange(None, move |_| Ok(body)).await
    }

    async fn upload_pack_exchange<F>(
        &self,
        expected_boundaries: Option<&[String]>,
        make_body: F,
    ) -> Result<FetchStream, IoError>
    where
        F: FnOnce(&DiscoveryResult) -> Result<Bytes, IoError>,
    {
        let mut child = self.spawn_service(ServiceType::UploadPack).await?;
        let advertisement = {
            let stdout = child
                .child
                .stdout
                .as_mut()
                .ok_or_else(|| IoError::other("SSH child stdout not captured"))?;
            self.read_advertisement(stdout, &mut child.stdout_observed)
                .await
        };
        let advertisement = match advertisement {
            Ok(bytes) => bytes,
            Err(read_err) => {
                return Err(finish_ssh_read_error(
                    child,
                    read_err,
                    "SSH advertisement read failed",
                )
                .await);
            }
        };
        let discovery = match parse_discovered_references(advertisement, ServiceType::UploadPack) {
            Ok(discovery) => discovery,
            Err(error) => {
                let source = IoError::new(
                    ErrorKind::InvalidData,
                    format!("invalid SSH upload-pack advertisement: {error}"),
                );
                return Err(
                    finish_ssh_read_error(child, source, "SSH advertisement parse failed").await,
                );
            }
        };
        if let Some(expected) = expected_boundaries
            && let Err(error) =
                verify_shallow_advertisement_unchanged(expected, &discovery.shallow_boundaries)
        {
            return Err(
                finish_ssh_read_error(child, error, "SSH shallow advertisement changed").await,
            );
        }

        // Send the upload-pack request
        let body = match make_body(&discovery) {
            Ok(body) => body,
            Err(error) => {
                return Err(
                    finish_ssh_read_error(child, error, "SSH shallow negotiation failed").await,
                );
            }
        };
        super::packet_trace::trace_pkt_line_bytes('>', &body);
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| IoError::other("SSH child stdin not captured"))?;
        Self::write_all_with_idle_timeout(&mut stdin, &body, self.idle_timeout).await?;
        tokio::time::timeout(self.idle_timeout, stdin.shutdown())
            .await
            .map_err(|_| {
                IoError::new(
                    ErrorKind::TimedOut,
                    "SSH upload-pack stdin shutdown timed out",
                )
            })??;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| IoError::other("SSH child stdout not captured"))?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, IoError>>(32);
        let idle_timeout = self.idle_timeout;

        tokio::spawn(async move {
            let SshProcess {
                mut child,
                stderr_capture,
                ..
            } = child;

            let mut buf = [0u8; 16 * 1024];
            let mut forward_err: Option<IoError> = None;
            let mut sent_any_stdout = false;
            loop {
                let read = tokio::select! {
                    _ = tx.closed() => return,
                    result = tokio::time::timeout(idle_timeout, stdout.read(&mut buf)) => result,
                };
                match read {
                    Err(_) => {
                        let _ = child.start_kill();
                        if !sent_any_stdout {
                            forward_err = Some(IoError::new(
                                std::io::ErrorKind::TimedOut,
                                format!(
                                    "SSH upload-pack stdout timed out after {}s (idle)",
                                    idle_timeout.as_secs()
                                ),
                            ));
                        }
                        break;
                    }
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        sent_any_stdout = true;
                        if tx
                            .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                            .await
                            .is_err()
                        {
                            // Consumer dropped the stream; rely on
                            // `kill_on_drop` (set in `spawn_service`) to take
                            // down the ssh subprocess when `child` is dropped.
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        forward_err = Some(IoError::other(format!(
                            "failed to read SSH upload-pack stdout: {err}"
                        )));
                        break;
                    }
                }
            }

            // After stdout EOF the upload-pack service is finished. The local
            // `ssh` process can still take a while to exit (control sockets,
            // late exit-status, server-side keepalive), so don't block the
            // consumer's stream on a clean exit — wait briefly, then kill.
            let status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(Ok(status)) => Some(status),
                Ok(Err(_)) => None,
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                    None
                }
            };

            // Stderr stays open until the ssh process actually exits; if we
            // had to kill it above the read may already be unblocked, but cap
            // the join anyway so a stuck pipe can't keep the channel alive.
            let stderr_buf = finish_stderr_capture(
                stderr_capture,
                tokio::time::Instant::now() + Duration::from_secs(1),
            ).await;

            if let Some(err) = forward_err {
                let _ = tx.send(Err(err)).await;
            } else if let Some(status) = status
                && !status.success()
            {
                let _ = tx
                    .send(Err(IoError::other(format!(
                        "SSH upload-pack failed: {}",
                        describe_status_with_stderr(&status, stderr_buf.as_ref())
                    ))))
                    .await;
            }
        }.with_current_subscriber());

        Ok(ReceiverStream::new(rx).boxed())
    }

    pub async fn send_pack(&self, data: Bytes) -> Result<Bytes, IoError> {
        match self.send_pack_inner(data.clone()).await {
            Err(error)
                if self.host_key_confirmation_enabled()
                    && io_error_is_host_key_untrusted(&error) =>
            {
                match self.confirm_host_key().await {
                    HostKeyDecision::Accepted => self.send_pack_inner(data).await,
                    _ => Err(error),
                }
            }
            other => other,
        }
    }

    async fn send_pack_inner(&self, data: Bytes) -> Result<Bytes, IoError> {
        let mut child = self.spawn_service(ServiceType::ReceivePack).await?;
        let advertisement = {
            let stdout = child
                .child
                .stdout
                .as_mut()
                .ok_or_else(|| IoError::other("SSH child stdout not captured"))?;
            self.read_advertisement(stdout, &mut child.stdout_observed)
                .await
        };
        if let Err(read_err) = advertisement {
            return Err(
                finish_ssh_read_error(child, read_err, "SSH advertisement read failed").await,
            );
        }

        // Send the pack data with the timeout resetting after each successful
        // write. A single write_all over the whole pack would incorrectly turn
        // this into a total-transfer timeout for large pushes.
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| IoError::other("SSH child stdin not captured"))?;
        Self::write_all_with_idle_timeout(stdin, data.as_ref(), self.idle_timeout).await?;
        let timeout = self.idle_timeout;
        tokio::time::timeout(timeout, stdin.shutdown())
            .await
            .map_err(|_| {
                IoError::other(format!(
                    "SSH shutdown timed out after {}s (idle)",
                    timeout.as_secs()
                ))
            })?
            .map_err(|e| IoError::other(format!("SSH shutdown failed: {e}")))?;

        // Wait for remote to process the pack (with idle timeout)
        let timeout = self.idle_timeout;
        let output = tokio::time::timeout(
            timeout,
            child.collect_output(
                tokio::time::Instant::now() + timeout,
                SSH_PROTOCOL_OUTPUT_LIMIT,
            ),
        )
        .await
        .map_err(|_| {
            IoError::other(format!(
                "SSH receive-pack timed out after {}s (idle)",
                timeout.as_secs()
            ))
        })?
        .map_err(|e| IoError::other(format!("SSH wait failed: {e}")))?;
        if !output.status.success() {
            return Err(IoError::other(format!(
                "SSH receive-pack failed: {}",
                describe_process_output(&output)
            )));
        }
        if output.stdout.total > SSH_PROTOCOL_OUTPUT_LIMIT as u64 {
            return Err(IoError::other(
                "SSH receive-pack response exceeded the 16 MiB limit; push fewer refs and retry",
            ));
        }
        Ok(Bytes::from(output.stdout.bytes))
    }

    async fn write_all_with_idle_timeout<W>(
        writer: &mut W,
        data: &[u8],
        idle_timeout: Duration,
    ) -> Result<(), IoError>
    where
        W: AsyncWrite + Unpin,
    {
        let mut written = 0;
        while written < data.len() {
            let chunk_end = (written + SSH_SEND_PACK_CHUNK_SIZE).min(data.len());
            let n = tokio::time::timeout(idle_timeout, writer.write(&data[written..chunk_end]))
                .await
                .map_err(|_| {
                    IoError::new(
                        ErrorKind::TimedOut,
                        format!(
                            "SSH write timed out after {}s (idle)",
                            idle_timeout.as_secs()
                        ),
                    )
                })?
                .map_err(|e| IoError::other(format!("SSH write failed: {e}")))?;
            if n == 0 {
                return Err(IoError::new(
                    ErrorKind::WriteZero,
                    "SSH write failed: wrote zero bytes",
                ));
            }
            written += n;
        }
        Ok(())
    }

    /// Run `ssh -G` for this destination with the exact transport options and
    /// bounded per-stream collection (`SSH_STDERR_LIMIT` = 64 KiB). Spawn
    /// failure, non-zero exit, timeout, stream overflow, or unparsable output
    /// returns `None` (fail-closed, ADR-SHK-01, GC-SHK-07).
    async fn run_ssh_g(&self) -> Option<ResolvedSshTarget> {
        let invocation = self.ssh_invocation().ok()?;
        let mut cmd = tokio::process::Command::new(&invocation.program);
        cmd.args(&invocation.args);
        cmd.args(self.build_ssh_g_args());
        let stdout_bytes = run_bounded_command(cmd, self.idle_timeout, SSH_STDERR_LIMIT).await?;
        let text = String::from_utf8_lossy(&stdout_bytes);
        parse_ssh_g_output(&text, self.port)
    }

    /// Fetch and strictly validate host keys via bounded `ssh-keyscan`
    /// (`SSH_STDERR_LIMIT` = 64 KiB per stream) for the resolved target.
    /// Returns deduplicated validated candidate tuples or `None` when keyscan
    /// fails, overflows, or yields zero valid host keys (ADR-SHK-04, SHK-05).
    async fn run_ssh_keyscan(
        &self,
        confirmation: &HostKeyConfirmation,
        target: &ResolvedSshTarget,
    ) -> Option<Vec<ValidatedHostKey>> {
        let cmd_str = ssh_keyscan_command(confirmation.keyscan_command.as_deref());
        let mut cmd = tokio::process::Command::new(cmd_str);
        cmd.arg("-t").arg("ed25519,ecdsa,rsa");
        if target.port != DEFAULT_SSH_PORT {
            cmd.arg("-p").arg(target.port.to_string());
        }
        cmd.arg(&target.host);
        let stdout_bytes = run_bounded_command(cmd, self.idle_timeout, SSH_STDERR_LIMIT).await?;
        let text = String::from_utf8_lossy(&stdout_bytes);
        let candidates = parse_validated_keyscan_output(&text);
        if candidates.is_empty() {
            None
        } else {
            Some(candidates)
        }
    }

    /// Run the interactive host-key confirmation (ADR-HKT-01, ADR-SHK-01,
    /// ADR-SHK-04). Only called when Libra policy is `ask` and the transport
    /// reported a typed `Untrusted` host key.
    ///
    /// Fail-closed preconditions:
    /// - `ssh -G` must succeed and confirm OpenSSH effective `stricthostkeychecking ask`,
    ///   non-disabled `userknownhostsfile` (neither `none` nor `/dev/null`), and no
    ///   active `proxycommand` or `proxyjump`.
    /// - Resolved host/alias must pass safe `known_hosts` token validation without
    ///   silently rewriting OpenSSH's identity.
    /// - Every candidate key is wire-validated into an immutable `(algorithm,
    ///   blob, SHA-256 fingerprint)` record before prompting; answering `yes`
    ///   writes all displayed validated keys, while entering a unique SHA-256
    ///   fingerprint writes ONLY that matched key.
    async fn confirm_host_key(&self) -> HostKeyDecision {
        let confirmation = match &self.host_key_confirmation {
            Some(confirmation) => confirmation,
            None => return HostKeyDecision::Rejected,
        };
        let Some(target) = self.run_ssh_g().await else {
            return HostKeyDecision::Rejected;
        };
        if !target.allows_interactive_host_key_confirmation() {
            return HostKeyDecision::Rejected;
        }
        let Some(host_label) = target.safe_known_hosts_token() else {
            return HostKeyDecision::Rejected;
        };
        let known_hosts_path = match &target.known_hosts {
            KnownHostsDestination::Path(path) => path.clone(),
            KnownHostsDestination::Unconfigured => confirmation.known_hosts_path.clone(),
            KnownHostsDestination::Disabled => return HostKeyDecision::Rejected,
        };
        let candidates = match self.run_ssh_keyscan(confirmation, &target).await {
            Some(candidates) => candidates,
            None => return HostKeyDecision::NoHostKeys,
        };

        // Bounded re-prompt loop: an unrecognized answer re-prompts a small
        // number of times, then fails closed (Rejected) rather than hanging.
        let mut attempts = 0u32;
        loop {
            let mut prompt =
                format!("The authenticity of host '{host_label}' can't be established.\n");
            for candidate in &candidates {
                prompt.push_str(&format!(
                    "{} key fingerprint is {}.\n",
                    candidate.algorithm, candidate.fingerprint
                ));
            }
            prompt.push_str(
                "Verify each fingerprint through a trusted channel before accepting.\n\
                 Enter 'yes' to trust all displayed keys, a single SHA-256 fingerprint to trust only that matching key, or 'no' to abort.\n\
                 Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            );
            if (confirmation.write_prompt)(&prompt).is_err() {
                return HostKeyDecision::Rejected;
            }
            let answer = match (confirmation.read_answer)() {
                Ok(answer) => answer,
                Err(_) => return HostKeyDecision::Rejected,
            };
            match resolve_host_key_answer(&answer, &candidates) {
                HostKeySelection::All => {
                    let lines: Vec<String> = candidates
                        .iter()
                        .map(|candidate| candidate.known_hosts_line(&host_label))
                        .collect();
                    if let Err(error) = (confirmation.write_known_hosts)(&known_hosts_path, &lines)
                    {
                        let _ = (confirmation.write_prompt)(&format!(
                            "Failed to append trusted host key(s) to {}: {error}. Inspect the file manually because a partial write may have occurred; connection will not be retried.\n",
                            known_hosts_path.display()
                        ));
                        return HostKeyDecision::Rejected;
                    }
                    return HostKeyDecision::Accepted;
                }
                HostKeySelection::Single(idx) => {
                    let Some(selected) = candidates.get(idx) else {
                        return HostKeyDecision::Rejected;
                    };
                    let lines = vec![selected.known_hosts_line(&host_label)];
                    if let Err(error) = (confirmation.write_known_hosts)(&known_hosts_path, &lines)
                    {
                        let _ = (confirmation.write_prompt)(&format!(
                            "Failed to append trusted host key to {}: {error}. Inspect the file manually because a partial write may have occurred; connection will not be retried.\n",
                            known_hosts_path.display()
                        ));
                        return HostKeyDecision::Rejected;
                    }
                    return HostKeyDecision::Accepted;
                }
                HostKeySelection::Reject | HostKeySelection::Ambiguous => {
                    return HostKeyDecision::Rejected;
                }
                HostKeySelection::Retry => {
                    attempts += 1;
                    if attempts >= 10 {
                        return HostKeyDecision::Rejected;
                    }
                }
            }
        }
    }
}

fn git_error_ssh_connection_failed(error: &GitError) -> Option<SshConnectionFailed> {
    match error {
        GitError::IOError(error) => ssh_connection_failed(error),
        _ => None,
    }
}

fn git_error_is_host_key_untrusted(error: &GitError) -> bool {
    matches!(
        error,
        GitError::NetworkError(detail) if detail.starts_with(SSH_HOST_KEY_UNCONFIRMED_SIGNAL)
    )
}

fn io_error_is_host_key_untrusted(error: &IoError) -> bool {
    error.get_ref().is_some_and(|inner| {
        matches!(
            inner.downcast_ref::<SshHostKeyUnconfirmed>(),
            Some(SshHostKeyUnconfirmed::Untrusted)
        )
    })
}

#[derive(Debug)]
struct SshProtocolReadExit {
    source: IoError,
    code: i32,
}

impl std::fmt::Display for SshProtocolReadExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; SSH exited with status {}; check SSH connectivity, trusted host keys, ssh-agent authentication (load or unlock the key first), and remote repository access",
            self.source, self.code
        )
    }
}

impl std::error::Error for SshProtocolReadExit {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Preserve the protocol carrier before adding any SSH or cleanup diagnostics.
/// All inner reads and outer advertisement failures share this formatter.
fn wrap_ssh_read_error(
    read_error: IoError,
    context: &'static str,
    output: Option<Result<SshProcessOutput, IoError>>,
) -> IoError {
    wrap_ssh_read_error_with_auth_classification(read_error, context, output, false)
}

fn wrap_ssh_discovery_read_error(
    read_error: IoError,
    context: &'static str,
    output: Option<Result<SshProcessOutput, IoError>>,
) -> IoError {
    wrap_ssh_read_error_with_auth_classification(read_error, context, output, true)
}

fn wrap_ssh_read_error_with_auth_classification(
    read_error: IoError,
    context: &'static str,
    output: Option<Result<SshProcessOutput, IoError>>,
    classify_public_key_authentication: bool,
) -> IoError {
    if is_pkt_line_io_error(&read_error)
        && let Some(Ok(output)) = &output
    {
        trace_ssh_output_metadata(&output.status, output.stderr.as_ref());
    }
    let header_eof = read_error
        .get_ref()
        .and_then(|error| error.downcast_ref::<PktLineError>())
        == Some(&PktLineError::TruncatedHeader);
    if header_eof
        && let Some(Ok(output)) = &output
        && !output.stdout_observed
        && let Some(kind) = ssh_host_key_unconfirmed(&output.status, output.stderr.as_ref())
    {
        return IoError::other(kind);
    }
    if classify_public_key_authentication
        && header_eof
        && let Some(Ok(output)) = &output
        && !output.stdout_observed
        && ssh_public_key_authentication_rejected(&output.status, output.stderr.as_ref())
    {
        return IoError::other(SshPublicKeyAuthenticationFailed);
    }
    if header_eof
        && let Some(Ok(output)) = &output
        && !output.stdout_observed
        && let Some(failure) = ssh_connection_failure(&output.status, output.stderr.as_ref())
    {
        return IoError::new(failure.io_error_kind(), failure);
    }
    if is_pkt_line_io_error(&read_error) {
        if let Some(Ok(output)) = &output
            && let Some(code) = output.status.code()
            && code != 0
        {
            return IoError::new(
                read_error.kind(),
                SshProtocolReadExit {
                    source: read_error,
                    code,
                },
            );
        }
        return read_error;
    }
    if is_missing_shallow_capability(&read_error) || is_shallow_advertisement_changed(&read_error) {
        // Keep the typed negotiation cause for the CLI's protocol mapping.
        return read_error;
    }
    match output {
        None => IoError::other(format!("{context}: {read_error}")),
        Some(Ok(output)) => IoError::other(format!(
            "{context}: {read_error}; {}",
            describe_process_output(&output)
        )),
        Some(Err(error)) => IoError::other(format!(
            "{context}: {read_error}; unable to collect process output: {error}"
        )),
    }
}

/// Bound the entire direct-child cleanup, including a short header-EOF window
/// for SSH's own exit status. Other read failures request termination immediately.
async fn finish_ssh_read_error(
    child: SshProcess,
    read_error: IoError,
    context: &'static str,
) -> IoError {
    finish_ssh_read_error_with_auth_classification(child, read_error, context, false).await
}

async fn finish_ssh_discovery_read_error(
    child: SshProcess,
    read_error: IoError,
    context: &'static str,
) -> IoError {
    finish_ssh_read_error_with_auth_classification(child, read_error, context, true).await
}

async fn finish_ssh_read_error_with_auth_classification(
    mut child: SshProcess,
    read_error: IoError,
    context: &'static str,
    classify_public_key_authentication: bool,
) -> IoError {
    let deadline = tokio::time::Instant::now() + SSH_READ_ERROR_REAP_TIMEOUT;
    let header_eof = read_error
        .get_ref()
        .and_then(|error| error.downcast_ref::<PktLineError>())
        == Some(&PktLineError::TruncatedHeader);
    let mut cleanup_error = None;
    let exited = if header_eof {
        let status_deadline =
            (tokio::time::Instant::now() + SSH_HEADER_EOF_STATUS_TIMEOUT).min(deadline);
        match tokio::time::timeout_at(status_deadline, child.wait()).await {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => {
                cleanup_error = Some(IoError::other(format!(
                    "unable to read SSH exit status: {error}"
                )));
                false
            }
            Err(_) => false,
        }
    } else {
        false
    };
    if !exited && let Err(error) = child.start_kill() {
        let detail = format!("unable to stop SSH child: {error}");
        cleanup_error = Some(match cleanup_error {
            Some(previous) => IoError::other(format!("{previous}; {detail}")),
            None => IoError::other(detail),
        });
    }
    if is_pkt_line_io_error(&read_error) {
        // Discard stdout; retain only bounded stderr for metadata and local
        // host-trust classification, subject to the same cleanup deadline.
        drop(child.stdout.take());
    }
    let output = match tokio::time::timeout_at(deadline, child.collect_output(deadline, 0)).await {
        Ok(output) => output,
        Err(_) => Err(IoError::new(
            ErrorKind::TimedOut,
            "SSH child cleanup exceeded the two-second limit",
        )),
    };
    // The primary protocol error survives even a cleanup failure. The child is
    // configured with kill_on_drop as a fallback; no remote output is rendered.
    finish_ssh_read_result_with_auth_classification(
        read_error,
        context,
        output,
        cleanup_error,
        classify_public_key_authentication,
    )
}

#[cfg(test)]
fn finish_ssh_read_result(
    read_error: IoError,
    context: &'static str,
    output: Result<SshProcessOutput, IoError>,
    cleanup_error: Option<IoError>,
) -> IoError {
    finish_ssh_read_result_with_auth_classification(
        read_error,
        context,
        output,
        cleanup_error,
        false,
    )
}

#[cfg(test)]
fn finish_ssh_discovery_read_result(
    read_error: IoError,
    context: &'static str,
    output: Result<SshProcessOutput, IoError>,
    cleanup_error: Option<IoError>,
) -> IoError {
    finish_ssh_read_result_with_auth_classification(
        read_error,
        context,
        output,
        cleanup_error,
        true,
    )
}

fn finish_ssh_read_result_with_auth_classification(
    read_error: IoError,
    context: &'static str,
    output: Result<SshProcessOutput, IoError>,
    cleanup_error: Option<IoError>,
    classify_public_key_authentication: bool,
) -> IoError {
    let error = if classify_public_key_authentication {
        wrap_ssh_discovery_read_error(read_error, context, Some(output))
    } else {
        wrap_ssh_read_error(read_error, context, Some(output))
    };
    if let Some(cleanup_error) = cleanup_error
        && !is_pkt_line_io_error(&error)
        && !is_missing_shallow_capability(&error)
        && !is_shallow_advertisement_changed(&error)
        && !error
            .get_ref()
            .is_some_and(|inner| inner.is::<SshHostKeyUnconfirmed>())
        && !is_ssh_public_key_authentication_failed(&error)
        && !is_ssh_connection_failed(&error)
    {
        // Preserve typed protocol, shallow-negotiation, and host-trust errors.
        // An ordinary failure includes collected status and the cleanup warning.
        return IoError::other(format!("{error}; SSH cleanup warning: {cleanup_error}"));
    }
    error
}

fn trace_ssh_output_metadata(status: &std::process::ExitStatus, stderr: Option<&SshCapturedBytes>) {
    let status_text = status.code().map_or_else(
        || "terminated by signal".to_string(),
        |code| code.to_string(),
    );
    let Some(stderr) = stderr else {
        tracing::debug!(ssh_exit_status = %status_text, stderr_available = false, "SSH process diagnostics unavailable");
        return;
    };
    tracing::debug!(ssh_exit_status = %status_text, stderr_bytes = stderr.total, stderr_retained_bytes = stderr.bytes.len(), stderr_sha256 = %hex::encode(stderr.digest), "SSH process diagnostics");
}

fn describe_process_output(output: &SshProcessOutput) -> String {
    describe_status_with_stderr(&output.status, output.stderr.as_ref())
}

fn describe_status_with_stderr(
    status: &std::process::ExitStatus,
    stderr: Option<&SshCapturedBytes>,
) -> String {
    let status_text = status.code().map_or_else(
        || "terminated by signal".to_string(),
        |code| code.to_string(),
    );
    trace_ssh_output_metadata(status, stderr);
    if status.code() == Some(255) {
        format!(
            "exit status {status_text}; SSH diagnostics withheld; check connectivity and repository access, and load or unlock the key in ssh-agent before retrying"
        )
    } else {
        format!("exit status {status_text}; SSH diagnostics withheld")
    }
}

fn normalize_host_key_checking_mode(mode: &str) -> Option<&'static str> {
    ["ask", "yes", "accept-new", "no"]
        .into_iter()
        .find(|known| mode.eq_ignore_ascii_case(known))
}

fn shell_single_quote(value: &str) -> String {
    let escaped = value.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

/// Format the remote command passed to `ssh` for `git-upload-pack` or
/// `git-receive-pack`.
///
/// The static built-in defaults (`git-upload-pack` / `git-receive-pack`) stay
/// unquoted for compatibility with restricted Git SSH shells (`git-shell`,
/// GitHub, GitLab), while any custom override is strictly tokenized (rejecting
/// shell metacharacters, command substitution, and control characters) and
/// every token is individually single-quoted before joining.
fn format_ssh_remote_command(
    service: ServiceType,
    custom_cmd: Option<&str>,
    repo_path: &str,
) -> Result<String, IoError> {
    let Some(raw) = custom_cmd else {
        let default_service = match service {
            ServiceType::UploadPack => "git-upload-pack",
            ServiceType::ReceivePack => "git-receive-pack",
        };
        return Ok(format!(
            "{default_service} {}",
            shell_single_quote(repo_path)
        ));
    };
    let parsed = super::local_client::parse_upload_pack_command(raw)?;
    let mut parts = Vec::with_capacity(parsed.envs.len() + parsed.args.len() + 2);
    for (key, val) in &parsed.envs {
        parts.push(format!("{key}={}", shell_single_quote(val)));
    }
    parts.push(shell_single_quote(&parsed.program));
    for arg in &parsed.args {
        parts.push(shell_single_quote(arg));
    }
    parts.push(shell_single_quote(repo_path));
    Ok(parts.join(" "))
}

/// Ordinary SSH transports do not carry a Mega2 traces locator.
pub(crate) fn ordinary_code_transport_allows(url: &str) -> Result<(), String> {
    super::mega2_traces::reject_traces_locator_on_code_transport(url)
}

/// Check if a remote spec looks like an SSH URL.
pub fn is_ssh_spec(spec: &str) -> bool {
    if spec.starts_with("ssh://") {
        return true;
    }

    // SCP-style: [user@]host:path
    if spec.contains("://")
        || spec.starts_with('/')
        || spec.starts_with("./")
        || spec.starts_with("../")
    {
        return false;
    }

    let Some((user_host, path)) = spec.split_once(':') else {
        return false;
    };
    if user_host.is_empty() || path.is_empty() {
        return false;
    }

    // Avoid mistaking Windows local paths (e.g. C:\repo) for SSH remotes.
    if user_host.len() == 1
        && user_host
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        return false;
    }

    if user_host.contains('/') || user_host.contains('\\') {
        return false;
    }

    true
}

#[cfg(test)]
pub(crate) mod tests {
    #[tokio::test]
    async fn pkt_line_header_ssh_client_header_marker() {
        use crate::internal::protocol::git_client::tests::assert_typed_frame_error;
        for (wire, expected) in [
            (b"+004".as_slice(), PktLineError::InvalidHexHeader),
            (b"SECR", PktLineError::InvalidHexHeader),
            (b"\xff000", PktLineError::InvalidHeaderEncoding),
        ] {
            assert_typed_frame_error(read_frame_fixture(wire).await.unwrap_err(), expected);
        }
    }

    #[cfg(unix)]
    use std::sync::{Arc, Mutex};

    use super::*;

    const PKT11_SENTINEL: &str = "PKT11_REMOTE_SECRET_8dcbf3\x1b[31m\rspoof";
    #[cfg(unix)]
    const PKT11_FIXTURE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    #[cfg(unix)]
    const PKT11_FIXTURE_OUTER_TIMEOUT: Duration = Duration::from_secs(45);

    #[derive(Clone, Default)]
    struct Pkt11Trace(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Pkt11Trace {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Pkt11Trace {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
    impl Pkt11Trace {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
        fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(self.clone())
                .finish()
        }
    }

    #[test]
    fn pkt_line_client_describe_status_no_stderr() {
        let mut output = pkt12_output_with_code(23);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            PKT11_SENTINEL.as_bytes(),
            SSH_STDERR_LIMIT,
        ));
        assert_eq!(
            describe_status_with_stderr(&output.status, output.stderr.as_ref()),
            "exit status 23; SSH diagnostics withheld"
        );
        assert!(!format!("{output:?}").contains("PKT11_REMOTE_SECRET"));
        let mut native = pkt12_output_with_code(255);
        assert_eq!(
            describe_process_output(&native),
            "exit status 255; SSH diagnostics withheld; check connectivity and repository access, and load or unlock the key in ssh-agent before retrying"
        );
        native.stderr = None;
        let trace = Pkt11Trace::default();
        tracing::subscriber::with_default(trace.subscriber(), || {
            assert_eq!(
                describe_process_output(&native),
                "exit status 255; SSH diagnostics withheld; check connectivity and repository access, and load or unlock the key in ssh-agent before retrying"
            );
        });
        let logs = trace.text();
        assert!(logs.contains("stderr_available=false"));
        assert!(!logs.contains("stderr_sha256") && !logs.contains("stderr_bytes"));
    }

    #[test]
    fn pkt_line_client_describe_process_output_no_stderr() {
        let mut output = pkt12_output_with_code(23);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            PKT11_SENTINEL.as_bytes(),
            SSH_STDERR_LIMIT,
        ));
        output.stdout =
            SshCapturedBytes::from_fixture(PKT11_SENTINEL.as_bytes(), SSH_PROTOCOL_OUTPUT_LIMIT);
        assert_eq!(
            describe_process_output(&output),
            "exit status 23; SSH diagnostics withheld"
        );
        assert!(!format!("{output:?}").contains("PKT11_REMOTE_SECRET"));
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn pkt_line_client_debug_trace_records_status_length_digest() {
        let trace = Pkt11Trace::default();
        let mut output = pkt12_output_with_code(23);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            PKT11_SENTINEL.as_bytes(),
            SSH_STDERR_LIMIT,
        ));
        tracing::subscriber::with_default(trace.subscriber(), || describe_process_output(&output));
        let text = trace.text();
        assert!(text.contains("ssh_exit_status=23"), "{text}");
        assert!(
            text.contains(&format!("stderr_bytes={}", PKT11_SENTINEL.len())),
            "{text}"
        );
        assert!(
            text.contains(&format!("stderr_retained_bytes={}", PKT11_SENTINEL.len())),
            "{text}"
        );
        assert!(
            text.contains(&hex::encode(sha2::Sha256::digest(
                PKT11_SENTINEL.as_bytes()
            ))),
            "{text}"
        );
        assert!(!text.contains("PKT11_REMOTE_SECRET"));
        assert!(!text.contains('\x1b'));
        assert!(!text.contains("spoof"));
    }

    #[cfg(unix)]
    struct Pkt11Fixture {
        _root: tempfile::TempDir,
        script: std::path::PathBuf,
        arguments: std::path::PathBuf,
        pid: std::path::PathBuf,
    }
    #[cfg(unix)]
    impl Pkt11Fixture {
        fn new(
            advertisement: &[u8],
            complete: bool,
            stderr: &[u8],
            stdout: &[u8],
            code: i32,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let script = root.path().join("ssh");
            let arguments = root.path().join("arguments");
            let pid = root.path().join("pid");
            let ad = root.path().join("advertisement");
            let err = root.path().join("stderr");
            let out = root.path().join("stdout");
            std::fs::write(&ad, advertisement).unwrap();
            std::fs::write(&err, stderr).unwrap();
            std::fs::write(&out, stdout).unwrap();
            let q = |p: &std::path::Path| shell_single_quote(p.to_str().unwrap());
            let completion = if complete {
                format!("cat >/dev/null\ncat {}\nexit {code}", q(&out))
            } else {
                format!("exit {code}")
            };
            let text = format!(
                "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    exit 255\n  fi\ndone\nprintf '%s\\n' \"$@\" > {}\nprintf '%s\\n' \"$$\" > {}\ncat {} >&2\ncat {}\n{completion}\n",
                q(&arguments),
                q(&pid),
                q(&err),
                q(&ad)
            );
            std::fs::write(&script, text).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                _root: root,
                script,
                arguments,
                pid,
            }
        }
        fn assert_reaped(&self) {
            let pid = std::fs::read_to_string(&self.pid)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            pkt12_assert_reaped(pid);
        }
    }

    #[cfg(unix)]
    async fn pkt11_run_client(phase: &str, fixture: &Pkt11Fixture) -> (String, String) {
        use crate::utils::test::ScopedEnvVar;
        let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo")
            .unwrap()
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        let trace = Pkt11Trace::default();
        let error = tokio::time::timeout(
            PKT11_FIXTURE_OUTER_TIMEOUT,
            async {
                match phase {
                    "discovery" => client
                        .discovery_reference(ServiceType::UploadPack)
                        .await
                        .unwrap_err()
                        .to_string(),
                    "fetch" => match client
                        .fetch_objects(
                            &[],
                            &["1111111111111111111111111111111111111111".to_string()],
                            &[],
                            None,
                        )
                        .await
                    {
                        Err(error) => error.to_string(),
                        Ok(mut stream) => {
                            let mut errors = Vec::new();
                            while let Some(item) = stream.next().await {
                                if let Err(error) = item {
                                    errors.push(error.to_string());
                                }
                            }
                            assert_eq!(errors.len(), 1, "fetch status must fail exactly once");
                            errors.remove(0)
                        }
                    },
                    "push" => client
                        .send_pack(Bytes::from_static(b"0000"))
                        .await
                        .unwrap_err()
                        .to_string(),
                    _ => unreachable!(),
                }
            }
            .with_subscriber(trace.subscriber()),
        )
        .await
        .expect("SSH fixture must terminate within its local budget");
        fixture.assert_reaped();
        assert!(!error.contains("PKT11_REMOTE_SECRET"), "{phase}: {error}");
        assert!(!error.contains('\x1b'), "{phase}: {error}");
        let logs = trace.text();
        assert!(!logs.contains("PKT11_REMOTE_SECRET"), "{phase}: {logs}");
        assert!(!logs.contains('\x1b'), "{phase}: {logs}");
        (error, logs)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn pkt_line_client_nonzero_exit_discovery_zero_stderr() {
        // Exit after the advertisement without waiting for a request: this is
        // the native nonzero discovery branch, rather than a malformed reader.
        let fixture = Pkt11Fixture::new(b"0000", false, PKT11_SENTINEL.as_bytes(), b"", 23);
        let (error, _) = pkt11_run_client("discovery", &fixture).await;
        assert!(
            error
                .contains("SSH discovery command failed: exit status 23; SSH diagnostics withheld"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn pkt_line_client_status_task_zero_stderr() {
        let fixture = Pkt11Fixture::new(
            b"0000",
            true,
            PKT11_SENTINEL.as_bytes(),
            b"PACK-fixture",
            23,
        );
        let (error, _) = pkt11_run_client("fetch", &fixture).await;
        assert!(
            error.contains("SSH upload-pack failed: exit status 23; SSH diagnostics withheld"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn pkt_line_client_send_pack_zero_stderr() {
        let fixture = Pkt11Fixture::new(
            b"0000",
            true,
            PKT11_SENTINEL.as_bytes(),
            PKT11_SENTINEL.as_bytes(),
            23,
        );
        let (error, _) = pkt11_run_client("push", &fixture).await;
        assert!(
            error.contains("SSH receive-pack failed: exit status 23; SSH diagnostics withheld"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn pkt_line_client_malicious_stderr_sentinel() {
        for phase in ["discovery", "fetch", "push"] {
            let fixture = Pkt11Fixture::new(b"0001", false, PKT11_SENTINEL.as_bytes(), b"", 23);
            let (error, _) = pkt11_run_client(phase, &fixture).await;
            assert!(
                error.contains(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX),
                "{phase}: {error}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_batch_mode_enforced() {
        for service in [ServiceType::UploadPack, ServiceType::ReceivePack] {
            for mode in ["ask", "yes", "accept-new", "no"] {
                use crate::utils::test::ScopedEnvVar;
                let fixture = Pkt11Fixture::new(b"", false, b"", b"", 23);
                let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
                let client = SshClient::from_ssh_spec("git@fixture.invalid:repo")
                    .unwrap()
                    .with_strict_host_key_checking(mode.to_string())
                    .unwrap();
                let child = client.spawn_service(service).await.unwrap();
                let output = child
                    .collect_output(tokio::time::Instant::now() + Duration::from_secs(5), 0)
                    .await
                    .unwrap();
                assert_eq!(output.status.code(), Some(23));
                let args = std::fs::read_to_string(&fixture.arguments).unwrap();
                let args = args.lines().collect::<Vec<_>>();
                assert_eq!(&args[..2], &["-o", "BatchMode=yes"]);
                assert_eq!(
                    args.iter().filter(|a| a.starts_with("BatchMode=")).count(),
                    1
                );
                assert!(
                    !args.iter().any(|a| a.starts_with("IdentitiesOnly=")),
                    "system fallback must keep the user's ordinary SSH identity selection"
                );
                assert_eq!(
                    args.iter().any(|a| a.starts_with("StrictHostKeyChecking=")),
                    mode != "ask"
                );
                if mode != "ask" {
                    assert!(args.contains(&format!("StrictHostKeyChecking={mode}").as_str()));
                }
                fixture.assert_reaped();
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_host_key_fail_closed_guidance() {
        use clap::Parser;

        use crate::{
            command::clone,
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };
        for (wire, kind, message, guidance, signal) in [
            (
                "Host key verification failed",
                SshHostKeyUnconfirmed::Untrusted,
                "SSH host key could not be verified",
                SSH_HOST_KEY_GUIDANCE,
                SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
            ),
            (
                "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed",
                SshHostKeyUnconfirmed::Changed,
                "SSH host identity has changed",
                SSH_HOST_KEY_CHANGED_GUIDANCE,
                SSH_HOST_KEY_CHANGED_SIGNAL,
            ),
        ] {
            let mut output = pkt12_output_with_code(255);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                format!("{wire} {PKT11_SENTINEL}").as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            assert_eq!(
                ssh_host_key_unconfirmed(&output.status, output.stderr.as_ref()),
                Some(kind)
            );
            assert_eq!(kind.to_string(), format!("{message}; {guidance}"));
            assert_eq!(
                describe_process_output(&output),
                "exit status 255; SSH diagnostics withheld; check connectivity and repository access, and load or unlock the key in ssh-agent before retrying"
            );
            let error = finish_ssh_discovery_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<SshHostKeyUnconfirmed>()),
                Some(&kind)
            );
            let GitError::NetworkError(detail) = ssh_discovery_read_error(error) else {
                panic!("expected network carrier")
            };
            assert_eq!(detail, format!("{signal}{message}; {guidance}"));
            assert!(!detail.contains("PKT11_REMOTE_SECRET") && !detail.contains("cleanup warning"));
        }
        for pattern in [
            "Host key verification failed",
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
        ] {
            let malicious = format!("{pattern}; {PKT11_SENTINEL}");
            let mut output = pkt12_output_with_code(255);
            output.stdout_observed = true;
            output.stderr = Some(SshCapturedBytes::from_fixture(
                malicious.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error =
                wrap_ssh_read_error(pkt12_typed_error(), "SSH read failed", Some(Ok(output)));
            assert!(is_pkt_line_io_error(&error));
            assert!(
                error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<SshProtocolReadExit>())
            );
            assert!(!error.to_string().contains("known_hosts"));

            for stdout_before_eof in [b"0".as_slice(), b"0004"] {
                let fixture =
                    Pkt11Fixture::new(stdout_before_eof, false, malicious.as_bytes(), b"", 255);
                let (error, _) = pkt11_run_client("discovery", &fixture).await;
                assert!(
                    error.contains(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX),
                    "{error}"
                );
                assert!(!error.contains("known_hosts"));
                assert!(!error.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!error.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
            }
            for phase in ["discovery", "fetch", "push"] {
                let fixture = Pkt11Fixture::new(
                    b"0000",
                    phase != "discovery",
                    malicious.as_bytes(),
                    b"PACK-fixture",
                    255,
                );
                let (error, _) = pkt11_run_client(phase, &fixture).await;
                assert!(
                    error.contains("SSH diagnostics withheld"),
                    "{phase}: {error}"
                );
                assert!(!error.contains("known_hosts"));
                assert!(!error.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!error.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
            }
        }
        let stderr = format!("Host key verification failed. {PKT11_SENTINEL}");
        for code in [23, 255] {
            let mut output = pkt12_output_with_code(code);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            assert_eq!(
                ssh_host_key_unconfirmed(&output.status, output.stderr.as_ref()).is_some(),
                code == 255
            );
            let carrier = ssh_discovery_read_error(wrap_ssh_read_error(
                pkt12_typed_error(),
                "SSH read failed",
                Some(Ok(output)),
            ));
            let GitError::NetworkError(detail) = carrier else {
                panic!("expected network carrier")
            };
            assert_eq!(
                detail.starts_with(SSH_HOST_KEY_UNCONFIRMED_SIGNAL),
                code == 255
            );
            assert!(!detail.contains("PKT11_REMOTE_SECRET"));
        }
        for code in [23, 255] {
            let mut output = pkt12_output_with_code(code);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error = finish_ssh_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(
                error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<SshHostKeyUnconfirmed>()),
                code == 255
            );
            let GitError::NetworkError(detail) = ssh_discovery_read_error(error) else {
                panic!("expected network carrier")
            };
            assert_eq!(
                detail.starts_with(SSH_HOST_KEY_UNCONFIRMED_SIGNAL),
                code == 255
            );
            assert!(!detail.contains("PKT11_REMOTE_SECRET"));
            assert!(!detail.contains("fixture cleanup warning"));
        }
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        // Keep the current-thread runtime and call transport setup directly
        // after DB writes: a blocking nested-runtime lookup strands pool returns.
        {
            use crate::{command::fetch::RemoteClient, internal::config::ConfigKv};

            // Exercise required vault-entry and unseal reads on that same runtime.
            // Invalid ciphertext reaches decode only after the unseal lookup.
            tokio::time::timeout(Duration::from_secs(5), async {
                let key = "vault.ssh.pkt11-vault.privkey";
                ConfigKv::set(key, "not-hex", false).await.unwrap();
                let error = RemoteClient::from_spec_with_remote_and_confirmation(
                    "git@fixture.invalid:repo",
                    Some("pkt11-vault"),
                    None,
                )
                .await
                .err()
                .expect("unencrypted vault entry must be rejected");
                assert_eq!(
                    error.to_string(),
                    format!("vault SSH private key '{key}' must be encrypted")
                );
                ConfigKv::set("vault.unsealkey", &"11".repeat(32), false)
                    .await
                    .unwrap();
                ConfigKv::set(key, "not-hex", true).await.unwrap();
                let error = RemoteClient::from_spec_with_remote_and_confirmation(
                    "git@fixture.invalid:repo",
                    Some("pkt11-vault"),
                    None,
                )
                .await
                .err()
                .expect("invalid ciphertext must be rejected");
                let error = error.to_string();
                assert!(
                    error.starts_with(&format!("failed to decode vault SSH private key '{key}':")),
                    "{error}"
                );
            })
            .await
            .expect("vault configuration must not block the runtime worker");
        }
        for (wire, message, guidance) in [
            (
                stderr,
                "SSH host key could not be verified",
                SSH_HOST_KEY_GUIDANCE,
            ),
            (
                format!(
                    "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed {PKT11_SENTINEL}"
                ),
                "SSH host identity has changed",
                SSH_HOST_KEY_CHANGED_GUIDANCE,
            ),
        ] {
            let fixture = Pkt11Fixture::new(b"", false, wire.as_bytes(), b"", 255);
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            let target = repo.path().join("clone-target");
            let args = clone::CloneArgs::try_parse_from([
                "clone",
                "git@fixture.invalid:repo",
                target.to_str().unwrap(),
            ])
            .unwrap();
            let error = tokio::time::timeout(
                Duration::from_secs(15),
                clone::execute_safe(args, &OutputConfig::default()),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(error.message(), message);
            assert_eq!(error.hints().len(), 1);
            assert_eq!(error.hints()[0].as_str(), guidance);
            for output in [
                error.render(),
                error.render_report(),
                error.render_json().to_string(),
            ] {
                assert!(!output.contains("PKT11_REMOTE_SECRET"));
                assert!(!output.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!output.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
                assert!(!output.contains("ssh-keyscan"));
            }
            fixture.assert_reaped();
            let args = std::fs::read_to_string(&fixture.arguments).unwrap();
            assert_eq!(args.lines().last(), Some("git-upload-pack 'repo'"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_stderr_flood_capped() {
        use clap::Parser;

        use crate::{
            command::{clone, push},
            internal::{branch::Branch, config::ConfigKv},
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };
        let flood = PKT11_SENTINEL.as_bytes().repeat(40_000);
        assert!(flood.len() > 1024 * 1024);
        let expected_digest = hex::encode(sha2::Sha256::digest(&flood));
        for phase in ["discovery", "fetch", "push"] {
            for malformed in [true, false] {
                let ad = if malformed { b"0001" } else { b"0000" };
                let complete = !malformed && phase != "discovery";
                let fixture = Pkt11Fixture::new(ad, complete, &flood, b"PACK-fixture", 23);
                let (error, logs) = pkt11_run_client(phase, &fixture).await;
                assert!(
                    if malformed {
                        error.contains(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX)
                    } else {
                        error.contains("SSH diagnostics withheld")
                    },
                    "{phase}: {error}"
                );
                assert!(
                    logs.contains(&format!("stderr_bytes={}", flood.len())),
                    "{phase}: {logs}"
                );
                assert!(
                    logs.contains(&format!("stderr_retained_bytes={SSH_STDERR_LIMIT}")),
                    "{phase}: {logs}"
                );
                assert!(logs.contains(&expected_digest), "{phase}: {logs}");
            }
        }
        // Check bounded retention and full-stream digest independently of stderr
        // lifecycle, including zero-retention discarded stdout.
        for limit in [0, SSH_STDERR_LIMIT, SSH_PROTOCOL_OUTPUT_LIMIT] {
            let input = vec![b'x'; limit + 17];
            let (mut writer, reader) = tokio::io::duplex(1024);
            let task = SshCaptureTask::start(reader, limit);
            let expected = input.clone();
            let write = tokio::spawn(async move {
                writer.write_all(&input).await.unwrap();
                writer.shutdown().await.unwrap();
            });
            let captured = task
                .finish(tokio::time::Instant::now() + Duration::from_secs(5))
                .await
                .unwrap();
            write.await.unwrap();
            assert_eq!(captured.bytes.len(), limit);
            assert_eq!(captured.total, expected.len() as u64);
            assert_eq!(
                captured.digest,
                <[u8; 32]>::from(sha2::Sha256::digest(&expected))
            );
        }
        let (mut writer, reader) = tokio::io::duplex(8);
        let task = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
        let abort = task.task.abort_handle();
        let error = task
            .finish(tokio::time::Instant::now() + Duration::from_millis(10))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            writer.write_all(b"x").await.is_err(),
            "timed-out collector must close its pipe"
        );
        // Model a descendant-held stderr descriptor with a test-owned open
        // pipe. The native child really exits; keeping the writer in this test
        // avoids spawning an orphan solely to delay EOF.
        for code in [0, 23] {
            let child = tokio::process::Command::new("sh")
                .args(["-c", &format!("printf '0000'; exit {code}")])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            let mut process = SshProcess::new(child).unwrap();
            tokio::time::timeout(Duration::from_secs(5), process.child.wait())
                .await
                .unwrap()
                .unwrap();
            let (writer, reader) = tokio::io::duplex(8);
            process.stderr_capture = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
            let output = process
                .collect_output(
                    tokio::time::Instant::now() + Duration::from_millis(50),
                    SSH_PROTOCOL_OUTPUT_LIMIT,
                )
                .await
                .unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert_eq!(output.stdout.bytes, b"0000");
            assert!(output.stderr.is_none());
            assert_eq!(
                describe_process_output(&output),
                format!("exit status {code}; SSH diagnostics withheld")
            );
            parse_discovered_references(Bytes::from(output.stdout.bytes), ServiceType::UploadPack)
                .unwrap();
            drop(writer);
            pkt12_assert_reaped(pid);
        }
        let (writer, reader) = tokio::io::duplex(8);
        let capture = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
        let abort = capture.task.abort_handle();
        assert!(
            finish_stderr_capture(
                capture,
                tokio::time::Instant::now() + Duration::from_millis(10)
            )
            .await
            .is_none()
        );
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let oversized = vec![b'x'; SSH_PROTOCOL_OUTPUT_LIMIT + 1];
        let fixture = Pkt11Fixture::new(b"0000", true, b"", &oversized, 0);
        let (error, _) = pkt11_run_client("push", &fixture).await;
        assert!(error.contains("response exceeded the 16 MiB limit"));
        let mut ad = Vec::new();
        while ad.len() <= SSH_PROTOCOL_OUTPUT_LIMIT {
            ad.extend_from_slice(b"ffff");
            ad.extend(std::iter::repeat_n(b'x', 65531));
        }
        let fixture = Pkt11Fixture::new(&ad, false, b"", b"", 0);
        let (error, _) = pkt11_run_client("discovery", &fixture).await;
        assert!(error.contains("SSH advertisement exceeded the 16 MiB limit; use the repository's HTTPS URL if available, or ask its maintainer to reduce refs"));

        // Exercise the real command mappings with the actual over-limit bytes.
        // The delete-only push avoids object/cloud access and must preserve the
        // local tracking ref when the remote response cannot be accepted.
        let _storage = ScopedEnvVar::set("LIBRA_STORAGE_TYPE", "local");
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let target = repo.path().join("oversized-clone");
        let clone_error = {
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            tokio::time::timeout(
                Duration::from_secs(15),
                clone::execute_safe(
                    clone::CloneArgs::try_parse_from([
                        "clone",
                        "git@fixture.invalid:repo",
                        target.to_str().unwrap(),
                    ])
                    .unwrap(),
                    &OutputConfig::default(),
                ),
            )
            .await
            .unwrap()
            .unwrap_err()
        };
        fixture.assert_reaped();
        assert!(
            clone_error
                .message()
                .contains("SSH advertisement exceeded the 16 MiB limit; use the repository's HTTPS URL if available, or ask its maintainer to reduce refs")
        );
        let oid = "1111111111111111111111111111111111111111";
        let tracking = "refs/remotes/origin/main";
        ConfigKv::set("remote.origin.url", "git@fixture.invalid:repo", false)
            .await
            .unwrap();
        Branch::update_branch(tracking, oid, Some("origin"))
            .await
            .unwrap();
        let reference = format!("{oid} refs/heads/main\0report-status delete-refs\n");
        let advertisement = format!("{:04x}{reference}0000", reference.len() + 4);
        let fixture = Pkt11Fixture::new(advertisement.as_bytes(), true, b"", &oversized, 0);
        let push_error = {
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            tokio::time::timeout(
                Duration::from_secs(15),
                push::execute_safe(
                    push::PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"]).unwrap(),
                    &OutputConfig::default(),
                ),
            )
            .await
            .unwrap()
            .unwrap_err()
        };
        fixture.assert_reaped();
        assert!(
            push_error
                .message()
                .contains("response exceeded the 16 MiB limit"),
            "{push_error:?}"
        );
        assert_eq!(
            Branch::find_branch_result(tracking, Some("origin"))
                .await
                .unwrap()
                .unwrap()
                .commit
                .to_string(),
            oid
        );
        for (error, hint) in [
            (
                clone_error,
                "check the remote host, DNS, VPN/proxy, and network connectivity",
            ),
            (push_error, "check network connectivity and retry"),
        ] {
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(
                error.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                [hint]
            );
            for rendered in [error.render(), error.render_report(), error.render_json()] {
                assert!(!rendered.contains(PKT11_SENTINEL));
                assert!(!rendered.contains("xxxxxxxxxxxxxxxx"));
            }
            let report: serde_json::Value = serde_json::from_str(&error.render_json()).unwrap();
            assert_eq!(report["error_code"], "LBR-NET-001");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn pkt_line_client_interactive_stderr_captured_sanitized() {
        use std::{io::IsTerminal, os::fd::FromRawFd};
        const CHILD: &str = "LIBRA_PKT11_PTY_CHILD";
        if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new("1")) {
            assert!(
                std::io::stdin().is_terminal(),
                "child must have actual terminal stdin"
            );
            let fixture = Pkt11Fixture::new(b"", false, PKT11_SENTINEL.as_bytes(), b"", 23);
            let _ = pkt11_run_client("discovery", &fixture).await;
            let args = std::fs::read_to_string(&fixture.arguments).unwrap();
            assert!(args.contains("BatchMode=yes"));
            return;
        }
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: both descriptors are writable integers; optional name,
        // termios and window-size pointers are null as allowed by openpty.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: successful openpty transferred two distinct owned descriptors.
        let master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "internal::protocol::ssh_client::tests::pkt_line_client_interactive_stderr_captured_sanitized", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").stdin(slave).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(30), child.output())
            .await
            .expect("terminal child test must finish")
            .unwrap();
        drop(master);
        assert!(
            output.status.success(),
            "terminal child test failed with {:?}",
            output.status.code()
        );
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !text.contains("PKT11_REMOTE_SECRET"),
                "remote sentinel reached inherited terminal output"
            );
            assert!(
                !text.contains('\x1b'),
                "remote terminal control sequence escaped capture"
            );
        }
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed;"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_batch_mode_passphrase_error_points_to_agent() {
        use crate::utils::test::ScopedEnvVar;
        let root = tempfile::tempdir().unwrap();
        let key = root.path().join("encrypted_ed25519");
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new("ssh-keygen")
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "pkt11-fixture-passphrase",
                    "-f",
                ])
                .arg(&key)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .expect("the Unix SSH regression requires OpenSSH ssh-keygen");
        assert!(output.status.success());
        // This fixture contains a real encrypted key, no agent, and a simulated
        // SSH exit255 after verifying that an empty passphrase cannot unlock it.
        // It tests our process/guidance contract, not an actual network handshake.
        let fixture = Pkt11Fixture::new(
            b"",
            false,
            format!("Permission denied (publickey). {PKT11_SENTINEL}").as_bytes(),
            b"",
            255,
        );
        let original = std::fs::read_to_string(&fixture.script).unwrap();
        let key_arg = shell_single_quote(key.to_str().unwrap());
        let checks = format!(
            "test -z \"${{SSH_AUTH_SOCK-}}\"\nfound_key=no\nfor arg; do if [ \"$arg\" = {key_arg} ]; then found_key=yes; fi; done\ntest \"$found_key\" = yes\nif ssh-keygen -y -P '' -f {key_arg} >/dev/null 2>&1; then exit 91; fi\n"
        );
        std::fs::write(
            &fixture.script,
            original.replacen("set -eu\n", &format!("set -eu\n{checks}"), 1),
        )
        .unwrap();
        let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
        let _agent = ScopedEnvVar::unset("SSH_AUTH_SOCK");
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo")
            .unwrap()
            .with_key_path(key.to_str().unwrap().to_string());
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            client.discovery_reference(ServiceType::UploadPack),
        )
        .await
        .unwrap()
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            format!("IO Error: {SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE}")
        );
        assert!(!error.contains("PKT11_REMOTE_SECRET"));
        assert!(!error.contains("pkt11-fixture-passphrase"));
        fixture.assert_reaped();
        let args = std::fs::read_to_string(&fixture.arguments).unwrap();
        assert!(args.contains("BatchMode=yes"));
        assert!(!args.contains("IdentitiesOnly=yes"));
        assert!(args.lines().any(|arg| arg == "-i"));

        for (phase, expected) in [
            (
                "fetch",
                "SSH upload-pack failed: exit status 255; SSH diagnostics withheld",
            ),
            (
                "push",
                "SSH receive-pack failed: exit status 255; SSH diagnostics withheld",
            ),
        ] {
            let fixture = Pkt11Fixture::new(
                b"0000",
                true,
                format!("Permission denied (publickey). {PKT11_SENTINEL}").as_bytes(),
                b"PACK-fixture",
                255,
            );
            let (error, _) = pkt11_run_client(phase, &fixture).await;
            assert!(error.contains(expected), "{phase}: {error}");
            assert!(
                !error.contains(SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE),
                "{phase}: later SSH spawns must keep their transfer classification"
            );
        }
    }

    const PKT12_SENTINEL: &str = "PKT12_REMOTE_SECRET_0ec451";

    fn pkt12_output() -> SshProcessOutput {
        pkt12_output_with_code(23)
    }

    fn pkt12_output_with_code(code: i32) -> SshProcessOutput {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        };
        SshProcessOutput {
            stdout_observed: false,
            status,
            stdout: SshCapturedBytes::from_fixture(
                PKT12_SENTINEL.as_bytes(),
                SSH_PROTOCOL_OUTPUT_LIMIT,
            ),
            stderr: Some(SshCapturedBytes::from_fixture(
                PKT12_SENTINEL.as_bytes(),
                SSH_STDERR_LIMIT,
            )),
        }
    }

    fn pkt12_typed_error() -> IoError {
        IoError::new(ErrorKind::InvalidData, PktLineError::TruncatedHeader)
    }

    #[test]
    fn pkt_line_client_publickey_auth_classification() {
        const FIXED_MESSAGE: &str =
            "SSH public-key authentication failed: Permission denied (publickey)";

        for stderr in [
            "Permission denied (publickey).",
            "git@github.com: Permission denied (publickey).",
            "user@host: Permission denied (gssapi-keyex,gssapi-with-mic,publickey). retry",
            "banner text\nPermission denied (keyboard-interactive, publickey)\ntrailer",
            "Permission denied (incomplete\nPermission denied (publickey).",
        ] {
            let mut output = pkt12_output_with_code(255);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                format!("{stderr} {PKT12_SENTINEL}").as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error = finish_ssh_discovery_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(error.to_string(), FIXED_MESSAGE, "{stderr}");
            assert!(!is_pkt_line_io_error(&error), "{stderr}");
            let GitError::IOError(error) = ssh_discovery_read_error(error) else {
                panic!("public-key rejection must retain a typed IO carrier: {stderr}")
            };
            assert_eq!(error.to_string(), FIXED_MESSAGE, "{stderr}");
            assert!(!error.to_string().contains(PKT12_SENTINEL));
            assert!(!error.to_string().contains("cleanup warning"));
        }

        for (stderr, code, stdout_observed, header_eof) in [
            ("Permission denied (publickey).", 23, false, true),
            ("Permission denied (publickey).", 255, true, true),
            ("Permission denied (publickey).", 255, false, false),
            ("Permission denied.", 255, false, true),
            ("Permission denied (publickey-cert).", 255, false, true),
            ("Permission denied (mypublickey).", 255, false, true),
            ("Permission denied (publickey", 255, false, true),
            ("publickey Permission denied", 255, false, true),
            (
                "remote banner says Permission denied (publickey).",
                255,
                false,
                true,
            ),
            (
                "github.com: Permission denied (publickey).",
                255,
                false,
                true,
            ),
        ] {
            let mut output = pkt12_output_with_code(code);
            output.stdout_observed = stdout_observed;
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let read_error = if header_eof {
                pkt12_typed_error()
            } else {
                IoError::new(ErrorKind::InvalidData, PktLineError::TruncatedPayload)
            };
            let error =
                wrap_ssh_discovery_read_error(read_error, "SSH read failed", Some(Ok(output)));
            assert_ne!(error.to_string(), FIXED_MESSAGE, "{stderr}");
        }

        let mut output = pkt12_output_with_code(255);
        output.stderr = None;
        let error =
            wrap_ssh_discovery_read_error(pkt12_typed_error(), "SSH read failed", Some(Ok(output)));
        assert_ne!(error.to_string(), FIXED_MESSAGE);

        let mut output = pkt12_output_with_code(255);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            b"REMOTE HOST IDENTIFICATION HAS CHANGED; Permission denied (publickey).",
            SSH_STDERR_LIMIT,
        ));
        let error =
            wrap_ssh_discovery_read_error(pkt12_typed_error(), "SSH read failed", Some(Ok(output)));
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<SshHostKeyUnconfirmed>()),
            "host-key failures must take precedence over the public-key heuristic"
        );

        let mut output = pkt12_output_with_code(255);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            b"Permission denied (publickey).",
            SSH_STDERR_LIMIT,
        ));
        let error = wrap_ssh_read_error(
            pkt12_typed_error(),
            "SSH advertisement read failed",
            Some(Ok(output)),
        );
        assert!(!is_ssh_public_key_authentication_failed(&error));
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<SshProtocolReadExit>())
        );
        assert!(error.to_string().contains("SSH exited with status 255"));
    }

    #[test]
    fn ssh_connection_failure_classification() {
        for (stderr, expected_kind, expected_io_kind) in [
            (
                "ssh: connect to host github.com port 22: Connection timed out",
                SshConnectionFailureKind::TimedOut,
                ErrorKind::TimedOut,
            ),
            (
                "ssh: connect to host github.com port 22: Operation timed out",
                SshConnectionFailureKind::TimedOut,
                ErrorKind::TimedOut,
            ),
            (
                "kex_exchange_identification: read: Connection timed out",
                SshConnectionFailureKind::TimedOut,
                ErrorKind::TimedOut,
            ),
            (
                "Connection timed out during banner exchange",
                SshConnectionFailureKind::TimedOut,
                ErrorKind::TimedOut,
            ),
            (
                "kex_exchange_identification: Connection closed by remote host",
                SshConnectionFailureKind::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (
                "kex_exchange_identification: read: Connection reset by peer",
                SshConnectionFailureKind::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (
                "ssh: connect to host 198.18.0.11 port 22: Connection reset by peer",
                SshConnectionFailureKind::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (
                "Connection closed by 198.18.0.11 port 22",
                SshConnectionFailureKind::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (
                "Connection reset by 198.18.0.11 port 22",
                SshConnectionFailureKind::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (
                "ssh: connect to host github.com port 22: Connection refused",
                SshConnectionFailureKind::ConnectionRefused,
                ErrorKind::ConnectionRefused,
            ),
            (
                "ssh: Could not resolve hostname github.com: Temporary failure in name resolution",
                SshConnectionFailureKind::HostResolutionFailed,
                ErrorKind::NotConnected,
            ),
            (
                "ssh: connect to host 2001:db8::1 port 22: Network is unreachable",
                SshConnectionFailureKind::NetworkUnreachable,
                ErrorKind::NotConnected,
            ),
            (
                "ssh: connect to host github.com port 22: No route to host",
                SshConnectionFailureKind::NetworkUnreachable,
                ErrorKind::NotConnected,
            ),
            (
                "ssh: connect to host 2001:db8::1 port 22: Network is unreachable\nssh: connect to host 198.18.0.11 port 22: Connection timed out",
                SshConnectionFailureKind::TimedOut,
                ErrorKind::TimedOut,
            ),
        ] {
            let expected = SshConnectionFailed::new(expected_kind);
            let mut output = pkt12_output_with_code(255);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                format!("{stderr}\n{PKT12_SENTINEL}").as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error = finish_ssh_discovery_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(error.kind(), expected_io_kind, "{stderr}");
            assert_eq!(ssh_connection_failed(&error), Some(expected), "{stderr}");
            assert_eq!(error.to_string(), expected.message(), "{stderr}");
            assert!(!is_pkt_line_io_error(&error), "{stderr}");
            let GitError::IOError(error) = ssh_discovery_read_error(error) else {
                panic!("SSH connection failure must retain a typed IO carrier: {stderr}")
            };
            assert_eq!(error.to_string(), expected.message(), "{stderr}");
            assert!(!error.to_string().contains(PKT12_SENTINEL));
            assert!(!error.to_string().contains("cleanup warning"));
        }

        // Upload-pack / receive-pack advertisement reads also classify SSH transport failures.
        let mut output = pkt12_output_with_code(255);
        output.stderr = Some(SshCapturedBytes::from_fixture(
            b"kex_exchange_identification: Connection closed by remote host",
            SSH_STDERR_LIMIT,
        ));
        let transfer_error = wrap_ssh_read_error(
            pkt12_typed_error(),
            "SSH advertisement read failed",
            Some(Ok(output)),
        );
        assert_eq!(
            ssh_connection_failed(&transfer_error),
            Some(SshConnectionFailed::new(
                SshConnectionFailureKind::ConnectionClosed
            ))
        );
        assert!(!is_pkt_line_io_error(&transfer_error));

        // Precedence: host-key and public-key auth rejection take priority over earlier connect warnings.
        let mut host_key_output = pkt12_output_with_code(255);
        host_key_output.stderr = Some(SshCapturedBytes::from_fixture(
            b"ssh: connect to host 2001:db8::1 port 22: Network is unreachable\nHost key verification failed.",
            SSH_STDERR_LIMIT,
        ));
        let error = wrap_ssh_discovery_read_error(
            pkt12_typed_error(),
            "SSH read failed",
            Some(Ok(host_key_output)),
        );
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<SshHostKeyUnconfirmed>())
        );

        let mut auth_output = pkt12_output_with_code(255);
        auth_output.stderr = Some(SshCapturedBytes::from_fixture(
            b"ssh: connect to host 2001:db8::1 port 22: Network is unreachable\ngit@github.com: Permission denied (publickey).",
            SSH_STDERR_LIMIT,
        ));
        let error = wrap_ssh_discovery_read_error(
            pkt12_typed_error(),
            "SSH read failed",
            Some(Ok(auth_output)),
        );
        assert!(is_ssh_public_key_authentication_failed(&error));

        // Strict negative cases: must NOT classify as SshConnectionFailed.
        for (stderr, code, stdout_observed, header_eof) in [
            (
                "ssh: connect to host github.com port 22: Connection timed out",
                23,
                false,
                true,
            ),
            (
                "ssh: connect to host github.com port 22: Connection timed out",
                255,
                true,
                true,
            ),
            (
                "ssh: connect to host github.com port 22: Connection timed out",
                255,
                false,
                false,
            ),
            (
                "kex_exchange_identification: banner line contains invalid characters",
                255,
                false,
                true,
            ),
            ("remote banner says Connection timed out", 255, false, true),
            (
                "SSH fixture failed without authentication diagnostic.",
                255,
                false,
                true,
            ),
        ] {
            let mut output = pkt12_output_with_code(code);
            output.stdout_observed = stdout_observed;
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let read_error = if header_eof {
                pkt12_typed_error()
            } else {
                IoError::new(ErrorKind::InvalidData, PktLineError::TruncatedPayload)
            };
            let error =
                wrap_ssh_discovery_read_error(read_error, "SSH read failed", Some(Ok(output)));
            assert!(!is_ssh_connection_failed(&error), "{stderr}");
        }
    }

    fn pkt12_assert_wrapper(context: &'static str) {
        for output in [
            Ok(pkt12_output_with_code(0)),
            Ok(pkt12_output()),
            Err(IoError::other(format!("collect failed: {PKT12_SENTINEL}"))),
        ] {
            let exit_code = output.as_ref().ok().and_then(|output| output.status.code());
            let error = wrap_ssh_read_error(pkt12_typed_error(), context, Some(output));
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            let original = if exit_code == Some(23) {
                let cause = error
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<SshProtocolReadExit>()
                    .unwrap();
                assert_eq!(cause.code, 23);
                assert!(
                    error
                        .to_string()
                        .starts_with(&PktLineError::TruncatedHeader.to_string())
                );
                assert!(error.to_string().contains("SSH exited with status 23"));
                assert!(error.to_string().contains("ssh-agent authentication"));
                &cause.source
            } else {
                assert_eq!(error.to_string(), PktLineError::TruncatedHeader.to_string());
                &error
            };
            assert_eq!(
                original
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<PktLineError>()),
                Some(&PktLineError::TruncatedHeader)
            );
            assert!(!error.to_string().contains(PKT12_SENTINEL));
        }
    }

    #[test]
    fn pkt_line_client_ssh_wrapper_marker_passthrough_discovery() {
        pkt12_assert_wrapper("SSH read failed");
        for output in [Ok(pkt12_output()), Err(IoError::other(PKT12_SENTINEL))] {
            let error = wrap_ssh_read_error(pkt12_typed_error(), "SSH read failed", Some(output));
            let expected = error.to_string();
            let carrier = GitError::NetworkError(expected.clone());
            assert!(matches!(carrier, GitError::NetworkError(ref detail)
                if detail == &expected));
        }
    }

    #[test]
    fn pkt_line_client_ssh_wrapper_passthrough_fetch_objects() {
        pkt12_assert_wrapper("SSH advertisement read failed");
    }

    #[test]
    fn pkt_line_client_ssh_wrapper_passthrough_send_pack() {
        pkt12_assert_wrapper("SSH advertisement read failed");
    }

    #[test]
    fn missing_shallow_capability_survives_ssh_cleanup_context() {
        let missing_capability = || {
            super::super::generate_upload_pack_content_with_capabilities(
                &[],
                &["1".repeat(40)],
                &[],
                Some(1),
                &[],
            )
            .expect_err("depth requires the remote shallow capability")
        };
        let wrapped = wrap_ssh_read_error(
            missing_capability(),
            "SSH shallow negotiation failed",
            Some(Ok(pkt12_output())),
        );
        assert!(is_missing_shallow_capability(&wrapped));
        assert!(
            wrapped
                .to_string()
                .contains("use a server with shallow support")
        );

        let after_cleanup = finish_ssh_read_result(
            missing_capability(),
            "SSH shallow negotiation failed",
            Ok(pkt12_output()),
            Some(IoError::other("cleanup fixture failed")),
        );
        assert!(is_missing_shallow_capability(&after_cleanup));
        assert_eq!(after_cleanup.to_string(), wrapped.to_string());
    }

    #[test]
    fn changed_shallow_advertisement_survives_ssh_cleanup_context() {
        let changed = || {
            verify_shallow_advertisement_unchanged(&["1".repeat(40)], &["2".repeat(40)])
                .expect_err("second SSH upload-pack advertisement must match discovery")
        };
        let wrapped = wrap_ssh_read_error(
            changed(),
            "SSH shallow advertisement changed",
            Some(Ok(pkt12_output())),
        );
        assert!(is_shallow_advertisement_changed(&wrapped));
        assert!(wrapped.to_string().contains("retry the operation"));

        let after_cleanup = finish_ssh_read_result(
            changed(),
            "SSH shallow advertisement changed",
            Ok(pkt12_output()),
            Some(IoError::other("cleanup fixture failed")),
        );
        assert!(is_shallow_advertisement_changed(&after_cleanup));
        assert_eq!(after_cleanup.to_string(), wrapped.to_string());
    }

    #[tokio::test]
    async fn pkt_line_client_non_marker_wrapped_regression() {
        let ordinary = || IoError::new(ErrorKind::ConnectionReset, "connection reset fixture");
        assert_eq!(
            wrap_ssh_read_error(ordinary(), "SSH read failed", None).to_string(),
            "SSH read failed: connection reset fixture"
        );
        for context in ["SSH read failed", "SSH advertisement read failed"] {
            assert_eq!(
                wrap_ssh_read_error(ordinary(), context, Some(Ok(pkt12_output()))).to_string(),
                format!(
                    "{context}: connection reset fixture; exit status 23; SSH diagnostics withheld"
                )
            );
            assert_eq!(
                wrap_ssh_read_error(
                    ordinary(),
                    context,
                    Some(Err(IoError::other("fixture wait failure")))
                )
                .to_string(),
                format!(
                    "{context}: connection reset fixture; unable to collect process output: fixture wait failure"
                )
            );
            let collected = finish_ssh_read_result(
                ordinary(),
                context,
                Ok(pkt12_output()),
                Some(IoError::other("fixture kill denied")),
            );
            assert_eq!(
                collected.to_string(),
                format!(
                    "{context}: connection reset fixture; exit status 23; SSH diagnostics withheld; SSH cleanup warning: fixture kill denied"
                )
            );
            let failed = finish_ssh_read_result(
                ordinary(),
                context,
                Err(IoError::other("fixture wait failure")),
                Some(IoError::other("fixture kill denied")),
            );
            assert!(failed.to_string().contains("fixture wait failure"));
            assert!(failed.to_string().contains("fixture kill denied"));
        }

        #[cfg(unix)]
        {
            let mut child = pkt12_fault_child(b"0001").await;
            let pid = child.id().unwrap();
            // Reading the fixture's frame confirms its stderr was written and
            // the still-running process is ready before injecting ordinary IO.
            let client = SshClient::from_ssh_spec("git@fixture.invalid:repo").unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                client.read_advertisement(
                    child.child.stdout.as_mut().unwrap(),
                    &mut child.stdout_observed,
                ),
            )
            .await
            .expect("ordinary-error fixture becomes ready")
            .unwrap_err();
            assert!(child.try_wait().unwrap().is_none());
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                finish_ssh_read_error(child, ordinary(), "SSH read failed"),
            )
            .await
            .expect("ordinary read-error cleanup is bounded");
            assert!(
                error
                    .to_string()
                    .starts_with("SSH read failed: connection reset fixture; ")
            );
            assert!(error.to_string().contains("terminated by signal"));
            assert!(!error.to_string().contains(PKT12_SENTINEL));
            assert!(!is_pkt_line_io_error(&error));
            pkt12_assert_reaped(pid);
        }
    }

    #[test]
    fn pkt_line_client_zero_echo_sentinel() {
        for context in ["SSH read failed", "SSH advertisement read failed"] {
            pkt12_assert_wrapper(context);
        }
        // Actual malicious child stderr is additionally exercised by the existing
        // end-to-end named gate below; helper inputs are not that proof.
    }

    #[test]
    fn pkt_line_client_marker_at_string_start() {
        use crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX;
        for context in ["SSH read failed", "SSH advertisement read failed"] {
            let error = wrap_ssh_read_error(pkt12_typed_error(), context, Some(Ok(pkt12_output())));
            assert!(
                error
                    .to_string()
                    .starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX)
            );
            let lookalike = IoError::other(format!(
                "context: {PKT_LINE_PROTOCOL_ERROR_PREFIX}lookalike"
            ));
            let error = wrap_ssh_read_error(lookalike, context, None);
            assert!(error.to_string().starts_with(context));
        }
    }

    struct Pkt12InjectedReader {
        prefix: &'static [u8],
    }

    impl AsyncRead for Pkt12InjectedReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.prefix.is_empty() {
                return std::task::Poll::Ready(Err(pkt12_typed_error()));
            }
            let count = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..count]);
            self.prefix = &self.prefix[count..];
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn pkt_line_client_ssh_inner_wrapper_marker_passthrough() {
        for prefix in [b"".as_slice(), b"0005"] {
            let error =
                read_test_stream(&mut Pkt12InjectedReader { prefix }, Duration::from_secs(1))
                    .await
                    .unwrap_err();
            assert_eq!(error.to_string(), PktLineError::TruncatedHeader.to_string());
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn pkt_line_client_shared_helper_single_source() {
        let source = include_str!("ssh_client.rs");
        let production = source.split("pub(crate) mod tests {").next().unwrap();
        assert_eq!(production.matches("fn wrap_ssh_read_error(").count(), 1);
        assert_eq!(production.matches("fn finish_ssh_read_error(").count(), 1);
        assert_eq!(production.matches("wrap_ssh_read_error(").count(), 4);
        assert_eq!(production.matches("finish_ssh_read_error(").count(), 6);
        assert_eq!(
            production
                .matches("fn wrap_ssh_discovery_read_error(")
                .count(),
            1
        );
        assert_eq!(
            production
                .matches("fn finish_ssh_discovery_read_error(")
                .count(),
            1
        );
    }

    #[cfg(unix)]
    async fn pkt12_fault_child(wire: &[u8]) -> SshProcess {
        // Octal format escapes encode only fixed fixture bytes. No remote text is
        // interpreted as shell syntax, and exec leaves a single direct child PID.
        let encoded = wire
            .iter()
            .map(|b| format!("\\{b:03o}"))
            .collect::<String>();
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "printf '%s' '{PKT12_SENTINEL}' >&2; printf '{encoded}'; exec 1>&-; exec sleep 30"
            ))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        SshProcess::new(child).unwrap()
    }

    #[cfg(unix)]
    fn pkt12_assert_reaped(pid: u32) {
        let mut status = 0;
        // SAFETY: waitpid receives a writable status pointer and the exact PID of
        // this test's child; WNOHANG cannot wait on an unrelated process.
        let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
        assert_eq!(result, -1, "direct SSH child should already be reaped");
        assert_eq!(IoError::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pkt_line_client_ssh_read_error_reaps_child() {
        let mut child = pkt12_fault_child(b"0008abc").await;
        let pid = child.id().unwrap();
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo").unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.read_advertisement(
                child.child.stdout.as_mut().unwrap(),
                &mut child.stdout_observed,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            PktLineError::TruncatedPayload.to_string()
        );
        assert!(child.try_wait().unwrap().is_none());
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            finish_ssh_read_error(child, error, "SSH read failed"),
        )
        .await
        .expect("direct child cleanup bounded");
        assert_eq!(
            error.to_string(),
            PktLineError::TruncatedPayload.to_string()
        );
        assert!(!error.to_string().contains(PKT12_SENTINEL));
        pkt12_assert_reaped(pid);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_ssh_read_error_no_hang() {
        let mut child = pkt12_fault_child(b"0001").await;
        let pid = child.id().unwrap();
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo").unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.read_advertisement(
                child.child.stdout.as_mut().unwrap(),
                &mut child.stdout_observed,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            child.try_wait().unwrap().is_none(),
            "malformed peer still running"
        );
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            finish_ssh_read_error(child, error, "SSH advertisement read failed"),
        )
        .await
        .expect("must not wait for the 30-second sleeper");
        assert!(is_pkt_line_io_error(&error));
        assert!(!error.to_string().contains(PKT12_SENTINEL));
        pkt12_assert_reaped(pid);
    }

    #[cfg(unix)]
    struct Pkt12SshFixture {
        script: std::path::PathBuf,
        transcript: std::path::PathBuf,
        expected_calls: usize,
    }

    #[cfg(unix)]
    impl Pkt12SshFixture {
        fn write(
            root: &std::path::Path,
            command: &str,
            malformed: &[u8],
            native_stderr: Option<&str>,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt;

            use crate::git_protocol::add_pkt_line_string;

            let successful_advertisements = if native_stderr.is_some() {
                0
            } else {
                match command {
                    "ls-remote" => 0,
                    "clone" => 2,
                    _ => 1,
                }
            };
            let mut valid = BytesMut::new();
            let oid = "1111111111111111111111111111111111111111";
            if command == "push" {
                add_pkt_line_string(
                    &mut valid,
                    format!(
                        "{oid} refs/heads/main\0report-status delete-refs object-format=sha1\n"
                    ),
                );
            } else {
                add_pkt_line_string(
                    &mut valid,
                    format!(
                        "{oid} HEAD\0multi_ack_detailed side-band-64k ofs-delta symref=HEAD:refs/heads/main object-format=sha1\n"
                    ),
                );
                add_pkt_line_string(&mut valid, format!("{oid} refs/heads/main\n"));
            }
            valid.extend_from_slice(b"0000");
            let encode = |wire: &[u8]| {
                wire.iter()
                    .map(|b| format!("\\{b:03o}"))
                    .collect::<String>()
            };
            let counter = root.join("ssh-count");
            let transcript = root.join("ssh-calls");
            let script = root.join("fake-ssh");
            std::fs::write(&counter, "0\n").unwrap();
            let counter_arg = shell_single_quote(counter.to_str().unwrap());
            let log_arg = shell_single_quote(transcript.to_str().unwrap());
            let stderr = native_stderr
                .map(|message| format!("{message} {PKT12_SENTINEL}"))
                .unwrap_or_else(|| PKT12_SENTINEL.to_string());
            let termination = if native_stderr.is_some() {
                "exit 255"
            } else {
                "exec sleep 30"
            };
            let script_text = format!(
                "#!/bin/sh\nset -eu\nread -r count < {counter_arg}\ncount=$((count + 1))\nprintf '%s\\n' \"$count\" > {counter_arg}\nremote_command=''\nfor arg; do remote_command=$arg; done\nprintf '%s %s\\n' \"$$\" \"$remote_command\" >> {log_arg}\nif [ \"$count\" -le {successful_advertisements} ]; then\n  printf '{}'\n  exit 0\nfi\nprintf '%s' '{stderr}' >&2\nprintf '{}'\nexec 1>&-\n{termination}\n",
                encode(&valid),
                encode(malformed),
            );
            std::fs::write(&script, script_text).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                script,
                transcript,
                expected_calls: successful_advertisements + 1,
            }
        }

        fn assert_calls_and_last_reaped(&self, command: &str) {
            let log = std::fs::read_to_string(&self.transcript).unwrap();
            let lines = log.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), self.expected_calls, "{command}: {log}");
            let expected_service = if command == "push" {
                "git-receive-pack"
            } else {
                "git-upload-pack"
            };
            for line in &lines {
                let (_, service) = line.split_once(' ').unwrap();
                assert_eq!(service, format!("{expected_service} 'repo'"));
            }
            let (pid, _) = lines.last().unwrap().split_once(' ').unwrap();
            pkt12_assert_reaped(pid.parse().unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_ssh_frame_errors_end_to_end_net_002() {
        use clap::Parser;

        use crate::{
            command::{clone, fetch, ls_remote, pull, push},
            git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
            internal::{branch::Branch, config::ConfigKv},
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };

        // Fetch, pull, and clone reject `LIBRA_STORAGE_TYPE=local`. Leave the
        // type unset and point the global config at a missing file so object
        // storage stays local and the transport error is the one under test.
        let _storage = ScopedEnvVar::unset("LIBRA_STORAGE_TYPE");
        let isolated = tempfile::tempdir().unwrap();
        let _global = ScopedEnvVar::set(
            "LIBRA_CONFIG_GLOBAL_DB",
            isolated.path().join("missing-global.db"),
        );
        let mut checked = 0;
        for (malformed, native_stderr) in [
            b"0001".as_slice(),
            b"0002",
            b"0003",
            b"",
            b"0",
            b"00",
            b"000",
            b"0005",
            b"0008abc",
            b"ffffabc",
        ]
        .into_iter()
        .map(|wire| (wire, None))
        .chain([
            (b"".as_slice(), Some("Permission denied (publickey).")),
            (
                b"".as_slice(),
                Some("ssh: connect to host fixture.invalid port 22: Connection timed out"),
            ),
            (
                b"".as_slice(),
                Some("kex_exchange_identification: Connection closed by remote host"),
            ),
            (
                b"".as_slice(),
                Some("SSH fixture failed without authentication diagnostic."),
            ),
        ]) {
            let public_key_rejection = native_stderr
                .is_some_and(|message| message.contains("Permission denied (publickey)"));
            let expected_connection_failure = native_stderr.and_then(|message| {
                ssh_connection_failure_line(message.as_bytes()).map(SshConnectionFailed::new)
            });
            let expected_reason = if matches!(malformed, b"0001" | b"0002" | b"0003") {
                PktLineError::InvalidFrameLength(
                    crate::git_protocol::PktFrameError::LengthBelowHeader,
                )
            } else if malformed.len() < 4 {
                PktLineError::TruncatedHeader
            } else {
                PktLineError::TruncatedPayload
            };
            for command in ["ls-remote", "fetch", "clone", "pull", "push"] {
                let repo = tempfile::tempdir().unwrap();
                setup_with_new_libra_in(repo.path()).await;
                let _cwd = ChangeDirGuard::new(repo.path());
                let fixture =
                    Pkt12SshFixture::write(repo.path(), command, malformed, native_stderr);
                let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
                ConfigKv::set("remote.origin.url", "git@fixture.invalid:repo", false)
                    .await
                    .unwrap();
                let tracking = "refs/remotes/origin/main";
                let oid = "1111111111111111111111111111111111111111";
                if command == "push" {
                    Branch::update_branch(tracking, oid, Some("origin"))
                        .await
                        .unwrap();
                }
                let target = repo.path().join("clone-target");
                let output = OutputConfig::default();
                let error = tokio::time::timeout(Duration::from_secs(45), async {
                    match command {
                        "ls-remote" => ls_remote::execute_safe(
                            ls_remote::LsRemoteArgs::try_parse_from(["ls-remote", "origin"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "fetch" => fetch::execute_safe(
                            fetch::FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "clone" => clone::execute_safe(
                            clone::CloneArgs::try_parse_from([
                                "clone",
                                "git@fixture.invalid:repo",
                                target.to_str().unwrap(),
                            ])
                            .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "pull" => pull::execute_safe(
                            pull::PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "push" => push::execute_safe(
                            push::PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        _ => unreachable!(),
                    }
                })
                .await
                .expect("malformed SSH command must terminate");
                let expected_code = if public_key_rejection {
                    StableErrorCode::AuthPermissionDenied
                } else if expected_connection_failure.is_some() {
                    StableErrorCode::NetworkUnavailable
                } else {
                    StableErrorCode::NetworkProtocol
                };
                assert_eq!(error.stable_code(), expected_code, "{command}: {error:?}");
                assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                if public_key_rejection {
                    assert_eq!(error.stable_code().as_str(), "LBR-AUTH-002");
                    assert_eq!(error.message(), SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE);
                } else if let Some(connection_failure) = expected_connection_failure {
                    assert_eq!(error.stable_code().as_str(), "LBR-NET-001");
                    assert_eq!(error.message(), connection_failure.message());
                    assert!(
                        !error.message().contains(PKT_LINE_PROTOCOL_ERROR_PREFIX),
                        "{command}: {error:?}"
                    );
                } else {
                    assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
                    assert!(
                        error.message().contains(PKT_LINE_PROTOCOL_ERROR_PREFIX),
                        "{command}: {error:?}"
                    );
                    assert!(
                        error.message().contains(&expected_reason.to_string()),
                        "{command}: {error:?}"
                    );
                    if native_stderr.is_some() {
                        assert!(
                            error.message().contains("SSH exited with status 255"),
                            "{command}: {error:?}"
                        );
                    }
                }
                let hint = if public_key_rejection {
                    SSH_PUBLIC_KEY_AUTHENTICATION_HINT
                } else if let Some(connection_failure) = expected_connection_failure {
                    connection_failure.hint()
                } else if command == "push" {
                    "check the remote Git service or proxy response and retry"
                } else {
                    "check that the remote serves Git data and that a proxy has not altered the response"
                };
                assert_eq!(
                    error.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                    [hint]
                );
                for rendered in [
                    error.render(),
                    error.render_report(),
                    error.render_json().to_string(),
                ] {
                    assert!(!rendered.contains(PKT12_SENTINEL), "{command}: {rendered}");
                }
                fixture.assert_calls_and_last_reaped(command);
                if command == "push" {
                    assert_eq!(
                        Branch::find_branch_result(tracking, Some("origin"))
                            .await
                            .unwrap()
                            .unwrap()
                            .commit
                            .to_string(),
                        oid
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 70);
    }

    pub(crate) async fn read_test_stream<R: AsyncRead + Unpin>(
        stream: &mut R,
        idle: Duration,
    ) -> Result<Bytes, IoError> {
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo")
            .unwrap()
            .with_idle_timeout(idle);
        client.read_advertisement(stream, &mut false).await
    }

    pub(crate) async fn read_frame_fixture(mut input: &[u8]) -> Result<Bytes, IoError> {
        read_test_stream(&mut input, Duration::from_secs(1)).await
    }

    #[tokio::test]
    async fn pkt_line_client_ssh_rejects_len_below_four() {
        for input in [b"0001", b"0002", b"0003"] {
            crate::internal::protocol::git_client::tests::assert_typed_frame_error(
                read_frame_fixture(input).await.unwrap_err(),
                PktLineError::InvalidFrameLength(
                    crate::git_protocol::PktFrameError::LengthBelowHeader,
                ),
            );
        }
    }

    #[tokio::test]
    async fn pkt_line_client_ssh_flush_regression() {
        assert_eq!(
            read_frame_fixture(b"0000zzzz").await.unwrap(),
            b"0000".as_slice()
        );
    }

    #[tokio::test]
    async fn pkt_line_client_ssh_len4_regression() {
        let input = b"00040005x0000";
        assert_eq!(read_frame_fixture(input).await.unwrap(), input.as_slice());
    }

    #[tokio::test]
    async fn pkt_line_client_ssh_upper_bound_regression() {
        for header in [b"ffff", b"FFFF"] {
            let mut input = header.to_vec();
            input.extend_from_slice(&vec![0xff; 0xffff - 4]);
            input.extend_from_slice(b"0000");
            assert_eq!(read_frame_fixture(&input).await.unwrap(), input.as_slice());
        }
    }

    #[test]
    fn test_is_ssh_spec() {
        assert!(is_ssh_spec("git@github.com:user/repo.git"));
        assert!(is_ssh_spec("github.com:user/repo.git"));
        assert!(is_ssh_spec("ssh://git@github.com/user/repo.git"));
        assert!(is_ssh_spec("ssh://github.com/user/repo.git"));
        assert!(!is_ssh_spec("https://github.com/user/repo.git"));
        assert!(!is_ssh_spec("git://github.com/user/repo.git"));
        assert!(!is_ssh_spec("/local/path/to/repo"));
        assert!(!is_ssh_spec("C:\\repo\\path"));
        assert!(!is_ssh_spec("foo/bar:baz"));
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_parse_scp_style() {
        let client = SshClient::from_scp_style("git@github.com:user/repo.git").unwrap();
        assert_eq!(client.user, "git");
        assert_eq!(client.host, "github.com");
        assert_eq!(client.repo_path, "user/repo.git");
        assert_eq!(client.port, 22);
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_parse_ssh_url() {
        let client = SshClient::from_ssh_url("ssh://git@github.com:2222/user/repo.git").unwrap();
        assert_eq!(client.user, "git");
        assert_eq!(client.host, "github.com");
        assert_eq!(client.repo_path, "user/repo.git");
        assert_eq!(client.port, 2222);
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_parse_ssh_url_default_user() {
        let client = SshClient::from_ssh_url("ssh://github.com/user/repo.git").unwrap();
        assert_eq!(client.user, "git");
        assert_eq!(client.host, "github.com");
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_shell_single_quote() {
        assert_eq!(shell_single_quote("user/repo.git"), "'user/repo.git'");
        assert_eq!(
            shell_single_quote("user/repo'weird.git"),
            "'user/repo'\"'\"'weird.git'"
        );
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_default_host_key_checking_is_ask() {
        // The default defers host-key policy to ssh_config. BatchMode still
        // prevents interactive TOFU and passphrase prompts.
        let client = SshClient::from_scp_style("git@github.com:user/repo.git").unwrap();
        assert_eq!(client.strict_host_key_checking, "ask");
        let client = SshClient::from_ssh_url("ssh://git@github.com/user/repo.git").unwrap();
        assert_eq!(client.strict_host_key_checking, "ask");
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_with_strict_host_key_checking_accepts_git_modes() {
        for mode in ["ask", "yes", "accept-new", "no", "ACCEPT-NEW"] {
            let client = SshClient::from_scp_style("git@github.com:user/repo.git")
                .unwrap()
                .with_strict_host_key_checking(mode.to_string())
                .unwrap();
            assert_eq!(client.strict_host_key_checking, mode.to_lowercase());
        }
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn test_with_strict_host_key_checking_invalid_value() {
        let result = SshClient::from_scp_style("git@github.com:user/repo.git")
            .unwrap()
            .with_strict_host_key_checking("bogus".to_string());
        assert!(result.is_err(), "invalid mode should be rejected");
        let err = result.err().unwrap();
        assert!(err.contains("expected 'ask', 'yes', 'accept-new', or 'no'"));
    }

    #[tokio::test]
    async fn send_pack_write_helper_writes_large_payload_in_chunks() {
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let data = vec![42u8; SSH_SEND_PACK_CHUNK_SIZE * 2 + 17];
        let expected_len = data.len();

        let reader_task = tokio::spawn(async move {
            let mut received = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut received)
                .await
                .expect("duplex reader should drain written bytes");
            received.len()
        });

        SshClient::write_all_with_idle_timeout(&mut writer, &data, Duration::from_secs(1))
            .await
            .expect("chunked write should complete while the reader drains data");
        writer
            .shutdown()
            .await
            .expect("duplex writer should shut down cleanly");

        assert_eq!(
            reader_task.await.expect("reader task should finish"),
            expected_len
        );
    }

    #[cfg(unix)]
    fn write_interactive_ssh_script(
        root: &std::path::Path,
        ad: &std::path::Path,
        counter: &std::path::Path,
        fail_stderr: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("interactive_ssh.sh");
        // `ssh -G` is a local config dump; answer it before the failure counter
        // so host-key resolution does not consume a transport attempt.
        let text = format!(
            "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    printf 'host fakehost\\nhostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'\n    exit 0\n  fi\ndone\ncount=0\n[ -f {c} ] && count=$(cat {c})\nif [ \"$count\" -lt 1 ]; then\n  printf '%s\\n' {stderr} >&2\n  printf '%s' \"$((count+1))\" > {c}\n  exit 255\nfi\ncat {ad}\nexit 0\n",
            c = shell_single_quote(counter.to_str().unwrap()),
            stderr = shell_single_quote(fail_stderr),
            ad = shell_single_quote(ad.to_str().unwrap()),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// Fake `ssh` that reports a remapped `ssh -G` target (the
    /// `Host github.com` → `HostName ssh.github.com`, `Port 443` case) and only
    /// serves the transport once `known_hosts` contains the token OpenSSH
    /// would actually verify on that resolved endpoint.
    #[cfg(unix)]
    fn write_resolved_target_ssh_script(
        root: &std::path::Path,
        ad: &std::path::Path,
        known_hosts: &std::path::Path,
        expected_token: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("resolved_target_ssh.sh");
        let text = format!(
            "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    printf 'host github.com\\nhostname ssh.github.com\\nport 443\\nstricthostkeychecking ask\\nuserknownhostsfile %s\\n' {kh}\n    exit 0\n  fi\ndone\nif [ -f {kh} ] && grep -Fq {token} {kh}; then\n  cat {ad}\n  exit 0\nfi\nprintf '%s\\n' 'Host key verification failed.' >&2\nexit 255\n",
            kh = shell_single_quote(known_hosts.to_str().unwrap()),
            token = shell_single_quote(expected_token),
            ad = shell_single_quote(ad.to_str().unwrap()),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn write_keyscan_script(root: &std::path::Path, line: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("keyscan.sh");
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' {line}\n",
            line = shell_single_quote(line)
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// Generate a real SSH host key via `ssh-keygen` and verify its SHA-256
    /// fingerprint via `ssh-keygen -E sha256 -lf`.
    #[cfg(unix)]
    fn generate_test_ssh_key(
        root: &std::path::Path,
        stem: &str,
        key_type_arg: &str,
        bits: Option<&str>,
    ) -> (String, String, String) {
        let key_base = root.join(stem);
        let pubfile = root.join(format!("{stem}.pub"));
        let mut cmd = std::process::Command::new("ssh-keygen");
        cmd.args([
            "-t",
            key_type_arg,
            "-f",
            key_base.to_str().unwrap(),
            "-N",
            "",
        ]);
        if let Some(bits) = bits {
            cmd.args(["-b", bits]);
        }
        assert!(
            cmd.status().unwrap().success(),
            "ssh-keygen must generate {key_type_arg} fixture key"
        );
        let pubtext = std::fs::read_to_string(&pubfile).unwrap();
        let mut parts = pubtext.split_whitespace();
        let key_type = parts.next().unwrap().to_string();
        let blob = parts.next().unwrap().to_string();
        let fp_output = std::process::Command::new("ssh-keygen")
            .args(["-E", "sha256", "-lf", pubfile.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(fp_output.status.success(), "ssh-keygen -lf must succeed");
        let expected_fp = String::from_utf8(fp_output.stdout)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string();
        (key_type, blob, expected_fp)
    }

    /// Build an `SshClient` wired to fake ssh/keyscan plus an injectable prompt
    /// answer, returning the client and the env guards that must outlive the
    /// transport run (`LIBRA_SSH_COMMAND` / `LIBRA_SSH_KEYSCAN_COMMAND`).
    #[cfg(unix)]
    fn interactive_client(
        ssh_script: &std::path::Path,
        keyscan_script: &std::path::Path,
        known_hosts: &std::path::Path,
        answer: &'static str,
        prompt: Arc<Mutex<Vec<String>>>,
    ) -> (
        SshClient,
        crate::utils::test::ScopedEnvVar,
        crate::utils::test::ScopedEnvVar,
    ) {
        use crate::utils::test::ScopedEnvVar;
        let ssh_guard = ScopedEnvVar::set("LIBRA_SSH_COMMAND", ssh_script);
        let keyscan_guard = ScopedEnvVar::set("LIBRA_SSH_KEYSCAN_COMMAND", keyscan_script);
        let prompt_read = prompt.clone();
        let confirmation = HostKeyConfirmation {
            known_hosts_path: known_hosts.to_path_buf(),
            keyscan_command: None,
            read_answer: Box::new(move || Ok(answer.to_string())),
            write_prompt: Box::new(move |text| {
                prompt_read.lock().unwrap().push(text.to_string());
                Ok(())
            }),
            write_known_hosts: Box::new(append_known_hosts_entries),
        };
        let client = SshClient::from_ssh_spec("git@fakehost:repo")
            .unwrap()
            .with_strict_host_key_checking("ask".to_string())
            .unwrap()
            .with_host_key_confirmation(confirmation)
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        (client, ssh_guard, keyscan_guard)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_interactive_host_key_accepts_writes_trust_and_retries() {
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let ssh_script = write_interactive_ssh_script(
            root.path(),
            &ad,
            &counter,
            "Host key verification failed.",
        );
        std::fs::write(&ad, b"0000").unwrap();

        let (key_type, blob, expected_fp) =
            generate_test_ssh_key(root.path(), "id_accept", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let keyscan_script = write_keyscan_script(root.path(), &keyscan_line);

        let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
        let (client, _ssh, _keyscan) = interactive_client(
            &ssh_script,
            &keyscan_script,
            &known_hosts,
            "yes\n",
            prompt.clone(),
        );
        let result = client.discovery_reference(ServiceType::UploadPack).await;
        assert!(
            result.is_ok(),
            "accept must retry and succeed, got: {:?}",
            result.err()
        );
        let content = std::fs::read_to_string(&known_hosts).expect("known_hosts written");
        assert!(
            content.contains(&keyscan_line),
            "known_hosts must contain the accepted key line, got: {content}"
        );
        let joined = prompt.lock().unwrap().join("");
        assert!(
            joined.contains(&expected_fp),
            "prompt must show fingerprint: {joined}"
        );
        assert!(
            joined.contains("key fingerprint is"),
            "prompt must label fingerprint"
        );
        assert!(
            joined.contains("continue connecting"),
            "prompt must ask for confirmation"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_interactive_host_key_reject_writes_no_trust() {
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let ssh_script = write_interactive_ssh_script(
            root.path(),
            &ad,
            &counter,
            "Host key verification failed.",
        );
        std::fs::write(&ad, b"0000").unwrap();
        let (key_type, blob, _) = generate_test_ssh_key(root.path(), "id_reject", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let keyscan_script = write_keyscan_script(root.path(), &keyscan_line);

        let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
        let (client, _ssh, _keyscan) = interactive_client(
            &ssh_script,
            &keyscan_script,
            &known_hosts,
            "no\n",
            prompt.clone(),
        );
        let error = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .err()
            .unwrap();
        assert!(
            git_error_is_host_key_untrusted(&error),
            "reject must surface the untrusted error: {error:?}"
        );
        assert!(!known_hosts.exists(), "reject must not write known_hosts");
        assert!(
            !prompt.lock().unwrap().is_empty(),
            "reject must still show the prompt before reading the answer"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_interactive_host_key_eof_rejects_without_trust() {
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let ssh_script = write_interactive_ssh_script(
            root.path(),
            &ad,
            &counter,
            "Host key verification failed.",
        );
        std::fs::write(&ad, b"0000").unwrap();
        let (key_type, blob, _) = generate_test_ssh_key(root.path(), "id_eof", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let keyscan_script = write_keyscan_script(root.path(), &keyscan_line);

        let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
        let (client, _ssh, _keyscan) = interactive_client(
            &ssh_script,
            &keyscan_script,
            &known_hosts,
            "",
            prompt.clone(),
        );
        let error = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .err()
            .unwrap();
        assert!(
            git_error_is_host_key_untrusted(&error),
            "EOF must reject and surface untrusted: {error:?}"
        );
        assert!(!known_hosts.exists(), "EOF must not write known_hosts");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_interactive_host_key_changed_key_never_prompts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let ssh_script = write_interactive_ssh_script(
            root.path(),
            &ad,
            &counter,
            "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed.",
        );
        std::fs::write(&ad, b"0000").unwrap();
        let (key_type, blob, _) = generate_test_ssh_key(root.path(), "id_changed", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let keyscan_script = write_keyscan_script(root.path(), &keyscan_line);

        use crate::utils::test::ScopedEnvVar;
        let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &ssh_script);
        let _keyscan = ScopedEnvVar::set("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan_script);
        let answers = Arc::new(AtomicUsize::new(0));
        let answers_read = answers.clone();
        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_written = prompts.clone();
        let confirmation = HostKeyConfirmation {
            known_hosts_path: known_hosts.clone(),
            keyscan_command: None,
            read_answer: Box::new(move || {
                answers_read.fetch_add(1, Ordering::SeqCst);
                Ok("yes\n".to_string())
            }),
            write_prompt: Box::new(move |_| {
                prompts_written.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            write_known_hosts: Box::new(append_known_hosts_entries),
        };
        let client = SshClient::from_ssh_spec("git@fakehost:repo")
            .unwrap()
            .with_strict_host_key_checking("ask".to_string())
            .unwrap()
            .with_host_key_confirmation(confirmation)
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        let error = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&error, GitError::NetworkError(detail) if detail.starts_with(super::SSH_HOST_KEY_CHANGED_SIGNAL)),
            "changed key must surface the changed error: {error:?}"
        );
        assert_eq!(
            prompts.load(Ordering::SeqCst),
            0,
            "changed key must never invoke prompt writer"
        );
        assert_eq!(
            answers.load(Ordering::SeqCst),
            0,
            "changed key must never invoke answer reader"
        );
        assert!(
            !known_hosts.exists(),
            "changed key must not write known_hosts"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn ssh_host_key_tty_eligibility_matrix() {
        use std::{collections::BTreeSet, io::IsTerminal};

        use crate::utils::{output::OutputConfig, test::ScopedEnvVar};

        let modes: [(&str, OutputConfig); 3] = [
            ("human", OutputConfig::default()),
            (
                "json",
                OutputConfig::resolve(Some("pretty"), false, false, "auto", false, false, "auto"),
            ),
            (
                "machine",
                OutputConfig::resolve(None, true, false, "auto", false, false, "auto"),
            ),
        ];

        let mut executed = BTreeSet::new();
        let mut expected = BTreeSet::new();
        for (mode_name, output) in &modes {
            for stdin_tty in [false, true] {
                for stdout_tty in [false, true] {
                    for stderr_tty in [false, true] {
                        let case_id = format!(
                            "{mode_name}|{}-{}-{}",
                            u8::from(stdin_tty),
                            u8::from(stdout_tty),
                            u8::from(stderr_tty),
                        );
                        expected.insert(case_id.clone());
                        let eligible = host_key_confirmation_eligible(
                            output, stdin_tty, stdout_tty, stderr_tty,
                        );
                        let want = *mode_name == "human" && stdin_tty && stdout_tty && stderr_tty;
                        assert_eq!(eligible, want, "unexpected eligibility for case {case_id}");
                        executed.insert(case_id);
                    }
                }
            }
        }
        assert_eq!(executed.len(), 24, "must execute all 24 truth-table cases");
        assert_eq!(executed, expected);

        let all_tty = std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal()
            && std::io::stderr().is_terminal();

        // Production entry must never allow LIBRA_SSH_HOST_KEY_CONFIRM to bypass TTY checks.
        for override_val in [None, Some("1")] {
            let _guard = match override_val {
                Some(v) => ScopedEnvVar::set("LIBRA_SSH_HOST_KEY_CONFIRM", v),
                None => ScopedEnvVar::unset("LIBRA_SSH_HOST_KEY_CONFIRM"),
            };
            for (mode_name, output) in &modes {
                let got = host_key_confirmation_for_output(output).is_some();
                let want = *mode_name == "human" && all_tty;
                assert_eq!(
                    got, want,
                    "host_key_confirmation_for_output mismatch for mode={mode_name}, override={override_val:?}"
                );
            }
        }
    }

    /// The trust entry must use the identity OpenSSH resolves from
    /// `ssh_config` (`Host github.com` → `HostName ssh.github.com`,
    /// `Port 443`), not the URL host/port written by `ssh-keyscan`.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_interactive_host_key_writes_resolved_ssh_config_token() {
        use std::sync::{Arc, Mutex};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        let known_hosts = root.path().join("known_hosts");
        let key_base = root.path().join("id");
        let pubfile = root.path().join("id.pub");
        std::fs::write(&ad, b"0000").unwrap();

        assert!(
            std::process::Command::new("ssh-keygen")
                .args(["-t", "ed25519", "-f", key_base.to_str().unwrap(), "-N", ""])
                .status()
                .unwrap()
                .success(),
            "ssh-keygen must generate a fixture key"
        );
        let pubtext = std::fs::read_to_string(&pubfile).unwrap();
        let mut parts = pubtext.split_whitespace();
        let key_type = parts.next().unwrap().to_string();
        let blob = parts.next().unwrap().to_string();
        let expected_token = format!("[ssh.github.com]:443 {key_type} {blob}");

        let ssh_script =
            write_resolved_target_ssh_script(root.path(), &ad, &known_hosts, &expected_token);
        // keyscan can only report the command-line host; trust must still be
        // written under the resolved ssh_config identity.
        let keyscan_line = format!("github.com {key_type} {blob}");
        let keyscan_script = write_keyscan_script(root.path(), &keyscan_line);

        let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
        let (client, _ssh, _keyscan) = interactive_client(
            &ssh_script,
            &keyscan_script,
            &known_hosts,
            "yes\n",
            prompt.clone(),
        );
        let result = client.discovery_reference(ServiceType::UploadPack).await;
        assert!(
            result.is_ok(),
            "resolved-target accept must retry and succeed, got: {:?}",
            result.err()
        );
        let content = std::fs::read_to_string(&known_hosts).expect("known_hosts written");
        assert!(
            content.contains(&expected_token),
            "known_hosts must use the resolved ssh_config token, got: {content}"
        );
        assert!(
            !content.lines().any(|line| line.starts_with("github.com ")),
            "keyscan's URL-host token must not be written, got: {content}"
        );
        let joined = prompt.lock().unwrap().join("");
        assert!(
            joined.contains("[ssh.github.com]:443"),
            "prompt must name the resolved host identity, got: {joined}"
        );
    }

    #[test]
    fn host_key_fingerprint_matches_ssh_keygen() {
        // The fingerprint format must match `ssh-keygen -E sha256 -lf` so a user
        // can compare it against a trusted channel (GC-HKT-02).
        let root = tempfile::tempdir().unwrap();
        let key_base = root.path().join("id");
        let pubfile = root.path().join("id.pub");
        assert!(
            std::process::Command::new("ssh-keygen")
                .args(["-t", "ed25519", "-f", key_base.to_str().unwrap(), "-N", ""])
                .status()
                .unwrap()
                .success(),
            "ssh-keygen must generate a fixture key"
        );
        let pubtext = std::fs::read_to_string(&pubfile).unwrap();
        let blob = pubtext.split_whitespace().nth(1).unwrap().to_string();
        let fp_output = std::process::Command::new("ssh-keygen")
            .args(["-E", "sha256", "-lf", pubfile.to_str().unwrap()])
            .output()
            .unwrap();
        let expected_fp = String::from_utf8(fp_output.stdout)
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string();
        let computed = ssh_fingerprint(&blob).expect("fingerprint must compute");
        assert_eq!(computed, expected_fp, "fingerprint must match ssh-keygen");
    }

    #[test]
    fn resolve_host_key_answer_matrix() {
        use std::collections::BTreeSet;

        let candidates = vec![
            ValidatedHostKey {
                algorithm: "ssh-ed25519",
                blob_b64: "AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyA".to_string(),
                fingerprint: "SHA256:AbCdEf123456".to_string(),
            },
            ValidatedHostKey {
                algorithm: "ssh-rsa",
                blob_b64: "AAAAB3NzaC1yc2EAAAAMockKeyB".to_string(),
                fingerprint: "SHA256:ZyXwVu987654".to_string(),
            },
        ];

        let cases: [(&str, &str, HostKeySelection); 8] = [
            ("yes", "yes\n", HostKeySelection::All),
            ("no", "no\n", HostKeySelection::Reject),
            ("eof", "", HostKeySelection::Reject),
            ("full", "SHA256:AbCdEf123456\n", HostKeySelection::Single(0)),
            (
                "without-prefix",
                "ZyXwVu987654",
                HostKeySelection::Single(1),
            ),
            (
                "prefix-case",
                "sha256:AbCdEf123456",
                HostKeySelection::Single(0),
            ),
            (
                "body-case-mismatch",
                "SHA256:abcdef123456",
                HostKeySelection::Retry,
            ),
            ("unknown", "gibberish", HostKeySelection::Retry),
        ];

        let mut executed = BTreeSet::new();
        for (case_id, answer, expected) in cases {
            assert_eq!(
                resolve_host_key_answer(answer, &candidates),
                expected,
                "resolve_host_key_answer mismatch for case {case_id}"
            );
            executed.insert(case_id);
        }
        let expected_ids: BTreeSet<&str> = [
            "yes",
            "no",
            "eof",
            "full",
            "without-prefix",
            "prefix-case",
            "body-case-mismatch",
            "unknown",
        ]
        .into_iter()
        .collect();
        assert_eq!(executed, expected_ids);
        assert_eq!(
            resolve_host_key_answer("YES", &candidates),
            HostKeySelection::All
        );
        assert_eq!(
            resolve_host_key_answer("   \n", &candidates),
            HostKeySelection::Reject
        );
    }

    #[test]
    fn resolve_host_key_answer_handles_multibyte_utf8_without_panicking() {
        let candidates = vec![ValidatedHostKey {
            algorithm: "ssh-ed25519",
            blob_b64: "AAAAC3NzaC1lZDI1NTE5AAAAIMockKeyA".to_string(),
            fingerprint: "SHA256:AbCdEf123456".to_string(),
        }];

        // Inputs whose byte offset 7 lands inside a multi-byte UTF-8 sequence,
        // as well as mixed ASCII/UTF-8 and whitespace-only/rejection edge cases.
        for answer in [
            "éééé",
            "  éééé\n",
            "😀😀",
            "😀abcdef",
            "中文指紋測試",
            "sha256:中文指紋",
            "SHA256:",
            "sha256:",
            "aéééé",
        ] {
            assert_eq!(
                resolve_host_key_answer(answer, &candidates),
                HostKeySelection::Retry,
                "non-ASCII answer {answer:?} must safely return Retry without panicking"
            );
        }

        // Confirm rejection and valid matching still behave identically.
        assert_eq!(
            resolve_host_key_answer("no", &candidates),
            HostKeySelection::Reject
        );
        assert_eq!(
            resolve_host_key_answer("\u{3000}", &candidates),
            HostKeySelection::Reject
        );
        assert_eq!(
            resolve_host_key_answer("sha256:AbCdEf123456", &candidates),
            HostKeySelection::Single(0)
        );
    }

    #[test]
    fn parse_ssh_g_output_resolves_effective_host_key_identity() {
        let output = "\
host github.com
user git
hostname ssh.github.com
port 443
stricthostkeychecking ask
userknownhostsfile /tmp/libra-known-hosts /tmp/libra-known-hosts2
identityfile ~/.ssh/id_ed25519
";
        let target = parse_ssh_g_output(output, 22).expect("hostname must parse");
        assert_eq!(target.host, "ssh.github.com");
        assert_eq!(target.port, 443);
        assert_eq!(target.host_key_alias, None);
        assert_eq!(
            target.known_hosts,
            KnownHostsDestination::Path(std::path::PathBuf::from("/tmp/libra-known-hosts"))
        );
        assert_eq!(
            target.strict_host_key_checking,
            Some(OpenSshStrictHostKeyChecking::Ask)
        );
        assert!(target.allows_interactive_host_key_confirmation());
        assert_eq!(target.known_hosts_token(), "[ssh.github.com]:443");
    }

    #[test]
    fn expand_tilde_handles_windows_separator_and_unknown_hosts_paths_with_spaces() {
        let home = std::path::PathBuf::from(r"C:\Users\Jane Doe");
        assert_eq!(expand_tilde("~\\key", &home), home.join("key"));
        assert_eq!(expand_tilde("~/key", &home), home.join("key"));

        assert_eq!(
            first_ssh_config_path_value(
                r#""C:\Users\Jane Doe\.ssh\known_hosts" "C:\Users\Public\known_hosts""#
            ),
            r"C:\Users\Jane Doe\.ssh\known_hosts"
        );
        assert_eq!(
            first_ssh_config_path_value(
                r"C:\Users\Jane Doe\.ssh\known_hosts C:\Users\Jane Doe\.ssh\known_hosts2"
            ),
            r"C:\Users\Jane Doe\.ssh\known_hosts"
        );
        let target = parse_ssh_g_output(
            "hostname example.com\nport 22\nstricthostkeychecking ask\nuserknownhostsfile C:\\Users\\Jane Doe\\.ssh\\known_hosts C:\\Users\\Jane Doe\\.ssh\\known_hosts2\n",
            22,
        )
        .expect("hostname must parse");
        assert_eq!(
            target.known_hosts,
            KnownHostsDestination::Path(std::path::PathBuf::from(
                r"C:\Users\Jane Doe\.ssh\known_hosts"
            ))
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn home_directory_falls_back_to_userprofile_when_home_is_unset() {
        use crate::utils::test::ScopedEnvVar;

        let _home = ScopedEnvVar::unset("HOME");
        let profile = std::path::PathBuf::from(r"C:\Users\Jane Doe");
        let _profile = ScopedEnvVar::set("USERPROFILE", &profile);
        assert_eq!(home_directory().as_deref(), Some(profile.as_path()));
    }

    #[test]
    #[serial_test::serial(env)]
    fn user_known_hosts_file_from_ssh_config_handles_userprofile_and_spaces() {
        use crate::utils::test::ScopedEnvVar;

        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("Jane Doe");
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).expect("create .ssh");
        std::fs::write(
            ssh_dir.join("config"),
            "Host *\n  UserKnownHostsFile=~\\my known hosts\n",
        )
        .expect("write ssh config");
        let _home = ScopedEnvVar::unset("HOME");
        let _profile = ScopedEnvVar::set("USERPROFILE", &home);
        assert_eq!(
            user_known_hosts_file_from_ssh_config(),
            Some(home.join("my known hosts"))
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn git_ssh_command_env_splits_program_and_quoted_arguments() {
        use crate::utils::test::ScopedEnvVar;

        let _libra_ssh = ScopedEnvVar::unset("LIBRA_SSH_COMMAND");
        let _git_ssh = ScopedEnvVar::unset("GIT_SSH");
        let _git_ssh_command = ScopedEnvVar::set(
            "GIT_SSH_COMMAND",
            r#""C:\Program Files\OpenSSH\ssh.exe" -v -o "UserKnownHostsFile=C:\Users\Jane Doe\.ssh\known_hosts""#,
        );
        let invocation = configured_git_ssh_invocation()
            .expect("GIT_SSH_COMMAND should parse")
            .expect("GIT_SSH_COMMAND should be configured");
        let client =
            SshClient::from_ssh_spec("ssh://git@example.com/org/repo.git").expect("valid SSH spec");
        assert_eq!(
            client
                .ssh_invocation()
                .expect("SshClient must parse GIT_SSH_COMMAND"),
            invocation
        );
        assert_eq!(
            invocation.program,
            std::ffi::OsString::from(r"C:\Program Files\OpenSSH\ssh.exe")
        );
        assert_eq!(
            invocation.args,
            vec![
                std::ffi::OsString::from("-v"),
                std::ffi::OsString::from("-o"),
                std::ffi::OsString::from(r"UserKnownHostsFile=C:\Users\Jane Doe\.ssh\known_hosts"),
            ]
        );

        let _git_ssh_fallback = ScopedEnvVar::set("GIT_SSH", r"C:\OpenSSH\ssh.exe");
        assert_eq!(
            configured_git_ssh_invocation()
                .expect("configured command should win")
                .expect("configured command should be present")
                .program,
            std::ffi::OsString::from(r"C:\Program Files\OpenSSH\ssh.exe")
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn git_ssh_env_is_used_when_git_ssh_command_is_unset() {
        use crate::utils::test::ScopedEnvVar;

        let _git_ssh_command = ScopedEnvVar::unset("GIT_SSH_COMMAND");
        let _git_ssh = ScopedEnvVar::set("GIT_SSH", r"C:\OpenSSH\ssh.exe");
        let invocation = configured_git_ssh_invocation()
            .expect("GIT_SSH should resolve")
            .expect("GIT_SSH should be configured");
        assert_eq!(
            invocation.program,
            std::ffi::OsString::from(r"C:\OpenSSH\ssh.exe")
        );
        assert!(invocation.args.is_empty());
    }

    #[test]
    fn parse_ssh_g_output_prefers_host_key_alias_and_ignores_none() {
        let target = parse_ssh_g_output(
            "hostname example.com\nport 2222\nhostkeyalias corp-alias\nstricthostkeychecking ask\n",
            22,
        )
        .expect("hostname must parse");
        assert_eq!(target.known_hosts_token(), "corp-alias");
        assert_eq!(target.known_hosts, KnownHostsDestination::Unconfigured);
        assert!(target.allows_interactive_host_key_confirmation());

        let target_none = parse_ssh_g_output(
            "hostname example.com\nport 22\nhostkeyalias none\nstricthostkeychecking ask\nuserknownhostsfile none\n",
            22,
        )
        .expect("hostname must parse");
        assert_eq!(target_none.host_key_alias, None);
        assert_eq!(target_none.known_hosts, KnownHostsDestination::Disabled);
        assert!(!target_none.allows_interactive_host_key_confirmation());
        assert_eq!(target_none.known_hosts_token(), "example.com");

        let target_devnull = parse_ssh_g_output(
            "hostname example.com\nport 22\nstricthostkeychecking ask\nuserknownhostsfile /dev/null\n",
            22,
        )
        .expect("hostname must parse");
        assert_eq!(target_devnull.known_hosts, KnownHostsDestination::Disabled);
        assert!(!target_devnull.allows_interactive_host_key_confirmation());
    }

    #[test]
    fn parse_ssh_g_output_requires_hostname_and_falls_back_to_url_port() {
        assert!(parse_ssh_g_output("host github.com\nport 443\n", 22).is_none());
        let target = parse_ssh_g_output("hostname github.com\n", 2222)
            .expect("hostname must parse without an explicit port");
        assert_eq!(target.port, 2222);
        assert_eq!(target.known_hosts_token(), "[github.com]:2222");
    }

    #[test]
    fn ssh_g_effective_policy_matrix() {
        use std::collections::BTreeSet;

        let mut executed = BTreeSet::new();

        for (case_id, ssh_g_out, want_allowed) in [
            (
                "ask",
                "hostname example.com\nport 22\nstricthostkeychecking ask\nproxycommand none\nproxyjump none\n",
                true,
            ),
            (
                "true",
                "hostname example.com\nport 22\nstricthostkeychecking true\n",
                false,
            ),
            (
                "false",
                "hostname example.com\nport 22\nstricthostkeychecking false\n",
                false,
            ),
            (
                "yes",
                "hostname example.com\nport 22\nstricthostkeychecking yes\n",
                false,
            ),
            (
                "no",
                "hostname example.com\nport 22\nstricthostkeychecking no\n",
                false,
            ),
            (
                "accept-new",
                "hostname example.com\nport 22\nstricthostkeychecking accept-new\n",
                false,
            ),
            ("missing", "hostname example.com\nport 22\n", false),
            (
                "unknown",
                "hostname example.com\nport 22\nstricthostkeychecking maybe\n",
                false,
            ),
            (
                "known-hosts-none",
                "hostname example.com\nport 22\nstricthostkeychecking ask\nuserknownhostsfile none\n",
                false,
            ),
            (
                "known-hosts-devnull",
                "hostname example.com\nport 22\nstricthostkeychecking ask\nuserknownhostsfile /dev/null\n",
                false,
            ),
            (
                "proxy-command",
                "hostname example.com\nport 22\nstricthostkeychecking ask\nproxycommand ssh -W %h:%p bastion\n",
                false,
            ),
            (
                "proxy-jump",
                "hostname example.com\nport 22\nstricthostkeychecking ask\nproxyjump bastion.example.com\n",
                false,
            ),
        ] {
            let parsed = parse_ssh_g_output(ssh_g_out, 22).expect("valid hostname");
            assert_eq!(
                parsed.allows_interactive_host_key_confirmation(),
                want_allowed,
                "case {case_id}: unexpected confirmation eligibility"
            );
            if case_id == "known-hosts-none" || case_id == "known-hosts-devnull" {
                assert_eq!(
                    parsed.known_hosts,
                    KnownHostsDestination::Disabled,
                    "case {case_id}: must model explicit disable separately from Unconfigured"
                );
            } else {
                assert_eq!(
                    parsed.known_hosts,
                    KnownHostsDestination::Unconfigured,
                    "case {case_id}: omitted userknownhostsfile must remain Unconfigured"
                );
            }
            if case_id == "proxy-command" || case_id == "proxy-jump" {
                assert!(parsed.proxy_active, "case {case_id}: proxy must be active");
            } else {
                assert!(
                    !parsed.proxy_active,
                    "case {case_id}: proxy must be inactive"
                );
            }
            executed.insert(case_id);
        }

        // transport-options: `ssh -G` must receive the exact same config-affecting
        // options and user@host target as the real SSH transport.
        {
            let client = SshClient::from_ssh_spec("ssh://alice@example.com:2222/org/repo.git")
                .unwrap()
                .with_key_path("/tmp/test-id-key".to_string())
                .with_strict_host_key_checking("ask".to_string())
                .unwrap();
            let transport_opts = client.build_transport_ssh_options();
            let ssh_g_args = client.build_ssh_g_args();
            let mut expected_ssh_g: Vec<std::ffi::OsString> = vec!["-G".into()];
            expected_ssh_g.extend(transport_opts);
            expected_ssh_g.push("alice@example.com".into());
            assert_eq!(ssh_g_args, expected_ssh_g);
            assert!(ssh_g_args.iter().any(|a| a == "-p"));
            assert!(ssh_g_args.iter().any(|a| a == "2222"));
            assert!(ssh_g_args.iter().any(|a| a == "-i"));
            assert!(ssh_g_args.iter().any(|a| a == "/tmp/test-id-key"));
            assert!(ssh_g_args.iter().any(|a| a == "BatchMode=yes"));
            executed.insert("transport-options");
        }

        let expected: BTreeSet<&str> = [
            "ask",
            "true",
            "false",
            "yes",
            "no",
            "accept-new",
            "missing",
            "unknown",
            "transport-options",
            "known-hosts-none",
            "known-hosts-devnull",
            "proxy-command",
            "proxy-jump",
        ]
        .into_iter()
        .collect();
        assert_eq!(executed, expected);
    }

    #[cfg(unix)]
    fn write_custom_ssh_g_script(
        root: &std::path::Path,
        name: &str,
        ad: &std::path::Path,
        counter: &std::path::Path,
        ssh_g_body: &str,
        fail_stderr: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join(name);
        let text = format!(
            "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    {ssh_g_body}\n  fi\ndone\ncount=0\n[ -f {c} ] && count=$(cat {c})\nprintf '%s' \"$((count+1))\" > {c}\nif [ \"$count\" -lt 1 ]; then\n  printf '%s\\n' {stderr} >&2\n  exit 255\nfi\ncat {ad}\nexit 0\n",
            c = shell_single_quote(counter.to_str().unwrap()),
            stderr = shell_single_quote(fail_stderr),
            ad = shell_single_quote(ad.to_str().unwrap()),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn write_marker_keyscan_script(
        root: &std::path::Path,
        name: &str,
        lines: &str,
        marker: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join(name);
        let text = format!(
            "#!/bin/sh\nprintf 'ran\\n' > {m}\nprintf '%s\\n' {lines}\n",
            m = shell_single_quote(marker.to_str().unwrap()),
            lines = shell_single_quote(lines),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn is_process_alive(pid: u32) -> bool {
        let stat_path = std::path::PathBuf::from(format!("/proc/{pid}/stat"));
        if let Ok(stat) = std::fs::read_to_string(&stat_path) {
            // A zombie process would still exist in /proc with state 'Z' if not reaped.
            return !stat.is_empty();
        }
        false
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_host_key_effective_policy_gate_matrix() {
        use std::{
            collections::BTreeSet,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let root = tempfile::tempdir().unwrap();
        let (key_type, blob, _) =
            generate_test_ssh_key(root.path(), "gate_ed25519", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let sentinel = b"existing.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinel0000000000000000000000000=\n";

        let cases: [(&str, &str, String, bool); 15] = [
            (
                "explicit-yes",
                "yes",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0".to_string(),
                false,
            ),
            (
                "unset-openssh-yes",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking yes\\n'; exit 0".to_string(),
                false,
            ),
            (
                "true",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking true\\n'; exit 0".to_string(),
                false,
            ),
            (
                "false",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking false\\n'; exit 0".to_string(),
                false,
            ),
            (
                "literal-no",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking no\\n'; exit 0".to_string(),
                false,
            ),
            (
                "accept-new",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking accept-new\\n'; exit 0".to_string(),
                false,
            ),
            (
                "missing",
                "ask",
                "printf 'hostname fakehost\\nport 22\\n'; exit 0".to_string(),
                false,
            ),
            (
                "unknown",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking bogus\\n'; exit 0".to_string(),
                false,
            ),
            ("ssh-g-failed", "ask", "exit 255".to_string(), false),
            (
                "malformed",
                "ask",
                "printf 'garbage-without-hostname\\n'; exit 0".to_string(),
                false,
            ),
            (
                "known-hosts-none",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nuserknownhostsfile none\\n'; exit 0".to_string(),
                false,
            ),
            (
                "known-hosts-devnull",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nuserknownhostsfile /dev/null\\n'; exit 0".to_string(),
                false,
            ),
            (
                "proxy-command",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nproxycommand ssh -W %%h:%%p jump\\n'; exit 0".to_string(),
                false,
            ),
            (
                "proxy-jump",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nproxyjump jump.internal\\n'; exit 0".to_string(),
                false,
            ),
            (
                "ask-control",
                "ask",
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nproxycommand none\\nproxyjump none\\n'; exit 0".to_string(),
                true,
            ),
        ];

        let mut executed = BTreeSet::new();
        for (case_id, libra_policy, ssh_g_body, expect_accept) in cases {
            let case_dir = root.path().join(case_id);
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let fallback_kh = case_dir.join("known_hosts");
            std::fs::write(&fallback_kh, sentinel).unwrap();
            let keyscan_marker = case_dir.join("keyscan.marker");

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                &ssh_g_body,
                "Host key verification failed.",
            );
            let keyscan_script = write_marker_keyscan_script(
                &case_dir,
                "keyscan.sh",
                &keyscan_line,
                &keyscan_marker,
            );

            let prompts = Arc::new(AtomicUsize::new(0));
            let prompts_clone = prompts.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: fallback_kh.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |_| {
                    prompts_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_strict_host_key_checking(libra_policy.to_string())
                .unwrap()
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);

            let result = client.discovery_reference(ServiceType::UploadPack).await;
            let attempts: usize = std::fs::read_to_string(&counter)
                .unwrap()
                .trim()
                .parse()
                .unwrap();

            if expect_accept {
                assert!(
                    result.is_ok(),
                    "case {case_id}: ask-control must accept and retry, got {:?}",
                    result.err()
                );
                assert_eq!(attempts, 2, "case {case_id}: must retry once after accept");
                assert!(keyscan_marker.exists(), "case {case_id}: keyscan must run");
                assert!(
                    prompts.load(Ordering::SeqCst) >= 1,
                    "case {case_id}: prompt must run"
                );
                let content = std::fs::read(&fallback_kh).unwrap();
                assert!(
                    content.starts_with(sentinel),
                    "case {case_id}: sentinel must be preserved"
                );
                assert!(
                    String::from_utf8_lossy(&content).contains(&keyscan_line),
                    "case {case_id}: accepted key must be appended"
                );
            } else {
                let err = result.expect_err(&format!("case {case_id}: must fail closed"));
                assert!(
                    git_error_is_host_key_untrusted(&err),
                    "case {case_id}: must preserve original untrusted error, got {err:?}"
                );
                assert_eq!(attempts, 1, "case {case_id}: must not retry discovery");
                assert!(
                    !keyscan_marker.exists(),
                    "case {case_id}: must not invoke keyscan"
                );
                assert_eq!(
                    prompts.load(Ordering::SeqCst),
                    0,
                    "case {case_id}: must not invoke prompt writer"
                );
                assert_eq!(
                    std::fs::read(&fallback_kh).unwrap().as_slice(),
                    sentinel,
                    "case {case_id}: known_hosts sentinel must be untouched"
                );
            }
            executed.insert(case_id);
        }

        let expected: BTreeSet<&str> = [
            "explicit-yes",
            "unset-openssh-yes",
            "true",
            "false",
            "literal-no",
            "accept-new",
            "missing",
            "unknown",
            "ssh-g-failed",
            "malformed",
            "known-hosts-none",
            "known-hosts-devnull",
            "proxy-command",
            "proxy-jump",
            "ask-control",
        ]
        .into_iter()
        .collect();
        assert_eq!(executed, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_g_oversized_output_fails_closed() {
        use std::{
            os::unix::fs::PermissionsExt,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let root = tempfile::tempdir().unwrap();
        let (key_type, blob, _) =
            generate_test_ssh_key(root.path(), "sshg_cap_ed25519", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let sentinel = b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelCap000000000000000000000=\n";

        // 1. at-limit: exact 65536 bytes on stdout and 65536 bytes on stderr must succeed.
        {
            let header = "hostname fakehost\nport 22\nstricthostkeychecking ask\n";
            let pad_len = SSH_STDERR_LIMIT - header.len();
            let mut at_limit_stdout = Vec::with_capacity(SSH_STDERR_LIMIT);
            at_limit_stdout.extend_from_slice(header.as_bytes());
            at_limit_stdout.resize(SSH_STDERR_LIMIT - 1, b'x');
            at_limit_stdout.push(b'\n');
            assert_eq!(at_limit_stdout.len(), SSH_STDERR_LIMIT);
            let out_file = root.path().join("sshg_at_limit.out");
            let err_file = root.path().join("sshg_at_limit.err");
            std::fs::write(&out_file, &at_limit_stdout).unwrap();
            std::fs::write(&err_file, vec![b'e'; SSH_STDERR_LIMIT]).unwrap();

            let script = root.path().join("sshg_at_limit.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ncat {out}\ncat {err} >&2\nexit 0\n",
                    out = shell_single_quote(out_file.to_str().unwrap()),
                    err = shell_single_quote(err_file.to_str().unwrap()),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(script)
                .with_idle_timeout(Duration::from_secs(5));
            let parsed = client
                .run_ssh_g()
                .await
                .expect("at-limit (65536 bytes) ssh -G must succeed");
            assert_eq!(parsed.host, "fakehost");
            assert!(parsed.allows_interactive_host_key_confirmation());
            let _ = pad_len;
        }

        // 2. limit+1 on stdout and limit+1 on stderr must fail closed, kill & reap child,
        // and prevent keyscan/prompt/write/retry.
        for stream in ["stdout", "stderr"] {
            let case_dir = root.path().join(format!("sshg_over_{stream}"));
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let pid_file = case_dir.join("child.pid");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let keyscan_marker = case_dir.join("keyscan.marker");
            let over_file = case_dir.join("over.bin");
            let mut over_bytes =
                b"hostname fakehost\nport 22\nstricthostkeychecking ask\n".to_vec();
            over_bytes.resize(SSH_STDERR_LIMIT + 1, b'A');
            std::fs::write(&over_file, &over_bytes).unwrap();

            let emit_cmd = if stream == "stdout" {
                format!(
                    "printf '%s' \"$$\" > {pid}; cat {over}; sleep 30; exit 0",
                    pid = shell_single_quote(pid_file.to_str().unwrap()),
                    over = shell_single_quote(over_file.to_str().unwrap()),
                )
            } else {
                format!(
                    "printf '%s' \"$$\" > {pid}; printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; cat {over} >&2; sleep 30; exit 0",
                    pid = shell_single_quote(pid_file.to_str().unwrap()),
                    over = shell_single_quote(over_file.to_str().unwrap()),
                )
            };

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                &emit_cmd,
                "Host key verification failed.",
            );
            let keyscan_script = write_marker_keyscan_script(
                &case_dir,
                "keyscan.sh",
                &keyscan_line,
                &keyscan_marker,
            );
            let prompts = Arc::new(AtomicUsize::new(0));
            let prompts_clone = prompts.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |_| {
                    prompts_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(Duration::from_secs(5));

            let err = client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect_err("oversized ssh -G must fail closed");
            assert!(
                git_error_is_host_key_untrusted(&err),
                "ssh -G {stream} limit+1 must preserve untrusted error: {err:?}"
            );
            assert!(!keyscan_marker.exists(), "must not run keyscan");
            assert_eq!(prompts.load(Ordering::SeqCst), 0, "must not prompt");
            assert_eq!(
                std::fs::read(&known_hosts).unwrap().as_slice(),
                sentinel,
                "known_hosts sentinel must remain unchanged"
            );
            let attempts: usize = std::fs::read_to_string(&counter)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(attempts, 1, "must not retry discovery");

            let pid: u32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                !is_process_alive(pid),
                "oversized ssh -G child (pid {pid}) must be killed and reaped"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ssh_keyscan_validated_record_matrix() {
        use std::collections::BTreeSet;

        use base64::{Engine, engine::general_purpose::STANDARD};

        let root = tempfile::tempdir().unwrap();
        let mut executed = BTreeSet::new();

        // 5 valid algorithms verified against `ssh-keygen -E sha256 -lf`.
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "k_ed25519", "ed25519", None);
        let (rsa_type, rsa_blob, rsa_fp) =
            generate_test_ssh_key(root.path(), "k_rsa", "rsa", Some("2048"));
        let (p256_type, p256_blob, p256_fp) =
            generate_test_ssh_key(root.path(), "k_p256", "ecdsa", Some("256"));
        let (p384_type, p384_blob, p384_fp) =
            generate_test_ssh_key(root.path(), "k_p384", "ecdsa", Some("384"));
        let (p521_type, p521_blob, p521_fp) =
            generate_test_ssh_key(root.path(), "k_p521", "ecdsa", Some("521"));

        for (case_id, expected_alg, blob, expected_fp) in [
            (
                "valid-ed25519",
                ed_type.as_str(),
                ed_blob.as_str(),
                ed_fp.as_str(),
            ),
            (
                "valid-rsa",
                rsa_type.as_str(),
                rsa_blob.as_str(),
                rsa_fp.as_str(),
            ),
            (
                "valid-p256",
                p256_type.as_str(),
                p256_blob.as_str(),
                p256_fp.as_str(),
            ),
            (
                "valid-p384",
                p384_type.as_str(),
                p384_blob.as_str(),
                p384_fp.as_str(),
            ),
            (
                "valid-p521",
                p521_type.as_str(),
                p521_blob.as_str(),
                p521_fp.as_str(),
            ),
        ] {
            let line = format!("example.com {expected_alg} {blob}");
            let parsed = parse_validated_keyscan_line(&line)
                .unwrap_or_else(|| panic!("case {case_id} must parse cleanly"));
            assert_eq!(parsed.algorithm, expected_alg);
            assert_eq!(parsed.blob_b64, blob);
            assert_eq!(parsed.fingerprint, expected_fp);
            executed.insert(case_id);
        }

        // invalid-base64
        assert!(parse_validated_keyscan_line("example.com ssh-ed25519 !!!not-base64!!!").is_none());
        executed.insert("invalid-base64");

        // truncated
        let ed_raw = STANDARD.decode(&ed_blob).unwrap();
        let truncated_b64 = STANDARD.encode(&ed_raw[..ed_raw.len() - 4]);
        assert!(
            parse_validated_keyscan_line(&format!("example.com ssh-ed25519 {truncated_b64}"))
                .is_none()
        );
        executed.insert("truncated");

        // type-mismatch (outer algorithm disagrees with inner wire blob)
        assert!(parse_validated_keyscan_line(&format!("example.com ssh-rsa {ed_blob}")).is_none());
        executed.insert("type-mismatch");

        // unsupported (valid wire-encoded FIDO/SK key not in the 5 allowed host-key types)
        let sk_key = ssh_key::PublicKey::from(ssh_key::public::KeyData::SkEd25519(
            ssh_key::public::SkEd25519::new(ssh_key::public::Ed25519PublicKey([7u8; 32]), "ssh:"),
        ));
        let sk_b64 = STANDARD.encode(sk_key.to_bytes().unwrap());
        assert!(
            parse_validated_keyscan_line(&format!(
                "example.com sk-ssh-ed25519@openssh.com {sk_b64}"
            ))
            .is_none()
        );
        executed.insert("unsupported");

        // malicious-algorithm
        assert!(
            parse_validated_keyscan_line(&format!("example.com ssh-ed25519\x1b[31mFAKE {ed_blob}"))
                .is_none()
        );
        assert!(parse_validated_keyscan_line(&format!("example.com evil-alg {ed_blob}")).is_none());
        executed.insert("malicious-algorithm");

        // extra-data (both trailing bytes inside wire blob and trailing extra line token)
        let mut extra_raw = ed_raw.clone();
        extra_raw.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let extra_b64 = STANDARD.encode(&extra_raw);
        assert!(
            parse_validated_keyscan_line(&format!("example.com ssh-ed25519 {extra_b64}")).is_none()
        );
        assert!(
            parse_validated_keyscan_line(&format!(
                "example.com ssh-ed25519 {ed_blob} trailing-extra"
            ))
            .is_none()
        );
        executed.insert("extra-data");

        let expected: BTreeSet<&str> = [
            "valid-ed25519",
            "valid-rsa",
            "valid-p256",
            "valid-p384",
            "valid-p521",
            "invalid-base64",
            "truncated",
            "type-mismatch",
            "unsupported",
            "malicious-algorithm",
            "extra-data",
        ]
        .into_iter()
        .collect();
        assert_eq!(executed, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_keyscan_oversized_output_fails_closed() {
        use std::{
            os::unix::fs::PermissionsExt,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let root = tempfile::tempdir().unwrap();
        let (key_type, blob, expected_fp) =
            generate_test_ssh_key(root.path(), "ks_cap_ed25519", "ed25519", None);
        let keyscan_line = format!("fakehost {key_type} {blob}\n");
        let sentinel = b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelKs0000000000000000000000=\n";

        // 1. at-limit: exact 65536 bytes stdout + 65536 bytes stderr succeeds.
        {
            let pad_comment_len = SSH_STDERR_LIMIT - keyscan_line.len();
            let mut at_limit_stdout = Vec::with_capacity(SSH_STDERR_LIMIT);
            at_limit_stdout.push(b'#');
            at_limit_stdout.resize(pad_comment_len - 1, b'c');
            at_limit_stdout.push(b'\n');
            at_limit_stdout.extend_from_slice(keyscan_line.as_bytes());
            assert_eq!(at_limit_stdout.len(), SSH_STDERR_LIMIT);
            let out_file = root.path().join("ks_at_limit.out");
            let err_file = root.path().join("ks_at_limit.err");
            std::fs::write(&out_file, &at_limit_stdout).unwrap();
            std::fs::write(&err_file, vec![b'e'; SSH_STDERR_LIMIT]).unwrap();

            let script = root.path().join("ks_at_limit.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ncat {out}\ncat {err} >&2\nexit 0\n",
                    out = shell_single_quote(out_file.to_str().unwrap()),
                    err = shell_single_quote(err_file.to_str().unwrap()),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let confirmation = HostKeyConfirmation {
                known_hosts_path: root.path().join("kh"),
                keyscan_command: Some(script),
                read_answer: Box::new(|| Ok("no\n".to_string())),
                write_prompt: Box::new(|_| Ok(())),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_idle_timeout(Duration::from_secs(5));
            let target = ResolvedSshTarget {
                host: "fakehost".to_string(),
                port: 22,
                host_key_alias: None,
                known_hosts: KnownHostsDestination::Unconfigured,
                strict_host_key_checking: Some(OpenSshStrictHostKeyChecking::Ask),
                proxy_active: false,
            };
            let parsed = client
                .run_ssh_keyscan(&confirmation, &target)
                .await
                .expect("at-limit (65536 bytes) keyscan must succeed");
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].fingerprint, expected_fp);
        }

        // 2. limit+1 stdout and limit+1 stderr fail closed, kill & reap child.
        for stream in ["stdout", "stderr"] {
            let case_dir = root.path().join(format!("ks_over_{stream}"));
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let pid_file = case_dir.join("ks.pid");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let over_file = case_dir.join("over.bin");
            let mut over_bytes = keyscan_line.as_bytes().to_vec();
            over_bytes.resize(SSH_STDERR_LIMIT + 1, b'Z');
            std::fs::write(&over_file, &over_bytes).unwrap();

            let ks_script = case_dir.join("keyscan.sh");
            let ks_body = if stream == "stdout" {
                format!(
                    "#!/bin/sh\nprintf '%s' \"$$\" > {pid}\ncat {over}\nsleep 30\nexit 0\n",
                    pid = shell_single_quote(pid_file.to_str().unwrap()),
                    over = shell_single_quote(over_file.to_str().unwrap()),
                )
            } else {
                format!(
                    "#!/bin/sh\nprintf '%s' \"$$\" > {pid}\nprintf '%s' {valid}\ncat {over} >&2\nsleep 30\nexit 0\n",
                    pid = shell_single_quote(pid_file.to_str().unwrap()),
                    valid = shell_single_quote(&keyscan_line),
                    over = shell_single_quote(over_file.to_str().unwrap()),
                )
            };
            std::fs::write(&ks_script, ks_body).unwrap();
            std::fs::set_permissions(&ks_script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
                "Host key verification failed.",
            );
            let prompts = Arc::new(AtomicUsize::new(0));
            let prompts_clone = prompts.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(ks_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |_| {
                    prompts_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(Duration::from_secs(5));

            let err = client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect_err("oversized keyscan must fail closed");
            assert!(
                git_error_is_host_key_untrusted(&err),
                "keyscan {stream} limit+1 must preserve untrusted error: {err:?}"
            );
            assert_eq!(prompts.load(Ordering::SeqCst), 0, "must not prompt");
            assert_eq!(
                std::fs::read(&known_hosts).unwrap().as_slice(),
                sentinel,
                "known_hosts sentinel must be untouched"
            );
            let attempts: usize = std::fs::read_to_string(&counter)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(attempts, 1, "must not retry discovery");

            let pid: u32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(
                !is_process_alive(pid),
                "oversized keyscan child (pid {pid}) must be killed and reaped"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_tuple_binding_interaction() {
        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "bind_ed25519", "ed25519", None);
        let (ec_type, ec_blob, ec_fp) =
            generate_test_ssh_key(root.path(), "bind_p256", "ecdsa", Some("256"));
        let line_ed = format!("fakehost {ed_type} {ed_blob}");
        let line_ec = format!("fakehost {ec_type} {ec_blob}");
        let bad_front = "fakehost ssh-ed25519 !!!corrupt-front!!!";
        let bad_mid = format!("fakehost ssh-rsa {ed_blob}");
        let bad_back = "fakehost ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITruncated";

        for (order_id, raw_lines, expected_order) in [
            (
                "ed-then-ec",
                format!("{bad_front}\n{line_ed}\n{bad_mid}\n{line_ec}\n{bad_back}"),
                [
                    (ed_type.as_str(), ed_blob.as_str(), ed_fp.as_str()),
                    (ec_type.as_str(), ec_blob.as_str(), ec_fp.as_str()),
                ],
            ),
            (
                "ec-then-ed",
                format!("{bad_front}\n{line_ec}\n{bad_mid}\n{line_ed}\n{bad_back}"),
                [
                    (ec_type.as_str(), ec_blob.as_str(), ec_fp.as_str()),
                    (ed_type.as_str(), ed_blob.as_str(), ed_fp.as_str()),
                ],
            ),
        ] {
            let case_dir = root.path().join(order_id);
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let known_hosts = case_dir.join("known_hosts");
            let keyscan_marker = case_dir.join("ks.marker");

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
                "Host key verification failed.",
            );
            let keyscan_script =
                write_marker_keyscan_script(&case_dir, "keyscan.sh", &raw_lines, &keyscan_marker);
            let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
            let prompt_clone = prompt.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |text| {
                    prompt_clone.lock().unwrap().push(text.to_string());
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect("accept must succeed");

            let prompt_text = prompt.lock().unwrap().join("");
            let first_line = format!(
                "{} key fingerprint is {}.",
                expected_order[0].0, expected_order[0].2
            );
            let second_line = format!(
                "{} key fingerprint is {}.",
                expected_order[1].0, expected_order[1].2
            );
            let idx0 = prompt_text
                .find(&first_line)
                .unwrap_or_else(|| panic!("{order_id}: missing {first_line} in {prompt_text}"));
            let idx1 = prompt_text
                .find(&second_line)
                .unwrap_or_else(|| panic!("{order_id}: missing {second_line} in {prompt_text}"));
            assert!(
                idx0 < idx1,
                "{order_id}: prompt must preserve candidate order"
            );
            assert!(
                !prompt_text.contains("ssh-rsa"),
                "{order_id}: invalid mismatched ssh-rsa must never appear in prompt"
            );

            let written_lines: Vec<String> = std::fs::read_to_string(&known_hosts)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                written_lines,
                vec![
                    format!("fakehost {} {}", expected_order[0].0, expected_order[0].1),
                    format!("fakehost {} {}", expected_order[1].0, expected_order[1].1),
                ],
                "{order_id}: written trust lines must match validated tuples exactly"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_scanned_metadata_safe() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "meta_ed25519", "ed25519", None);
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelMeta00000000000000000000=\n";

        // 1. Keyscan output containing ESC sequences, control chars, fake banners,
        // and malicious algorithms alongside one valid key: prompt & known_hosts
        // must only contain clean canonical output from the validated key.
        {
            let case_dir = root.path().join("meta_keyscan");
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let keyscan_marker = case_dir.join("ks.marker");

            let malicious_scan = format!(
                "# \x1b[31mFAKE BANNER\x1b[0m\n\
                 fakehost ssh-ed25519\x1b[2J {ed_blob}\n\
                 fakehost ssh-ed25519 {ed_blob}\x07\n\
                 fakehost ssh-ed25519 {ed_blob} FAKE_COMMENT\n\
                 fakehost {ed_type} {ed_blob}"
            );
            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
                "Host key verification failed.",
            );
            let keyscan_script = write_marker_keyscan_script(
                &case_dir,
                "keyscan.sh",
                &malicious_scan,
                &keyscan_marker,
            );
            let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
            let prompt_clone = prompt.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |text| {
                    prompt_clone.lock().unwrap().push(text.to_string());
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect("clean key in mixed scan must succeed");

            let prompt_text = prompt.lock().unwrap().join("");
            assert!(!prompt_text.contains('\x1b'), "prompt must contain no ESC");
            assert!(!prompt_text.contains('\x07'), "prompt must contain no BEL");
            assert!(
                !prompt_text.contains("FAKE BANNER") && !prompt_text.contains("FAKE_COMMENT"),
                "prompt must not replay untrusted banner/comments: {prompt_text}"
            );
            assert!(prompt_text.contains(&ed_fp));

            let content = std::fs::read_to_string(&known_hosts).unwrap();
            assert!(content.starts_with(std::str::from_utf8(sentinel).unwrap()));
            let appended = &content[sentinel.len()..];
            assert_eq!(appended, format!("fakehost {ed_type} {ed_blob}\n"));
        }

        // 2. Malicious resolved hostname / hostkeyalias tokens must fail closed
        // without prompting or writing known_hosts.
        for (idx, bad_alias) in [
            "*.evil.example",
            "host,other.example",
            "@cert-authority",
            "-oProxyCommand=id",
            "evil\x1b[31mhost",
            "evil host",
        ]
        .into_iter()
        .enumerate()
        {
            let case_dir = root.path().join(format!("meta_token_{idx}"));
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let keyscan_marker = case_dir.join("ks.marker");

            let ssh_g_body = format!(
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\nhostkeyalias %s\\n' {}; exit 0",
                shell_single_quote(bad_alias)
            );
            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                &ssh_g_body,
                "Host key verification failed.",
            );
            let keyscan_script = write_marker_keyscan_script(
                &case_dir,
                "keyscan.sh",
                &format!("fakehost {ed_type} {ed_blob}"),
                &keyscan_marker,
            );
            let prompts = Arc::new(AtomicUsize::new(0));
            let prompts_clone = prompts.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(|| Ok("yes\n".to_string())),
                write_prompt: Box::new(move |_| {
                    prompts_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            let err = client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect_err("unsafe host token must fail closed");
            assert!(
                git_error_is_host_key_untrusted(&err),
                "bad alias {bad_alias:?}: expected untrusted error, got {err:?}"
            );
            assert_eq!(prompts.load(Ordering::SeqCst), 0);
            assert!(!keyscan_marker.exists());
            assert_eq!(std::fs::read(&known_hosts).unwrap().as_slice(), sentinel);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_no_valid_candidates_never_prompts_or_writes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        std::fs::write(&ad, b"0000").unwrap();
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelNoValid00000000000000000=\n";
        std::fs::write(&known_hosts, sentinel).unwrap();
        let keyscan_marker = root.path().join("ks.marker");

        let invalid_only =
            "# comment only\nfakehost ssh-ed25519 !!!bad!!!\nfakehost ssh-rsa AAAATruncated\n";
        let ssh_script = write_custom_ssh_g_script(
            root.path(),
            "ssh.sh",
            &ad,
            &counter,
            "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
            "Host key verification failed.",
        );
        let keyscan_script =
            write_marker_keyscan_script(root.path(), "keyscan.sh", invalid_only, &keyscan_marker);
        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_clone = prompts.clone();
        let writes = Arc::new(AtomicUsize::new(0));
        let writes_clone = writes.clone();
        let confirmation = HostKeyConfirmation {
            known_hosts_path: known_hosts.clone(),
            keyscan_command: Some(keyscan_script),
            read_answer: Box::new(|| Ok("yes\n".to_string())),
            write_prompt: Box::new(move |_| {
                prompts_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            write_known_hosts: Box::new(move |path, entries| {
                writes_clone.fetch_add(1, Ordering::SeqCst);
                append_known_hosts_entries(path, entries)
            }),
        };
        let client = SshClient::from_ssh_spec("git@fakehost:repo")
            .unwrap()
            .with_ssh_command(ssh_script)
            .with_host_key_confirmation(confirmation)
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        let err = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect_err("invalid-only candidates must fail closed");
        assert!(git_error_is_host_key_untrusted(&err));
        assert!(keyscan_marker.exists(), "keyscan should have run");
        assert_eq!(prompts.load(Ordering::SeqCst), 0, "must not prompt");
        assert_eq!(writes.load(Ordering::SeqCst), 0, "must not write trust");
        assert_eq!(
            std::fs::read(&known_hosts).unwrap().as_slice(),
            sentinel,
            "known_hosts sentinel must be untouched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_partial_write_error_never_retries() {
        use std::io::Write;

        let root = tempfile::tempdir().unwrap();
        let ad = root.path().join("ad");
        std::fs::write(&ad, b"0000").unwrap();
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelPartial00000000000000000=\n";
        std::fs::write(&known_hosts, sentinel).unwrap();
        let keyscan_marker = root.path().join("ks.marker");

        let (ed_type, ed_blob, _) =
            generate_test_ssh_key(root.path(), "partial_ed25519", "ed25519", None);
        let ssh_script = write_custom_ssh_g_script(
            root.path(),
            "ssh.sh",
            &ad,
            &counter,
            "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
            "Host key verification failed.",
        );
        let keyscan_script = write_marker_keyscan_script(
            root.path(),
            "keyscan.sh",
            &format!("fakehost {ed_type} {ed_blob}"),
            &keyscan_marker,
        );
        let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let prompts_clone = prompts.clone();
        let confirmation = HostKeyConfirmation {
            known_hosts_path: known_hosts.clone(),
            keyscan_command: Some(keyscan_script),
            read_answer: Box::new(|| Ok("yes\n".to_string())),
            write_prompt: Box::new(move |text| {
                prompts_clone.lock().unwrap().push(text.to_string());
                Ok(())
            }),
            write_known_hosts: Box::new(|path, entries| {
                let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
                if let Some(first) = entries.first() {
                    let prefix_len = first.len().min(16);
                    file.write_all(&first.as_bytes()[..prefix_len])?;
                }
                Err(io::Error::other("injected mid-append write failure"))
            }),
        };
        let client = SshClient::from_ssh_spec("git@fakehost:repo")
            .unwrap()
            .with_ssh_command(ssh_script)
            .with_host_key_confirmation(confirmation)
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        let err = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect_err("partial write I/O error must fail without claiming success");
        assert!(
            git_error_is_host_key_untrusted(&err),
            "must preserve original untrusted error: {err:?}"
        );
        let attempts: usize = std::fs::read_to_string(&counter)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            attempts, 1,
            "partial write failure must never retry connection"
        );
        let joined_prompts = prompts.lock().unwrap().join("");
        assert!(
            joined_prompts.contains("partial write")
                && joined_prompts.contains("Inspect the file manually")
                && joined_prompts.contains(&known_hosts.display().to_string()),
            "must warn user to inspect destination after write failure: {joined_prompts}"
        );
        let after = std::fs::read(&known_hosts).unwrap();
        assert!(
            after.starts_with(sentinel),
            "pre-existing sentinel bytes must never be deleted or overwritten"
        );
        assert!(
            after.len() > sentinel.len(),
            "test fixture actually injected a partial write"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_single_fingerprint_selects_only_matching_key() {
        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "sel_ed25519", "ed25519", None);
        let (ec_type, ec_blob, ec_fp) =
            generate_test_ssh_key(root.path(), "sel_p256", "ecdsa", Some("256"));
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelSingle000000000000000000=\n";
        let raw_scan = format!(
            "fakehost ssh-ed25519 !!!invalid-before!!!\n\
             fakehost {ed_type} {ed_blob}\n\
             fakehost {ec_type} {ec_blob}\n\
             fakehost ssh-rsa AAAATruncatedAfter"
        );

        let expected_ed_line = format!("fakehost {ed_type} {ed_blob}\n");
        let expected_ec_line = format!("fakehost {ec_type} {ec_blob}\n");

        for (case_id, answer, expected_line, absent_blob) in [
            (
                "select-first",
                format!("{ed_fp}\n"),
                expected_ed_line.as_str(),
                ec_blob.as_str(),
            ),
            (
                "select-second-no-prefix",
                format!("{}\n", ec_fp.strip_prefix("SHA256:").unwrap()),
                expected_ec_line.as_str(),
                ed_blob.as_str(),
            ),
        ] {
            let case_dir = root.path().join(case_id);
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let keyscan_marker = case_dir.join("ks.marker");

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
                "Host key verification failed.",
            );
            let keyscan_script =
                write_marker_keyscan_script(&case_dir, "keyscan.sh", &raw_scan, &keyscan_marker);
            let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
            let prompts_clone = prompts.clone();
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(move || Ok(answer.clone())),
                write_prompt: Box::new(move |text| {
                    prompts_clone.lock().unwrap().push(text.to_string());
                    Ok(())
                }),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .unwrap_or_else(|e| panic!("{case_id}: single-fp accept must succeed: {e:?}"));

            let prompt_text = prompts.lock().unwrap().join("");
            assert!(prompt_text.contains(&format!("{ed_type} key fingerprint is {ed_fp}.")));
            assert!(prompt_text.contains(&format!("{ec_type} key fingerprint is {ec_fp}.")));

            let actual = std::fs::read(&known_hosts).unwrap();
            let mut expected_bytes = sentinel.to_vec();
            expected_bytes.extend_from_slice(expected_line.as_bytes());
            assert_eq!(
                actual, expected_bytes,
                "{case_id}: known_hosts must preserve sentinel and append ONLY the selected key"
            );
            assert!(
                !String::from_utf8_lossy(&actual).contains(absent_blob),
                "{case_id}: unselected key must not be written"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_unmatched_fingerprint_does_not_write_trust() {
        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "unmatch_ed25519", "ed25519", None);
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelUnmatch00000000000000000=\n";

        // Flip case of the first ASCII alphabetic char in the Base64 body.
        let fp_body = ed_fp.strip_prefix("SHA256:").unwrap();
        let flipped_body: String = {
            let mut flipped = false;
            fp_body
                .chars()
                .map(|c| {
                    if !flipped && c.is_ascii_alphabetic() {
                        flipped = true;
                        if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else {
                            c.to_ascii_lowercase()
                        }
                    } else {
                        c
                    }
                })
                .collect()
        };
        assert_ne!(flipped_body, fp_body);

        for (case_id, bad_answer) in [
            ("case-flipped-body", format!("SHA256:{flipped_body}\n")),
            (
                "unknown-fingerprint",
                "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n".to_string(),
            ),
            ("exhausted-retries", "not-a-valid-answer\n".to_string()),
        ] {
            let case_dir = root.path().join(case_id);
            std::fs::create_dir_all(&case_dir).unwrap();
            let ad = case_dir.join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let counter = case_dir.join("count");
            let known_hosts = case_dir.join("known_hosts");
            std::fs::write(&known_hosts, sentinel).unwrap();
            let keyscan_marker = case_dir.join("ks.marker");

            let ssh_script = write_custom_ssh_g_script(
                &case_dir,
                "ssh.sh",
                &ad,
                &counter,
                "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
                "Host key verification failed.",
            );
            let keyscan_script = write_marker_keyscan_script(
                &case_dir,
                "keyscan.sh",
                &format!("fakehost {ed_type} {ed_blob}"),
                &keyscan_marker,
            );
            let confirmation = HostKeyConfirmation {
                known_hosts_path: known_hosts.clone(),
                keyscan_command: Some(keyscan_script),
                read_answer: Box::new(move || Ok(bad_answer.clone())),
                write_prompt: Box::new(|_| Ok(())),
                write_known_hosts: Box::new(append_known_hosts_entries),
            };
            let client = SshClient::from_ssh_spec("git@fakehost:repo")
                .unwrap()
                .with_ssh_command(ssh_script)
                .with_host_key_confirmation(confirmation)
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            let err = client
                .discovery_reference(ServiceType::UploadPack)
                .await
                .expect_err(&format!("{case_id}: unmatched answer must fail closed"));
            assert!(
                git_error_is_host_key_untrusted(&err),
                "{case_id}: expected untrusted error, got {err:?}"
            );
            assert_eq!(
                std::fs::read(&known_hosts).unwrap().as_slice(),
                sentinel,
                "{case_id}: known_hosts sentinel must be unchanged"
            );
            let attempts: usize = std::fs::read_to_string(&counter)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert_eq!(attempts, 1, "{case_id}: must not retry discovery");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_key_yes_trusts_all_displayed_valid_keys() {
        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "all_ed25519", "ed25519", None);
        let (rsa_type, rsa_blob, rsa_fp) =
            generate_test_ssh_key(root.path(), "all_rsa", "rsa", Some("2048"));
        let (ec_type, ec_blob, ec_fp) =
            generate_test_ssh_key(root.path(), "all_p256", "ecdsa", Some("256"));
        let sentinel = b"existing.host ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelAllKeys00000000000000000=\n";

        let ad = root.path().join("ad");
        std::fs::write(&ad, b"0000").unwrap();
        let counter = root.path().join("count");
        let known_hosts = root.path().join("known_hosts");
        std::fs::write(&known_hosts, sentinel).unwrap();
        let keyscan_marker = root.path().join("ks.marker");

        // Duplicate ed25519 + invalid before/after must be deduplicated & filtered.
        let raw_scan = format!(
            "fakehost ssh-ed25519 !!!invalid-before!!!\n\
             fakehost {ed_type} {ed_blob}\n\
             fakehost {rsa_type} {rsa_blob}\n\
             fakehost {ed_type} {ed_blob}\n\
             fakehost {ec_type} {ec_blob}\n\
             fakehost ssh-rsa AAAATruncated"
        );
        let ssh_script = write_custom_ssh_g_script(
            root.path(),
            "ssh.sh",
            &ad,
            &counter,
            "printf 'hostname fakehost\\nport 22\\nstricthostkeychecking ask\\n'; exit 0",
            "Host key verification failed.",
        );
        let keyscan_script =
            write_marker_keyscan_script(root.path(), "keyscan.sh", &raw_scan, &keyscan_marker);
        let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let prompts_clone = prompts.clone();
        let confirmation = HostKeyConfirmation {
            known_hosts_path: known_hosts.clone(),
            keyscan_command: Some(keyscan_script),
            read_answer: Box::new(|| Ok("yes\n".to_string())),
            write_prompt: Box::new(move |text| {
                prompts_clone.lock().unwrap().push(text.to_string());
                Ok(())
            }),
            write_known_hosts: Box::new(append_known_hosts_entries),
        };
        let client = SshClient::from_ssh_spec("git@fakehost:repo")
            .unwrap()
            .with_ssh_command(ssh_script)
            .with_host_key_confirmation(confirmation)
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("yes must accept all displayed valid keys and retry");

        let prompt_text = prompts.lock().unwrap().join("");
        assert!(
            prompt_text.contains("trust all displayed keys"),
            "prompt must explicitly state yes trusts all displayed keys: {prompt_text}"
        );
        assert_eq!(prompt_text.matches(&ed_fp).count(), 1);
        assert_eq!(prompt_text.matches(&rsa_fp).count(), 1);
        assert_eq!(prompt_text.matches(&ec_fp).count(), 1);

        let actual = std::fs::read(&known_hosts).unwrap();
        let mut expected = sentinel.to_vec();
        expected.extend_from_slice(
            format!(
                "fakehost {ed_type} {ed_blob}\nfakehost {rsa_type} {rsa_blob}\nfakehost {ec_type} {ec_blob}\n"
            )
            .as_bytes(),
        );
        assert_eq!(
            actual, expected,
            "yes must preserve sentinel and append each displayed valid candidate exactly once"
        );
    }

    #[cfg(unix)]
    #[test]
    fn host_key_ambiguous_fingerprint_rejected() {
        let root = tempfile::tempdir().unwrap();
        let (ed_type, ed_blob, ed_fp) =
            generate_test_ssh_key(root.path(), "ambig_ed25519", "ed25519", None);

        // 1. Identical duplicate lines are deduplicated first, so unique fingerprint works.
        let dup_output = format!("fakehost {ed_type} {ed_blob}\nfakehost {ed_type} {ed_blob}\n");
        let deduped = parse_validated_keyscan_output(&dup_output);
        assert_eq!(deduped.len(), 1);
        assert_eq!(
            resolve_host_key_answer(&ed_fp, &deduped),
            HostKeySelection::Single(0)
        );

        // 2. Two distinct candidates injected with the same fingerprint in a pure
        // selector fixture must reject single-fingerprint input as Ambiguous.
        let ambiguous_candidates = vec![
            ValidatedHostKey {
                algorithm: "ssh-ed25519",
                blob_b64: "AAAAC3NzaC1lZDI1NTE5AAAAICandidateOne".to_string(),
                fingerprint: "SHA256:SharedMockDigest0123456789".to_string(),
            },
            ValidatedHostKey {
                algorithm: "ssh-rsa",
                blob_b64: "AAAAB3NzaC1yc2EAAAACandidateTwo".to_string(),
                fingerprint: "SHA256:SharedMockDigest0123456789".to_string(),
            },
        ];
        assert_eq!(
            resolve_host_key_answer("SHA256:SharedMockDigest0123456789", &ambiguous_candidates),
            HostKeySelection::Ambiguous
        );
        assert_eq!(
            resolve_host_key_answer("SharedMockDigest0123456789", &ambiguous_candidates),
            HostKeySelection::Ambiguous
        );
    }

    /// How the fake `ssh` answers `ssh -G` in the SSH-over-443 repair tests.
    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum FakeSshConfigResolution {
        /// Reports `ssh.github.com:443` once the block is in the config.
        HonorsBlock,
        /// Always reports `github.com:22`, as if an earlier entry won.
        IgnoresBlock,
        /// Already reports `ssh.github.com:443` before any edit.
        AlreadyMapped,
    }

    /// Fake `ssh` whose transport is cut before Git negotiation until the
    /// user's config maps GitHub to `ssh.github.com`. Every transport attempt
    /// appends one byte to `attempts`.
    #[cfg(unix)]
    fn write_port_443_repair_ssh_script(
        root: &std::path::Path,
        ad: &std::path::Path,
        config: &std::path::Path,
        attempts: &std::path::Path,
        resolution: FakeSshConfigResolution,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("port_443_repair_ssh.sh");
        let resolved = match resolution {
            FakeSshConfigResolution::HonorsBlock => {
                "if [ \"$mapped\" = 1 ]; then printf 'hostname ssh.github.com\\nport 443\\n'; else printf 'hostname github.com\\nport 22\\n'; fi"
            }
            FakeSshConfigResolution::IgnoresBlock => "printf 'hostname github.com\\nport 22\\n'",
            FakeSshConfigResolution::AlreadyMapped => {
                "printf 'hostname ssh.github.com\\nport 443\\n'"
            }
        };
        let text = format!(
            "#!/bin/sh\nset -eu\nmapped=0\nif [ -f {cfg} ] && grep -Fq 'Hostname ssh.github.com' {cfg}; then mapped=1; fi\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    {resolved}\n    exit 0\n  fi\ndone\nprintf x >> {attempts}\nif [ \"$mapped\" = 1 ]; then\n  cat {ad}\n  exit 0\nfi\nprintf '%s\\n' 'kex_exchange_identification: Connection closed by remote host' >&2\nexit 255\n",
            cfg = shell_single_quote(config.to_str().unwrap()),
            attempts = shell_single_quote(attempts.to_str().unwrap()),
            ad = shell_single_quote(ad.to_str().unwrap()),
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// Everything one SSH-over-443 repair test needs: a private `HOME`, the
    /// fake `ssh`, and the recorded prompt.
    #[cfg(unix)]
    struct Port443RepairFixture {
        _root: tempfile::TempDir,
        config: std::path::PathBuf,
        attempts: std::path::PathBuf,
        prompt: Arc<Mutex<Vec<String>>>,
        client: SshClient,
        _env: [crate::utils::test::ScopedEnvVar; 2],
    }

    #[cfg(unix)]
    impl Port443RepairFixture {
        fn new(
            spec: &str,
            resolution: FakeSshConfigResolution,
            answer: Option<&'static str>,
        ) -> Self {
            use crate::utils::test::ScopedEnvVar;
            let root = tempfile::tempdir().unwrap();
            let ad = root.path().join("ad");
            std::fs::write(&ad, b"0000").unwrap();
            let config = root.path().join(".ssh").join("config");
            let attempts = root.path().join("attempts");
            let script =
                write_port_443_repair_ssh_script(root.path(), &ad, &config, &attempts, resolution);
            let env = [
                ScopedEnvVar::set("LIBRA_SSH_COMMAND", &script),
                ScopedEnvVar::set("HOME", root.path()),
            ];
            let prompt = Arc::new(Mutex::new(Vec::<String>::new()));
            let mut client = SshClient::from_ssh_spec(spec)
                .unwrap()
                .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
            if let Some(answer) = answer {
                let recorded = prompt.clone();
                client = client.with_host_key_confirmation(HostKeyConfirmation {
                    known_hosts_path: root.path().join("known_hosts"),
                    keyscan_command: None,
                    read_answer: Box::new(move || Ok(answer.to_string())),
                    write_prompt: Box::new(move |text| {
                        recorded.lock().unwrap().push(text.to_string());
                        Ok(())
                    }),
                    write_known_hosts: Box::new(append_known_hosts_entries),
                });
            }
            Self {
                _root: root,
                config,
                attempts,
                prompt,
                client,
                _env: env,
            }
        }

        fn transport_attempts(&self) -> usize {
            std::fs::read(&self.attempts).map_or(0, |bytes| bytes.len())
        }

        fn prompt_text(&self) -> String {
            self.prompt.lock().unwrap().join("")
        }
    }

    #[cfg(unix)]
    fn assert_connection_closed(result: Result<DiscoveryResult, GitError>) {
        let error = result.expect_err("the cut connection must surface");
        let failure = git_error_ssh_connection_failed(&error)
            .unwrap_or_else(|| panic!("expected a typed connection failure, got: {error:?}"));
        assert_eq!(
            failure,
            SshConnectionFailed::new(SshConnectionFailureKind::ConnectionClosed)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn github_port_443_repair_accept_writes_config_and_retries() {
        let fixture = Port443RepairFixture::new(
            "git@github.com:owner/repo.git",
            FakeSshConfigResolution::HonorsBlock,
            Some("yes\n"),
        );

        let result = fixture
            .client
            .discovery_reference(ServiceType::UploadPack)
            .await;

        assert!(
            result.is_ok(),
            "accept must retry and succeed: {:?}",
            result.err()
        );
        assert_eq!(fixture.transport_attempts(), 2, "exactly one retry");
        let config = std::fs::read_to_string(&fixture.config).expect("ssh_config written");
        assert!(
            config.contains("Host github.com\n    Hostname ssh.github.com\n    Port 443\n"),
            "config must carry the GitHub block, got: {config}"
        );
        let prompt = fixture.prompt_text();
        assert!(
            prompt.contains("connection closed or reset before Git negotiation"),
            "prompt must name the failure: {prompt}"
        );
        assert!(
            prompt.contains(&fixture.config.display().to_string()),
            "prompt must name the file it will edit: {prompt}"
        );
        assert!(
            prompt.contains("retrying through ssh.github.com:443"),
            "the applied edit must be reported: {prompt}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn github_port_443_repair_decline_leaves_config_untouched() {
        let fixture = Port443RepairFixture::new(
            "git@github.com:owner/repo.git",
            FakeSshConfigResolution::HonorsBlock,
            Some("no\n"),
        );

        let result = fixture
            .client
            .discovery_reference(ServiceType::UploadPack)
            .await;

        assert_connection_closed(result);
        assert_eq!(fixture.transport_attempts(), 1, "a decline must not retry");
        assert!(
            !fixture.config.exists(),
            "a decline must not create the config"
        );
        assert!(fixture.prompt_text().contains("(yes/no)? "));

        // One command asks at most once, whatever the answer was.
        let again = fixture
            .client
            .discovery_reference(ServiceType::UploadPack)
            .await;
        assert_connection_closed(again);
        assert_eq!(
            fixture.prompt_text().matches("(yes/no)? ").count(),
            1,
            "the offer must not repeat"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn github_port_443_repair_rolls_back_an_overridden_block() {
        let fixture = Port443RepairFixture::new(
            "git@github.com:owner/repo.git",
            FakeSshConfigResolution::IgnoresBlock,
            Some("yes\n"),
        );
        let original = "Host *\n    Port 22\n";
        std::fs::create_dir_all(fixture.config.parent().unwrap()).unwrap();
        std::fs::write(&fixture.config, original).unwrap();

        let result = fixture
            .client
            .discovery_reference(ServiceType::UploadPack)
            .await;

        assert_connection_closed(result);
        assert_eq!(fixture.transport_attempts(), 1, "no retry on a dead edit");
        assert_eq!(
            std::fs::read_to_string(&fixture.config).unwrap(),
            original,
            "an overridden block must be removed again"
        );
        assert!(
            fixture.prompt_text().contains("was left unchanged"),
            "the rollback must be reported: {}",
            fixture.prompt_text()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn github_port_443_repair_is_not_offered_when_it_cannot_help() {
        // Already routed through ssh.github.com:443, a host that is not
        // GitHub, an explicit non-default port, and a non-interactive command.
        for (spec, resolution, answer) in [
            (
                "git@github.com:owner/repo.git",
                FakeSshConfigResolution::AlreadyMapped,
                Some("yes\n"),
            ),
            (
                "git@example.com:owner/repo.git",
                FakeSshConfigResolution::HonorsBlock,
                Some("yes\n"),
            ),
            (
                "ssh://git@github.com:2222/owner/repo.git",
                FakeSshConfigResolution::HonorsBlock,
                Some("yes\n"),
            ),
            (
                "git@github.com:owner/repo.git",
                FakeSshConfigResolution::HonorsBlock,
                None,
            ),
        ] {
            let fixture = Port443RepairFixture::new(spec, resolution, answer);

            let result = fixture
                .client
                .discovery_reference(ServiceType::UploadPack)
                .await;

            assert_connection_closed(result);
            assert_eq!(fixture.transport_attempts(), 1, "{spec}: no retry");
            assert!(
                !fixture.config.exists(),
                "{spec}: config must not be written"
            );
            assert_eq!(fixture.prompt_text(), "", "{spec}: nothing may be asked");
        }
    }

    #[cfg(unix)]
    fn escape_ext_template_arg(path: &std::path::Path) -> String {
        path.to_str()
            .expect("utf-8 test path")
            .replace('%', "%%")
            .replace(' ', "% ")
    }

    #[cfg(unix)]
    fn write_ext_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write ext test script");
        let mut perms = std::fs::metadata(&path)
            .expect("stat ext test script")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod ext test script");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_argv_keeps_semicolon_literal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file = tmp.path().join("argv.txt");
        let script = write_ext_test_script(
            tmp.path(),
            "record_argv.sh",
            &format!(
                "for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{}'; done",
                out_file.display()
            ),
        );
        let spec = format!("ext::{} foo;bar %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::UploadPack)
            .await
            .expect("spawn ext service");
        let output = child
            .child
            .wait_with_output()
            .await
            .expect("wait ext child");
        assert!(output.status.success(), "script should exit 0");

        let recorded = std::fs::read_to_string(&out_file).expect("read recorded argv");
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["foo;bar", "upload-pack"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_no_shell_side_effect() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pwned = tmp.path().join("pwned");
        let script = write_ext_test_script(tmp.path(), "noop.sh", "exit 0");
        let spec = format!(
            "ext::{} ;touch {}",
            escape_ext_template_arg(&script),
            escape_ext_template_arg(&pwned)
        );
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::UploadPack)
            .await
            .expect("spawn ext service");
        let output = child
            .child
            .wait_with_output()
            .await
            .expect("wait ext child");
        assert!(output.status.success(), "script should exit 0");
        assert!(
            !pwned.exists(),
            "shell metacharacters in ext:: template must not execute side effects"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_service_env_upload_pack() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file = tmp.path().join("env.txt");
        let script = write_ext_test_script(
            tmp.path(),
            "record_env.sh",
            &format!(
                "printf '%s' \"$GIT_EXT_SERVICE\" > '{}'",
                out_file.display()
            ),
        );
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::UploadPack)
            .await
            .expect("spawn upload-pack");
        let output = child.child.wait_with_output().await.expect("wait child");
        assert!(output.status.success());
        let recorded = std::fs::read_to_string(&out_file).expect("read env file");
        assert_eq!(recorded, "git-upload-pack");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_service_env_no_prefix_upload_pack() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file = tmp.path().join("env.txt");
        let script = write_ext_test_script(
            tmp.path(),
            "record_env.sh",
            &format!(
                "printf '%s' \"$GIT_EXT_SERVICE_NOPREFIX\" > '{}'",
                out_file.display()
            ),
        );
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::UploadPack)
            .await
            .expect("spawn upload-pack");
        let output = child.child.wait_with_output().await.expect("wait child");
        assert!(output.status.success());
        let recorded = std::fs::read_to_string(&out_file).expect("read env file");
        assert_eq!(recorded, "upload-pack");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_service_env_receive_pack() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file = tmp.path().join("env.txt");
        let script = write_ext_test_script(
            tmp.path(),
            "record_env.sh",
            &format!(
                "printf '%s' \"$GIT_EXT_SERVICE\" > '{}'",
                out_file.display()
            ),
        );
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::ReceivePack)
            .await
            .expect("spawn receive-pack");
        let output = child.child.wait_with_output().await.expect("wait child");
        assert!(output.status.success());
        let recorded = std::fs::read_to_string(&out_file).expect("read env file");
        assert_eq!(recorded, "git-receive-pack");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_service_env_no_prefix_receive_pack() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out_file = tmp.path().join("env.txt");
        let script = write_ext_test_script(
            tmp.path(),
            "record_env.sh",
            &format!(
                "printf '%s' \"$GIT_EXT_SERVICE_NOPREFIX\" > '{}'",
                out_file.display()
            ),
        );
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let child = client
            .spawn_service(ServiceType::ReceivePack)
            .await
            .expect("spawn receive-pack");
        let output = child.child.wait_with_output().await.expect("wait child");
        assert!(output.status.success());
        let recorded = std::fs::read_to_string(&out_file).expect("read env file");
        assert_eq!(recorded, "receive-pack");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_invalid_template_no_spawn() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sentinel = tmp.path().join("spawned");
        let script = write_ext_test_script(
            tmp.path(),
            "mark_spawned.sh",
            &format!("touch '{}'", sentinel.display()),
        );
        let spec = format!("ext::{} %z", escape_ext_template_arg(&script));
        let err = SshClient::from_ext_spec(&spec)
            .err()
            .expect("invalid ext:: template must fail before spawning");
        assert!(
            err.contains("unknown ext:: placeholder"),
            "unexpected error: {err}"
        );
        assert!(
            !sentinel.exists(),
            "invalid ext:: template must never spawn the child process"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_nonzero_child_exit_is_128() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = write_ext_test_script(tmp.path(), "fail_one.sh", "exit 1");
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let source = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect_err("child exiting 1 must fail discovery");
        let cli_error =
            crate::utils::error::CliError::from(crate::command::fetch::FetchError::Discovery {
                remote: "origin".to_string(),
                source,
            });
        assert_eq!(cli_error.exit_code(), 128);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cfp09_ssh_custom_upload_pack_forwarded_and_errors_cleanly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let args_log = tmp.path().join("ssh_args.log");
        let fake_ssh = write_ext_test_script(
            tmp.path(),
            "fake_ssh.sh",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf '0000'\n",
                args_log.display()
            ),
        );
        let client = SshClient::from_ssh_spec("ssh://git@example.com/org/repo.git")
            .expect("valid ssh url")
            .with_ssh_command(fake_ssh)
            .with_upload_pack(Some("/opt/custom/git-upload-pack".to_string()));
        let child = client
            .spawn_service(ServiceType::UploadPack)
            .await
            .expect("spawn custom upload-pack");
        let output = child.child.wait_with_output().await.expect("wait ssh");
        assert!(output.status.success());
        let recorded = std::fs::read_to_string(&args_log).expect("read ssh args");
        assert!(
            recorded.contains("'/opt/custom/git-upload-pack' 'org/repo.git'"),
            "expected single-quoted custom upload-pack remote command, got:\n{recorded}"
        );

        // Failing custom upload-pack over SSH surfaces a clean error.
        let fail_ssh = write_ext_test_script(
            tmp.path(),
            "fail_ssh.sh",
            "echo 'fatal: custom-upload-pack: command not found' >&2; exit 127",
        );
        let failing = SshClient::from_ssh_spec("ssh://git@example.com/org/repo.git")
            .expect("valid ssh url")
            .with_ssh_command(fail_ssh)
            .with_upload_pack(Some("missing-upload-pack".to_string()));
        let err = failing
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect_err("failing ssh upload-pack must error");
        let msg = err.to_string();
        assert!(
            msg.contains("command not found") || msg.contains("failed") || msg.contains("127"),
            "expected actionable error, got: {msg}"
        );
    }

    #[test]
    fn ssh_remote_command_quotes_custom_upload_and_receive_pack_and_rejects_injection() {
        assert_eq!(
            format_ssh_remote_command(ServiceType::UploadPack, None, "org/repo.git")
                .expect("default upload-pack"),
            "git-upload-pack 'org/repo.git'"
        );
        assert_eq!(
            format_ssh_remote_command(ServiceType::ReceivePack, None, "org/repo.git")
                .expect("default receive-pack"),
            "git-receive-pack 'org/repo.git'"
        );
        assert_eq!(
            format_ssh_remote_command(
                ServiceType::UploadPack,
                Some("/usr/bin/git upload-pack --strict"),
                "org/repo.git",
            )
            .expect("multi-word upload-pack"),
            "'/usr/bin/git' 'upload-pack' '--strict' 'org/repo.git'"
        );
        assert_eq!(
            format_ssh_remote_command(
                ServiceType::UploadPack,
                Some(r#"GIT_TRACE=1 '/opt/my bin/git-upload-pack' --opt="a b""#),
                "org/repo.git",
            )
            .expect("quoted env + args upload-pack"),
            "GIT_TRACE='1' '/opt/my bin/git-upload-pack' '--opt=a b' 'org/repo.git'"
        );

        for bad in [
            "",
            "   ",
            "git-upload-pack; id",
            "git-upload-pack | cat",
            "git-upload-pack && id",
            "git-upload-pack $(id)",
            "git-upload-pack `id`",
            "git-upload-pack \"$(id)\"",
            "git-upload-pack\nid",
            "git-upload-pack\rid",
            "git-upload-pack\0id",
            "git-upload-pack 'unterminated",
        ] {
            for svc in [ServiceType::UploadPack, ServiceType::ReceivePack] {
                let err = format_ssh_remote_command(svc, Some(bad), "org/repo.git")
                    .expect_err(&format!("must reject unsafe SSH service command: {bad:?}"));
                assert_eq!(err.kind(), ErrorKind::InvalidInput);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_spawn_service_rejects_injected_upload_pack_before_spawning_ssh() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sentinel = tmp.path().join("ssh_spawned");
        let fake_ssh = write_ext_test_script(
            tmp.path(),
            "fake_ssh.sh",
            &format!("touch '{}'\n", sentinel.display()),
        );
        let client = SshClient::from_ssh_spec("ssh://git@example.com/org/repo.git")
            .expect("valid ssh url")
            .with_ssh_command(fake_ssh)
            .with_upload_pack(Some("git-upload-pack; id".to_string()));
        let err = match client.spawn_service(ServiceType::UploadPack).await {
            Ok(_) => panic!("injected SSH upload-pack must fail before spawning"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            !sentinel.exists(),
            "ssh binary must not be spawned when upload-pack command fails validation"
        );
    }
}
