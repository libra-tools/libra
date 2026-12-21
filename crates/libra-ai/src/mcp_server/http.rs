//! Loopback Streamable HTTP transport for `libra agent mcp --transport http`
//! (plan-20261019 MC-13, MC-17, MC-14, ADR-MC-04, ADR-MC-07).
//!
//! Security and bounding invariants:
//! - Unix-only (`http_supported_on_platform`); refused with `LBR-CLI-002` elsewhere.
//! - Binds only literal loopback IP addresses (validated at parse time and again
//!   after `TcpListener::bind`); every accepted connection re-verifies loopback peer.
//! - Strict `Host` and `Origin` validation (403 on mismatch; prevents DNS rebinding).
//! - Constant-time SHA-256 comparison of `Authorization: Bearer` tokens (401 +
//!   `WWW-Authenticate: Bearer`; query tokens ignored; secret never logged).
//! - Crash-safe two-phase `--token-out` publishing/rotation guarded by a private
//!   advisory lock in the token file's canonical parent directory.
//! - HTTP/1.1 only (`hyper::server::conn::http1::Builder`), 10 s header read
//!   timeout, 10 s absolute body read deadline (408), 10 s response write
//!   deadline (capped to 2 s during shutdown), 256 KiB pre-buffer body limit
//!   (413), 64 read-phase connection permits (503 + `Retry-After: 1`), 16
//!   concurrent read execution slots + 64 bounded wait queue (503 +
//!   `Retry-After: 1`) held through response completion, and serial in-process
//!   + cross-process write execution.

#[cfg(any(unix, test))]
use std::{
    collections::HashMap,
    net::IpAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
#[cfg(unix)]
use std::{convert::Infallible, io::Write as _, pin::Pin};
use std::{fmt, net::SocketAddr, path::PathBuf, time::Duration};

#[cfg(unix)]
use axum::http::{Method, Request};
#[cfg(any(unix, test))]
use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Response, StatusCode, header},
};
#[cfg(unix)]
use hyper::body::{Body as _, Incoming};
#[cfg(any(unix, test))]
use serde::{Deserialize, Serialize};
#[cfg(any(unix, test))]
use serde_json::{Map, Value};
#[cfg(any(unix, test))]
use sha2::{Digest, Sha256};
#[cfg(any(unix, test))]
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
#[cfg(unix)]
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::Mutex as AsyncMutex};
#[cfg(unix)]
use zeroize::Zeroize;

use super::protocol::MAX_LINE_BYTES;
#[cfg(unix)]
use super::{
    lock::{PrivateLockError, PrivateLockGuard, acquire_private_lock_in_owned_dir},
    protocol::{JSONRPC_METHOD_NOT_FOUND, JSONRPC_PARSE_ERROR, Session},
    rate,
    session::{McpWriteSession, WriteSessionOpenError, with_write_cancel_gate},
    stdio::repository_id_for_storage,
};
#[cfg(any(unix, test))]
use super::{
    modern,
    protocol::{self, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST},
    session::WriteCancelGate,
};

/// Default loopback listen address (ephemeral port).
pub const HTTP_DEFAULT_LISTEN: &str = "127.0.0.1:0";

/// Single Streamable HTTP MCP endpoint path.
pub const HTTP_ENDPOINT_PATH: &str = "/mcp";

/// Maximum connections concurrently reading headers or request bodies (MC-13 AC-73).
pub const HTTP_MAX_READING_CONNECTIONS: usize = 64;

/// Maximum concurrent read/protocol executions (MC-17).
pub const HTTP_MAX_CONCURRENT_READS: usize = 16;

/// Maximum queued requests waiting for an execution slot (MC-17).
pub const HTTP_MAX_WAIT_QUEUE: usize = 64;

/// Total admitted in-flight + queued requests (16 active + 64 queued = 80).
pub const HTTP_MAX_ADMITTED_REQUESTS: usize = HTTP_MAX_CONCURRENT_READS + HTTP_MAX_WAIT_QUEUE;

/// Connection-layer HTTP/1.1 header read deadline (MC-13 AC-72).
pub const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Absolute deadline for receiving the entire HTTP request body after headers (MC-13 AC-70).
pub const HTTP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum duration allowed for writing and flushing an HTTP/1.1 response
/// after request handling finishes.
pub const HTTP_RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum remaining response-write grace window after SIGTERM/SIGINT starts
/// draining active connections.
#[cfg(unix)]
const HTTP_SHUTDOWN_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum accepted HTTP request body size (256 KiB; MC-13 AC-32).
pub const HTTP_MAX_BODY_BYTES: usize = MAX_LINE_BYTES;

/// Reserved filename prefix for token ownership lock and state files (MC-13 AC-69).
pub const TOKEN_RESERVED_PREFIX: &str = ".libra-mcp-token-";

/// Entropy size of each minted bearer token in bytes (256 bits = 64 hex chars).
#[cfg(unix)]
const TOKEN_RANDOM_BYTES: usize = 32;

#[cfg(unix)]
const RETRY_AFTER_SECONDS: &str = "1";

#[cfg(any(unix, test))]
const HEADER_MCP_PROTOCOL_VERSION: &str = "mcp-protocol-version";
#[cfg(any(unix, test))]
const HEADER_MCP_METHOD: &str = "mcp-method";
#[cfg(any(unix, test))]
const HEADER_MCP_NAME: &str = "mcp-name";

/// Pure platform gate for `--transport http` (MC-13 AC-3/4, ADR-MC-07, DEFER-MC-05).
pub const fn http_supported_on_platform(is_unix: bool) -> bool {
    is_unix
}

/// Errors produced when starting or running the MCP HTTP server.
#[derive(Debug)]
pub enum HttpServeError {
    /// Usage/policy error mapped to `LBR-CLI-002` (exit code 129).
    Usage(String),
    /// Fatal lock, token-file, bind, or I/O error (non-zero exit).
    Fatal(String),
}

impl fmt::Display for HttpServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Fatal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for HttpServeError {}

/// Configuration passed from `src/command/agent/mcp.rs` to [`serve_http`].
#[derive(Debug, Clone)]
pub struct HttpServeConfig {
    pub listen_addr: SocketAddr,
    pub token_out: PathBuf,
    pub allowed_hosts: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub actor: String,
    pub allow_write: bool,
    pub storage_path: PathBuf,
}

/// Parse `--listen <addr>` strictly as a literal loopback `SocketAddr`.
///
/// Hostnames (including `localhost:0`) and non-loopback IPs (such as `0.0.0.0:0`)
/// are refused so the server can never open a non-loopback listener (ADR-MC-07).
pub fn parse_loopback_listen_addr(raw: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw.parse().map_err(|_| {
        format!(
            "libra agent mcp: --listen '{raw}' must be a literal loopback IP:port (for example 127.0.0.1:0 or [::1]:8765); hostnames are rejected"
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "libra agent mcp: --listen '{raw}' must be a loopback address (127.0.0.0/8 or ::1)"
        ));
    }
    Ok(addr)
}

#[cfg(any(unix, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowedHost {
    host: String,
    port: Option<u16>,
}

#[cfg(any(unix, test))]
fn parse_allowed_hosts(raw_list: &[String]) -> Result<Vec<AllowedHost>, HttpServeError> {
    let mut parsed = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(HttpServeError::Usage(format!(
                "libra agent mcp: invalid --allowed-host value '{raw}'"
            )));
        }
        let Some((host, port)) = parse_host_header_value(trimmed) else {
            return Err(HttpServeError::Usage(format!(
                "libra agent mcp: invalid --allowed-host value '{raw}'"
            )));
        };
        parsed.push(AllowedHost {
            host: host.to_ascii_lowercase(),
            port,
        });
    }
    Ok(parsed)
}

#[cfg(any(unix, test))]
fn parse_allowed_origins(raw_list: &[String]) -> Result<Vec<String>, HttpServeError> {
    let mut parsed = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        let normalized = normalize_origin(raw).ok_or_else(|| {
            HttpServeError::Usage(format!(
                "libra agent mcp: invalid --allowed-origin value '{raw}'; expected scheme://host[:port]"
            ))
        })?;
        parsed.push(normalized);
    }
    Ok(parsed)
}

#[cfg(any(unix, test))]
fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    let url = url::Url::parse(trimmed).ok()?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    match url.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// Parse an HTTP `Host` header value into `(host_without_brackets, optional_port)`.
#[cfg(any(unix, test))]
fn parse_host_header_value(raw: &str) -> Option<(&str, Option<u16>)> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    if let Some(after_open) = raw.strip_prefix('[') {
        let close_idx = after_open.find(']')?;
        let ipv6_str = &after_open[..close_idx];
        let ip: std::net::Ipv6Addr = ipv6_str.parse().ok()?;
        let _ = ip;
        let rest = &after_open[close_idx + 1..];
        if rest.is_empty() {
            return Some((ipv6_str, None));
        }
        let port_str = rest.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((ipv6_str, Some(port)));
    }
    if let Some((host, port_str)) = raw.split_once(':') {
        if host.is_empty() || port_str.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    Some((raw, None))
}

#[cfg(any(unix, test))]
fn validate_host_header(headers: &HeaderMap, allowed_hosts: &[AllowedHost]) -> bool {
    let mut values = headers.get_all(header::HOST).iter();
    let Some(first) = values.next() else {
        return false;
    };
    // Reject duplicate Host headers to prevent smuggling.
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some((host, port)) = parse_host_header_value(raw.trim()) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && ip.is_loopback()
    {
        return true;
    }
    allowed_hosts.iter().any(|allowed| {
        allowed.host.eq_ignore_ascii_case(host)
            && match allowed.port {
                Some(required_port) => port == Some(required_port),
                None => true,
            }
    })
}

#[cfg(any(unix, test))]
fn validate_origin_header(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(first) = values.next() else {
        // Absence of Origin is allowed (non-browser clients).
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some(normalized) = normalize_origin(raw) else {
        return false;
    };
    allowed_origins.iter().any(|allowed| allowed == &normalized)
}

#[cfg(any(unix, test))]
fn constant_time_eq_32(lhs: &[u8; 32], rhs: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= std::hint::black_box(lhs[i] ^ rhs[i]);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(any(unix, test))]
fn verify_bearer_token(headers: &HeaderMap, expected_sha256: &[u8; 32]) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some((scheme, token)) = raw.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Bearer") || token.is_empty() {
        return false;
    }
    if token.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    constant_time_eq_32(&digest, expected_sha256)
}

/// Persisted state recording hashes of tokens published by this server for
/// crash-safe two-phase creation and rotation (MC-13 AC-54..63).
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct TokenState {
    current: Option<String>,
    pending: Option<String>,
}

/// Filesystem operations abstracted so AC-60 and AC-61 unit gates can assert
/// the exact durability ordering (`state(pending) -> tmp -> fsync -> link/rename -> fsync(dir) -> state(current)`).
#[cfg(any(unix, test))]
trait TokenFsOps {
    fn write_state_atomic(
        &mut self,
        dir: &Path,
        state_path: &Path,
        state: &TokenState,
    ) -> Result<(), String>;
    fn create_temp_token(&mut self, dir: &Path, content: &[u8]) -> Result<PathBuf, String>;
    fn fsync_file(&mut self, path: &Path) -> Result<(), String>;
    fn link_file(&mut self, src: &Path, dst: &Path) -> Result<(), String>;
    fn rename_file(&mut self, src: &Path, dst: &Path) -> Result<(), String>;
    fn fsync_dir(&mut self, dir: &Path) -> Result<(), String>;
    fn remove_file(&mut self, path: &Path) -> Result<(), String>;
}

#[cfg(unix)]
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

#[cfg(unix)]
fn random_hex(byte_len: usize) -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};

    let rng = SystemRandom::new();
    let mut buf = vec![0u8; byte_len];
    rng.fill(&mut buf)
        .map_err(|_| "OS CSPRNG failed to generate token bytes".to_string())?;
    let encoded = hex::encode(&buf);
    buf.zeroize();
    Ok(encoded)
}

#[cfg(any(unix, test))]
fn maybe_trigger_token_crash_point(point: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_MCP_TEST_TOKEN_CRASH_POINT")
            .ok()
            .as_deref()
            == Some(point)
    {
        std::process::exit(99);
    }
    let _ = point;
}

/// Execute the two-phase crash-safe token publish (first creation) or atomic
/// rotation sequence using `fs` (MC-13 AC-56..63).
#[cfg(any(unix, test))]
fn publish_or_rotate_token(
    fs: &mut dyn TokenFsOps,
    dir: &Path,
    state_path: &Path,
    token_path: &Path,
    existing_token_hash: Option<String>,
    new_token_content: &[u8],
    new_token_file_hash: &str,
) -> Result<(), String> {
    let is_rotation = existing_token_hash.is_some();
    let pending_state = TokenState {
        // Keep the verified hash currently on disk as `current` so even a
        // crash before `rename` preserves ownership recognition on restart.
        current: existing_token_hash,
        pending: Some(new_token_file_hash.to_string()),
    };
    fs.write_state_atomic(dir, state_path, &pending_state)?;

    if is_rotation {
        maybe_trigger_token_crash_point("rotate_before_rename");
        let tmp = fs.create_temp_token(dir, new_token_content)?;
        if let Err(err) = fs.fsync_file(&tmp) {
            let _ = fs.remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs.rename_file(&tmp, token_path) {
            let _ = fs.remove_file(&tmp);
            return Err(err);
        }
        fs.fsync_dir(dir)?;
        maybe_trigger_token_crash_point("rotate_after_rename");
    } else {
        maybe_trigger_token_crash_point("first_create_after_pending");
        let tmp = fs.create_temp_token(dir, new_token_content)?;
        if let Err(err) = fs.fsync_file(&tmp) {
            let _ = fs.remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs.link_file(&tmp, token_path) {
            let _ = fs.remove_file(&tmp);
            return Err(err);
        }
        fs.fsync_dir(dir)?;
        fs.remove_file(&tmp)?;
        maybe_trigger_token_crash_point("first_create_after_file");
    }

    let current_state = TokenState {
        current: Some(new_token_file_hash.to_string()),
        pending: None,
    };
    fs.write_state_atomic(dir, state_path, &current_state)?;
    Ok(())
}

#[cfg(unix)]
struct UnixTokenFs;

#[cfg(unix)]
impl UnixTokenFs {
    fn open_exclusive_0600(path: &Path) -> Result<std::fs::File, String> {
        use std::{
            fs::OpenOptions,
            os::unix::fs::{OpenOptionsExt, PermissionsExt},
        };

        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|err| format!("failed to create '{}': {err}", path.display()))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to chmod 0600 '{}': {err}", path.display()))?;
        Ok(file)
    }
}

#[cfg(unix)]
impl TokenFsOps for UnixTokenFs {
    fn write_state_atomic(
        &mut self,
        dir: &Path,
        state_path: &Path,
        state: &TokenState,
    ) -> Result<(), String> {
        let encoded = serde_json::to_vec(state)
            .map_err(|err| format!("failed to encode token state: {err}"))?;
        let suffix = random_hex(8)?;
        let tmp_path = dir.join(format!(
            "{TOKEN_RESERVED_PREFIX}tmp-{}-{suffix}.state",
            std::process::id()
        ));
        let mut file = Self::open_exclusive_0600(&tmp_path)?;
        let split = encoded.len() / 2;
        file.write_all(&encoded[..split]).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to write temp state '{}': {err}", tmp_path.display())
        })?;
        file.flush().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to flush temp state '{}': {err}", tmp_path.display())
        })?;
        maybe_trigger_token_crash_point("state_partial_write");
        file.write_all(&encoded[split..]).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!(
                "failed to finish temp state '{}': {err}",
                tmp_path.display()
            )
        })?;
        file.sync_all().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to fsync temp state '{}': {err}", tmp_path.display())
        })?;
        drop(file);
        std::fs::rename(&tmp_path, state_path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!(
                "failed to replace state file '{}': {err}",
                state_path.display()
            )
        })?;
        self.fsync_dir(dir)?;
        Ok(())
    }

    fn create_temp_token(&mut self, dir: &Path, content: &[u8]) -> Result<PathBuf, String> {
        let suffix = random_hex(8)?;
        let tmp_path = dir.join(format!(
            "{TOKEN_RESERVED_PREFIX}tmp-{}-{suffix}.tok",
            std::process::id()
        ));
        let mut file = Self::open_exclusive_0600(&tmp_path)?;
        let split = content.len() / 2;
        file.write_all(&content[..split]).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to write temp token '{}': {err}", tmp_path.display())
        })?;
        file.flush().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to flush temp token '{}': {err}", tmp_path.display())
        })?;
        maybe_trigger_token_crash_point("token_partial_write");
        file.write_all(&content[split..]).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!(
                "failed to finish temp token '{}': {err}",
                tmp_path.display()
            )
        })?;
        file.flush().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to flush temp token '{}': {err}", tmp_path.display())
        })?;
        Ok(tmp_path)
    }

    fn fsync_file(&mut self, path: &Path) -> Result<(), String> {
        use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|err| format!("failed to reopen '{}' for fsync: {err}", path.display()))?;
        file.sync_all()
            .map_err(|err| format!("failed to fsync '{}': {err}", path.display()))
    }

    fn link_file(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        std::fs::hard_link(src, dst).map_err(|err| {
            format!(
                "failed to publish token via link '{}' -> '{}': {err}",
                src.display(),
                dst.display()
            )
        })
    }

    fn rename_file(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        std::fs::rename(src, dst).map_err(|err| {
            format!(
                "failed to rotate token via rename '{}' -> '{}': {err}",
                src.display(),
                dst.display()
            )
        })
    }

    fn fsync_dir(&mut self, dir: &Path) -> Result<(), String> {
        use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};

        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
            .map_err(|err| {
                format!(
                    "failed to open directory '{}' for fsync: {err}",
                    dir.display()
                )
            })?;
        dir_file
            .sync_all()
            .map_err(|err| format!("failed to fsync directory '{}': {err}", dir.display()))
    }

    fn remove_file(&mut self, path: &Path) -> Result<(), String> {
        std::fs::remove_file(path).map_err(|err| {
            format!(
                "failed to remove temporary file '{}': {err}",
                path.display()
            )
        })
    }
}

#[cfg(unix)]
struct TokenOwnership {
    _lock: PrivateLockGuard,
    canonical_parent: PathBuf,
    token_path: PathBuf,
    state_path: PathBuf,
}

#[cfg(unix)]
fn acquire_token_ownership(
    token_out: &Path,
    storage_path: &Path,
) -> Result<TokenOwnership, HttpServeError> {
    use std::os::unix::ffi::OsStrExt;

    if token_out.as_os_str().is_empty() || token_out.as_os_str().as_bytes().ends_with(b"/") {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' must name a file, not a directory",
            token_out.display()
        )));
    }
    let Some(file_name) = token_out.file_name() else {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' must name a regular file",
            token_out.display()
        )));
    };
    if file_name
        .as_bytes()
        .starts_with(TOKEN_RESERVED_PREFIX.as_bytes())
    {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out filename '{}' must not start with reserved prefix '{TOKEN_RESERVED_PREFIX}'",
            file_name.to_string_lossy()
        )));
    }
    let raw_parent = match token_out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let canonical_parent = std::fs::canonicalize(raw_parent).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out parent directory '{}' is not accessible: {err}",
            raw_parent.display()
        ))
    })?;
    let canonical_storage = std::fs::canonicalize(storage_path).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: repository storage directory '{}' is not accessible: {err}",
            storage_path.display()
        ))
    })?;
    if canonical_parent.starts_with(&canonical_storage) {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' must not be placed inside the repository storage directory '{}'",
            token_out.display(),
            canonical_storage.display()
        )));
    }

    let name_hash = sha256_hex(file_name.as_bytes());
    let lock_file_name = format!("{TOKEN_RESERVED_PREFIX}{name_hash}.lock");
    let state_path = canonical_parent.join(format!("{TOKEN_RESERVED_PREFIX}{name_hash}.state"));
    let token_path = canonical_parent.join(file_name);

    let lock = acquire_private_lock_in_owned_dir(&canonical_parent, &lock_file_name, None)
        .map_err(|err| match err {
            PrivateLockError::Busy { path } => HttpServeError::Fatal(format!(
                "libra agent mcp: --token-out is already owned by another live server (lock '{}')",
                path.display()
            )),
            other => HttpServeError::Fatal(format!(
                "libra agent mcp: failed to secure --token-out lock: {other}"
            )),
        })?;

    Ok(TokenOwnership {
        _lock: lock,
        canonical_parent,
        token_path,
        state_path,
    })
}

#[cfg(unix)]
fn read_existing_token_state(state_path: &Path) -> Result<TokenState, HttpServeError> {
    use std::{
        fs::OpenOptions,
        io::Read as _,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(state_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TokenState::default());
        }
        Err(err) => {
            return Err(HttpServeError::Fatal(format!(
                "libra agent mcp: cannot read token state '{}': {err}",
                state_path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: cannot stat token state '{}': {err}",
            state_path.display()
        ))
    })?;
    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o077) != 0 {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: token state '{}' failed ownership/mode checks",
            state_path.display()
        )));
    }
    let mut raw = Vec::new();
    file.take(4096).read_to_end(&mut raw).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to read token state '{}': {err}",
            state_path.display()
        ))
    })?;
    serde_json::from_slice(&raw).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: token state '{}' is corrupt: {err}",
            state_path.display()
        ))
    })
}

/// Inspect `--token-out` before publishing or rotating. Returns `Ok(None)` when
/// the file does not exist (first create) or `Ok(Some(existing_sha256_hex))`
/// when an existing regular 0600 file owned by the current UID matches either
/// `current` or `pending` in `.state`. Any other state fails closed without
/// modifying `--token-out`.
#[cfg(unix)]
fn verify_existing_token_file(
    token_path: &Path,
    state: &TokenState,
) -> Result<Option<String>, HttpServeError> {
    use std::{
        fs::OpenOptions,
        io::Read as _,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    let sym_meta = match std::fs::symlink_metadata(token_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(HttpServeError::Fatal(format!(
                "libra agent mcp: cannot inspect --token-out '{}': {err}",
                token_path.display()
            )));
        }
    };
    if sym_meta.file_type().is_symlink() {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' must not be a symbolic link",
            token_path.display()
        )));
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(token_path)
        .map_err(|err| {
            HttpServeError::Fatal(format!(
                "libra agent mcp: cannot safely open existing --token-out '{}': {err}",
                token_path.display()
            ))
        })?;
    let meta = file.metadata().map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: cannot stat existing --token-out '{}': {err}",
            token_path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' exists and is not a regular file",
            token_path.display()
        )));
    }
    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: --token-out '{}' is owned by uid {}, expected {euid}",
            token_path.display(),
            meta.uid()
        )));
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o600 {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: existing --token-out '{}' has permissions 0o{mode:04o}; exact 0600 required",
            token_path.display()
        )));
    }

    // Bounded read: a token file minted by this server is 65 bytes (64 hex + '\n').
    let mut existing_bytes = Vec::new();
    file.take(257)
        .read_to_end(&mut existing_bytes)
        .map_err(|err| {
            HttpServeError::Fatal(format!(
                "libra agent mcp: failed to read existing --token-out '{}': {err}",
                token_path.display()
            ))
        })?;
    if existing_bytes.len() > 256 {
        existing_bytes.zeroize();
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: existing --token-out '{}' was not created by libra agent mcp (unexpected size); refusing to overwrite",
            token_path.display()
        )));
    }
    let existing_hash = sha256_hex(&existing_bytes);
    existing_bytes.zeroize();

    let matches_state = state.current.as_deref() == Some(existing_hash.as_str())
        || state.pending.as_deref() == Some(existing_hash.as_str());
    if !matches_state {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: existing --token-out '{}' does not match any token published by libra agent mcp; refusing to overwrite",
            token_path.display()
        )));
    }
    Ok(Some(existing_hash))
}

#[cfg(unix)]
struct HttpServerState {
    token_sha256: [u8; 32],
    allowed_hosts: Vec<AllowedHost>,
    allowed_origins: Vec<String>,
    read_phase_semaphore: Arc<Semaphore>,
    admission_semaphore: Arc<Semaphore>,
    exec_semaphore: Arc<Semaphore>,
    write_mutex: Arc<AsyncMutex<()>>,
    active_tasks: Arc<ActiveTaskCounter>,
    active_requests: Arc<ActiveRequestRegistry>,
    session_template: Session,
    hash_kind: git_internal::hash::HashKind,
}

/// JSON-RPC cancellation error code returned when an in-flight request is
/// cancelled via `notifications/cancelled`.
#[cfg(unix)]
const JSONRPC_REQUEST_CANCELLED: i64 = -32800;

#[cfg(any(unix, test))]
fn request_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(format!("n:{n}")),
        _ => None,
    }
}

#[cfg(any(unix, test))]
type ActiveRequestEntry = (
    u64,
    tokio::sync::watch::Sender<bool>,
    Option<Arc<WriteCancelGate>>,
);

/// Tracks active HTTP requests keyed by typed JSON-RPC request ID so
/// `notifications/cancelled` can deliver cancellation signals before replying
/// with `202 Accepted`.
#[cfg(any(unix, test))]
struct ActiveRequestRegistry {
    next_seq: AtomicU64,
    entries: Mutex<HashMap<String, Vec<ActiveRequestEntry>>>,
}

#[cfg(any(unix, test))]
impl ActiveRequestRegistry {
    fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn register(
        self: &Arc<Self>,
        id: &Value,
        write_gate: Option<Arc<WriteCancelGate>>,
    ) -> (RequestCancelGuard, tokio::sync::watch::Receiver<bool>) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let key = request_id_key(id);
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(ref k) = key {
            let mut map = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.entry(k.clone())
                .or_default()
                .push((seq, tx, write_gate));
        }
        (
            RequestCancelGuard {
                registry: Arc::clone(self),
                key,
                seq,
            },
            rx,
        )
    }

    fn cancel(&self, request_id: &Value) -> usize {
        let Some(key) = request_id_key(request_id) else {
            return 0;
        };
        let targets: Vec<(
            tokio::sync::watch::Sender<bool>,
            Option<Arc<WriteCancelGate>>,
        )> = {
            let map = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.get(&key)
                .map(|list| {
                    list.iter()
                        .map(|(_, tx, gate)| (tx.clone(), gate.clone()))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut cancelled = 0;
        for (tx, gate) in targets {
            // For write requests, only acknowledge cancellation when the gate
            // atomically transitions PENDING -> CANCELLED before the commit
            // boundary; once COMMITTING is entered, cancellation is ignored.
            if let Some(ref g) = gate
                && !g.try_cancel()
            {
                continue;
            }
            let _ = tx.send(true);
            cancelled += 1;
        }
        cancelled
    }
}

#[cfg(any(unix, test))]
struct RequestCancelGuard {
    registry: Arc<ActiveRequestRegistry>,
    key: Option<String>,
    seq: u64,
}

#[cfg(any(unix, test))]
impl Drop for RequestCancelGuard {
    fn drop(&mut self) {
        let Some(ref key) = self.key else {
            return;
        };
        let mut map = self
            .registry
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = map.get_mut(key) {
            list.retain(|(seq, _, _)| *seq != self.seq);
            if list.is_empty() {
                map.remove(key);
            }
        }
    }
}

/// On modern Streamable HTTP (`2026-07-28`), closing the HTTP connection while
/// a write request is still pre-commit triggers cancellation via the shared
/// [`WriteCancelGate`].
#[cfg(unix)]
struct DisconnectCancelGuard {
    gate: Arc<WriteCancelGate>,
    completed: bool,
}

#[cfg(unix)]
impl DisconnectCancelGuard {
    fn new(gate: Arc<WriteCancelGate>) -> Self {
        Self {
            gate,
            completed: false,
        }
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

#[cfg(unix)]
impl Drop for DisconnectCancelGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.gate.try_cancel();
        }
    }
}

#[cfg(unix)]
async fn wait_cancelled(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(unix)]
fn cancelled_http_response(id: Value) -> Response<Body> {
    json_response(
        StatusCode::OK,
        &protocol::jsonrpc_error(id, JSONRPC_REQUEST_CANCELLED, "Request cancelled"),
    )
}

/// Holds the active semaphore permit for an HTTP connection across its entire
/// lifetime: starts with a read-phase permit (64), and on admission atomically
/// swaps to an execution-admission permit (80) so the connection stays bounded
/// until Hyper finishes writing the response and closing the socket.
#[cfg(any(unix, test))]
#[derive(Clone)]
struct ConnectionPermitSlot(Arc<Mutex<Option<OwnedSemaphorePermit>>>);

#[cfg(any(unix, test))]
impl ConnectionPermitSlot {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self(Arc::new(Mutex::new(Some(permit))))
    }

    fn replace(&self, next: OwnedSemaphorePermit) {
        let previous = {
            let mut guard = self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.replace(next)
        };
        drop(previous);
    }
}

#[cfg(unix)]
enum BodyReadError {
    TooLarge,
    Io,
}

#[cfg(unix)]
async fn read_body_bounded(mut body: Incoming, max_bytes: usize) -> Result<Vec<u8>, BodyReadError> {
    let mut buf = Vec::new();
    loop {
        let next = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        match next {
            None => return Ok(buf),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    if buf.len().saturating_add(data.len()) > max_bytes {
                        return Err(BodyReadError::TooLarge);
                    }
                    buf.extend_from_slice(&data);
                }
            }
            Some(Err(_)) => return Err(BodyReadError::Io),
        }
    }
}

#[cfg(any(unix, test))]
fn empty_response(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[cfg(any(unix, test))]
fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .body(Body::from(bytes))
        .unwrap_or_else(|_| empty_response(status))
}

#[cfg(unix)]
fn retry_after_response(status: StatusCode, json_body: Option<&Value>) -> Response<Body> {
    let mut builder = Response::builder().status(status).header(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECONDS),
    );
    if let Some(value) = json_body {
        let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        builder = builder.header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        builder
            .body(Body::from(bytes))
            .unwrap_or_else(|_| empty_response(status))
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| empty_response(status))
    }
}

#[cfg(unix)]
fn unauthorized_response() -> Response<Body> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))
        .body(Body::empty())
        .unwrap_or_else(|_| empty_response(StatusCode::UNAUTHORIZED))
}

#[cfg(unix)]
fn method_not_allowed_response() -> Response<Body> {
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(header::ALLOW, HeaderValue::from_static("POST"))
        .body(Body::empty())
        .unwrap_or_else(|_| empty_response(StatusCode::METHOD_NOT_ALLOWED))
}

#[cfg(any(unix, test))]
enum HeaderExtract<'a> {
    Absent,
    Present(&'a str),
    Invalid,
}

#[cfg(any(unix, test))]
fn single_header_str<'a>(headers: &'a HeaderMap, name: &str) -> HeaderExtract<'a> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return HeaderExtract::Absent;
    };
    if iter.next().is_some() {
        return HeaderExtract::Invalid;
    }
    match first.to_str() {
        Ok(val) => HeaderExtract::Present(val),
        Err(_) => HeaderExtract::Invalid,
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteEra {
    Legacy,
    Modern,
}

#[cfg(unix)]
fn is_write_tool_call(allow_write: bool, method: &str, params: Option<&Value>) -> bool {
    if !allow_write || method != "tools/call" {
        return false;
    }
    let Some(name) = params
        .and_then(Value::as_object)
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    super::tools::registered_tools_for_mode(true)
        .into_iter()
        .any(|tool| tool.name == name && !tool.read_only)
}

#[cfg(unix)]
async fn handle_http_request(
    state: Arc<HttpServerState>,
    peer_addr: SocketAddr,
    permit_slot: ConnectionPermitSlot,
    req: Request<Incoming>,
) -> Response<Body> {
    if !peer_addr.ip().is_loopback() {
        return empty_response(StatusCode::FORBIDDEN);
    }

    let (parts, body) = req.into_parts();

    if !validate_host_header(&parts.headers, &state.allowed_hosts) {
        return empty_response(StatusCode::FORBIDDEN);
    }
    if !validate_origin_header(&parts.headers, &state.allowed_origins) {
        return empty_response(StatusCode::FORBIDDEN);
    }
    if !verify_bearer_token(&parts.headers, &state.token_sha256) {
        return unauthorized_response();
    }
    if parts.uri.path() != HTTP_ENDPOINT_PATH {
        return empty_response(StatusCode::NOT_FOUND);
    }
    if parts.method != Method::POST {
        return method_not_allowed_response();
    }

    if let Some(cl_val) = parts.headers.get(header::CONTENT_LENGTH)
        && let Ok(cl_str) = cl_val.to_str()
        && let Ok(cl) = cl_str.trim().parse::<usize>()
        && cl > HTTP_MAX_BODY_BYTES
    {
        return empty_response(StatusCode::PAYLOAD_TOO_LARGE);
    }

    // Read the complete body under a single absolute deadline while holding the
    // read-phase connection permit. Stalled/trickled bodies never acquire an
    // execution-admission slot (MC-13 AC-70/71/73).
    let body_bytes = match tokio::time::timeout(
        HTTP_BODY_READ_TIMEOUT,
        read_body_bounded(body, HTTP_MAX_BODY_BYTES),
    )
    .await
    {
        Err(_) => return empty_response(StatusCode::REQUEST_TIMEOUT),
        Ok(Err(BodyReadError::TooLarge)) => return empty_response(StatusCode::PAYLOAD_TOO_LARGE),
        Ok(Err(BodyReadError::Io)) => return empty_response(StatusCode::BAD_REQUEST),
        Ok(Ok(bytes)) => bytes,
    };

    // Transition from read-phase permit (64) to execution-admission permit
    // (16 active + 64 queued = 80). Keeping the admission permit in
    // `permit_slot` ensures the connection stays bounded until Hyper finishes
    // writing the response and closing the socket. Excess requests immediately
    // get 503 + Retry-After: 1 without consuming rate-limit tokens (MC-17).
    let Ok(admission_permit) = state.admission_semaphore.clone().try_acquire_owned() else {
        return retry_after_response(StatusCode::SERVICE_UNAVAILABLE, None);
    };
    permit_slot.replace(admission_permit);

    let span = protocol::request_span_for_bytes(
        &body_bytes,
        state.session_template.repository_id(),
        state.session_template.allow_write(),
    );
    let _entered = span.enter();

    let text = match std::str::from_utf8(&body_bytes) {
        Ok(text) => text,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &protocol::jsonrpc_error(
                    Value::Null,
                    JSONRPC_PARSE_ERROR,
                    "MCP message is not UTF-8 JSON",
                ),
            );
        }
    };
    let parsed: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &protocol::jsonrpc_error(
                    Value::Null,
                    JSONRPC_PARSE_ERROR,
                    "MCP message is not valid JSON",
                ),
            );
        }
    };
    if parsed.is_array() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "MCP JSON-RPC batches are not supported",
            ),
        );
    }
    let Some(message) = parsed.as_object() else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "MCP message must be a JSON object",
            ),
        );
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                protocol::request_id(message),
                JSONRPC_INVALID_REQUEST,
                "MCP message must set jsonrpc to \"2.0\"",
            ),
        );
    }

    // Notifications (messages without an `id` field) must name a valid MCP
    // `notifications/*` method; request-only methods without an `id` are
    // rejected with 400 Invalid Request.
    if !message.contains_key("id") {
        return handle_http_notification(&state.active_requests, &parts.headers, message);
    }

    let id = match protocol::request_id_checked(message) {
        Ok(id) => id,
        Err(err_resp) => return json_response(StatusCode::BAD_REQUEST, &err_resp),
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                id,
                JSONRPC_INVALID_REQUEST,
                "MCP request is missing a method string",
            ),
        );
    };
    let params = message.get("params");

    // Epoch-first routing (ADR-MC-04): route legacy vs modern BEFORE method dispatch.
    let era = match route_http_era(&parts.headers, &id, method, params) {
        Ok(era) => era,
        Err(resp) => return *resp,
    };

    if era == RouteEra::Modern
        && let Err(resp) = validate_modern_http_request(&parts.headers, &id, method, params)
    {
        return *resp;
    }

    // Release the tracing span guard across `.await` points; drop before awaits.
    drop(_entered);

    let is_tool_call = method == "tools/call";
    let is_write = is_write_tool_call(state.session_template.allow_write(), method, params);
    let method_owned = method.to_string();
    let params_owned = params.cloned();
    let write_cancel_gate = is_write.then(|| Arc::new(WriteCancelGate::new()));
    let (_cancel_guard, mut cancel_rx) = state
        .active_requests
        .register(&id, write_cancel_gate.clone());
    // Modern Streamable HTTP (2026-07-28) treats closing the client connection
    // before completion as cancellation of an in-flight pre-commit write.
    let mut disconnect_cancel = if era == RouteEra::Modern {
        write_cancel_gate.clone().map(DisconnectCancelGuard::new)
    } else {
        None
    };

    let response_value = if let Some(gate) = write_cancel_gate {
        let write_guard = tokio::select! {
            biased;
            () = wait_cancelled(&mut cancel_rx) => {
                if let Some(ref mut dc) = disconnect_cancel {
                    dc.disarm();
                }
                return cancelled_http_response(id);
            }
            guard = Arc::clone(&state.write_mutex).lock_owned() => guard,
        };
        if gate.is_cancelled() || *cancel_rx.borrow() {
            let _ = gate.try_cancel();
            if let Some(ref mut dc) = disconnect_cancel {
                dc.disarm();
            }
            return cancelled_http_response(id);
        }
        if !rate::try_acquire_tool_call() {
            if let Some(ref mut dc) = disconnect_cancel {
                dc.disarm();
            }
            return rate_limited_http_response(id, era);
        }
        let session = state.session_template.duplicate();
        let hash_kind = state.hash_kind;
        // Move BOTH the write mutex guard AND an active-task guard into the
        // worker thread so a client disconnect cannot release the write lock
        // early or allow SIGTERM draining (`wait_for_zero`) to exit while a
        // committed/committing mutation is still running.
        let worker_guard = state.active_tasks.enter();
        let worker_gate = Arc::clone(&gate);
        let worker_id = id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawn_res = std::thread::Builder::new()
            .name("mcp-http-write-exec".to_string())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let _worker_guard = worker_guard;
                let _write_guard = write_guard;
                git_internal::hash::set_hash_kind(hash_kind);
                let _span_guard = span.enter();
                let resp = with_write_cancel_gate(Arc::clone(&worker_gate), || {
                    if worker_gate.is_cancelled() {
                        return protocol::jsonrpc_error(
                            worker_id.clone(),
                            JSONRPC_REQUEST_CANCELLED,
                            "Request cancelled",
                        );
                    }
                    let out = match era {
                        RouteEra::Legacy => protocol::handle_stateless_legacy(
                            &session,
                            worker_id.clone(),
                            &method_owned,
                            params_owned.as_ref(),
                            Some(true),
                        ),
                        RouteEra::Modern => protocol::handle_stateless_modern(
                            &session,
                            worker_id.clone(),
                            &method_owned,
                            params_owned.as_ref(),
                            Some(true),
                        ),
                    };
                    if worker_gate.is_cancelled() {
                        protocol::jsonrpc_error(
                            worker_id,
                            JSONRPC_REQUEST_CANCELLED,
                            "Request cancelled",
                        )
                    } else {
                        out
                    }
                });
                let _ = tx.send(resp);
            });
        if spawn_res.is_err() {
            if let Some(ref mut dc) = disconnect_cancel {
                dc.disarm();
            }
            return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
        // Once the write worker has started, always await its authoritative
        // outcome rather than racing cancellation against `rx`: the worker
        // either observed CANCELLED before crossing `try_enter_commit()` (zero
        // mutation, returns `-32800`) or entered COMMITTING and returns the
        // real write result.
        let resp = match rx.await {
            Ok(resp) => resp,
            Err(_) => {
                if let Some(ref mut dc) = disconnect_cancel {
                    dc.disarm();
                }
                return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        if let Some(ref mut dc) = disconnect_cancel {
            dc.disarm();
        }
        resp
    } else {
        let exec_permit = tokio::select! {
            biased;
            () = wait_cancelled(&mut cancel_rx) => {
                return cancelled_http_response(id);
            }
            permit = state.exec_semaphore.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return retry_after_response(StatusCode::SERVICE_UNAVAILABLE, None),
            }
        };
        if *cancel_rx.borrow() {
            return cancelled_http_response(id);
        }
        if is_tool_call && !rate::try_acquire_tool_call() {
            return rate_limited_http_response(id, era);
        }
        if is_tool_call {
            let session = state.session_template.duplicate();
            let hash_kind = state.hash_kind;
            let worker_guard = state.active_tasks.enter();
            let worker_cancel_rx = cancel_rx.clone();
            let worker_id = id.clone();
            let join_handle = tokio::task::spawn_blocking(move || {
                let _worker_guard = worker_guard;
                let _exec_permit = exec_permit;
                if *worker_cancel_rx.borrow() {
                    return protocol::jsonrpc_error(
                        worker_id,
                        JSONRPC_REQUEST_CANCELLED,
                        "Request cancelled",
                    );
                }
                git_internal::hash::set_hash_kind(hash_kind);
                let _span_guard = span.enter();
                match era {
                    RouteEra::Legacy => protocol::handle_stateless_legacy(
                        &session,
                        worker_id,
                        &method_owned,
                        params_owned.as_ref(),
                        Some(true),
                    ),
                    RouteEra::Modern => protocol::handle_stateless_modern(
                        &session,
                        worker_id,
                        &method_owned,
                        params_owned.as_ref(),
                        Some(true),
                    ),
                }
            });
            tokio::select! {
                biased;
                () = wait_cancelled(&mut cancel_rx) => return cancelled_http_response(id),
                res = join_handle => match res {
                    Ok(resp) => resp,
                    Err(_) => return empty_response(StatusCode::INTERNAL_SERVER_ERROR),
                }
            }
        } else {
            let _exec_permit = exec_permit;
            let _span_guard = span.enter();
            match era {
                RouteEra::Legacy => protocol::handle_stateless_legacy(
                    &state.session_template,
                    id,
                    &method_owned,
                    params_owned.as_ref(),
                    None,
                ),
                RouteEra::Modern => protocol::handle_stateless_modern(
                    &state.session_template,
                    id,
                    &method_owned,
                    params_owned.as_ref(),
                    None,
                ),
            }
        }
    };

    let status = match era {
        RouteEra::Modern => match response_value
            .get("error")
            .and_then(|err| err.get("code"))
            .and_then(Value::as_i64)
        {
            Some(JSONRPC_METHOD_NOT_FOUND) => StatusCode::NOT_FOUND,
            Some(JSONRPC_INVALID_PARAMS)
            | Some(modern::JSONRPC_HEADER_MISMATCH)
            | Some(modern::JSONRPC_UNSUPPORTED_PROTOCOL_VERSION) => StatusCode::BAD_REQUEST,
            _ => StatusCode::OK,
        },
        RouteEra::Legacy => StatusCode::OK,
    };
    json_response(status, &response_value)
}

#[cfg(unix)]
fn rate_limited_http_response(id: Value, era: RouteEra) -> Response<Body> {
    let err_result = protocol::tool_error_result(
        "LBR-AGENT-029",
        "MCP tool call rate limit exceeded (10 calls/s, burst 20); retry shortly",
        true,
    );
    let decorated = match era {
        RouteEra::Modern => modern::decorate_modern_result(err_result),
        RouteEra::Legacy => err_result,
    };
    let body = protocol::jsonrpc_result(id, decorated);
    retry_after_response(StatusCode::TOO_MANY_REQUESTS, Some(&body))
}

#[cfg(any(unix, test))]
fn handle_http_notification(
    active_requests: &ActiveRequestRegistry,
    headers: &HeaderMap,
    message: &Map<String, Value>,
) -> Response<Body> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "MCP notification is missing a method string",
            ),
        );
    };
    if method.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "MCP notification method must not be empty",
            ),
        );
    }
    if !method.starts_with("notifications/") || method.len() == "notifications/".len() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &protocol::jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                &format!("MCP method '{method}' requires a request id"),
            ),
        );
    }
    let params = message.get("params");
    let body_meta_ver = modern::extract_meta_protocol_version(params);
    match single_header_str(headers, HEADER_MCP_PROTOCOL_VERSION) {
        HeaderExtract::Invalid => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &modern::header_mismatch_error(
                    Value::Null,
                    "invalid or duplicate MCP-Protocol-Version header",
                ),
            );
        }
        HeaderExtract::Present(hv) => {
            if let Some(bv) = body_meta_ver
                && bv != hv
            {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::header_mismatch_error(
                        Value::Null,
                        "MCP-Protocol-Version header does not match params._meta protocolVersion",
                    ),
                );
            }
            if modern::is_modern_version(hv) {
                if let Err(resp) =
                    validate_modern_http_request(headers, &Value::Null, method, params)
                {
                    return *resp;
                }
            } else if !modern::is_legacy_version(hv) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::unsupported_protocol_version_error(Value::Null, hv),
                );
            }
        }
        HeaderExtract::Absent => {
            if body_meta_ver.is_some() {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::header_mismatch_error(
                        Value::Null,
                        "MCP-Protocol-Version header is required for modern MCP requests",
                    ),
                );
            }
        }
    }

    if method == "notifications/cancelled"
        && let Some(req_id) = params
            .and_then(Value::as_object)
            .and_then(|p| p.get("requestId"))
    {
        if request_id_key(req_id).is_none() {
            return json_response(
                StatusCode::BAD_REQUEST,
                &protocol::jsonrpc_error(
                    Value::Null,
                    JSONRPC_INVALID_PARAMS,
                    "notifications/cancelled params.requestId must be a string or integer",
                ),
            );
        }
        active_requests.cancel(req_id);
    }

    empty_response(StatusCode::ACCEPTED)
}

#[cfg(unix)]
fn route_http_era(
    headers: &HeaderMap,
    id: &Value,
    method: &str,
    params: Option<&Value>,
) -> Result<RouteEra, Box<Response<Body>>> {
    let body_meta_ver = modern::extract_meta_protocol_version(params);
    match single_header_str(headers, HEADER_MCP_PROTOCOL_VERSION) {
        HeaderExtract::Invalid => Err(Box::new(json_response(
            StatusCode::BAD_REQUEST,
            &modern::header_mismatch_error(
                id.clone(),
                "invalid or duplicate MCP-Protocol-Version header",
            ),
        ))),
        HeaderExtract::Present(hv) => {
            if let Some(bv) = body_meta_ver
                && bv != hv
            {
                return Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::header_mismatch_error(
                        id.clone(),
                        "MCP-Protocol-Version header does not match params._meta protocolVersion",
                    ),
                )));
            }
            if modern::is_modern_version(hv) {
                Ok(RouteEra::Modern)
            } else if modern::is_legacy_version(hv) {
                Ok(RouteEra::Legacy)
            } else {
                Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::unsupported_protocol_version_error(id.clone(), hv),
                )))
            }
        }
        HeaderExtract::Absent => {
            if body_meta_ver.is_some() {
                return Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::header_mismatch_error(
                        id.clone(),
                        "MCP-Protocol-Version header is required when _meta declares a protocol version",
                    ),
                )));
            }
            if method == "initialize" {
                Ok(RouteEra::Legacy)
            } else {
                Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &protocol::jsonrpc_error(
                        id.clone(),
                        JSONRPC_INVALID_REQUEST,
                        "MCP-Protocol-Version header is required on non-initialize HTTP requests",
                    ),
                )))
            }
        }
    }
}

#[cfg(any(unix, test))]
fn validate_modern_http_request(
    headers: &HeaderMap,
    id: &Value,
    method: &str,
    params: Option<&Value>,
) -> Result<(), Box<Response<Body>>> {
    match single_header_str(headers, HEADER_MCP_METHOD) {
        HeaderExtract::Present(hdr_method) if hdr_method == method => {}
        HeaderExtract::Present(_) => {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &modern::header_mismatch_error(
                    id.clone(),
                    "Mcp-Method header does not match request body method",
                ),
            )));
        }
        HeaderExtract::Absent | HeaderExtract::Invalid => {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &modern::header_mismatch_error(
                    id.clone(),
                    "Mcp-Method header is required for modern MCP HTTP requests",
                ),
            )));
        }
    }

    if method == "tools/call" {
        let raw_name = match single_header_str(headers, HEADER_MCP_NAME) {
            HeaderExtract::Present(val) => val,
            HeaderExtract::Absent | HeaderExtract::Invalid => {
                return Err(Box::new(json_response(
                    StatusCode::BAD_REQUEST,
                    &modern::header_mismatch_error(
                        id.clone(),
                        "Mcp-Name header is required for modern tools/call HTTP requests",
                    ),
                )));
            }
        };
        let decoded_name = modern::decode_mcp_header_value(raw_name).map_err(|msg| {
            Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &modern::header_mismatch_error(id.clone(), msg),
            ))
        })?;
        let body_name = params
            .and_then(Value::as_object)
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str);
        if body_name != Some(decoded_name.as_str()) {
            return Err(Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &modern::header_mismatch_error(
                    id.clone(),
                    "Mcp-Name header does not match request body target name",
                ),
            )));
        }
    }

    if let Err(err_resp) = modern::validate_modern_meta(id, params) {
        return Err(Box::new(json_response(StatusCode::BAD_REQUEST, &err_resp)));
    }
    Ok(())
}

/// Write an immediate HTTP/1.1 `503 Service Unavailable` response when all 64
/// read-phase connection slots are occupied, then close the socket (MC-13 AC-73).
#[cfg(unix)]
async fn write_connection_busy_503(mut stream: tokio::net::TcpStream) {
    const BUSY_RESPONSE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        let _ = stream.write_all(BUSY_RESPONSE).await;
        let _ = stream.shutdown().await;
    })
    .await;
}

#[cfg(any(unix, test))]
struct ActiveTaskCounter {
    count: AtomicUsize,
    zero_notify: Notify,
}

#[cfg(any(unix, test))]
impl ActiveTaskCounter {
    fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            zero_notify: Notify::new(),
        }
    }

    fn enter(self: &Arc<Self>) -> ActiveTaskGuard {
        self.count.fetch_add(1, Ordering::SeqCst);
        ActiveTaskGuard(Arc::clone(self))
    }

    async fn wait_for_zero(&self) {
        loop {
            let notified = self.zero_notify.notified();
            tokio::pin!(notified);
            // Register the waiter BEFORE checking `count` so a concurrent last
            // `ActiveTaskGuard::drop` calling `notify_waiters()` cannot be missed.
            notified.as_mut().enable();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(any(unix, test))]
struct ActiveTaskGuard(Arc<ActiveTaskCounter>);

#[cfg(any(unix, test))]
impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.zero_notify.notify_waiters();
        }
    }
}

#[cfg(any(unix, test))]
async fn drive_connection<F, E>(
    conn: F,
    mut response_ready_rx: tokio::sync::watch::Receiver<bool>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    write_timeout: Duration,
    shutdown_write_timeout: Duration,
) where
    F: std::future::Future<Output = Result<(), E>>,
{
    let mut conn = std::pin::pin!(conn);
    // Drive the connection until either it completes before producing a
    // response (e.g., header timeout or peer disconnect) or
    // `handle_http_request` hands a response back to Hyper for writing.
    let response_ready = if *response_ready_rx.borrow() {
        true
    } else {
        tokio::select! {
            biased;
            _ = conn.as_mut() => false,
            changed = response_ready_rx.changed() => {
                changed.is_ok() && *response_ready_rx.borrow()
            }
        }
    };
    if !response_ready {
        return;
    }

    // Bound response writing/flushing so a stalled peer cannot hold a
    // connection permit or block graceful shutdown indefinitely.
    let mut shutdown_applied = *shutdown_rx.borrow();
    let initial_budget = if shutdown_applied {
        write_timeout.min(shutdown_write_timeout)
    } else {
        write_timeout
    };
    let sleep = tokio::time::sleep_until(tokio::time::Instant::now() + initial_budget);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            biased;
            _ = conn.as_mut() => return,
            _ = sleep.as_mut() => return,
            changed = shutdown_rx.changed(), if !shutdown_applied => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutdown_applied = true;
                    let capped = tokio::time::Instant::now() + shutdown_write_timeout;
                    if capped < sleep.deadline() {
                        sleep.as_mut().reset(capped);
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptErrorClass {
    /// Per-connection or interrupted error — safe to retry immediately.
    Transient,
    /// Temporary descriptor or memory exhaustion (`EMFILE`/`ENFILE`/`ENOBUFS`/`ENOMEM`)
    /// — sleep with bounded backoff (still interruptible by SIGTERM/SIGINT).
    ResourceExhausted,
    /// Non-recoverable listener error (`EBADF`/`EINVAL`/etc.) — abort server loop.
    Fatal,
}

#[cfg(unix)]
fn classify_accept_error(err: &std::io::Error) -> AcceptErrorClass {
    use std::io::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    ) {
        return AcceptErrorClass::Transient;
    }
    if err.kind() == ErrorKind::OutOfMemory
        || matches!(
            err.raw_os_error(),
            Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
        )
    {
        return AcceptErrorClass::ResourceExhausted;
    }
    AcceptErrorClass::Fatal
}

/// Start and run the loopback Streamable HTTP MCP server until SIGTERM/SIGINT.
#[cfg(unix)]
pub async fn serve_http(config: HttpServeConfig) -> Result<(), HttpServeError> {
    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::{TokioIo, TokioTimer};
    use tokio::signal::unix::{SignalKind, signal};

    if !http_supported_on_platform(true) {
        return Err(HttpServeError::Usage(
            "libra agent mcp: --transport http is only supported on Unix platforms".to_string(),
        ));
    }
    if !config.listen_addr.ip().is_loopback() {
        return Err(HttpServeError::Usage(format!(
            "libra agent mcp: --listen '{}' must be a loopback address",
            config.listen_addr
        )));
    }
    let allowed_hosts = parse_allowed_hosts(&config.allowed_hosts)?;
    let allowed_origins = parse_allowed_origins(&config.allowed_origins)?;

    // 1. Secure --token-out ownership lock first (without touching --token-out).
    let ownership = acquire_token_ownership(&config.token_out, &config.storage_path)?;

    // 2. Bind listener and re-verify loopback BEFORE touching --token-out (AC-42..44).
    let listener = TcpListener::bind(config.listen_addr).await.map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to bind loopback listener on '{}': {err}",
            config.listen_addr
        ))
    })?;
    let bound_addr = listener.local_addr().map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to inspect bound listener address: {err}"
        ))
    })?;
    if !bound_addr.ip().is_loopback() {
        return Err(HttpServeError::Fatal(format!(
            "libra agent mcp: bound listener address '{bound_addr}' is not loopback"
        )));
    }

    // 3. Open optional write session BEFORE publishing the token.
    let write_session = if config.allow_write {
        let session = McpWriteSession::open(config.storage_path.clone(), config.actor.clone())
            .await
            .map_err(|err| match err {
                WriteSessionOpenError::Usage(msg) => HttpServeError::Usage(msg),
                WriteSessionOpenError::Fatal(msg) => HttpServeError::Fatal(msg),
            })?;
        Some(Arc::new(session))
    } else {
        None
    };

    // 4. Validate any existing --token-out against `.state`, then mint and
    //    publish/rotate a fresh 256-bit CSPRNG bearer token.
    let existing_state = read_existing_token_state(&ownership.state_path)?;
    let existing_hash = verify_existing_token_file(&ownership.token_path, &existing_state)?;

    let mut raw_token = random_hex(TOKEN_RANDOM_BYTES).map_err(HttpServeError::Fatal)?;
    let token_sha256: [u8; 32] = Sha256::digest(raw_token.as_bytes()).into();
    let mut token_file_bytes = format!("{raw_token}\n").into_bytes();
    raw_token.zeroize();
    let new_file_hash = sha256_hex(&token_file_bytes);

    let mut unix_fs = UnixTokenFs;
    let publish_res = publish_or_rotate_token(
        &mut unix_fs,
        &ownership.canonical_parent,
        &ownership.state_path,
        &ownership.token_path,
        existing_hash,
        &token_file_bytes,
        &new_file_hash,
    );
    token_file_bytes.zeroize();
    publish_res.map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to publish bearer token to '{}': {err}",
            config.token_out.display()
        ))
    })?;

    let repo_id = match write_session.as_ref() {
        Some(ws) => ws.repository_id().to_string(),
        None => repository_id_for_storage(&config.storage_path).await,
    };
    let active_tasks = Arc::new(ActiveTaskCounter::new());
    let hash_kind = git_internal::hash::get_hash_kind();
    let state = Arc::new(HttpServerState {
        token_sha256,
        allowed_hosts,
        allowed_origins,
        read_phase_semaphore: Arc::new(Semaphore::new(HTTP_MAX_READING_CONNECTIONS)),
        admission_semaphore: Arc::new(Semaphore::new(HTTP_MAX_ADMITTED_REQUESTS)),
        exec_semaphore: Arc::new(Semaphore::new(HTTP_MAX_CONCURRENT_READS)),
        write_mutex: Arc::new(AsyncMutex::new(())),
        active_tasks: Arc::clone(&active_tasks),
        active_requests: Arc::new(ActiveRequestRegistry::new()),
        session_template: Session::with_options(repo_id, config.actor, write_session),
        hash_kind,
    });

    let mut sigterm = signal(SignalKind::terminate()).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to register SIGTERM handler: {err}"
        ))
    })?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(|err| {
        HttpServeError::Fatal(format!(
            "libra agent mcp: failed to register SIGINT handler: {err}"
        ))
    })?;

    // Announce readiness only after lock, bind, write-session open, and token publish all succeeded.
    {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "libra agent mcp: listening on http://{bound_addr}/mcp"
        );
        let _ = stderr.flush();
    }

    const MAX_OVERLOAD_REJECTION_TASKS: usize = 64;
    const INITIAL_ACCEPT_BACKOFF: Duration = Duration::from_millis(50);
    const MAX_ACCEPT_BACKOFF: Duration = Duration::from_millis(500);
    let overload_semaphore = Arc::new(Semaphore::new(MAX_OVERLOAD_REJECTION_TASKS));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut accept_backoff = INITIAL_ACCEPT_BACKOFF;
    let mut serve_result: Result<(), HttpServeError> = Ok(());

    loop {
        tokio::select! {
            biased;
            _ = sigterm.recv() => {
                break;
            }
            _ = sigint.recv() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => {
                        accept_backoff = INITIAL_ACCEPT_BACKOFF;
                        pair
                    }
                    Err(err) => match classify_accept_error(&err) {
                        AcceptErrorClass::Transient => continue,
                        AcceptErrorClass::ResourceExhausted => {
                            let delay = accept_backoff;
                            accept_backoff = (accept_backoff * 2).min(MAX_ACCEPT_BACKOFF);
                            tokio::select! {
                                biased;
                                _ = sigterm.recv() => break,
                                _ = sigint.recv() => break,
                                _ = tokio::time::sleep(delay) => continue,
                            }
                        }
                        AcceptErrorClass::Fatal => {
                            serve_result = Err(HttpServeError::Fatal(format!(
                                "libra agent mcp: listener accept failed on {bound_addr}: {err}"
                            )));
                            break;
                        }
                    },
                };
                if !peer_addr.ip().is_loopback() {
                    drop(stream);
                    continue;
                }
                let Ok(read_permit) = state.read_phase_semaphore.clone().try_acquire_owned() else {
                    if let Ok(reject_permit) = overload_semaphore.clone().try_acquire_owned() {
                        let task_guard = active_tasks.enter();
                        tokio::spawn(async move {
                            let _guard = task_guard;
                            let _reject_permit = reject_permit;
                            write_connection_busy_503(stream).await;
                        });
                    } else {
                        drop(stream);
                    }
                    continue;
                };
                let conn_state = Arc::clone(&state);
                let task_guard = active_tasks.enter();
                let conn_shutdown_rx = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _guard = task_guard;
                    let permit_slot = ConnectionPermitSlot::new(read_permit);
                    let (response_ready_tx, response_ready_rx) =
                        tokio::sync::watch::channel(false);
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req: Request<Incoming>| {
                        let req_state = Arc::clone(&conn_state);
                        let req_slot = permit_slot.clone();
                        let req_ready_tx = response_ready_tx.clone();
                        async move {
                            let resp =
                                handle_http_request(req_state, peer_addr, req_slot, req).await;
                            let _ = req_ready_tx.send(true);
                            Ok::<Response<Body>, Infallible>(resp)
                        }
                    });
                    let mut builder = http1::Builder::new();
                    builder
                        .keep_alive(false)
                        .header_read_timeout(HTTP_HEADER_READ_TIMEOUT)
                        .timer(TokioTimer::new());
                    drive_connection(
                        builder.serve_connection(io, service),
                        response_ready_rx,
                        conn_shutdown_rx,
                        HTTP_RESPONSE_WRITE_TIMEOUT,
                        HTTP_SHUTDOWN_WRITE_TIMEOUT,
                    )
                    .await;
                });
            }
        }
    }

    // Stop accepting new connections and wait for in-flight requests to finish cleanly (AC-40/41).
    drop(listener);
    let _ = shutdown_tx.send(true);
    active_tasks.wait_for_zero().await;
    drop(ownership);
    serve_result
}

/// Non-Unix stub: HTTP transport is unsupported off Unix (DEFER-MC-05).
#[cfg(not(unix))]
pub async fn serve_http(_config: HttpServeConfig) -> Result<(), HttpServeError> {
    Err(HttpServeError::Usage(
        "libra agent mcp: --transport http is only supported on Unix platforms".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedOp {
        WriteStatePending,
        WriteStateCurrent,
        WriteTempToken,
        FsyncTempToken,
        LinkToken,
        RenameToken,
        FsyncDir,
        RemoveTempToken,
    }

    struct RecordingTokenFs {
        ops: Vec<RecordedOp>,
    }

    impl RecordingTokenFs {
        fn new() -> Self {
            Self { ops: Vec::new() }
        }
    }

    impl TokenFsOps for RecordingTokenFs {
        fn write_state_atomic(
            &mut self,
            _dir: &Path,
            _state_path: &Path,
            state: &TokenState,
        ) -> Result<(), String> {
            if state.pending.is_some() {
                self.ops.push(RecordedOp::WriteStatePending);
            } else if state.current.is_some() {
                self.ops.push(RecordedOp::WriteStateCurrent);
            }
            Ok(())
        }

        fn create_temp_token(&mut self, dir: &Path, _content: &[u8]) -> Result<PathBuf, String> {
            self.ops.push(RecordedOp::WriteTempToken);
            Ok(dir.join(".libra-mcp-token-tmp-test.tok"))
        }

        fn fsync_file(&mut self, _path: &Path) -> Result<(), String> {
            self.ops.push(RecordedOp::FsyncTempToken);
            Ok(())
        }

        fn link_file(&mut self, _src: &Path, _dst: &Path) -> Result<(), String> {
            self.ops.push(RecordedOp::LinkToken);
            Ok(())
        }

        fn rename_file(&mut self, _src: &Path, _dst: &Path) -> Result<(), String> {
            self.ops.push(RecordedOp::RenameToken);
            Ok(())
        }

        fn fsync_dir(&mut self, _dir: &Path) -> Result<(), String> {
            self.ops.push(RecordedOp::FsyncDir);
            Ok(())
        }

        fn remove_file(&mut self, _path: &Path) -> Result<(), String> {
            self.ops.push(RecordedOp::RemoveTempToken);
            Ok(())
        }
    }

    // MC-13 AC-3
    #[test]
    fn http_unsupported_off_unix() {
        assert!(!http_supported_on_platform(false));
    }

    // MC-13 AC-4
    #[test]
    fn http_supported_on_unix() {
        assert!(http_supported_on_platform(true));
    }

    // MC-13 AC-60
    #[test]
    fn token_publish_fsync_order() {
        let mut fs = RecordingTokenFs::new();
        let dir = Path::new("/tmp/mcp-test-dir");
        publish_or_rotate_token(
            &mut fs,
            dir,
            &dir.join(".libra-mcp-token-hash.state"),
            &dir.join("token"),
            None,
            b"0123456789abcdef\n",
            "new-hash",
        )
        .expect("first publish succeeds");
        assert_eq!(
            fs.ops,
            vec![
                RecordedOp::WriteStatePending,
                RecordedOp::WriteTempToken,
                RecordedOp::FsyncTempToken,
                RecordedOp::LinkToken,
                RecordedOp::FsyncDir,
                RecordedOp::RemoveTempToken,
                RecordedOp::WriteStateCurrent,
            ]
        );
    }

    // MC-13 AC-61
    #[test]
    fn token_rotation_fsync_order() {
        let mut fs = RecordingTokenFs::new();
        let dir = Path::new("/tmp/mcp-test-dir");
        publish_or_rotate_token(
            &mut fs,
            dir,
            &dir.join(".libra-mcp-token-hash.state"),
            &dir.join("token"),
            Some("old-hash".to_string()),
            b"fedcba9876543210\n",
            "new-hash",
        )
        .expect("rotation succeeds");
        assert_eq!(
            fs.ops,
            vec![
                RecordedOp::WriteStatePending,
                RecordedOp::WriteTempToken,
                RecordedOp::FsyncTempToken,
                RecordedOp::RenameToken,
                RecordedOp::FsyncDir,
                RecordedOp::WriteStateCurrent,
            ]
        );
    }

    #[test]
    fn listen_addr_enforces_literal_loopback() {
        assert!(parse_loopback_listen_addr("127.0.0.1:0").is_ok());
        assert!(parse_loopback_listen_addr("127.0.0.1:8765").is_ok());
        assert!(parse_loopback_listen_addr("[::1]:0").is_ok());
        assert!(parse_loopback_listen_addr("0.0.0.0:0").is_err());
        assert!(parse_loopback_listen_addr("[::]:8765").is_err());
        assert!(parse_loopback_listen_addr("localhost:0").is_err());
        assert!(parse_loopback_listen_addr("192.168.1.10:8765").is_err());
    }

    #[test]
    fn host_origin_and_bearer_validators_enforce_security_rules() {
        let allowed_hosts = parse_allowed_hosts(&["mcp.example.com".to_string()]).expect("hosts");
        let allowed_origins =
            parse_allowed_origins(&["https://client.example".to_string()]).expect("origins");

        let mut ok_headers = HeaderMap::new();
        ok_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8765"));
        assert!(validate_host_header(&ok_headers, &[]));
        assert!(validate_origin_header(&ok_headers, &[]));

        let mut custom_host = HeaderMap::new();
        custom_host.insert(header::HOST, HeaderValue::from_static("mcp.example.com"));
        assert!(!validate_host_header(&custom_host, &[]));
        assert!(validate_host_header(&custom_host, &allowed_hosts));

        let mut bad_host = HeaderMap::new();
        bad_host.insert(header::HOST, HeaderValue::from_static("evil.example"));
        assert!(!validate_host_header(&bad_host, &allowed_hosts));

        let mut bad_origin = HeaderMap::new();
        bad_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!validate_origin_header(&bad_origin, &allowed_origins));

        let mut good_origin = HeaderMap::new();
        good_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://client.example"),
        );
        assert!(validate_origin_header(&good_origin, &allowed_origins));

        let token = "a".repeat(64);
        let expected: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut auth = HeaderMap::new();
        auth.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header"),
        );
        assert!(verify_bearer_token(&auth, &expected));

        let mut wrong_auth = HeaderMap::new();
        wrong_auth.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", "b".repeat(64))).expect("wrong header"),
        );
        assert!(!verify_bearer_token(&wrong_auth, &expected));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_task_counter_wait_for_zero_does_not_lose_wakeup() {
        // 1. Direct regression: dropping the last guard immediately after the
        // waiter registers must wake `wait_for_zero` without hanging.
        let counter = Arc::new(ActiveTaskCounter::new());
        let guard = counter.enter();
        let waiter = {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move { counter.wait_for_zero().await })
        };
        tokio::task::yield_now().await;
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("wait_for_zero must not hang after last guard drops")
            .expect("waiter task join");

        // 2. Concurrent stress across 200 enter/drop races to prove no lost wakeups
        // between waiter registration and count load.
        for _ in 0..200 {
            let counter = Arc::new(ActiveTaskCounter::new());
            let guard = counter.enter();
            let drop_task = tokio::spawn(async move {
                tokio::task::yield_now().await;
                drop(guard);
            });
            tokio::time::timeout(Duration::from_secs(2), counter.wait_for_zero())
                .await
                .expect("wait_for_zero lost wakeup under concurrent drop");
            drop_task.await.expect("drop task join");
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_readers_reject_fifos_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let state_fifo = dir.path().join("token.state");
        let token_fifo = dir.path().join("token.out");
        for fifo in [&state_fifo, &token_fifo] {
            let c_path = CString::new(fifo.as_os_str().as_bytes()).expect("cstr path");
            // SAFETY: `c_path` is a valid NUL-terminated path inside the tempdir.
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed for {}", fifo.display());
        }

        let start = std::time::Instant::now();
        let state_err = read_existing_token_state(&state_fifo)
            .expect_err("FIFO token state file must fail closed without blocking");
        assert!(
            matches!(state_err, HttpServeError::Fatal(_)),
            "expected fatal error for FIFO state file, got: {state_err:?}"
        );
        let token_err = verify_existing_token_file(&token_fifo, &TokenState::default())
            .expect_err("FIFO --token-out must fail closed without blocking");
        assert!(
            matches!(token_err, HttpServeError::Fatal(_)),
            "expected fatal error for FIFO token file, got: {token_err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "FIFO rejection must complete immediately without blocking"
        );
    }

    #[test]
    fn http_notification_rejects_missing_or_invalid_method() {
        let registry = ActiveRequestRegistry::new();
        let headers = HeaderMap::new();
        for raw in [
            serde_json::json!({ "jsonrpc": "2.0" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": 42 }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "libra_status" } }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "tools/list" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "initialize" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "ping" }),
            serde_json::json!({ "jsonrpc": "2.0", "method": "server/discover" }),
        ] {
            let obj = raw.as_object().expect("json object");
            let resp = handle_http_notification(&registry, &headers, obj);
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "malformed or request-only no-id JSON-RPC payload must return 400, not 202: {raw}"
            );
        }

        let valid = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let ok_resp =
            handle_http_notification(&registry, &headers, valid.as_object().expect("json object"));
        assert_eq!(ok_resp.status(), StatusCode::ACCEPTED);
    }

    #[cfg(unix)]
    #[test]
    fn classify_accept_error_distinguishes_transient_resource_and_fatal() {
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::ECONNABORTED)),
            AcceptErrorClass::Transient
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::EINTR)),
            AcceptErrorClass::Transient
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::EMFILE)),
            AcceptErrorClass::ResourceExhausted
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::ENFILE)),
            AcceptErrorClass::ResourceExhausted
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::EBADF)),
            AcceptErrorClass::Fatal
        );
        assert_eq!(
            classify_accept_error(&std::io::Error::from_raw_os_error(libc::EINVAL)),
            AcceptErrorClass::Fatal
        );
    }

    #[test]
    fn connection_permit_slot_holds_admission_permit_until_drop() {
        let read_sem = Arc::new(Semaphore::new(1));
        let admission_sem = Arc::new(Semaphore::new(1));

        let read_permit = read_sem.clone().try_acquire_owned().expect("read permit");
        let slot = ConnectionPermitSlot::new(read_permit);
        assert_eq!(read_sem.available_permits(), 0);
        assert_eq!(admission_sem.available_permits(), 1);

        let admission_permit = admission_sem
            .clone()
            .try_acquire_owned()
            .expect("admission permit");
        slot.replace(admission_permit);
        assert_eq!(
            read_sem.available_permits(),
            1,
            "read permit must be released once admitted"
        );
        assert_eq!(
            admission_sem.available_permits(),
            0,
            "admission permit must remain held through response write"
        );

        drop(slot);
        assert_eq!(
            admission_sem.available_permits(),
            1,
            "admission permit must be released when connection finishes"
        );
    }

    #[tokio::test]
    async fn drive_connection_bounds_stalled_response_write() {
        let admission_sem = Arc::new(Semaphore::new(1));
        let permit_slot = ConnectionPermitSlot::new(
            admission_sem
                .clone()
                .try_acquire_owned()
                .expect("admission permit"),
        );
        let (ready_tx, ready_rx) = tokio::sync::watch::channel(false);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let started = std::time::Instant::now();
        let conn = async move {
            let _held_permit = permit_slot;
            // Simulate request execution exceeding `write_timeout` before the
            // response is ready: must NOT be cancelled prematurely.
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = ready_tx.send(true);
            // Simulate stalled TCP response write that never completes.
            std::future::pending::<Result<(), ()>>().await
        };

        drive_connection(
            conn,
            ready_rx,
            shutdown_rx,
            Duration::from_millis(50),
            Duration::from_millis(50),
        )
        .await;

        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(120),
            "request execution before response_ready must not be cut short: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "stalled response write must terminate at write_timeout: {elapsed:?}"
        );
        assert_eq!(
            admission_sem.available_permits(),
            1,
            "dropping timed-out connection must release held permit"
        );
    }

    #[tokio::test]
    async fn drive_connection_caps_stalled_response_write_on_shutdown() {
        let active = Arc::new(ActiveTaskCounter::new());
        let (ready_tx, ready_rx) = tokio::sync::watch::channel(false);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let guard = active.enter();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            let conn = async move {
                let _ = ready_tx.send(true);
                std::future::pending::<Result<(), ()>>().await
            };
            drive_connection(
                conn,
                ready_rx,
                shutdown_rx,
                Duration::from_secs(30),
                Duration::from_millis(50),
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let shutdown_started = std::time::Instant::now();
        let _ = shutdown_tx.send(true);

        tokio::time::timeout(Duration::from_secs(2), active.wait_for_zero())
            .await
            .expect("shutdown must cancel stalled response write promptly");
        handle.await.expect("connection task join");
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(2),
            "stalled response write took too long after shutdown: {:?}",
            shutdown_started.elapsed()
        );
    }

    #[test]
    fn validate_modern_http_request_requires_mcp_name_only_for_tools_call() {
        let meta_params = serde_json::json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": modern::MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let id = serde_json::json!(1);

        // Unsupported methods outside `tools/call` (`resources/read`,
        // `prompts/get`) must not be rejected with 400 missing `Mcp-Name` so
        // they proceed to method dispatch and return 404 `-32601`.
        for method in ["resources/read", "prompts/get"] {
            let mut headers = HeaderMap::new();
            headers.insert(HEADER_MCP_METHOD, HeaderValue::from_static(method));
            assert!(
                validate_modern_http_request(&headers, &id, method, Some(&meta_params)).is_ok(),
                "{method} without Mcp-Name must pass header validation"
            );
        }

        // `tools/call` still requires `Mcp-Name` matching `params.name`.
        let mut tool_headers = HeaderMap::new();
        tool_headers.insert(HEADER_MCP_METHOD, HeaderValue::from_static("tools/call"));
        let tool_params = serde_json::json!({
            "name": "libra_status",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": modern::MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let err =
            validate_modern_http_request(&tool_headers, &id, "tools/call", Some(&tool_params))
                .expect_err("tools/call without Mcp-Name must fail header validation");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn modern_http_notification_requires_mcp_method_and_meta() {
        let registry = ActiveRequestRegistry::new();
        let valid_meta = serde_json::json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": modern::MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        });
        let modern_notif_with_meta = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": valid_meta
        });
        let modern_notif_no_meta = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });

        // 1. Missing `Mcp-Method` on modern notification -> 400.
        let mut missing_method_hdrs = HeaderMap::new();
        missing_method_hdrs.insert(
            HEADER_MCP_PROTOCOL_VERSION,
            HeaderValue::from_static(modern::MODERN_PROTOCOL_VERSION),
        );
        let resp = handle_http_notification(
            &registry,
            &missing_method_hdrs,
            modern_notif_with_meta.as_object().expect("obj"),
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 2. Mismatched `Mcp-Method` on modern notification -> 400.
        let mut mismatched_hdrs = missing_method_hdrs.clone();
        mismatched_hdrs.insert(HEADER_MCP_METHOD, HeaderValue::from_static("tools/list"));
        let resp = handle_http_notification(
            &registry,
            &mismatched_hdrs,
            modern_notif_with_meta.as_object().expect("obj"),
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 3. Matching `Mcp-Method` but missing `_meta` on modern notification -> 400.
        let mut matching_hdrs = missing_method_hdrs;
        matching_hdrs.insert(
            HEADER_MCP_METHOD,
            HeaderValue::from_static("notifications/initialized"),
        );
        let resp = handle_http_notification(
            &registry,
            &matching_hdrs,
            modern_notif_no_meta.as_object().expect("obj"),
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 4. Matching `Mcp-Method` + valid `_meta` on modern notification -> 202.
        let resp = handle_http_notification(
            &registry,
            &matching_hdrs,
            modern_notif_with_meta.as_object().expect("obj"),
        );
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[test]
    fn active_request_registry_delivers_cancellation_by_typed_id() {
        let registry = Arc::new(ActiveRequestRegistry::new());
        let (guard_num, rx_num) = registry.register(&serde_json::json!(1), None);
        let (guard_str, rx_str) = registry.register(&serde_json::json!("1"), None);

        let headers = HeaderMap::new();
        let bad_cancel = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": true }
        });
        assert_eq!(
            handle_http_notification(&registry, &headers, bad_cancel.as_object().expect("obj"))
                .status(),
            StatusCode::BAD_REQUEST
        );

        let cancel_num = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 1 }
        });
        assert_eq!(
            handle_http_notification(&registry, &headers, cancel_num.as_object().expect("obj"))
                .status(),
            StatusCode::ACCEPTED
        );
        assert!(
            *rx_num.borrow(),
            "integer requestId 1 must receive cancellation"
        );
        assert!(
            !*rx_str.borrow(),
            "string requestId \"1\" must not collide with integer requestId 1"
        );

        drop(guard_num);
        drop(guard_str);
        assert_eq!(
            registry.cancel(&serde_json::json!(1)),
            0,
            "dropped request guards must unregister cleanly"
        );
    }

    #[test]
    fn write_cancel_gate_is_mutually_exclusive_with_commit() {
        let registry = Arc::new(ActiveRequestRegistry::new());

        // Case 1: write enters commit before cancel -> cancel must NOT succeed.
        let gate_committed = Arc::new(WriteCancelGate::new());
        let (_g1, rx1) =
            registry.register(&serde_json::json!(10), Some(Arc::clone(&gate_committed)));
        assert!(gate_committed.try_enter_commit());
        assert_eq!(
            registry.cancel(&serde_json::json!(10)),
            0,
            "cancellation must not fire once write crossed commit boundary"
        );
        assert!(!gate_committed.is_cancelled());
        assert!(!*rx1.borrow());

        // Case 2: cancel fires before commit -> try_enter_commit must return false.
        let gate_cancelled = Arc::new(WriteCancelGate::new());
        let (_g2, rx2) =
            registry.register(&serde_json::json!(11), Some(Arc::clone(&gate_cancelled)));
        assert_eq!(registry.cancel(&serde_json::json!(11)), 1);
        assert!(gate_cancelled.is_cancelled());
        assert!(*rx2.borrow());
        assert!(
            !gate_cancelled.try_enter_commit(),
            "cancelled write must never enter commit"
        );
    }
}
