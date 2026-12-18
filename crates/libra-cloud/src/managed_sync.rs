//! CS-11: Managed repository storage upload/sync client and shared managed HTTP transport.
//!
//! Wires directly to `libra-backend`'s `/api/repository-storage/{repositories,sessions,chunks,commit}`
//! contract using the website CLI login session (`internal::account::load_session`).
//!
//! Strictly NEVER reads or writes self-managed `object_index.is_synced` or `cloud.metadata_hash`.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    net::IpAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use clap::Parser;
use futures_util::StreamExt;
use libra_core::{
    internal::account,
    utils::{
        error::CliResult,
        output::{OutputConfig, emit_json_data},
        pager::LIBRA_TEST_ENV,
    },
};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::io::ReaderStream;
use url::Url;
use zeroize::Zeroizing;

use super::managed_snapshot::{
    CaptureMode, DEFAULT_CHUNK_SIZE, ManagedCloudError, ManagedExportReport, ManagedProfile,
    ManagedResult, ManagedSnapshotArgs, StagedManagedSnapshot, build_staged_managed_snapshot,
    is_lower_hex_64,
};

/// Default Libra managed storage service origin.
pub const DEFAULT_MANAGED_HOST: &str = "https://libra.tools";
/// Optional env var pointing to a PEM CA certificate for isolated HTTPS tests.
/// Loaded ONLY when the target origin is a loopback host or `LIBRA_TEST=1` is explicitly set;
/// ignored for non-loopback origins when `LIBRA_TEST=1` is not set. TLS certificate and
/// hostname verification ALWAYS remain enabled.
pub const MANAGED_CA_CERT_ENV: &str = "LIBRA_MANAGED_CA_CERT";
/// Optional env var providing a pinned frozen protocol digest when the server omits top-level capability.
pub const MANAGED_PROTOCOL_DIGEST_ENV: &str = "LIBRA_MANAGED_PROTOCOL_DIGEST";
/// Wire version header sent on every managed storage request.
pub const MANAGED_STORAGE_VERSION_HEADER: &str = "Libra-Storage-Version";
pub const MANAGED_STORAGE_PROTOCOL_VERSION: &str = "libra-managed-repository-v1";
/// Maximum response body size for managed storage JSON API responses (1 MiB).
pub const MAX_JSON_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum response body size for managed storage error responses (64 KiB).
pub const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
/// Maximum sanitized characters retained in a structured server error detail string.
const MAX_ERROR_DETAIL_CHARS: usize = 512;
/// Maximum items per `POST /api/repository-storage/chunks` negotiate call.
const NEGOTIATE_BATCH_SIZE: usize = 32;
/// Maximum polling attempts when a chunk/page PUT returns `202 Accepted` (`pending`).
const MAX_PENDING_POLLS: usize = 10;
/// Maximum bounded retries for idempotent control requests (`open`/`inspect`/`negotiate`/`stage`/`seal`/`publish`)
/// and transient network / `503` failures on `PUT /chunks`.
const MAX_CONTROL_RETRIES: usize = 3;
/// Maximum seconds honored from a server `Retry-After` header to avoid unbounded stalls.
const MAX_RETRY_AFTER_SECS: u64 = 10;
/// Hard upper bound on discovery pagination depth (`GET /api/repository-storage/repositories`).
pub const MAX_DISCOVERY_PAGES: usize = 1024;
/// Streaming buffer capacity per `PUT /chunks` file read frame (64 KiB, keeping peak per-chunk RAM <= 256 KiB).
const STREAM_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
/// Default TCP + TLS connect timeout for managed storage HTTP clients.
pub const MANAGED_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Default total timeout for JSON control-plane requests (`repositories`, `sessions`, `negotiate`, `commit`, `delete`).
pub const MANAGED_CONTROL_TIMEOUT: Duration = Duration::from_secs(120);
/// Default read/write idle timeout for streaming object transfers (`PUT /chunks`), allowing large
/// chunks (up to 96 MiB) on slow links to complete without being killed by the control timeout.
pub const MANAGED_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Managed-sync specific arguments flattened into `SyncArgs`.
#[derive(Parser, Debug, Clone)]
pub struct ManagedSyncFlags {
    /// Upload a consistent managed repository snapshot instead of self-managed D1/R2 backup
    #[arg(long)]
    pub managed: bool,

    /// Managed storage service origin (default: <https://libra.tools>; https://, or loopback http:// for local testing)
    #[arg(long, value_name = "ORIGIN")]
    pub host: Option<String>,

    /// Authorized managed storage subject ID (required with --managed unless using --abort-upload-id or --resume-upload-id)
    #[arg(long, value_name = "SUBJECT_ID")]
    pub subject: Option<String>,

    /// Existing managed repository ID to update or rebuild (omit with --display-name to create new)
    #[arg(long, value_name = "REPO_ID")]
    pub repo_id: Option<String>,

    /// Name for a newly created managed repository: 1-63 characters of a-z, 0-9 and '-' (upper case is folded to lower case; required when --repo-id is omitted)
    #[arg(long, value_name = "NAME")]
    pub display_name: Option<String>,

    /// Expected repository incarnation when updating an existing managed repository
    #[arg(long, value_name = "N")]
    pub incarnation: Option<u64>,

    /// Expected current published generation when updating an existing managed repository
    #[arg(long, value_name = "N")]
    pub base_generation: Option<u64>,

    /// Consistency capture mode for managed upload (default: atomic; atomic or lock)
    #[arg(long, value_enum)]
    pub capture_mode: Option<CaptureMode>,

    /// Acknowledge that external writers to the repository are stopped during lock-mode capture
    #[arg(long)]
    pub external_writes_stopped: bool,

    /// Verified atomic filesystem snapshot boundary directory (for --capture-mode atomic)
    #[arg(long, value_name = "DIR")]
    pub atomic_source: Option<std::path::PathBuf>,

    /// Managed snapshot projection profile (default: repository-v1; repository-v1 or committed-files-v1)
    #[arg(long, value_enum)]
    pub profile: Option<ManagedProfile>,

    /// Expected frozen protocol document SHA-256 (64 lowercase hex characters)
    #[arg(long, value_name = "SHA256")]
    pub protocol_digest: Option<String>,

    /// Expected server policy revision token
    #[arg(long, value_name = "REV")]
    pub policy_revision: Option<String>,

    /// Expected profile revision token
    #[arg(long, value_name = "REV")]
    pub profile_revision: Option<String>,

    /// Chunk packing size in bytes for managed uploads (default: 67108864 / 64 MiB)
    #[arg(long, value_name = "BYTES")]
    pub chunk_size: Option<u64>,

    /// Resume a previously opened managed upload session ID
    #[arg(long, value_name = "UPLOAD_ID")]
    pub resume_upload_id: Option<String>,

    /// Abort an unfinished managed upload session ID to release its 24h slot/quota reservation
    #[arg(long, value_name = "UPLOAD_ID")]
    pub abort_upload_id: Option<String>,

    /// Explicit UUIDv7 idempotency key for session open/publish retries
    #[arg(long, value_name = "UUID7")]
    pub idempotency_key: Option<String>,

    /// Clear local self-managed cloud.metadata_hash cache after preflight (requires --force, self-managed only)
    #[arg(long)]
    pub clear_self_managed_metadata_cache: bool,
}

impl ManagedSyncFlags {
    /// Effective managed storage origin (defaults to [`DEFAULT_MANAGED_HOST`]).
    pub fn effective_host(&self) -> &str {
        self.host.as_deref().unwrap_or(DEFAULT_MANAGED_HOST)
    }

    /// Effective consistency capture mode (defaults to [`CaptureMode::Atomic`]).
    pub fn effective_capture_mode(&self) -> CaptureMode {
        self.capture_mode.unwrap_or(CaptureMode::Atomic)
    }

    /// Effective managed snapshot profile (defaults to [`ManagedProfile::RepositoryV1`]).
    pub fn effective_profile(&self) -> ManagedProfile {
        self.profile.unwrap_or(ManagedProfile::RepositoryV1)
    }

    /// Effective chunk packing size in bytes (defaults to [`DEFAULT_CHUNK_SIZE`]).
    pub fn effective_chunk_size(&self) -> u64 {
        self.chunk_size.unwrap_or(DEFAULT_CHUNK_SIZE)
    }

    /// Return the CLI flag names of every managed-only sync option explicitly provided.
    pub fn explicit_managed_only_flag_names(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.host.is_some() {
            flags.push("--host");
        }
        if self.subject.is_some() {
            flags.push("--subject");
        }
        if self.repo_id.is_some() {
            flags.push("--repo-id");
        }
        if self.display_name.is_some() {
            flags.push("--display-name");
        }
        if self.incarnation.is_some() {
            flags.push("--incarnation");
        }
        if self.base_generation.is_some() {
            flags.push("--base-generation");
        }
        if self.capture_mode.is_some() {
            flags.push("--capture-mode");
        }
        if self.external_writes_stopped {
            flags.push("--external-writes-stopped");
        }
        if self.atomic_source.is_some() {
            flags.push("--atomic-source");
        }
        if self.profile.is_some() {
            flags.push("--profile");
        }
        if self.protocol_digest.is_some() {
            flags.push("--protocol-digest");
        }
        if self.policy_revision.is_some() {
            flags.push("--policy-revision");
        }
        if self.profile_revision.is_some() {
            flags.push("--profile-revision");
        }
        if self.chunk_size.is_some() {
            flags.push("--chunk-size");
        }
        if self.resume_upload_id.is_some() {
            flags.push("--resume-upload-id");
        }
        if self.abort_upload_id.is_some() {
            flags.push("--abort-upload-id");
        }
        if self.idempotency_key.is_some() {
            flags.push("--idempotency-key");
        }
        flags
    }

    /// Return managed upload/resume/snapshot flags that cannot be combined with `--abort-upload-id`.
    pub fn explicit_non_abort_managed_flag_names(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if self.subject.is_some() {
            flags.push("--subject");
        }
        if self.repo_id.is_some() {
            flags.push("--repo-id");
        }
        if self.display_name.is_some() {
            flags.push("--display-name");
        }
        if self.incarnation.is_some() {
            flags.push("--incarnation");
        }
        if self.base_generation.is_some() {
            flags.push("--base-generation");
        }
        if self.capture_mode.is_some() {
            flags.push("--capture-mode");
        }
        if self.external_writes_stopped {
            flags.push("--external-writes-stopped");
        }
        if self.atomic_source.is_some() {
            flags.push("--atomic-source");
        }
        if self.profile.is_some() {
            flags.push("--profile");
        }
        if self.protocol_digest.is_some() {
            flags.push("--protocol-digest");
        }
        if self.policy_revision.is_some() {
            flags.push("--policy-revision");
        }
        if self.profile_revision.is_some() {
            flags.push("--profile-revision");
        }
        if self.chunk_size.is_some() {
            flags.push("--chunk-size");
        }
        if self.resume_upload_id.is_some() {
            flags.push("--resume-upload-id");
        }
        if self.idempotency_key.is_some() {
            flags.push("--idempotency-key");
        }
        flags
    }
}

// ---------------------------------------------------------------------------
// Shared Managed Storage HTTP Client, Auth, Discovery & Error Parsing
// ---------------------------------------------------------------------------

fn host_is_loopback(host: &str) -> bool {
    let ip_host = host
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(host);
    ip_host.eq_ignore_ascii_case("localhost")
        || ip_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Normalize and validate a managed storage origin (`https://...`, or loopback `http://...`).
pub fn normalize_managed_host(raw_input: &str) -> ManagedResult<String> {
    let raw = raw_input.trim();
    if raw.is_empty() {
        return Err(ManagedCloudError::InvalidArguments(
            "--host must not be empty".to_string(),
        ));
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&with_scheme)
        .map_err(|e| ManagedCloudError::InvalidArguments(format!("invalid --host: {e}")))?;
    let host = url.host_str().ok_or_else(|| {
        ManagedCloudError::InvalidArguments("--host is missing a hostname".to_string())
    })?;
    let loopback = host_is_loopback(host);
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(ManagedCloudError::InvalidArguments(
            "--host must use https:// (http:// is allowed only for loopback testing)".to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ManagedCloudError::InvalidArguments(
            "--host must not include embedded credentials".to_string(),
        ));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(ManagedCloudError::InvalidArguments(
            "--host must be an origin only (for example https://libra.tools)".to_string(),
        ));
    }
    Ok(url.origin().ascii_serialization())
}

/// Shared authenticated client for all managed storage CLI operations.
pub struct ManagedStorageClient {
    origin: String,
    bearer_token: Zeroizing<String>,
    http: Client,
    stream_http: Client,
    release_http: Client,
    stream_idle_timeout: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSubject {
    pub subject_id: String,
    pub display_name: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredRepository {
    pub repository_id: String,
    pub incarnation: String,
    pub display_name: String,
    pub current_generation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDeletableRepository {
    pub repository_id: String,
    pub incarnation: String,
    pub display_name: String,
    pub current_generation: Option<String>,
    pub state: String,
    pub fencing_epoch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerCapabilityProfile {
    pub profile_id: String,
    #[serde(alias = "profile_revision")]
    pub revision: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerCapability {
    pub protocol_version: String,
    #[serde(default)]
    pub frozen_doc_sha256: Option<String>,
    #[serde(default)]
    pub writable_profiles: Vec<ServerCapabilityProfile>,
    #[serde(default)]
    pub readable_profiles: Vec<ServerCapabilityProfile>,
    pub policy_revision: String,
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: Option<String>,
    message: Option<String>,
    reason: Option<String>,
    scope: Option<String>,
    limit_bytes: Option<serde_json::Value>,
    used_bytes: Option<serde_json::Value>,
    reserved_bytes: Option<serde_json::Value>,
}

fn should_load_managed_ca_cert_with_env(is_loopback: bool, libra_test_env: Option<&str>) -> bool {
    is_loopback || libra_test_env == Some("1")
}

fn should_load_managed_ca_cert(is_loopback: bool) -> bool {
    let libra_test = std::env::var(LIBRA_TEST_ENV).ok();
    should_load_managed_ca_cert_with_env(is_loopback, libra_test.as_deref())
}

/// Read an HTTP response body into memory while enforcing a hard byte limit and
/// optional per-chunk read idle timeout.
///
/// Rejects immediately if `Content-Length` exceeds `max_bytes` or as soon as
/// streamed chunks exceed `max_bytes`, preventing unbounded memory growth.
async fn read_bounded_body_with_timeout(
    mut resp: reqwest::Response,
    max_bytes: usize,
    chunk_idle_timeout: Option<Duration>,
    context: &str,
) -> ManagedResult<Vec<u8>> {
    if let Some(declared) = resp.content_length()
        && declared > max_bytes as u64
    {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "{context} exceeded maximum allowed size of {max_bytes} bytes (declared {declared} bytes)"
        )));
    }
    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    loop {
        let next_chunk = match chunk_idle_timeout {
            Some(limit) => tokio::time::timeout(limit, resp.chunk())
                .await
                .map_err(|_| {
                    ManagedCloudError::Network(format!(
                        "timed out reading {context} (idle timeout {} ms exceeded)",
                        limit.as_millis()
                    ))
                })?
                .map_err(|e| {
                    ManagedCloudError::Network(format!("failed to read {context}: {e}"))
                })?,
            None => resp.chunk().await.map_err(|e| {
                ManagedCloudError::Network(format!("failed to read {context}: {e}"))
            })?,
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "{context} exceeded maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_bounded_body(
    resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> ManagedResult<Vec<u8>> {
    read_bounded_body_with_timeout(resp, max_bytes, None, context).await
}

/// Read and parse a bounded JSON response body (at most [`MAX_JSON_RESPONSE_BYTES`]).
async fn read_bounded_json(
    resp: reqwest::Response,
    context: &str,
) -> ManagedResult<serde_json::Value> {
    let bytes = read_bounded_body(resp, MAX_JSON_RESPONSE_BYTES, context).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| ManagedCloudError::ProtocolUnsupported(format!("malformed {context}: {e}")))
}

async fn read_bounded_json_with_timeout(
    resp: reqwest::Response,
    chunk_idle_timeout: Duration,
    context: &str,
) -> ManagedResult<serde_json::Value> {
    let bytes = read_bounded_body_with_timeout(
        resp,
        MAX_JSON_RESPONSE_BYTES,
        Some(chunk_idle_timeout),
        context,
    )
    .await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| ManagedCloudError::ProtocolUnsupported(format!("malformed {context}: {e}")))
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn skip_csi_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(&ch) = chars.peek() {
        if ('\x20'..='\x3f').contains(&ch) {
            let _ = chars.next();
        } else {
            if ('\x40'..='\x7e').contains(&ch) {
                let _ = chars.next();
            }
            break;
        }
    }
}

fn skip_st_terminated_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\x07' || ch == '\u{009C}' {
            break;
        }
        if ch == '\x1b' && chars.peek() == Some(&'\\') {
            let _ = chars.next();
            break;
        }
    }
}

fn skip_esc_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(&next) = chars.peek() else {
        return;
    };
    match next {
        '[' => {
            let _ = chars.next();
            skip_csi_sequence(chars);
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            let _ = chars.next();
            skip_st_terminated_sequence(chars);
        }
        ' '..='/' => {
            while let Some(&ch) = chars.peek() {
                let _ = chars.next();
                if !(' '..='/').contains(&ch) {
                    break;
                }
            }
        }
        '0'..='~' => {
            let _ = chars.next();
        }
        _ => {}
    }
}

fn sanitize_error_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn sanitize_error_detail(raw: &str) -> Option<String> {
    let trimmed_raw = raw.trim_start();
    let lower_prefix: String = trimmed_raw
        .chars()
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if lower_prefix.starts_with("<!doctype") || lower_prefix.starts_with("<html") {
        return None;
    }

    let mut cleaned = String::new();
    let mut chars = raw.chars().peekable();
    let mut prev_space = true;
    let mut char_count = 0usize;
    let mut truncated = false;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            skip_esc_sequence(&mut chars);
            continue;
        }
        if c == '\u{009B}' {
            skip_csi_sequence(&mut chars);
            continue;
        }
        if matches!(
            c,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            skip_st_terminated_sequence(&mut chars);
            continue;
        }
        if matches!(c, '\n' | '\r' | '\t' | ' ') {
            if !prev_space {
                if char_count >= MAX_ERROR_DETAIL_CHARS {
                    truncated = true;
                    break;
                }
                cleaned.push(' ');
                char_count += 1;
                prev_space = true;
            }
            continue;
        }
        if c.is_control() || is_bidi_control(c) {
            continue;
        }
        if char_count >= MAX_ERROR_DETAIL_CHARS {
            truncated = true;
            break;
        }
        cleaned.push(c);
        char_count += 1;
        prev_space = false;
    }

    let trimmed = cleaned.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    if truncated {
        Some(format!("{trimmed}..."))
    } else {
        Some(trimmed.to_string())
    }
}

fn sanitize_error_scalar(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => sanitize_error_detail(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn classify_error_body(status: StatusCode, body: &[u8]) -> ManagedCloudError {
    let parsed = serde_json::from_slice::<ErrorEnvelope>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|e| e.error.as_deref())
        .and_then(sanitize_error_code)
        .unwrap_or_else(|| format!("HTTP_{}", status.as_u16()));

    let message = parsed
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .and_then(sanitize_error_detail);
    let reason = parsed
        .as_ref()
        .and_then(|e| e.reason.as_deref())
        .and_then(sanitize_error_detail);
    let scope = parsed
        .as_ref()
        .and_then(|e| e.scope.as_deref())
        .and_then(sanitize_error_detail);
    let limit_bytes = parsed
        .as_ref()
        .and_then(|e| e.limit_bytes.as_ref())
        .and_then(sanitize_error_scalar);
    let used_bytes = parsed
        .as_ref()
        .and_then(|e| e.used_bytes.as_ref())
        .and_then(sanitize_error_scalar);
    let reserved_bytes = parsed
        .as_ref()
        .and_then(|e| e.reserved_bytes.as_ref())
        .and_then(sanitize_error_scalar);

    // Kept apart from the flattened `detail` below for the codes that need the reason
    // itself: text in `message` or `scope` must never be read as a reason.
    let structured_reason = reason.clone();

    let mut metadata = Vec::new();
    let base = if let Some(msg) = message {
        if let Some(r) = reason {
            metadata.push(format!("reason={r}"));
        }
        Some(msg)
    } else {
        reason
    };
    if let Some(s) = scope {
        metadata.push(format!("scope={s}"));
    }
    if let Some(v) = limit_bytes {
        metadata.push(format!("limit_bytes={v}"));
    }
    if let Some(v) = used_bytes {
        metadata.push(format!("used_bytes={v}"));
    }
    if let Some(v) = reserved_bytes {
        metadata.push(format!("reserved_bytes={v}"));
    }

    let detail = match (base, metadata.is_empty()) {
        (Some(b), true) => b,
        (Some(b), false) => format!("{b} ({})", metadata.join(", ")),
        (None, false) => metadata.join(", "),
        (None, true) => format!("server returned HTTP {} ({code})", status.as_u16()),
    };

    if is_repository_name_refusal_code(&code) {
        return ManagedCloudError::RepositoryNameRefused {
            code,
            reason: structured_reason,
            detail,
        };
    }
    classify_server_error(status, &code, &detail)
}

/// Whether `code` is one of the service's managed repository name refusals.
fn is_repository_name_refusal_code(code: &str) -> bool {
    matches!(code, "REPOSITORY_NAME_INVALID" | "REPOSITORY_NAME_TAKEN")
}

fn parse_retry_after_delay(headers: &header::HeaderMap, default_delay: Duration) -> Duration {
    if let Some(raw) = headers.get(header::RETRY_AFTER)
        && let Ok(text) = raw.to_str()
    {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_digit())
            && let Ok(secs) = trimmed.parse::<u64>()
        {
            return Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS));
        }
    }
    default_delay
}

fn control_retry_backoff(attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(3) as u32;
    Duration::from_millis(100u64.saturating_mul(1u64 << shift))
}

fn is_retryable_503_error(err: &ManagedCloudError) -> bool {
    matches!(
        err,
        ManagedCloudError::OperationBlocked { code, .. }
            if matches!(code.as_str(), "CAPACITY_BUSY" | "STORAGE_UNAVAILABLE" | "HTTP_503")
    )
}

fn append_retry_context(err: ManagedCloudError, retry_ctx: &str) -> ManagedCloudError {
    if retry_ctx.is_empty() {
        return err;
    }
    match err {
        ManagedCloudError::Network(detail) => {
            ManagedCloudError::Network(format!("{detail} ({retry_ctx})"))
        }
        ManagedCloudError::OperationBlocked { code, detail } => {
            ManagedCloudError::OperationBlocked {
                code,
                detail: format!("{detail} ({retry_ctx})"),
            }
        }
        other => other,
    }
}

/// Validate and advance a discovery pagination `next_cursor`, enforcing both
/// cursor cycle detection (`seen_cursors`) and the hard [`MAX_DISCOVERY_PAGES`] cap.
pub fn validate_next_discovery_cursor(
    next_cursor: Option<&serde_json::Value>,
    seen_cursors: &mut HashSet<String>,
    pages_fetched: usize,
    context: &str,
) -> ManagedResult<Option<String>> {
    match next_cursor {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(next)) if next.is_empty() => Ok(None),
        Some(serde_json::Value::String(next)) => {
            if !seen_cursors.insert(next.clone()) {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} returned duplicate pagination cursor (cycle detected)"
                )));
            }
            if pages_fetched >= MAX_DISCOVERY_PAGES {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} exceeded maximum pagination limit of {MAX_DISCOVERY_PAGES} pages"
                )));
            }
            Ok(Some(next.clone()))
        }
        Some(_) => Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} returned non-string next_cursor"
        ))),
    }
}

fn build_managed_http_client(
    is_loopback: bool,
    https_only: bool,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
    pool_max_idle_per_host: Option<usize>,
    root_certs: &[reqwest::Certificate],
) -> ManagedResult<Client> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout);

    if let Some(t) = total_timeout {
        builder = builder.timeout(t);
    }
    if let Some(max_idle) = pool_max_idle_per_host {
        builder = builder.pool_max_idle_per_host(max_idle);
    }
    if is_loopback {
        builder = builder.no_proxy();
    }
    if https_only {
        builder = builder.https_only(true);
    }
    for cert in root_certs {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder.build().map_err(|e| {
        ManagedCloudError::Network(format!("failed to build managed storage HTTP client: {e}"))
    })
}

impl ManagedStorageClient {
    /// Load the website CLI session for `raw_host` and construct TLS-verified control & streaming HTTP clients.
    pub async fn connect(raw_host: &str) -> ManagedResult<Self> {
        Self::connect_with_timeouts(
            raw_host,
            MANAGED_CONNECT_TIMEOUT,
            MANAGED_CONTROL_TIMEOUT,
            MANAGED_STREAM_IDLE_TIMEOUT,
        )
        .await
    }

    /// Construct a [`ManagedStorageClient`] with explicit connect, control-plane, and streaming idle timeouts.
    pub async fn connect_with_timeouts(
        raw_host: &str,
        connect_timeout: Duration,
        control_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> ManagedResult<Self> {
        let origin = normalize_managed_host(raw_host)?;
        let parsed_origin = Url::parse(&origin).map_err(|e| {
            ManagedCloudError::InvalidArguments(format!(
                "invalid normalized --host '{origin}': {e}"
            ))
        })?;
        let is_loopback = parsed_origin.host_str().is_some_and(host_is_loopback);
        let https_only = !is_loopback || parsed_origin.scheme() == "https";

        let session = account::load_session(&origin)
            .await
            .map_err(|e| {
                ManagedCloudError::AuthRequired(format!(
                    "failed to read login session for '{origin}': {e}"
                ))
            })?
            .ok_or_else(|| {
                ManagedCloudError::AuthRequired(format!(
                    "not logged in to '{origin}'; run `libra login --host {origin}` first"
                ))
            })?;
        let bearer_token = Zeroizing::new(session.session_token);
        if bearer_token.trim().is_empty() {
            return Err(ManagedCloudError::AuthRequired(format!(
                "stored session for '{origin}' has an empty token; run `libra login --host {origin}`"
            )));
        }

        let mut root_certs = Vec::new();
        if should_load_managed_ca_cert(is_loopback)
            && let Ok(ca_path) = std::env::var(MANAGED_CA_CERT_ENV)
            && !ca_path.trim().is_empty()
        {
            let pem = fs::read(&ca_path).map_err(|e| {
                ManagedCloudError::Network(format!(
                    "failed to read CA certificate from {MANAGED_CA_CERT_ENV}: {e}"
                ))
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
                ManagedCloudError::Network(format!(
                    "invalid PEM CA certificate in {MANAGED_CA_CERT_ENV}: {e}"
                ))
            })?;
            if certs.is_empty() {
                return Err(ManagedCloudError::Network(format!(
                    "invalid PEM CA certificate in {MANAGED_CA_CERT_ENV}: no PEM certificates found"
                )));
            }
            root_certs = certs;
        }

        let http = build_managed_http_client(
            is_loopback,
            https_only,
            connect_timeout,
            Some(control_timeout),
            None,
            &root_certs,
        )?;
        // Streaming client enforces `connect_timeout` at the client layer and delegates
        // progress-aware write/read idle timeouts to `send_streaming_put` + `read_bounded_*_with_timeout`,
        // because reqwest's `read_timeout` ticks even while the request body is actively streaming.
        let stream_http = build_managed_http_client(
            is_loopback,
            https_only,
            connect_timeout,
            None,
            None,
            &root_certs,
        )?;
        // Dedicated lease-release HTTP client disables idle connection pooling so `Drop`-spawned
        // cleanup threads running on an independent Tokio runtime never reuse dead pooled sockets
        // bound to a shutting-down runtime while preserving custom CA certs, TLS, and proxy rules.
        let release_http = build_managed_http_client(
            is_loopback,
            https_only,
            connect_timeout,
            Some(control_timeout),
            Some(0),
            &root_certs,
        )?;

        Ok(Self {
            origin,
            bearer_token,
            http,
            stream_http,
            release_http,
            stream_idle_timeout,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}/api/repository-storage/{suffix}", self.origin)
    }

    pub fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.bearer_auth(self.bearer_token.as_str()).header(
            MANAGED_STORAGE_VERSION_HEADER,
            MANAGED_STORAGE_PROTOCOL_VERSION,
        )
    }

    pub(super) fn bearer_token_zeroizing(&self) -> Zeroizing<String> {
        self.bearer_token.clone()
    }

    /// Parse a non-2xx managed storage HTTP response into a typed [`ManagedCloudError`].
    ///
    /// Enforces BOTH per-chunk idle timeout and a bounded total read deadline (`stream_idle_timeout`)
    /// so slow-drip or stalled error bodies on `stream_http` can never hang the CLI indefinitely.
    pub async fn classify_error_response(&self, resp: reqwest::Response) -> ManagedCloudError {
        let status = resp.status();
        if status.is_redirection() {
            return ManagedCloudError::ProtocolUnsupported(format!(
                "HTTP_{}: refused HTTP {} redirect from managed storage server; redirects are disabled",
                status.as_u16(),
                status.as_u16()
            ));
        }
        let err_timeout = self.stream_idle_timeout;
        let body = match tokio::time::timeout(
            err_timeout,
            read_bounded_body_with_timeout(
                resp,
                MAX_ERROR_RESPONSE_BYTES,
                Some(err_timeout),
                &format!("HTTP {} error response body", status.as_u16()),
            ),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err @ ManagedCloudError::ProtocolUnsupported(_))) => return err,
            Ok(Err(_)) | Err(_) => {
                let code = format!("HTTP_{}", status.as_u16());
                return classify_server_error(
                    status,
                    &code,
                    &format!(
                        "server returned HTTP {} (unreadable error body)",
                        status.as_u16()
                    ),
                );
            }
        };
        classify_error_body(status, &body)
    }

    /// Fetch top-level server `capability` via a single bounded `GET /api/repository-storage/repositories?limit=1`.
    pub async fn fetch_capability(&self) -> ManagedResult<Option<ServerCapability>> {
        let mut url = Url::parse(&self.endpoint("repositories"))
            .map_err(|e| ManagedCloudError::Generic(format!("build repositories URL: {e}")))?;
        url.query_pairs_mut().append_pair("limit", "1");
        let resp = self
            .auth_headers(self.http.get(url))
            .send()
            .await
            .map_err(|e| {
                ManagedCloudError::Network(format!("capability handshake request failed: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(self.classify_error_response(resp).await);
        }
        let val = read_bounded_json(resp, "capability handshake response JSON").await?;
        parse_and_validate_capability(&val)
    }

    /// Paginate `GET /api/repository-storage/repositories` to list all authorized subjects
    /// and optionally inspect top-level server `capability`.
    pub async fn list_subjects(
        &self,
    ) -> ManagedResult<(Vec<DiscoveredSubject>, Option<ServerCapability>)> {
        let mut all_items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut capability: Option<ServerCapability> = None;

        for page_num in 1..=MAX_DISCOVERY_PAGES {
            let mut url = Url::parse(&self.endpoint("repositories"))
                .map_err(|e| ManagedCloudError::Generic(format!("build repositories URL: {e}")))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("limit", "32");
                if let Some(ref cur) = cursor {
                    pairs.append_pair("cursor", cur);
                }
            }
            let resp = self
                .auth_headers(self.http.get(url))
                .send()
                .await
                .map_err(|e| {
                    ManagedCloudError::Network(format!("discovery request failed: {e}"))
                })?;
            if !resp.status().is_success() {
                return Err(self.classify_error_response(resp).await);
            }
            let val = read_bounded_json(resp, "discovery response JSON").await?;
            if let Some(cap) = parse_and_validate_capability(&val)? {
                capability = Some(cap);
            }
            let items: Vec<DiscoveredSubject> = serde_json::from_value(
                val.get("items").cloned().unwrap_or_default(),
            )
            .map_err(|e| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "malformed subject items in discovery response: {e}"
                ))
            })?;
            all_items.extend(items);
            match validate_next_discovery_cursor(
                val.get("next_cursor"),
                &mut seen_cursors,
                page_num,
                "subject discovery",
            )? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok((all_items, capability))
    }

    /// Paginate `GET /api/repository-storage/repositories?subject_id=S` for restorable repositories.
    pub async fn list_restorable_repositories(
        &self,
        subject_id: &str,
    ) -> ManagedResult<(Vec<DiscoveredRepository>, Option<ServerCapability>)> {
        let mut all_items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut capability: Option<ServerCapability> = None;

        for page_num in 1..=MAX_DISCOVERY_PAGES {
            let mut url = Url::parse(&self.endpoint("repositories"))
                .map_err(|e| ManagedCloudError::Generic(format!("build repositories URL: {e}")))?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("subject_id", subject_id);
                pairs.append_pair("limit", "32");
                if let Some(ref cur) = cursor {
                    pairs.append_pair("cursor", cur);
                }
            }
            let resp = self
                .auth_headers(self.http.get(url))
                .send()
                .await
                .map_err(|e| {
                    ManagedCloudError::Network(format!("repository list request failed: {e}"))
                })?;
            if !resp.status().is_success() {
                return Err(self.classify_error_response(resp).await);
            }
            let val = read_bounded_json(resp, "repository list JSON").await?;
            if let Some(cap) = parse_and_validate_capability(&val)? {
                capability = Some(cap);
            }
            let items: Vec<DiscoveredRepository> = serde_json::from_value(
                val.get("items").cloned().unwrap_or_default(),
            )
            .map_err(|e| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "malformed repository items in discovery response: {e}"
                ))
            })?;
            all_items.extend(items);
            match validate_next_discovery_cursor(
                val.get("next_cursor"),
                &mut seen_cursors,
                page_num,
                "repository discovery",
            )? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok((all_items, capability))
    }

    /// Fetch one page of `GET /api/repository-storage/repositories?subject_id=S&view=deletable`.
    pub async fn fetch_deletable_repositories_page(
        &self,
        subject_id: &str,
        cursor: Option<&str>,
    ) -> ManagedResult<(
        Vec<DiscoveredDeletableRepository>,
        Option<serde_json::Value>,
    )> {
        let mut url = Url::parse(&self.endpoint("repositories"))
            .map_err(|e| ManagedCloudError::Generic(format!("build repositories URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("subject_id", subject_id);
            pairs.append_pair("view", "deletable");
            pairs.append_pair("limit", "32");
            if let Some(cur) = cursor {
                pairs.append_pair("cursor", cur);
            }
        }
        let resp = self
            .auth_headers(self.http.get(url))
            .send()
            .await
            .map_err(|e| {
                ManagedCloudError::Network(format!("deletable list request failed: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(self.classify_error_response(resp).await);
        }
        let val = read_bounded_json(resp, "deletable list JSON").await?;
        let _ = parse_and_validate_capability(&val)?;
        let items: Vec<DiscoveredDeletableRepository> =
            serde_json::from_value(val.get("items").cloned().unwrap_or_default()).map_err(|e| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "malformed deletable items in discovery response: {e}"
                ))
            })?;
        Ok((items, val.get("next_cursor").cloned()))
    }

    /// Paginate `GET /api/repository-storage/repositories?subject_id=S&view=deletable` (owner only).
    pub async fn list_deletable_repositories(
        &self,
        subject_id: &str,
    ) -> ManagedResult<Vec<DiscoveredDeletableRepository>> {
        let mut all_items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for page_num in 1..=MAX_DISCOVERY_PAGES {
            let (items, next_cursor) = self
                .fetch_deletable_repositories_page(subject_id, cursor.as_deref())
                .await?;
            all_items.extend(items);
            match validate_next_discovery_cursor(
                next_cursor.as_ref(),
                &mut seen_cursors,
                page_num,
                "deletable repository discovery",
            )? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(all_items)
    }

    pub async fn post_json(
        &self,
        suffix: &str,
        body: &serde_json::Value,
    ) -> ManagedResult<(StatusCode, serde_json::Value)> {
        let resp = self
            .auth_headers(self.http.post(self.endpoint(suffix)))
            .header(header::CONTENT_TYPE, "application/json")
            .json(body)
            .send()
            .await
            .map_err(|e| ManagedCloudError::Network(format!("POST {suffix} failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(self.classify_error_response(resp).await);
        }
        let val = read_bounded_json(resp, &format!("JSON response from POST {suffix}")).await?;
        Ok((status, val))
    }

    /// Send an idempotent JSON control request with bounded retries on network errors and
    /// transient `503` responses (`CAPACITY_BUSY` / `STORAGE_UNAVAILABLE`), honoring `Retry-After`
    /// and appending `retry_ctx` (opaque `upload_id` / `idempotency_key`) on exhaustion.
    pub async fn post_json_idempotent(
        &self,
        suffix: &str,
        body: &serde_json::Value,
        retry_ctx: &str,
    ) -> ManagedResult<(StatusCode, serde_json::Value)> {
        for attempt in 0..=MAX_CONTROL_RETRIES {
            let resp = match self
                .auth_headers(self.http.post(self.endpoint(suffix)))
                .header(header::CONTENT_TYPE, "application/json")
                .json(body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let net_err = ManagedCloudError::Network(format!("POST {suffix} failed: {e}"));
                    if attempt < MAX_CONTROL_RETRIES {
                        tokio::time::sleep(control_retry_backoff(attempt + 1)).await;
                        continue;
                    }
                    return Err(append_retry_context(net_err, retry_ctx));
                }
            };
            let status = resp.status();
            if status.is_success() {
                match read_bounded_json(resp, &format!("JSON response from POST {suffix}")).await {
                    Ok(val) => return Ok((status, val)),
                    Err(net_err @ ManagedCloudError::Network(_)) => {
                        if attempt < MAX_CONTROL_RETRIES {
                            tokio::time::sleep(control_retry_backoff(attempt + 1)).await;
                            continue;
                        }
                        return Err(append_retry_context(net_err, retry_ctx));
                    }
                    Err(other) => return Err(other),
                }
            }
            if status == StatusCode::SERVICE_UNAVAILABLE {
                let delay =
                    parse_retry_after_delay(resp.headers(), control_retry_backoff(attempt + 1));
                let err = self.classify_error_response(resp).await;
                if is_retryable_503_error(&err) {
                    if attempt < MAX_CONTROL_RETRIES {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return Err(append_retry_context(err, retry_ctx));
                }
                return Err(err);
            }
            return Err(self.classify_error_response(resp).await);
        }
        Err(append_retry_context(
            ManagedCloudError::Network(format!("POST {suffix} failed after bounded retries")),
            retry_ctx,
        ))
    }

    pub fn raw_http(&self) -> &Client {
        &self.http
    }

    pub fn stream_http(&self) -> &Client {
        &self.stream_http
    }

    pub(super) fn release_http(&self) -> &Client {
        &self.release_http
    }

    pub fn stream_idle_timeout(&self) -> Duration {
        self.stream_idle_timeout
    }
}

pub fn classify_server_error(status: StatusCode, code: &str, detail: &str) -> ManagedCloudError {
    match code {
        "PROTOCOL_UNSUPPORTED" | "DIALECT_UNSUPPORTED" => {
            ManagedCloudError::ProtocolUnsupported(format!("{code}: {detail}"))
        }
        "INTEGRITY_MISMATCH" => {
            ManagedCloudError::IntegrityFailed(format!("INTEGRITY_MISMATCH: {detail}"))
        }
        "UNAUTHORIZED" | "SESSION_EXPIRED" | "SESSION_REVOKED" | "unauthorized" | "expired"
        | "revoked" => ManagedCloudError::AuthRequired(format!("{code}: {detail}")),
        "ROLE_REQUIRED" | "FORBIDDEN" | "ACCOUNT_DISABLED" => {
            ManagedCloudError::PermissionDenied(format!("{code}: {detail}"))
        }
        "DRILL_SUBJECT_DENIED"
        | "WRITE_CLOSED"
        | "QUOTA_EXCEEDED"
        | "LIMIT_EXCEEDED"
        | "BASE_CHANGED"
        | "STALE_EPOCH"
        | "INCARNATION_CHANGED"
        | "IDEMPOTENCY_CONFLICT"
        | "RETIREMENT_PENDING"
        | "SESSION_CLOSED"
        | "RESULT_EXPIRED"
        | "LEASE_EXPIRED"
        | "LEASE_LIMIT"
        | "CAPACITY_BUSY"
        | "REPOSITORY_NAME_INVALID"
        | "REPOSITORY_NAME_TAKEN" => ManagedCloudError::OperationBlocked {
            code: code.to_string(),
            detail: detail.to_string(),
        },
        _ if status == StatusCode::UNAUTHORIZED => {
            ManagedCloudError::AuthRequired(format!("{code}: {detail}"))
        }
        _ if status == StatusCode::FORBIDDEN => {
            ManagedCloudError::PermissionDenied(format!("{code}: {detail}"))
        }
        _ if status == StatusCode::NOT_FOUND => {
            ManagedCloudError::PermissionDenied(format!("{code}: {detail}"))
        }
        _ => ManagedCloudError::OperationBlocked {
            code: code.to_string(),
            detail: detail.to_string(),
        },
    }
}

/// Strictly validate optional top-level `capability` returned by `GET repositories`.
/// Rejects any candidate or prototype fields per CS-01.
pub fn parse_and_validate_capability(
    val: &serde_json::Value,
) -> ManagedResult<Option<ServerCapability>> {
    let Some(cap_val) = val.get("capability") else {
        return Ok(None);
    };
    let obj = cap_val.as_object().ok_or_else(|| {
        ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: server capability field is not a JSON object".to_string(),
        )
    })?;
    if obj.contains_key("candidate_doc_sha256")
        || obj.contains_key("prototype")
        || obj.contains_key("prototype_namespace")
    {
        return Err(ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: server advertised candidate or prototype capability fields"
                .to_string(),
        ));
    }
    let cap: ServerCapability = serde_json::from_value(cap_val.clone()).map_err(|e| {
        ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: invalid server capability object: {e}"
        ))
    })?;
    if cap.protocol_version != MANAGED_STORAGE_PROTOCOL_VERSION {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported server protocol_version '{}'",
            cap.protocol_version
        )));
    }
    if let Some(ref digest) = cap.frozen_doc_sha256
        && !is_lower_hex_64(digest)
    {
        return Err(ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: server frozen_doc_sha256 is malformed".to_string(),
        ));
    }
    Ok(Some(cap))
}

// ---------------------------------------------------------------------------
// Managed Sync Execution (CS-11)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedSyncOutput {
    pub host: String,
    pub subject_id: String,
    pub repository_id: String,
    /// Final (lower-case folded) name of the repository this run created. Absent when
    /// the run updated, rebuilt or resumed an existing repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub incarnation: String,
    pub generation: String,
    pub upload_id: String,
    pub seal_id: String,
    pub manifest_root: String,
    pub profile_id: String,
    pub profile_revision: String,
    pub chunks_uploaded: u64,
    pub chunks_reused: u64,
    pub pages_uploaded: u64,
    pub pages_reused: u64,
    pub logical_bytes: u64,
    pub completed_at: Option<String>,
    pub replayed: bool,
    #[serde(default)]
    pub export: Option<ManagedExportReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedAbortOutput {
    pub host: String,
    pub upload_id: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AbortSessionResponse {
    upload_id: String,
    state: String,
    #[serde(default)]
    subject_id: Option<String>,
    #[serde(default)]
    repository_id: Option<String>,
    #[serde(default)]
    incarnation: Option<String>,
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    cleanup: Option<String>,
    #[serde(default)]
    closed_at: Option<String>,
}

fn deserialize_tri_state_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
struct OpenSessionResponse {
    upload_id: String,
    #[serde(default)]
    subject_id: Option<String>,
    repository_id: String,
    incarnation: String,
    generation: String,
    #[serde(default, deserialize_with = "deserialize_tri_state_string")]
    base_generation: Option<Option<String>>,
    #[serde(default)]
    result_handle: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    profile_revision: Option<String>,
    #[serde(default)]
    replayed: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct InspectSealSummary {
    seal_id: String,
    manifest_root: String,
    stage_digest: String,
    page_count: String,
    occurrence_count: String,
    logical_bytes: String,
}

#[derive(Debug, Deserialize)]
struct InspectSessionResponse {
    upload_id: String,
    #[serde(default)]
    subject_id: Option<String>,
    repository_id: String,
    incarnation: String,
    generation: String,
    #[serde(default)]
    base_generation: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    expired: Option<bool>,
    #[serde(default)]
    result_handle: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    profile_revision: Option<String>,
    #[serde(default)]
    progress: Option<InspectProgress>,
    #[serde(default)]
    seal: Option<InspectSealSummary>,
    #[serde(default)]
    seal_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InspectProgress {
    #[serde(default)]
    staged_cursor: Option<[String; 2]>,
}

#[derive(Debug, Deserialize)]
struct StageBatchResponse {
    #[serde(default)]
    upload_id: Option<String>,
    next_cursor: [String; 2],
    stage_digest: String,
}

#[derive(Debug, Deserialize)]
struct NegotiateResponse {
    items: Vec<NegotiateResponseItem>,
}

#[derive(Debug, Deserialize)]
struct NegotiateResponseItem {
    #[serde(rename = "type")]
    item_type: String,
    #[serde(default)]
    occurrence: Option<String>,
    #[serde(default)]
    page_no: Option<String>,
    status: String,
    #[serde(default)]
    handle: Option<String>,
}

fn parse_managed_profile(profile_id: &str) -> ManagedResult<ManagedProfile> {
    match profile_id {
        "repository-v1" => Ok(ManagedProfile::RepositoryV1),
        "committed-files-v1" => Ok(ManagedProfile::CommittedFilesV1),
        other => Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: server session uses unsupported profile_id '{other}'"
        ))),
    }
}

fn resolve_protocol_handshake(
    flags: &ManagedSyncFlags,
    capability: Option<&ServerCapability>,
) -> ManagedResult<(String, String, String)> {
    resolve_protocol_handshake_for_profile(flags, flags.effective_profile(), capability)
}

fn resolve_protocol_handshake_for_profile(
    flags: &ManagedSyncFlags,
    profile: ManagedProfile,
    capability: Option<&ServerCapability>,
) -> ManagedResult<(String, String, String)> {
    let profile_str = profile.as_str();
    let explicit_digest = flags.protocol_digest.clone().or_else(|| {
        std::env::var(MANAGED_PROTOCOL_DIGEST_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    match capability {
        Some(cap) => {
            let server_digest = cap.frozen_doc_sha256.as_deref().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(
                    "PROTOCOL_UNSUPPORTED: server has not frozen the protocol document (frozen_doc_sha256 is null); managed writes are disabled"
                        .to_string(),
                )
            })?;
            if !is_lower_hex_64(server_digest) {
                return Err(ManagedCloudError::ProtocolUnsupported(
                    "PROTOCOL_UNSUPPORTED: server frozen_doc_sha256 is malformed".to_string(),
                ));
            }
            if let Some(ref exp) = explicit_digest
                && exp != server_digest
            {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: server frozen_doc_sha256 '{server_digest}' does not match expected '{exp}'"
                )));
            }
            let matched_profile = cap
                .writable_profiles
                .iter()
                .find(|p| p.profile_id == profile_str)
                .ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: server does not advertise writable profile '{profile_str}'"
                    ))
                })?;
            let profile_rev = flags
                .profile_revision
                .clone()
                .unwrap_or_else(|| matched_profile.revision.clone());
            if profile_rev != matched_profile.revision {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: requested profile_revision '{profile_rev}' does not match server '{}'",
                    matched_profile.revision
                )));
            }
            let policy_rev = flags
                .policy_revision
                .clone()
                .unwrap_or_else(|| cap.policy_revision.clone());
            if policy_rev != cap.policy_revision {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: requested policy_revision '{policy_rev}' does not match server '{}'",
                    cap.policy_revision
                )));
            }
            Ok((server_digest.to_string(), profile_rev, policy_rev))
        }
        None => {
            let digest = explicit_digest.ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(
                    "PROTOCOL_UNSUPPORTED: server did not advertise capability and no --protocol-digest was provided"
                        .to_string(),
                )
            })?;
            if !is_lower_hex_64(&digest) {
                return Err(ManagedCloudError::ProtocolUnsupported(
                    "PROTOCOL_UNSUPPORTED: --protocol-digest must be 64 lowercase hex characters"
                        .to_string(),
                ));
            }
            let profile_rev = flags
                .profile_revision
                .clone()
                .unwrap_or_else(|| "1".to_string());
            let policy_rev = flags
                .policy_revision
                .clone()
                .unwrap_or_else(|| "1".to_string());
            Ok((digest, profile_rev, policy_rev))
        }
    }
}

// ---------------------------------------------------------------------------
// Managed repository names
// ---------------------------------------------------------------------------

/// Longest managed repository name the service accepts, in characters.
pub const MANAGED_REPOSITORY_NAME_MAX_CHARS: usize = 63;
/// Prefix a managed repository name must not begin with.
const MANAGED_REPOSITORY_NAME_RESERVED_PREFIX: &str = "xn--";
/// The naming rule, worded once for every message that quotes it.
const MANAGED_REPOSITORY_NAME_RULE: &str = "A repository name is 1 to 63 characters of a-z, 0-9 and '-', does not begin or end with '-', and does not begin with 'xn--' (upper-case A-Z is folded to lower case)";
/// Longest prefix of a refused name echoed back in an error message, in characters.
const MAX_ECHOED_NAME_CHARS: usize = 80;

/// The part of the managed repository naming rule a name breaks.
///
/// [`Self::reason`] is the same token the service returns in the `reason` field of
/// `REPOSITORY_NAME_INVALID`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryNameViolation {
    /// Empty, or longer than [`MANAGED_REPOSITORY_NAME_MAX_CHARS`].
    Length,
    /// Contains a character other than `a-z`, `0-9` and `-` after folding.
    Characters,
    /// Begins or ends with `-`.
    HyphenEdge,
    /// Begins with `xn--`.
    ReservedPrefix,
}

impl RepositoryNameViolation {
    /// Wire `reason` token for this violation.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Length => "length",
            Self::Characters => "characters",
            Self::HyphenEdge => "hyphen_edge",
            Self::ReservedPrefix => "reserved_prefix",
        }
    }

    /// Parse a wire `reason` token; unknown tokens yield `None`.
    pub fn from_reason(reason: &str) -> Option<Self> {
        match reason {
            "length" => Some(Self::Length),
            "characters" => Some(Self::Characters),
            "hyphen_edge" => Some(Self::HyphenEdge),
            "reserved_prefix" => Some(Self::ReservedPrefix),
            _ => None,
        }
    }

    /// One-clause description of the broken part of the rule, independent of any input.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Length => "the name is empty or longer than 63 characters",
            Self::Characters => "the name contains a character other than a-z, 0-9 and '-'",
            Self::HyphenEdge => "the name begins or ends with '-'",
            Self::ReservedPrefix => "the name begins with the reserved prefix 'xn--'",
        }
    }
}

/// Length of a name as the service measures it: UTF-16 code units. For every name made
/// of the allowed characters this is the number of characters.
fn repository_name_length(name: &str) -> usize {
    name.encode_utf16().count()
}

/// Fold ASCII `A`-`Z` to lower case (no trimming, no other transformation) and check the
/// result against the managed repository naming rule.
///
/// Returns the folded name, which is the spelling the service stores, or the first part
/// of the rule the name breaks. The order (length, characters, edge hyphen, reserved
/// prefix) and the length unit are the service's, so both sides give the same reason.
pub fn normalize_managed_repository_name(raw: &str) -> Result<String, RepositoryNameViolation> {
    let folded = raw.to_ascii_lowercase();
    let length = repository_name_length(&folded);
    if length == 0 || length > MANAGED_REPOSITORY_NAME_MAX_CHARS {
        return Err(RepositoryNameViolation::Length);
    }
    if !folded
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(RepositoryNameViolation::Characters);
    }
    if folded.starts_with('-') || folded.ends_with('-') {
        return Err(RepositoryNameViolation::HyphenEdge);
    }
    if folded.starts_with(MANAGED_REPOSITORY_NAME_RESERVED_PREFIX) {
        return Err(RepositoryNameViolation::ReservedPrefix);
    }
    Ok(folded)
}

/// Derive one usable spelling from a refused name: fold to lower case, replace every
/// other character with `-`, collapse hyphen runs, drop edge hyphens and cut to
/// [`MANAGED_REPOSITORY_NAME_MAX_CHARS`].
///
/// Returns `None` when nothing usable is left (for example a name made only of
/// punctuation). A returned name always satisfies the naming rule.
pub fn suggest_managed_repository_name(raw: &str) -> Option<String> {
    let mut candidate = String::new();
    for c in raw.chars() {
        // One extra character is enough to know the cut below is needed.
        if candidate.len() > MANAGED_REPOSITORY_NAME_MAX_CHARS {
            break;
        }
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            candidate.push(c);
        } else if !candidate.is_empty() && !candidate.ends_with('-') {
            // Collapses runs (so no `xn--` prefix survives) and never leads with `-`.
            candidate.push('-');
        }
    }
    // `candidate` is pure ASCII, so byte length equals character count.
    candidate.truncate(MANAGED_REPOSITORY_NAME_MAX_CHARS);
    let candidate = candidate.trim_end_matches('-');
    normalize_managed_repository_name(candidate).ok()
}

/// Render a user-supplied value for an error message: escaped, single-quoted and bounded.
fn quote_for_message(raw: &str) -> String {
    let mut shown: String = raw
        .chars()
        .take(MAX_ECHOED_NAME_CHARS)
        .flat_map(char::escape_debug)
        .collect();
    if raw.chars().count() > MAX_ECHOED_NAME_CHARS {
        shown.push_str("...");
    }
    format!("'{shown}'")
}

/// Describe how `raw` breaks the rule, naming the offending length, character or edge.
fn describe_repository_name_violation(raw: &str, violation: RepositoryNameViolation) -> String {
    match violation {
        RepositoryNameViolation::Length => {
            let length = repository_name_length(raw);
            if length == 0 {
                "the name is empty".to_string()
            } else if raw.is_ascii() {
                format!(
                    "the name is {length} characters long and the limit is {MANAGED_REPOSITORY_NAME_MAX_CHARS}"
                )
            } else {
                // The service measures UTF-16 code units, which is not a character count
                // for this input, so no number is printed.
                format!(
                    "the name is too long; the limit is {MANAGED_REPOSITORY_NAME_MAX_CHARS} characters"
                )
            }
        }
        RepositoryNameViolation::Characters => {
            let offending = raw.chars().find(|c| {
                let c = c.to_ascii_lowercase();
                !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            });
            match offending {
                Some(c) => format!("the character '{}' is not allowed", c.escape_debug()),
                None => violation.summary().to_string(),
            }
        }
        RepositoryNameViolation::HyphenEdge => match (raw.starts_with('-'), raw.ends_with('-')) {
            (true, true) => "the name begins and ends with '-'".to_string(),
            (true, false) => "the name begins with '-'".to_string(),
            (false, true) => "the name ends with '-'".to_string(),
            (false, false) => violation.summary().to_string(),
        },
        RepositoryNameViolation::ReservedPrefix => violation.summary().to_string(),
    }
}

/// Build the local refusal for a `--display-name` that breaks the naming rule.
fn invalid_repository_name_error(
    raw: &str,
    violation: RepositoryNameViolation,
) -> ManagedCloudError {
    let fix = match suggest_managed_repository_name(raw) {
        Some(suggestion) => format!("Try --display-name {suggestion}"),
        None => "No usable name can be derived from this input; pass a --display-name that follows the rule, for example my-repo".to_string(),
    };
    ManagedCloudError::InvalidRepositoryName {
        reason: violation.reason().to_string(),
        detail: format!(
            "invalid --display-name {}: {} (reason: {}). {MANAGED_REPOSITORY_NAME_RULE}. {fix}",
            quote_for_message(raw),
            describe_repository_name_violation(raw, violation),
            violation.reason(),
        ),
    }
}

/// Turn the service's repository-name refusals of an `open` request into messages that
/// say what to do next, keeping the machine code. Every other error passes through.
///
/// `new_name` is the folded name sent when this run creates a repository;
/// `rebuild_repo_id` is `--repo-id` when the run targets an existing repository, whose
/// stored name the service reuses and the client never sends.
fn explain_repository_name_refusal(
    err: ManagedCloudError,
    subject: &str,
    new_name: Option<&str>,
    rebuild_repo_id: Option<&str>,
) -> ManagedCloudError {
    // `reason` is the answer's own `reason` field; the flattened detail text is not read.
    let (code, reason) = match err {
        ManagedCloudError::RepositoryNameRefused { code, reason, .. } => (code, reason),
        other => return other,
    };
    let subject = quote_for_message(subject);
    let explained = if code == "REPOSITORY_NAME_TAKEN" {
        match (rebuild_repo_id, new_name) {
            (Some(repo_id), _) => format!(
                "the stored name of repository {} is now used by another repository of subject {subject}. A rebuild keeps the stored name and cannot change it: retry after that other repository has been deleted and its release has completed, or keep using that other repository",
                quote_for_message(repo_id)
            ),
            (None, Some(name)) => format!(
                "another repository of subject {subject} that is not released already uses the name {} (names are compared after lower-casing). Pass a different --display-name, or delete that repository and retry after its release has completed",
                quote_for_message(name)
            ),
            (None, None) => format!(
                "another repository of subject {subject} that is not released already uses this name. Pass a different --display-name, or delete that repository and retry after its release has completed"
            ),
        }
    } else {
        let reason = match reason.as_deref() {
            None => "the service gave no reason".to_string(),
            Some(token) => match RepositoryNameViolation::from_reason(token) {
                Some(violation) => {
                    format!("reason: {}; {}", violation.reason(), violation.summary())
                }
                None => format!(
                    "reason: {}, which this version of Libra does not know",
                    quote_for_message(token)
                ),
            },
        };
        match (rebuild_repo_id, new_name) {
            (Some(repo_id), _) => format!(
                "the service refused the stored name of repository {} ({reason}). {MANAGED_REPOSITORY_NAME_RULE}. A rebuild keeps the stored name and cannot change it: create a new repository with a --display-name that follows the rule instead",
                quote_for_message(repo_id)
            ),
            (None, name) => format!(
                "the service refused the repository name{} ({reason}). {MANAGED_REPOSITORY_NAME_RULE}. Pass a --display-name that follows the rule; if this name already does, the service applies a rule this version of Libra does not know: upgrade Libra and retry",
                name.map(|n| format!(" {}", quote_for_message(n)))
                    .unwrap_or_default()
            ),
        }
    };
    ManagedCloudError::RepositoryNameRefused {
        code,
        reason,
        detail: explained,
    }
}

/// Validate arguments for `libra cloud sync --managed --abort-upload-id <UPLOAD_ID>`.
pub fn validate_managed_abort_args(flags: &ManagedSyncFlags) -> ManagedResult<String> {
    if flags.clear_self_managed_metadata_cache {
        return Err(ManagedCloudError::InvalidArguments(
            "--clear-self-managed-metadata-cache applies only to self-managed `libra cloud sync`, not `--managed`"
                .to_string(),
        ));
    }
    let Some(ref raw_id) = flags.abort_upload_id else {
        return Err(ManagedCloudError::InvalidArguments(
            "--abort-upload-id <UPLOAD_ID> is required to abort an upload session".to_string(),
        ));
    };
    let abort_id = raw_id.trim();
    if abort_id.is_empty() {
        return Err(ManagedCloudError::InvalidArguments(
            "--abort-upload-id must not be empty".to_string(),
        ));
    }
    let conflicting = flags.explicit_non_abort_managed_flag_names();
    if !conflicting.is_empty() {
        return Err(ManagedCloudError::InvalidArguments(format!(
            "--abort-upload-id cannot be combined with {} (only --managed and --host are accepted with --abort-upload-id)",
            conflicting.join(", ")
        )));
    }
    Ok(abort_id.to_string())
}

/// Validate the flags of an upload run. Returns the folded name of the repository this
/// run creates (`--display-name` without `--repo-id`), or `None` for a run that targets
/// an existing repository or resumes a session.
fn validate_managed_sync_args(flags: &ManagedSyncFlags) -> ManagedResult<Option<String>> {
    if flags.clear_self_managed_metadata_cache {
        return Err(ManagedCloudError::InvalidArguments(
            "--clear-self-managed-metadata-cache applies only to self-managed `libra cloud sync`, not `--managed`"
                .to_string(),
        ));
    }
    if flags.abort_upload_id.is_some() {
        return Err(ManagedCloudError::InvalidArguments(
            "--abort-upload-id cannot be used with upload execution; run abort path".to_string(),
        ));
    }
    if let Some(ref resume_id) = flags.resume_upload_id {
        if resume_id.trim().is_empty() {
            return Err(ManagedCloudError::InvalidArguments(
                "--resume-upload-id must not be empty".to_string(),
            ));
        }
        if flags.display_name.is_some() {
            return Err(ManagedCloudError::InvalidArguments(
                "--display-name cannot be combined with --resume-upload-id".to_string(),
            ));
        }
        return Ok(None);
    }
    let Some(ref subject) = flags.subject else {
        return Err(ManagedCloudError::InvalidArguments(
            "--subject <SUBJECT_ID> is required for `libra cloud sync --managed`".to_string(),
        ));
    };
    if subject.trim().is_empty() {
        return Err(ManagedCloudError::InvalidArguments(
            "--subject must not be empty".to_string(),
        ));
    }
    if flags.repo_id.is_none() {
        // Only an absent flag is "missing": every value that was passed, an empty or
        // blank one included, is judged by the naming rule below.
        let Some(raw_name) = flags.display_name.as_deref() else {
            return Err(ManagedCloudError::InvalidArguments(
                "provide --display-name <NAME> when creating a new managed repository, or pass --repo-id and --incarnation for an existing repository"
                    .to_string(),
            ));
        };
        if flags.incarnation.is_some() || flags.base_generation.is_some() {
            return Err(ManagedCloudError::InvalidArguments(
                "--incarnation and --base-generation require --repo-id".to_string(),
            ));
        }
        // Checked here, before any snapshot capture or network request, so a name the
        // service would refuse never costs a capture. The name is not trimmed.
        let folded = normalize_managed_repository_name(raw_name)
            .map_err(|violation| invalid_repository_name_error(raw_name, violation))?;
        return Ok(Some(folded));
    } else {
        if flags.display_name.is_some() {
            return Err(ManagedCloudError::InvalidArguments(
                "--display-name cannot be passed together with --repo-id".to_string(),
            ));
        }
        if flags.incarnation.is_none() {
            return Err(ManagedCloudError::InvalidArguments(
                "--incarnation <N> is required when updating an existing --repo-id".to_string(),
            ));
        }
    }
    Ok(None)
}

/// Strictly parse a canonical non-negative decimal wire integer (no leading `+`/`-`,
/// no whitespace, no leading zeros except `"0"`, within signed 64-bit bounds `<= i64::MAX`).
fn parse_canonical_wire_u64(raw: &str, context: &str) -> ManagedResult<u64> {
    if raw.is_empty()
        || raw.len() > 19
        || (raw.len() > 1 && raw.starts_with('0'))
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} '{raw}' is not a canonical decimal integer"
        )));
    }
    let val = raw.parse::<u64>().map_err(|e| {
        ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: malformed {context} '{raw}': {e}"
        ))
    })?;
    if val > i64::MAX as u64 {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} '{raw}' exceeds signed 64-bit maximum"
        )));
    }
    Ok(val)
}

fn validate_wire_non_empty_id(field: &str, value: &str) -> ManagedResult<()> {
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: server response field '{field}' must be non-empty without whitespace or control characters"
        )));
    }
    Ok(())
}

fn parse_cursor_pair(pair: &[String; 2], context: &str) -> ManagedResult<[u64; 2]> {
    let page = parse_canonical_wire_u64(&pair[0], &format!("{context} page index"))?;
    let row = parse_canonical_wire_u64(&pair[1], &format!("{context} row index"))?;
    Ok([page, row])
}

#[derive(Debug, Clone)]
struct ValidatedInspectSeal {
    seal_id: String,
    manifest_root: String,
    stage_digest: String,
    page_count: u64,
    occurrence_count: u64,
    logical_bytes: u64,
}

fn validate_inspect_seal(raw: InspectSealSummary) -> ManagedResult<ValidatedInspectSeal> {
    validate_wire_non_empty_id("inspect.seal.seal_id", &raw.seal_id)?;
    if !is_lower_hex_64(&raw.manifest_root) {
        return Err(ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: inspect.seal.manifest_root must be 64 lowercase hex characters"
                .to_string(),
        ));
    }
    if !is_lower_hex_64(&raw.stage_digest) {
        return Err(ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: inspect.seal.stage_digest must be 64 lowercase hex characters"
                .to_string(),
        ));
    }
    let page_count = parse_canonical_wire_u64(&raw.page_count, "inspect.seal.page_count")?;
    if page_count == 0 {
        return Err(ManagedCloudError::ProtocolUnsupported(
            "PROTOCOL_UNSUPPORTED: inspect.seal.page_count must be at least 1".to_string(),
        ));
    }
    let occurrence_count =
        parse_canonical_wire_u64(&raw.occurrence_count, "inspect.seal.occurrence_count")?;
    let logical_bytes = parse_canonical_wire_u64(&raw.logical_bytes, "inspect.seal.logical_bytes")?;
    Ok(ValidatedInspectSeal {
        seal_id: raw.seal_id,
        manifest_root: raw.manifest_root,
        stage_digest: raw.stage_digest,
        page_count,
        occurrence_count,
        logical_bytes,
    })
}

struct ValidatedPublishedFields {
    subject_id: String,
    repository_id: String,
    incarnation: String,
    generation: String,
    seal_id: String,
    manifest_root: String,
    profile_id: String,
    profile_revision: String,
    page_count: u64,
    occurrence_count: u64,
    logical_bytes: u64,
    completed_at: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn parse_published_result_fields(
    res_val: &serde_json::Value,
    expected_subject_id: &str,
    expected_repository_id: &str,
    expected_incarnation: &str,
    expected_generation: &str,
    expected_profile_id: Option<&str>,
    expected_profile_rev: Option<&str>,
    expected_seal: Option<&ValidatedInspectSeal>,
    expected_seal_id_only: Option<&str>,
    explicit_protocol_digest: Option<&str>,
    context: &str,
) -> ManagedResult<ValidatedPublishedFields> {
    let seal_obj = res_val.get("seal").and_then(|v| v.as_object());

    let res_subject = match res_val.get("subject_id") {
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} subject_id is not a string"
                ))
            })?;
            validate_wire_non_empty_id(&format!("{context}.subject_id"), s)?;
            if !expected_subject_id.is_empty() && s != expected_subject_id {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} subject_id '{s}' does not match session '{expected_subject_id}'"
                )));
            }
            s.to_string()
        }
        None => {
            validate_wire_non_empty_id(&format!("{context}.subject_id"), expected_subject_id)?;
            expected_subject_id.to_string()
        }
    };

    let res_repo = match res_val.get("repository_id") {
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} repository_id is not a string"
                ))
            })?;
            validate_wire_non_empty_id(&format!("{context}.repository_id"), s)?;
            if s != expected_repository_id {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} repository_id '{s}' does not match session '{expected_repository_id}'"
                )));
            }
            s.to_string()
        }
        None => {
            validate_wire_non_empty_id(
                &format!("{context}.repository_id"),
                expected_repository_id,
            )?;
            expected_repository_id.to_string()
        }
    };

    let res_inc = match res_val.get("incarnation") {
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} incarnation is not a string"
                ))
            })?;
            let _ = parse_canonical_wire_u64(s, &format!("{context}.incarnation"))?;
            if s != expected_incarnation {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} incarnation '{s}' does not match session '{expected_incarnation}'"
                )));
            }
            s.to_string()
        }
        None => {
            let _ =
                parse_canonical_wire_u64(expected_incarnation, &format!("{context}.incarnation"))?;
            expected_incarnation.to_string()
        }
    };

    let res_gen = match res_val.get("generation") {
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} generation is not a string"
                ))
            })?;
            let gen_u64 = parse_canonical_wire_u64(s, &format!("{context}.generation"))?;
            if gen_u64 == 0 {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} generation must be >= 1"
                )));
            }
            if s != expected_generation {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} generation '{s}' does not match session '{expected_generation}'"
                )));
            }
            s.to_string()
        }
        None => {
            let gen_u64 =
                parse_canonical_wire_u64(expected_generation, &format!("{context}.generation"))?;
            if gen_u64 == 0 {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} generation must be >= 1"
                )));
            }
            expected_generation.to_string()
        }
    };

    let top_seal_id = match res_val.get("seal_id") {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal_id is not a string"
            ))
        })?),
        None => None,
    };
    let nested_seal_id = match seal_obj.and_then(|s| s.get("seal_id")) {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.seal_id is not a string"
            ))
        })?),
        None => None,
    };
    let seal_id = match (top_seal_id, nested_seal_id) {
        (Some(a), Some(b)) => {
            if a != b {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} top-level seal_id '{a}' disagrees with seal.seal_id '{b}'"
                )));
            }
            a
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} response missing required seal_id"
            )));
        }
    };
    validate_wire_non_empty_id(&format!("{context}.seal_id"), seal_id)?;

    let top_manifest_root = match res_val.get("manifest_root") {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} manifest_root is not a string"
            ))
        })?),
        None => None,
    };
    let nested_manifest_root = match seal_obj.and_then(|s| s.get("manifest_root")) {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.manifest_root is not a string"
            ))
        })?),
        None => None,
    };
    let manifest_root = match (top_manifest_root, nested_manifest_root) {
        (Some(a), Some(b)) => {
            if a != b {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} top-level manifest_root '{a}' disagrees with seal.manifest_root '{b}'"
                )));
            }
            a
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} response missing required manifest_root"
            )));
        }
    };
    if !is_lower_hex_64(manifest_root) {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} manifest_root '{manifest_root}' must be 64 lowercase hex characters"
        )));
    }

    let seal_count_str = |field: &str| -> ManagedResult<&str> {
        let nested = match seal_obj.and_then(|s| s.get(field)) {
            Some(v) => Some(v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} seal.{field} must be a canonical decimal string"
                ))
            })?),
            None => None,
        };
        let top = match res_val.get(field) {
            Some(v) => Some(v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} {field} must be a canonical decimal string"
                ))
            })?),
            None => None,
        };
        match (top, nested) {
            (Some(a), Some(b)) => {
                if a != b {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "INTEGRITY_MISMATCH: {context} top-level {field} '{a}' disagrees with seal.{field} '{b}'"
                    )));
                }
                Ok(a)
            }
            (Some(a), None) | (None, Some(a)) => Ok(a),
            (None, None) => Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} response missing required seal.{field}"
            ))),
        }
    };
    let logical_bytes = parse_canonical_wire_u64(
        seal_count_str("logical_bytes")?,
        &format!("{context}.seal.logical_bytes"),
    )?;
    let occurrence_count = parse_canonical_wire_u64(
        seal_count_str("occurrence_count")?,
        &format!("{context}.seal.occurrence_count"),
    )?;
    let page_count = parse_canonical_wire_u64(
        seal_count_str("page_count")?,
        &format!("{context}.seal.page_count"),
    )?;
    if page_count == 0 {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} seal.page_count must be >= 1"
        )));
    }

    if let Some(raw_digest) = seal_obj.and_then(|s| s.get("frozen_doc_sha256")) {
        let returned_digest = raw_digest.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.frozen_doc_sha256 must be a string"
            ))
        })?;
        if !is_lower_hex_64(returned_digest) {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.frozen_doc_sha256 '{returned_digest}' must be 64 lowercase hex characters"
            )));
        }
        if let Some(exp_digest) = explicit_protocol_digest
            && returned_digest != exp_digest
        {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.frozen_doc_sha256 '{returned_digest}' does not match expected '{exp_digest}'"
            )));
        }
    }

    let top_stage_digest = match res_val.get("stage_digest") {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} stage_digest must be a string"
            ))
        })?),
        None => None,
    };
    let nested_stage_digest = match seal_obj.and_then(|s| s.get("stage_digest")) {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.stage_digest must be a string"
            ))
        })?),
        None => None,
    };
    if expected_seal.is_none() && (top_stage_digest.is_some() || nested_stage_digest.is_some()) {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: {context} returned unverified stage_digest without an expected seal to verify it against"
        )));
    }
    let returned_stage_digest = match (top_stage_digest, nested_stage_digest) {
        (Some(a), Some(b)) => {
            if a != b {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} top-level stage_digest '{a}' disagrees with seal.stage_digest '{b}'"
                )));
            }
            Some(a)
        }
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    if let Some(sd) = returned_stage_digest {
        if !is_lower_hex_64(sd) {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.stage_digest '{sd}' must be 64 lowercase hex characters"
            )));
        }
        if let Some(exp_seal) = expected_seal
            && sd != exp_seal.stage_digest
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "INTEGRITY_MISMATCH: {context} seal.stage_digest '{sd}' does not match expected '{}'",
                exp_seal.stage_digest
            )));
        }
    }

    if let Some(exp_seal) = expected_seal {
        if seal_id != exp_seal.seal_id
            || manifest_root != exp_seal.manifest_root
            || page_count != exp_seal.page_count
            || occurrence_count != exp_seal.occurrence_count
            || logical_bytes != exp_seal.logical_bytes
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "INTEGRITY_MISMATCH: {context} seal metadata does not match inspected session seal"
            )));
        }
    } else if let Some(exp_sid) = expected_seal_id_only
        && seal_id != exp_sid
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "INTEGRITY_MISMATCH: {context} seal_id '{seal_id}' does not match inspected '{exp_sid}'"
        )));
    }

    let top_profile_id = match res_val.get("profile_id") {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} profile_id must be a string"
            ))
        })?),
        None => None,
    };
    let nested_profile_id = match seal_obj.and_then(|s| s.get("profile_id")) {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.profile_id must be a string"
            ))
        })?),
        None => None,
    };
    let profile_id = match (top_profile_id, nested_profile_id) {
        (Some(a), Some(b)) => {
            if a != b {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} top-level profile_id '{a}' disagrees with seal.profile_id '{b}'"
                )));
            }
            a
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => expected_profile_id.ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} response missing required profile_id"
            ))
        })?,
    };
    let _ = parse_managed_profile(profile_id)?;
    if let Some(exp_prof) = expected_profile_id
        && profile_id != exp_prof
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "INTEGRITY_MISMATCH: {context} profile_id '{profile_id}' does not match session '{exp_prof}'"
        )));
    }

    let top_profile_rev = match res_val.get("profile_revision") {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} profile_revision must be a string"
            ))
        })?),
        None => None,
    };
    let nested_profile_rev = match seal_obj.and_then(|s| s.get("profile_revision")) {
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} seal.profile_revision must be a string"
            ))
        })?),
        None => None,
    };
    let profile_revision = match (top_profile_rev, nested_profile_rev) {
        (Some(a), Some(b)) => {
            if a != b {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: {context} top-level profile_revision '{a}' disagrees with seal.profile_revision '{b}'"
                )));
            }
            a
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => expected_profile_rev.ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: {context} response missing required profile_revision"
            ))
        })?,
    };
    validate_wire_non_empty_id(&format!("{context}.profile_revision"), profile_revision)?;
    if let Some(exp_rev) = expected_profile_rev
        && profile_revision != exp_rev
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "INTEGRITY_MISMATCH: {context} profile_revision '{profile_revision}' does not match session '{exp_rev}'"
        )));
    }

    let completed_at = match res_val.get("completed_at") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} completed_at must be a string"
                ))
            })?;
            if s.trim().is_empty() || chrono::DateTime::parse_from_rfc3339(s).is_err() {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: {context} completed_at '{s}' is not a valid RFC3339 timestamp"
                )));
            }
            Some(s.to_string())
        }
    };

    Ok(ValidatedPublishedFields {
        subject_id: res_subject,
        repository_id: res_repo,
        incarnation: res_inc,
        generation: res_gen,
        seal_id: seal_id.to_string(),
        manifest_root: manifest_root.to_string(),
        profile_id: profile_id.to_string(),
        profile_revision: profile_revision.to_string(),
        page_count,
        occurrence_count,
        logical_bytes,
        completed_at,
    })
}

enum SyncWorkPlan {
    /// Fresh upload or resuming an `open` session: requires a local snapshot and runs
    /// negotiate -> PUT -> stage -> seal -> publish.
    FullOrOpen {
        staged: Box<StagedManagedSnapshot>,
        staged_cursor: [u64; 2],
    },
    /// Resuming an already-`sealed` session: NEVER rescans the local repository; drives
    /// idempotent `seal` using inspected seal metadata -> `publish`.
    SealedWithSummary(ValidatedInspectSeal),
    /// Compatibility fallback for an older/mock server returning `state == "sealed"` with
    /// only `seal_id` (no `stage_digest`): skips `seal` and jumps straight to `publish`.
    SealedPublishOnly { seal_id: String },
}

async fn build_local_managed_snapshot(
    flags: &ManagedSyncFlags,
    profile: ManagedProfile,
) -> ManagedResult<StagedManagedSnapshot> {
    let snap_args = ManagedSnapshotArgs {
        output: None,
        capture_mode: flags.effective_capture_mode(),
        external_writes_stopped: flags.external_writes_stopped,
        atomic_source: flags.atomic_source.clone(),
        profile,
        chunk_size: flags.effective_chunk_size(),
        repo: None,
        verify_only: true,
        quarantine_local_controls: false,
    };
    build_staged_managed_snapshot(&snap_args, false).await
}

fn make_publish_key(flags: &ManagedSyncFlags, open_key: &str) -> String {
    if flags.resume_upload_id.is_some() {
        return flags
            .idempotency_key
            .clone()
            .unwrap_or_else(|| format!("pub-{}", uuid::Uuid::now_v7().hyphenated()));
    }
    let candidate = format!("pub-{open_key}");
    if candidate.len() <= 128 {
        candidate
    } else {
        format!("pub-{}", uuid::Uuid::now_v7().hyphenated())
    }
}

/// Abort an unfinished managed upload session via `POST /api/repository-storage/sessions { op: "abort", upload_id }`.
///
/// Runs cleanly outside any local `.libra` repository and uses bounded idempotent retries on
/// transient network or `503` responses.
pub async fn run_managed_abort(flags: &ManagedSyncFlags) -> ManagedResult<ManagedAbortOutput> {
    let abort_id = validate_managed_abort_args(flags)?;
    let client = ManagedStorageClient::connect(flags.effective_host()).await?;
    let retry_ctx = format!("upload_id={abort_id}");
    let (_, val) = client
        .post_json_idempotent(
            "sessions",
            &serde_json::json!({
                "op": "abort",
                "upload_id": abort_id,
            }),
            &retry_ctx,
        )
        .await?;
    let parsed: AbortSessionResponse = serde_json::from_value(val).map_err(|e| {
        ManagedCloudError::ProtocolUnsupported(format!("invalid abort session response: {e}"))
    })?;
    if parsed.upload_id != abort_id {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: abort response upload_id '{}' does not match requested '{abort_id}'",
            parsed.upload_id
        )));
    }
    if !matches!(parsed.state.as_str(), "aborted" | "expired") {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: abort response returned unexpected session state '{}'",
            parsed.state
        )));
    }
    Ok(ManagedAbortOutput {
        host: client.origin().to_string(),
        upload_id: parsed.upload_id,
        state: parsed.state,
        subject_id: parsed.subject_id,
        repository_id: parsed.repository_id,
        incarnation: parsed.incarnation,
        generation: parsed.generation,
        cleanup: parsed.cleanup,
        closed_at: parsed.closed_at,
    })
}

/// Perform full managed snapshot upload/sync (CS-11).
pub async fn run_managed_sync(flags: &ManagedSyncFlags) -> ManagedResult<ManagedSyncOutput> {
    // Folded name of the repository this run creates; `None` for updates, rebuilds and resumes.
    let new_repository_name = validate_managed_sync_args(flags)?;

    // 1. Connect to the managed storage server.
    let client = ManagedStorageClient::connect(flags.effective_host()).await?;

    // 2. Determine session state BEFORE scanning local repo on `--resume-upload-id`
    //    so `aborted`, `expired`, `published`, and `sealed` sessions NEVER re-scan the repository.
    let open_key = flags
        .idempotency_key
        .clone()
        .unwrap_or_else(|| uuid::Uuid::now_v7().hyphenated().to_string());
    let explicit_protocol_digest = flags.protocol_digest.clone().or_else(|| {
        std::env::var(MANAGED_PROTOCOL_DIGEST_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    let (
        work_plan,
        upload_id,
        subject_id,
        repository_id,
        incarnation,
        generation,
        effective_base_generation,
        result_handle,
        effective_profile_id,
        effective_profile_rev,
        negotiated_frozen_doc_sha256,
        mut session_replayed,
    ) = if let Some(ref raw_resume_id) = flags.resume_upload_id {
        let resume_id = raw_resume_id.trim();
        let resume_ctx = format!("upload_id={resume_id}");
        let (_, val) = client
            .post_json_idempotent(
                "sessions",
                &serde_json::json!({
                    "op": "inspect",
                    "upload_id": resume_id,
                }),
                &resume_ctx,
            )
            .await?;
        let has_base_generation_field = val
            .as_object()
            .is_some_and(|obj| obj.contains_key("base_generation"));
        let inspected: InspectSessionResponse = serde_json::from_value(val).map_err(|e| {
            ManagedCloudError::ProtocolUnsupported(format!("invalid inspect session response: {e}"))
        })?;
        validate_wire_non_empty_id("inspect.upload_id", &inspected.upload_id)?;
        if inspected.upload_id != resume_id {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: inspect response upload_id '{}' does not match requested '{resume_id}'",
                inspected.upload_id
            )));
        }
        validate_wire_non_empty_id("inspect.repository_id", &inspected.repository_id)?;
        let _ = parse_canonical_wire_u64(&inspected.incarnation, "inspect.incarnation")?;
        let inspected_gen_u64 =
            parse_canonical_wire_u64(&inspected.generation, "inspect.generation")?;
        if inspected_gen_u64 == 0 {
            return Err(ManagedCloudError::ProtocolUnsupported(
                "PROTOCOL_UNSUPPORTED: inspect response generation must be >= 1".to_string(),
            ));
        }
        if let Some(ref bg) = inspected.base_generation {
            let _ = parse_canonical_wire_u64(bg, "inspect.base_generation")?;
        }

        let inspected_result_handle = match inspected.result_handle {
            Some(h) => {
                validate_wire_non_empty_id("inspect.result_handle", &h)?;
                h
            }
            None => inspected.upload_id.clone(),
        };

        // Validate ALL caller-supplied flags against the authoritative inspected session.
        if let (Some(flag_subj), Some(server_subj)) =
            (flags.subject.as_deref(), inspected.subject_id.as_deref())
            && flag_subj != server_subj
        {
            return Err(ManagedCloudError::InvalidArguments(format!(
                "--subject '{flag_subj}' does not match resumed upload session subject '{server_subj}'"
            )));
        }
        if let Some(flag_repo) = flags.repo_id.as_deref()
            && flag_repo != inspected.repository_id
        {
            return Err(ManagedCloudError::InvalidArguments(format!(
                "--repo-id '{flag_repo}' does not match resumed upload session repository '{}'",
                inspected.repository_id
            )));
        }
        if let Some(flag_inc) = flags.incarnation {
            let flag_inc_str = flag_inc.to_string();
            if flag_inc_str != inspected.incarnation {
                return Err(ManagedCloudError::InvalidArguments(format!(
                    "--incarnation '{flag_inc_str}' does not match resumed upload session incarnation '{}'",
                    inspected.incarnation
                )));
            }
        }
        if let (Some(flag_profile), Some(server_profile)) =
            (flags.profile, inspected.profile_id.as_deref())
            && flag_profile.as_str() != server_profile
        {
            return Err(ManagedCloudError::InvalidArguments(format!(
                "--profile '{}' does not match resumed upload session profile '{server_profile}'",
                flag_profile.as_str()
            )));
        }
        if let (Some(flag_rev), Some(server_rev)) = (
            flags.profile_revision.as_deref(),
            inspected.profile_revision.as_deref(),
        ) && flag_rev != server_rev
        {
            return Err(ManagedCloudError::InvalidArguments(format!(
                "--profile-revision '{flag_rev}' does not match resumed upload session profile_revision '{server_rev}'"
            )));
        }

        let inspected_subject_id = inspected
            .subject_id
            .clone()
            .or_else(|| flags.subject.clone())
            .unwrap_or_default();

        let effective_base_gen = if has_base_generation_field {
            if let Some(flag_gen) = flags.base_generation {
                let flag_gen_str = flag_gen.to_string();
                if inspected.base_generation.as_deref() != Some(flag_gen_str.as_str()) {
                    return Err(ManagedCloudError::InvalidArguments(format!(
                        "--base-generation '{flag_gen_str}' does not match resumed upload session base_generation '{:?}'",
                        inspected.base_generation
                    )));
                }
            }
            inspected.base_generation.clone()
        } else {
            flags.base_generation.map(|g| g.to_string())
        };

        let validated_inspect_seal = match inspected.seal {
            Some(raw_seal) => Some(validate_inspect_seal(raw_seal)?),
            None => None,
        };
        if let Some(ref top_sid) = inspected.seal_id {
            validate_wire_non_empty_id("inspect.seal_id", top_sid)?;
            if let Some(ref nested_seal) = validated_inspect_seal
                && top_sid != &nested_seal.seal_id
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: inspect top-level seal_id '{top_sid}' disagrees with inspect.seal.seal_id '{}'",
                    nested_seal.seal_id
                )));
            }
        }

        let state = inspected.state.as_deref().ok_or_else(|| {
            ManagedCloudError::ProtocolUnsupported(
                "PROTOCOL_UNSUPPORTED: inspect session response missing state".to_string(),
            )
        })?;

        match state {
            "published" => {
                // Require `inspect` to supply at least `seal` or `seal_id` so the fetched
                // durable `result` is never accepted without a seal identity cross-check.
                if validated_inspect_seal.is_none() && inspected.seal_id.is_none() {
                    return Err(ManagedCloudError::ProtocolUnsupported(
                        "PROTOCOL_UNSUPPORTED: published upload session inspect response missing seal metadata; refusing to accept unverified commit result"
                            .to_string(),
                    ));
                }
                // Check `published` BEFORE `expired`: commit results are retained for 7 days
                // even after the 24h upload session TTL passes.
                let (res_status, res_val) = client
                    .post_json_idempotent(
                        "commit",
                        &serde_json::json!({
                            "op": "result",
                            "result_handle": inspected_result_handle,
                        }),
                        &resume_ctx,
                    )
                    .await?;
                if res_status != StatusCode::OK && res_status != StatusCode::CREATED {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: commit result returned unexpected HTTP {} status",
                        res_status.as_u16()
                    )));
                }
                let parsed = parse_published_result_fields(
                    &res_val,
                    &inspected_subject_id,
                    &inspected.repository_id,
                    &inspected.incarnation,
                    &inspected.generation,
                    inspected.profile_id.as_deref(),
                    inspected.profile_revision.as_deref(),
                    validated_inspect_seal.as_ref(),
                    inspected.seal_id.as_deref(),
                    explicit_protocol_digest.as_deref(),
                    "commit result",
                )?;

                return Ok(ManagedSyncOutput {
                    host: client.origin().to_string(),
                    subject_id: parsed.subject_id,
                    repository_id: parsed.repository_id,
                    display_name: None,
                    incarnation: parsed.incarnation,
                    generation: parsed.generation,
                    upload_id: inspected.upload_id,
                    seal_id: parsed.seal_id,
                    manifest_root: parsed.manifest_root,
                    profile_id: parsed.profile_id,
                    profile_revision: parsed.profile_revision,
                    chunks_uploaded: 0,
                    chunks_reused: parsed.occurrence_count,
                    pages_uploaded: 0,
                    pages_reused: parsed.page_count,
                    logical_bytes: parsed.logical_bytes,
                    completed_at: parsed.completed_at,
                    replayed: true,
                    export: None,
                });
            }
            "aborted" | "expired" => {
                return Err(ManagedCloudError::OperationBlocked {
                    code: "SESSION_CLOSED".to_string(),
                    detail: format!(
                        "upload session '{}' is {state} and cannot be resumed",
                        inspected.upload_id
                    ),
                });
            }
            "open" | "sealed" => {
                if inspected.expired == Some(true) {
                    return Err(ManagedCloudError::OperationBlocked {
                        code: "SESSION_CLOSED".to_string(),
                        detail: format!(
                            "upload session '{}' is expired and cannot be resumed",
                            inspected.upload_id
                        ),
                    });
                }
                let effective_profile = match inspected.profile_id.as_deref() {
                    Some(pid) => parse_managed_profile(pid)?,
                    None => flags.effective_profile(),
                };
                // Enforce the frozen-digest-required-for-writes capability check on resume write paths too!
                let capability = client.fetch_capability().await?;
                let (frozen_doc_sha256, cap_profile_rev, _cap_policy_rev) =
                    resolve_protocol_handshake_for_profile(
                        flags,
                        effective_profile,
                        capability.as_ref(),
                    )?;
                let eff_profile_rev = inspected.profile_revision.unwrap_or(cap_profile_rev);

                let plan = if state == "sealed" {
                    // NEVER rescan the local repository when resuming an already-sealed session!
                    if let Some(seal_summary) = validated_inspect_seal {
                        SyncWorkPlan::SealedWithSummary(seal_summary)
                    } else if let Some(ref sid) = inspected.seal_id {
                        validate_wire_non_empty_id("inspect.seal_id", sid)?;
                        SyncWorkPlan::SealedPublishOnly {
                            seal_id: sid.clone(),
                        }
                    } else {
                        return Err(ManagedCloudError::ProtocolUnsupported(
                            "PROTOCOL_UNSUPPORTED: sealed upload session inspect response missing seal metadata; refusing to rescan local repository"
                                .to_string(),
                        ));
                    }
                } else {
                    let cursor = match inspected.progress.and_then(|p| p.staged_cursor) {
                        Some(pair) => parse_cursor_pair(&pair, "inspect staged_cursor")?,
                        None => [0, 0],
                    };
                    let staged = build_local_managed_snapshot(flags, effective_profile).await?;
                    SyncWorkPlan::FullOrOpen {
                        staged: Box::new(staged),
                        staged_cursor: cursor,
                    }
                };

                (
                    plan,
                    inspected.upload_id,
                    inspected_subject_id,
                    inspected.repository_id,
                    inspected.incarnation,
                    inspected.generation,
                    effective_base_gen,
                    inspected_result_handle,
                    inspected
                        .profile_id
                        .unwrap_or_else(|| effective_profile.as_str().to_string()),
                    eff_profile_rev,
                    frozen_doc_sha256,
                    true,
                )
            }
            other => {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: unsupported upload session state '{other}'"
                )));
            }
        }
    } else {
        // Fresh upload: verify server capability (requiring non-null frozen_doc_sha256)
        // BEFORE exporting or opening a session.
        let (_subjects, capability) = client.list_subjects().await?;
        let (frozen_doc_sha256, profile_revision, policy_revision) =
            resolve_protocol_handshake(flags, capability.as_ref())?;

        // Build consistent local snapshot (strictly off-machine: never allows local-only hook quarantine,
        // never reads or mutates self-managed `object_index.is_synced` or `cloud.metadata_hash`).
        let effective_profile = flags.effective_profile();
        let staged = build_local_managed_snapshot(flags, effective_profile).await?;

        let subject = flags.subject.clone().ok_or_else(|| {
            ManagedCloudError::InvalidArguments("--subject is required".to_string())
        })?;
        let mut open_body = serde_json::Map::new();
        open_body.insert("op".into(), serde_json::json!("open"));
        open_body.insert("subject_id".into(), serde_json::json!(subject));
        if let Some(ref repo_id) = flags.repo_id {
            open_body.insert("repository_id".into(), serde_json::json!(repo_id));
            open_body.insert(
                "incarnation".into(),
                serde_json::json!(flags.incarnation.unwrap_or(1).to_string()),
            );
            open_body.insert(
                "base_generation".into(),
                match flags.base_generation {
                    Some(g) => serde_json::json!(g.to_string()),
                    None => serde_json::Value::Null,
                },
            );
        } else {
            // Send the folded spelling: it is the one the service stores and compares.
            let name = new_repository_name.as_deref().ok_or_else(|| {
                ManagedCloudError::InvalidArguments(
                    "provide --display-name <NAME> when creating a new managed repository"
                        .to_string(),
                )
            })?;
            open_body.insert("repository_id".into(), serde_json::Value::Null);
            open_body.insert("display_name".into(), serde_json::json!(name));
            open_body.insert("incarnation".into(), serde_json::Value::Null);
            open_body.insert("base_generation".into(), serde_json::Value::Null);
        }
        // Always reserve at least 1 byte (open requires ByteCount >= 1).
        let requested_bytes = staged.report.required_upload_bytes.max(1);
        open_body.insert(
            "requested_bytes".into(),
            serde_json::json!(requested_bytes.to_string()),
        );
        open_body.insert("idempotency_key".into(), serde_json::json!(open_key));
        open_body.insert(
            "expected_frozen_doc_sha256".into(),
            serde_json::json!(frozen_doc_sha256),
        );
        open_body.insert(
            "profile_id".into(),
            serde_json::json!(effective_profile.as_str()),
        );
        open_body.insert(
            "profile_revision".into(),
            serde_json::json!(profile_revision),
        );
        open_body.insert(
            "expected_policy_revision".into(),
            serde_json::json!(policy_revision),
        );

        let open_ctx = format!("idempotency_key={open_key}");
        let (open_status, val) = client
            .post_json_idempotent("sessions", &serde_json::Value::Object(open_body), &open_ctx)
            .await
            .map_err(|err| {
                explain_repository_name_refusal(
                    err,
                    &subject,
                    new_repository_name.as_deref(),
                    flags.repo_id.as_deref(),
                )
            })?;
        if open_status != StatusCode::OK && open_status != StatusCode::CREATED {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: open session returned unexpected HTTP {} status",
                open_status.as_u16()
            )));
        }
        let opened: OpenSessionResponse = serde_json::from_value(val).map_err(|e| {
            ManagedCloudError::ProtocolUnsupported(format!("invalid open session response: {e}"))
        })?;
        validate_wire_non_empty_id("open.upload_id", &opened.upload_id)?;
        validate_wire_non_empty_id("open.repository_id", &opened.repository_id)?;
        if let Some(ref open_subj) = opened.subject_id {
            validate_wire_non_empty_id("open.subject_id", open_subj)?;
            if open_subj != &subject {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response subject_id '{open_subj}' does not match requested '{subject}'"
                )));
            }
        }
        let open_inc_u64 = parse_canonical_wire_u64(&opened.incarnation, "open.incarnation")?;
        if open_inc_u64 == 0 {
            return Err(ManagedCloudError::ProtocolUnsupported(
                "PROTOCOL_UNSUPPORTED: open response incarnation must be >= 1".to_string(),
            ));
        }
        let open_gen_u64 = parse_canonical_wire_u64(&opened.generation, "open.generation")?;
        if open_gen_u64 == 0 {
            return Err(ManagedCloudError::ProtocolUnsupported(
                "PROTOCOL_UNSUPPORTED: open response generation must be >= 1".to_string(),
            ));
        }
        let expected_base_str = flags.base_generation.map(|g| g.to_string());
        match &opened.base_generation {
            None => {}
            Some(None) => {
                if let Some(flag_base) = flags.base_generation {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "INTEGRITY_MISMATCH: open response base_generation is null, expected '{flag_base}'"
                    )));
                }
            }
            Some(Some(open_base)) => {
                let _ = parse_canonical_wire_u64(open_base, "open.base_generation")?;
                if expected_base_str.as_deref() != Some(open_base.as_str()) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "INTEGRITY_MISMATCH: open response base_generation '{open_base}' does not match requested '{}'",
                        expected_base_str.as_deref().unwrap_or("null")
                    )));
                }
            }
        }
        if let Some(flag_base) = flags.base_generation {
            let expected_gen = flag_base.checked_add(1).ok_or_else(|| {
                ManagedCloudError::InvalidArguments("base_generation overflow".to_string())
            })?;
            if open_gen_u64 != expected_gen {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response generation '{open_gen_u64}' does not equal base_generation + 1 ('{expected_gen}')"
                )));
            }
        }
        if let Some(ref flag_repo) = flags.repo_id {
            if &opened.repository_id != flag_repo {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response repository_id '{}' does not match requested '{flag_repo}'",
                    opened.repository_id
                )));
            }
            let expected_inc = flags.incarnation.unwrap_or(1).to_string();
            if opened.incarnation != expected_inc {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response incarnation '{}' does not match requested '{expected_inc}'",
                    opened.incarnation
                )));
            }
        } else if let Some(flag_inc) = flags.incarnation {
            let expected_inc = flag_inc.to_string();
            if opened.incarnation != expected_inc {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response incarnation '{}' does not match requested '{expected_inc}'",
                    opened.incarnation
                )));
            }
        }
        if let Some(ref open_profile) = opened.profile_id {
            let _ = parse_managed_profile(open_profile)?;
            if open_profile != effective_profile.as_str() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response profile_id '{open_profile}' does not match requested '{}'",
                    effective_profile.as_str()
                )));
            }
        }
        if let Some(ref open_rev) = opened.profile_revision {
            validate_wire_non_empty_id("open.profile_revision", open_rev)?;
            if open_rev != &profile_revision {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: open response profile_revision '{open_rev}' does not match requested '{profile_revision}'"
                )));
            }
        }
        let handle = match opened.result_handle {
            Some(h) => {
                validate_wire_non_empty_id("open.result_handle", &h)?;
                h
            }
            None => opened.upload_id.clone(),
        };
        (
            SyncWorkPlan::FullOrOpen {
                staged: Box::new(staged),
                staged_cursor: [0, 0],
            },
            opened.upload_id,
            subject,
            opened.repository_id,
            opened.incarnation,
            opened.generation,
            flags.base_generation.map(|g| g.to_string()),
            handle,
            opened
                .profile_id
                .unwrap_or_else(|| effective_profile.as_str().to_string()),
            opened.profile_revision.unwrap_or(profile_revision),
            frozen_doc_sha256,
            opened.replayed.unwrap_or(false),
        )
    };

    let upload_ctx = format!("upload_id={upload_id}");
    let mut chunks_uploaded = 0u64;
    let mut chunks_reused = 0u64;
    let mut pages_uploaded = 0u64;
    let mut pages_reused = 0u64;

    let (
        seal_id,
        expected_manifest_root,
        expected_logical_bytes,
        expected_seal_for_publish_check,
        export_report,
    ) = match work_plan {
        SyncWorkPlan::SealedPublishOnly { seal_id } => (seal_id, None, None, None, None),
        SyncWorkPlan::SealedWithSummary(seal_summary) => {
            // Session is already sealed on server: skip negotiate/PUT/stage completely and drive
            // idempotent `seal` using the authoritative inspected seal fields -> `publish`.
            chunks_reused = seal_summary.occurrence_count;
            pages_reused = seal_summary.page_count;
            let (_, seal_val) = client
                .post_json_idempotent(
                    "commit",
                    &serde_json::json!({
                        "op": "seal",
                        "upload_id": upload_id,
                        "manifest_root": seal_summary.manifest_root,
                        "stage_digest": seal_summary.stage_digest,
                        "page_count": seal_summary.page_count.to_string(),
                        "occurrence_count": seal_summary.occurrence_count.to_string(),
                        "logical_bytes": seal_summary.logical_bytes.to_string(),
                    }),
                    &upload_ctx,
                )
                .await?;
            let seal_obj = seal_val.get("seal").ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(
                    "seal response missing seal object".to_string(),
                )
            })?;
            let returned_seal_id = seal_obj
                .get("seal_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "seal response missing seal.seal_id".to_string(),
                    )
                })?;
            if returned_seal_id != seal_summary.seal_id {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: seal response seal_id '{returned_seal_id}' does not match inspected '{}'",
                    seal_summary.seal_id
                )));
            }
            let returned_root = seal_obj
                .get("manifest_root")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "seal response missing seal.manifest_root".to_string(),
                    )
                })?;
            if returned_root != seal_summary.manifest_root {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: seal response manifest_root '{returned_root}' does not match inspected '{}'",
                    seal_summary.manifest_root
                )));
            }
            if let Some(raw_sd) = seal_obj.get("stage_digest") {
                let sd = raw_sd.as_str().ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "PROTOCOL_UNSUPPORTED: seal response seal.stage_digest must be a string"
                            .to_string(),
                    )
                })?;
                if !is_lower_hex_64(sd) {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: seal response seal.stage_digest '{sd}' must be 64 lowercase hex characters"
                    )));
                }
                if sd != seal_summary.stage_digest {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "INTEGRITY_MISMATCH: seal response stage_digest '{sd}' does not match inspected '{}'",
                        seal_summary.stage_digest
                    )));
                }
            }
            if let Some(raw_fd) = seal_obj.get("frozen_doc_sha256") {
                let fd = raw_fd.as_str().ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "PROTOCOL_UNSUPPORTED: seal response seal.frozen_doc_sha256 must be a string"
                            .to_string(),
                    )
                })?;
                if !is_lower_hex_64(fd) || fd != negotiated_frozen_doc_sha256 {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: seal response seal.frozen_doc_sha256 '{fd}' does not match negotiated '{negotiated_frozen_doc_sha256}'"
                    )));
                }
            }
            (
                seal_summary.seal_id.clone(),
                Some(seal_summary.manifest_root.clone()),
                Some(seal_summary.logical_bytes),
                Some(seal_summary),
                None,
            )
        }
        SyncWorkPlan::FullOrOpen {
            staged,
            mut staged_cursor,
        } => {
            // 4. Negotiate & stream-upload chunks (in batches of 32, deduplicating identical SHA-256 chunks within each batch).
            for batch in staged.chunks.chunks(NEGOTIATE_BATCH_SIZE) {
                let mut batch_by_occ: BTreeMap<u64, &super::managed_snapshot::PackedChunkInfo> =
                    BTreeMap::new();
                let items: Vec<serde_json::Value> = batch
                    .iter()
                    .map(|c| {
                        batch_by_occ.insert(c.occurrence, c);
                        serde_json::json!({
                            "type": "chunk",
                            "occurrence": c.occurrence.to_string(),
                            "sha256": c.sha256,
                            "length": c.length.to_string(),
                        })
                    })
                    .collect();
                let (_, val) = client
                    .post_json_idempotent(
                        "chunks",
                        &serde_json::json!({
                            "op": "negotiate",
                            "upload_id": upload_id,
                            "items": items,
                        }),
                        &upload_ctx,
                    )
                    .await?;
                let neg: NegotiateResponse = serde_json::from_value(val).map_err(|e| {
                    ManagedCloudError::ProtocolUnsupported(format!(
                        "invalid negotiate response: {e}"
                    ))
                })?;
                if neg.items.len() != batch.len() {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: negotiate chunk response item count {} does not match requested count {}",
                        neg.items.len(),
                        batch.len()
                    )));
                }

                let mut seen_occs: HashSet<u64> = HashSet::with_capacity(batch.len());
                let mut uploaded_digests_in_batch: HashSet<(String, u64)> = HashSet::new();
                let mut duplicate_to_pin: Vec<&super::managed_snapshot::PackedChunkInfo> =
                    Vec::new();

                for item in neg.items {
                    if item.item_type != "chunk" {
                        return Err(ManagedCloudError::ProtocolUnsupported(format!(
                            "PROTOCOL_UNSUPPORTED: negotiate returned unexpected item type '{}' for chunk batch",
                            item.item_type
                        )));
                    }
                    let occ_str = item.occurrence.as_deref().ok_or_else(|| {
                        ManagedCloudError::ProtocolUnsupported(
                            "negotiate chunk missing occurrence number".to_string(),
                        )
                    })?;
                    let occ = parse_canonical_wire_u64(occ_str, "negotiate chunk occurrence")?;
                    if !seen_occs.insert(occ) {
                        return Err(ManagedCloudError::ProtocolUnsupported(format!(
                            "PROTOCOL_UNSUPPORTED: negotiate returned duplicate chunk occurrence {occ}"
                        )));
                    }
                    let chunk_info = batch_by_occ.get(&occ).copied().ok_or_else(|| {
                        ManagedCloudError::ProtocolUnsupported(format!(
                            "server negotiated unknown chunk occurrence {occ}"
                        ))
                    })?;

                    match item.status.as_str() {
                        "pinned" | "confirmed" | "staged" => {
                            chunks_reused += 1;
                        }
                        "pending" => {
                            // Never issue a new PUT Idempotency-Key for a chunk already in-flight from an earlier run.
                            return Err(ManagedCloudError::OperationBlocked {
                                code: "PUT_PENDING".to_string(),
                                detail: format!(
                                    "chunk occurrence {occ} is pending from an earlier upload attempt (upload_id={upload_id}); refusing to issue a new PUT key — wait for settlement or reconciliation before resuming"
                                ),
                            });
                        }
                        "upload" => {
                            let handle =
                                item.handle.filter(|h| !h.is_empty()).ok_or_else(|| {
                                    ManagedCloudError::ProtocolUnsupported(
                                        "negotiate returned upload item without object handle"
                                            .to_string(),
                                    )
                                })?;
                            let content_key = (chunk_info.sha256.clone(), chunk_info.length);
                            if uploaded_digests_in_batch.contains(&content_key) {
                                // Identical SHA-256 chunk already uploaded earlier in this batch:
                                // skip redundant PUT and pin it via follow-up negotiate!
                                duplicate_to_pin.push(chunk_info);
                                continue;
                            }
                            let chunk_path = staged.chunk_path(chunk_info);
                            client
                                .put_object_with_confirm(
                                    &upload_id,
                                    &handle,
                                    &chunk_path,
                                    chunk_info.length,
                                    &serde_json::json!({
                                        "type": "chunk",
                                        "occurrence": chunk_info.occurrence.to_string(),
                                        "sha256": chunk_info.sha256,
                                        "length": chunk_info.length.to_string(),
                                    }),
                                )
                                .await?;
                            chunks_uploaded += 1;
                            uploaded_digests_in_batch.insert(content_key);
                        }
                        other => {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: negotiate returned unsupported chunk status '{other}'"
                            )));
                        }
                    }
                }

                if !duplicate_to_pin.is_empty() {
                    let mut dup_occs: HashSet<u64> = HashSet::with_capacity(duplicate_to_pin.len());
                    let pin_items: Vec<serde_json::Value> = duplicate_to_pin
                        .iter()
                        .map(|c| {
                            dup_occs.insert(c.occurrence);
                            serde_json::json!({
                                "type": "chunk",
                                "occurrence": c.occurrence.to_string(),
                                "sha256": c.sha256,
                                "length": c.length.to_string(),
                            })
                        })
                        .collect();
                    let (_, pin_val) = client
                        .post_json_idempotent(
                            "chunks",
                            &serde_json::json!({
                                "op": "negotiate",
                                "upload_id": upload_id,
                                "items": pin_items,
                            }),
                            &upload_ctx,
                        )
                        .await?;
                    let pin_neg: NegotiateResponse =
                        serde_json::from_value(pin_val).map_err(|e| {
                            ManagedCloudError::ProtocolUnsupported(format!(
                                "invalid deduplicated chunk negotiate response: {e}"
                            ))
                        })?;
                    if pin_neg.items.len() != duplicate_to_pin.len() {
                        return Err(ManagedCloudError::ProtocolUnsupported(format!(
                            "PROTOCOL_UNSUPPORTED: deduplicated chunk negotiate count {} does not match requested count {}",
                            pin_neg.items.len(),
                            duplicate_to_pin.len()
                        )));
                    }
                    let mut pinned_seen: HashSet<u64> =
                        HashSet::with_capacity(duplicate_to_pin.len());
                    for item in pin_neg.items {
                        if item.item_type != "chunk" {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: deduplicated negotiate returned unexpected item type '{}'",
                                item.item_type
                            )));
                        }
                        let occ_str = item.occurrence.as_deref().ok_or_else(|| {
                            ManagedCloudError::ProtocolUnsupported(
                                "deduplicated negotiate chunk missing occurrence number"
                                    .to_string(),
                            )
                        })?;
                        let occ = parse_canonical_wire_u64(
                            occ_str,
                            "deduplicated negotiate chunk occurrence",
                        )?;
                        if !dup_occs.contains(&occ) || !pinned_seen.insert(occ) {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: deduplicated negotiate returned unexpected or duplicate occurrence {occ}"
                            )));
                        }
                        match item.status.as_str() {
                            "pinned" | "confirmed" | "staged" => {
                                chunks_reused += 1;
                            }
                            "pending" => {
                                return Err(ManagedCloudError::OperationBlocked {
                                    code: "PUT_PENDING".to_string(),
                                    detail: format!(
                                        "deduplicated chunk occurrence {occ} is pending (upload_id={upload_id}); refusing to issue a new PUT key"
                                    ),
                                });
                            }
                            other => {
                                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                    "PROTOCOL_UNSUPPORTED: deduplicated chunk occurrence {occ} was not pinned after live upload (status='{other}')"
                                )));
                            }
                        }
                    }
                }
            }

            // 5. Negotiate & stream-upload manifest pages (in batches of 32).
            for batch in staged.pages.chunks(NEGOTIATE_BATCH_SIZE) {
                let mut batch_by_no: BTreeMap<
                    u64,
                    &super::managed_snapshot::CanonicalManifestPage,
                > = BTreeMap::new();
                let items: Vec<serde_json::Value> = batch
                    .iter()
                    .map(|p| {
                        batch_by_no.insert(p.page_no, p);
                        serde_json::json!({
                            "type": "page",
                            "page_no": p.page_no.to_string(),
                            "sha256": p.sha256,
                            "length": p.bytes.len().to_string(),
                        })
                    })
                    .collect();
                let (_, val) = client
                    .post_json_idempotent(
                        "chunks",
                        &serde_json::json!({
                            "op": "negotiate",
                            "upload_id": upload_id,
                            "items": items,
                        }),
                        &upload_ctx,
                    )
                    .await?;
                let neg: NegotiateResponse = serde_json::from_value(val).map_err(|e| {
                    ManagedCloudError::ProtocolUnsupported(format!(
                        "invalid page negotiate response: {e}"
                    ))
                })?;
                if neg.items.len() != batch.len() {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: negotiate page response item count {} does not match requested count {}",
                        neg.items.len(),
                        batch.len()
                    )));
                }
                let mut seen_pages: HashSet<u64> = HashSet::with_capacity(batch.len());
                for item in neg.items {
                    if item.item_type != "page" {
                        return Err(ManagedCloudError::ProtocolUnsupported(format!(
                            "PROTOCOL_UNSUPPORTED: negotiate returned unexpected item type '{}' for page batch",
                            item.item_type
                        )));
                    }
                    let pno_str = item.page_no.as_deref().ok_or_else(|| {
                        ManagedCloudError::ProtocolUnsupported(
                            "negotiate page missing page_no".to_string(),
                        )
                    })?;
                    let pno = parse_canonical_wire_u64(pno_str, "negotiate page page_no")?;
                    if !seen_pages.insert(pno) {
                        return Err(ManagedCloudError::ProtocolUnsupported(format!(
                            "PROTOCOL_UNSUPPORTED: negotiate returned duplicate page_no {pno}"
                        )));
                    }
                    let page_info = batch_by_no.get(&pno).copied().ok_or_else(|| {
                        ManagedCloudError::ProtocolUnsupported(format!(
                            "server negotiated unknown page {pno}"
                        ))
                    })?;

                    match item.status.as_str() {
                        "pinned" | "confirmed" | "staged" => {
                            pages_reused += 1;
                        }
                        "pending" => {
                            return Err(ManagedCloudError::OperationBlocked {
                                code: "PUT_PENDING".to_string(),
                                detail: format!(
                                    "manifest page {pno} is pending from an earlier upload attempt (upload_id={upload_id}); refusing to issue a new PUT key — wait for settlement or reconciliation before resuming"
                                ),
                            });
                        }
                        "upload" => {
                            let handle =
                                item.handle.filter(|h| !h.is_empty()).ok_or_else(|| {
                                    ManagedCloudError::ProtocolUnsupported(
                                        "negotiate returned upload page without object handle"
                                            .to_string(),
                                    )
                                })?;
                            let page_path = staged.page_path(pno);
                            client
                                .put_object_with_confirm(
                                    &upload_id,
                                    &handle,
                                    &page_path,
                                    page_info.bytes.len() as u64,
                                    &serde_json::json!({
                                        "type": "page",
                                        "page_no": pno.to_string(),
                                        "sha256": page_info.sha256,
                                        "length": page_info.bytes.len().to_string(),
                                    }),
                                )
                                .await?;
                            pages_uploaded += 1;
                        }
                        other => {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: negotiate returned unsupported page status '{other}'"
                            )));
                        }
                    }
                }
            }

            // 6. Stage manifest batches (resuming cleanly from `staged_cursor`, with bounded network/503 retries
            //    and strict 200 response + `stage_digest` verification).
            for batch in &staged.batches {
                if batch.end_cursor <= staged_cursor {
                    continue;
                }
                let body = serde_json::json!({
                    "op": "stage",
                    "upload_id": upload_id,
                    "first_cursor": [batch.first_cursor[0].to_string(), batch.first_cursor[1].to_string()],
                    "end_cursor": [batch.end_cursor[0].to_string(), batch.end_cursor[1].to_string()],
                    "expected_previous_digest": batch.expected_previous_digest,
                    "batch_digest": batch.batch_digest,
                });
                let mut staged_ok = false;
                for attempt in 0..=MAX_CONTROL_RETRIES {
                    let resp = match client
                        .auth_headers(client.raw_http().post(client.endpoint("commit")))
                        .header(header::CONTENT_TYPE, "application/json")
                        .json(&body)
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            let net_err = ManagedCloudError::Network(format!(
                                "stage batch request failed: {e}"
                            ));
                            if attempt < MAX_CONTROL_RETRIES {
                                tokio::time::sleep(control_retry_backoff(attempt + 1)).await;
                                continue;
                            }
                            return Err(append_retry_context(net_err, &upload_ctx));
                        }
                    };
                    let status = resp.status();
                    if status.is_success() {
                        let val = match read_bounded_json(resp, "stage batch response JSON").await {
                            Ok(v) => v,
                            Err(net_err @ ManagedCloudError::Network(_)) => {
                                if attempt < MAX_CONTROL_RETRIES {
                                    tokio::time::sleep(control_retry_backoff(attempt + 1)).await;
                                    continue;
                                }
                                return Err(append_retry_context(net_err, &upload_ctx));
                            }
                            Err(other) => return Err(other),
                        };
                        let stage_resp: StageBatchResponse =
                            serde_json::from_value(val).map_err(|e| {
                                ManagedCloudError::ProtocolUnsupported(format!(
                                    "invalid stage 200 response JSON: {e}"
                                ))
                            })?;
                        if let Some(ref resp_uid) = stage_resp.upload_id
                            && resp_uid != &upload_id
                        {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: stage response upload_id '{resp_uid}' does not match '{upload_id}'"
                            )));
                        }
                        let next_cursor =
                            parse_cursor_pair(&stage_resp.next_cursor, "stage next_cursor")?;
                        if next_cursor != batch.end_cursor {
                            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                                "PROTOCOL_UNSUPPORTED: stage response next_cursor {next_cursor:?} does not match expected {:?}",
                                batch.end_cursor
                            )));
                        }
                        if !is_lower_hex_64(&stage_resp.stage_digest) {
                            return Err(ManagedCloudError::ProtocolUnsupported(
                                "PROTOCOL_UNSUPPORTED: stage response stage_digest is malformed"
                                    .to_string(),
                            ));
                        }
                        if stage_resp.stage_digest != batch.next_stage_digest {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "INTEGRITY_MISMATCH: stage response stage_digest '{}' does not match expected '{}'",
                                stage_resp.stage_digest, batch.next_stage_digest
                            )));
                        }
                        staged_cursor = batch.end_cursor;
                        staged_ok = true;
                        break;
                    }
                    if status == StatusCode::CONFLICT {
                        let conflict_body = read_bounded_body(
                            resp,
                            MAX_ERROR_RESPONSE_BYTES,
                            "HTTP 409 conflict response body",
                        )
                        .await?;
                        if let Ok(conflict_val) =
                            serde_json::from_slice::<serde_json::Value>(&conflict_body)
                            && conflict_val.get("error").and_then(|v| v.as_str())
                                == Some("IDEMPOTENCY_CONFLICT")
                            && conflict_val.get("reason").and_then(|v| v.as_str()) == Some("cursor")
                            && let Some([p_val, r_val]) = conflict_val
                                .get("next_cursor")
                                .and_then(|v| v.as_array())
                                .map(Vec::as_slice)
                            && let (Some(p_str), Some(r_str)) = (p_val.as_str(), r_val.as_str())
                            && let (Ok(np), Ok(nr)) = (
                                parse_canonical_wire_u64(p_str, "stage conflict next_cursor page"),
                                parse_canonical_wire_u64(r_str, "stage conflict next_cursor row"),
                            )
                            && [np, nr] >= batch.end_cursor
                        {
                            if let Some(server_digest) =
                                conflict_val.get("stage_digest").and_then(|v| v.as_str())
                            {
                                let expected_at_cursor = staged
                                    .batches
                                    .iter()
                                    .find(|b| b.end_cursor == [np, nr])
                                    .map(|b| b.next_stage_digest.as_str());
                                if expected_at_cursor != Some(server_digest) {
                                    return Err(ManagedCloudError::IntegrityFailed(format!(
                                        "INTEGRITY_MISMATCH: stage cursor conflict digest '{server_digest}' at [{np}, {nr}] does not match local snapshot chain"
                                    )));
                                }
                            }
                            staged_cursor = [np, nr];
                            staged_ok = true;
                            break;
                        }
                        return Err(classify_error_body(status, &conflict_body));
                    }
                    if status == StatusCode::SERVICE_UNAVAILABLE {
                        let delay = parse_retry_after_delay(
                            resp.headers(),
                            control_retry_backoff(attempt + 1),
                        );
                        let err = client.classify_error_response(resp).await;
                        if is_retryable_503_error(&err) {
                            if attempt < MAX_CONTROL_RETRIES {
                                if !delay.is_zero() {
                                    tokio::time::sleep(delay).await;
                                }
                                continue;
                            }
                            return Err(append_retry_context(err, &upload_ctx));
                        }
                        return Err(err);
                    }
                    return Err(client.classify_error_response(resp).await);
                }
                if !staged_ok {
                    return Err(append_retry_context(
                        ManagedCloudError::Network(
                            "stage batch failed after bounded retries".into(),
                        ),
                        &upload_ctx,
                    ));
                }
            }

            // 7. Seal generation (with bounded network/503 retries).
            let (_, seal_val) = client
                .post_json_idempotent(
                    "commit",
                    &serde_json::json!({
                        "op": "seal",
                        "upload_id": upload_id,
                        "manifest_root": staged.report.manifest_root,
                        "stage_digest": staged.report.stage_digest,
                        "page_count": staged.report.page_count.to_string(),
                        "occurrence_count": staged.report.chunk_count.to_string(),
                        "logical_bytes": staged.report.logical_bytes.to_string(),
                    }),
                    &upload_ctx,
                )
                .await?;
            let seal_obj = seal_val.get("seal").ok_or_else(|| {
                ManagedCloudError::ProtocolUnsupported(
                    "seal response missing seal object".to_string(),
                )
            })?;
            let seal_id = seal_obj
                .get("seal_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "seal response missing seal.seal_id".to_string(),
                    )
                })?
                .to_string();
            if let Some(returned_root) = seal_obj.get("manifest_root").and_then(|v| v.as_str())
                && returned_root != staged.report.manifest_root
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "INTEGRITY_MISMATCH: seal response manifest_root '{returned_root}' does not match local '{}'",
                    staged.report.manifest_root
                )));
            }
            if let Some(raw_sd) = seal_obj.get("stage_digest") {
                let sd = raw_sd.as_str().ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "PROTOCOL_UNSUPPORTED: seal response seal.stage_digest must be a string"
                            .to_string(),
                    )
                })?;
                if !is_lower_hex_64(sd) {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: seal response seal.stage_digest '{sd}' must be 64 lowercase hex characters"
                    )));
                }
                if sd != staged.report.stage_digest {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "INTEGRITY_MISMATCH: seal response stage_digest '{sd}' does not match local '{}'",
                        staged.report.stage_digest
                    )));
                }
            }
            if let Some(raw_fd) = seal_obj.get("frozen_doc_sha256") {
                let fd = raw_fd.as_str().ok_or_else(|| {
                    ManagedCloudError::ProtocolUnsupported(
                        "PROTOCOL_UNSUPPORTED: seal response seal.frozen_doc_sha256 must be a string"
                            .to_string(),
                    )
                })?;
                if !is_lower_hex_64(fd) || fd != negotiated_frozen_doc_sha256 {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: seal response seal.frozen_doc_sha256 '{fd}' does not match negotiated '{negotiated_frozen_doc_sha256}'"
                    )));
                }
            }
            let manifest_root = staged.report.manifest_root.clone();
            let logical_bytes = staged.report.logical_bytes;
            let expected_local_seal = ValidatedInspectSeal {
                seal_id: seal_id.clone(),
                manifest_root: manifest_root.clone(),
                stage_digest: staged.report.stage_digest.clone(),
                page_count: staged.report.page_count,
                occurrence_count: staged.report.chunk_count,
                logical_bytes,
            };
            (
                seal_id,
                Some(manifest_root),
                Some(logical_bytes),
                Some(expected_local_seal),
                Some(staged.report),
            )
        }
    };

    // 8. Publish generation (preserving authoritative `base_generation` from inspect on resume,
    //    with bounded lost-response recovery via `op: "result"` and same-key retry).
    let publish_key = make_publish_key(flags, &open_key);
    let publish_ctx = format!("upload_id={upload_id}, idempotency_key={publish_key}");
    let publish_body = serde_json::json!({
        "op": "publish",
        "upload_id": upload_id,
        "base_generation": effective_base_generation,
        "seal_id": seal_id,
        "idempotency_key": publish_key,
    });

    let mut publish_val_opt: Option<serde_json::Value> = None;
    let mut last_publish_err: Option<ManagedCloudError> = None;
    for attempt in 0..=MAX_CONTROL_RETRIES {
        let retry_info: (ManagedCloudError, Option<Duration>) = match client
            .auth_headers(client.raw_http().post(client.endpoint("commit")))
            .header(header::CONTENT_TYPE, "application/json")
            .json(&publish_body)
            .send()
            .await
        {
            Ok(r) => {
                let status = r.status();
                if status == StatusCode::OK || status == StatusCode::CREATED {
                    match read_bounded_json(r, "JSON response from POST commit publish").await {
                        Ok(val) => {
                            publish_val_opt = Some(val);
                            break;
                        }
                        Err(net_err @ ManagedCloudError::Network(_)) => (net_err, None),
                        Err(other) => return Err(other),
                    }
                } else if status.is_success() {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: POST commit publish returned unexpected HTTP {} status (expected 200 or 201)",
                        status.as_u16()
                    )));
                } else if status == StatusCode::SERVICE_UNAVAILABLE {
                    let delay =
                        parse_retry_after_delay(r.headers(), control_retry_backoff(attempt + 1));
                    let err = client.classify_error_response(r).await;
                    if is_retryable_503_error(&err) {
                        (err, Some(delay))
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(client.classify_error_response(r).await);
                }
            }
            Err(e) => (
                ManagedCloudError::Network(format!("POST commit publish failed: {e}")),
                None,
            ),
        };

        let (err, retry_delay) = retry_info;
        last_publish_err = Some(err);
        // Connection dropped or transient 503 after sending publish — query durable `result` first!
        if let Ok((res_status, res)) = client
            .post_json(
                "commit",
                &serde_json::json!({
                    "op": "result",
                    "result_handle": result_handle,
                }),
            )
            .await
            && (res_status == StatusCode::OK || res_status == StatusCode::CREATED)
        {
            session_replayed = true;
            publish_val_opt = Some(res);
            break;
        }
        if attempt < MAX_CONTROL_RETRIES {
            session_replayed = true;
            let delay = retry_delay.unwrap_or_else(|| control_retry_backoff(attempt + 1));
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
    }

    let publish_val = match publish_val_opt {
        Some(v) => v,
        None => {
            let err = last_publish_err.unwrap_or_else(|| {
                ManagedCloudError::Network(
                    "POST commit publish failed after bounded retries".into(),
                )
            });
            return Err(append_retry_context(err, &publish_ctx));
        }
    };

    let parsed_publish = parse_published_result_fields(
        &publish_val,
        &subject_id,
        &repository_id,
        &incarnation,
        &generation,
        Some(&effective_profile_id),
        Some(&effective_profile_rev),
        expected_seal_for_publish_check.as_ref(),
        Some(&seal_id),
        Some(negotiated_frozen_doc_sha256.as_str()),
        "commit publish",
    )?;
    if expected_manifest_root.is_none() || expected_logical_bytes.is_none() {
        chunks_reused = parsed_publish.occurrence_count;
        pages_reused = parsed_publish.page_count;
    }
    let final_manifest_root = parsed_publish.manifest_root;
    let final_logical_bytes = parsed_publish.logical_bytes;
    let completed_at = parsed_publish.completed_at;

    Ok(ManagedSyncOutput {
        host: client.origin().to_string(),
        subject_id,
        repository_id,
        display_name: new_repository_name,
        incarnation,
        generation,
        upload_id,
        seal_id,
        manifest_root: final_manifest_root,
        profile_id: effective_profile_id,
        profile_revision: effective_profile_rev,
        chunks_uploaded,
        chunks_reused,
        pages_uploaded,
        pages_reused,
        logical_bytes: final_logical_bytes,
        completed_at,
        replayed: session_replayed,
        export: export_report,
    })
}

async fn send_streaming_put(
    client: &ManagedStorageClient,
    upload_id: &str,
    handle: &str,
    idem_key: &str,
    file_path: &Path,
    expected_len: u64,
) -> ManagedResult<reqwest::Response> {
    let file = tokio::fs::File::open(file_path).await.map_err(|e| {
        ManagedCloudError::Generic(format!(
            "open staged object '{}' for streaming upload: {e}",
            file_path.display()
        ))
    })?;
    let meta = file.metadata().await.map_err(|e| {
        ManagedCloudError::Generic(format!(
            "stat staged object '{}' for streaming upload: {e}",
            file_path.display()
        ))
    })?;
    if meta.len() != expected_len {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "staged object '{}' length changed before PUT (expected {expected_len}, actual {})",
            file_path.display(),
            meta.len()
        )));
    }

    let started = Instant::now();
    let last_progress_ms = Arc::new(AtomicU64::new(0));
    let progress_notify = Arc::new(Notify::new());
    let length_overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let body = if expected_len == 0 {
        reqwest::Body::default()
    } else {
        let mut streamed_bytes = 0u64;
        let last_prog_bg = Arc::clone(&last_progress_ms);
        let notify_bg = Arc::clone(&progress_notify);
        let overflow_bg = Arc::clone(&length_overflow);
        let reader_stream = ReaderStream::with_capacity(file, STREAM_UPLOAD_CHUNK_BYTES).map(
            move |chunk_res| match chunk_res {
                Ok(chunk) => {
                    let next = streamed_bytes.saturating_add(chunk.len() as u64);
                    if next > expected_len {
                        overflow_bg.store(true, Ordering::Release);
                        return Err(std::io::Error::other(format!(
                            "staged object grew beyond declared length {expected_len} during streaming PUT"
                        )));
                    }
                    streamed_bytes = next;
                    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    last_prog_bg.store(elapsed, Ordering::Relaxed);
                    notify_bg.notify_one();
                    Ok(chunk)
                }
                Err(e) => Err(e),
            },
        );
        reqwest::Body::wrap_stream(reader_stream)
    };

    let req_fut = client
        .auth_headers(client.stream_http().put(client.endpoint("chunks")))
        .header("Libra-Upload-Id", upload_id)
        .header("Libra-Object-Handle", handle)
        .header("Idempotency-Key", idem_key)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, expected_len.to_string())
        .body(body)
        .send();

    let idle_timeout = client.stream_idle_timeout();
    let idle_watchdog = async {
        loop {
            let last_ms = last_progress_ms.load(Ordering::Relaxed);
            let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let elapsed_since_progress = Duration::from_millis(now_ms.saturating_sub(last_ms));
            if elapsed_since_progress >= idle_timeout {
                break;
            }
            let remaining = idle_timeout.saturating_sub(elapsed_since_progress);
            tokio::select! {
                _ = progress_notify.notified() => {}
                _ = tokio::time::sleep(remaining) => {}
            }
        }
    };

    tokio::select! {
        res = req_fut => match res {
            Ok(resp) => Ok(resp),
            Err(e) => {
                if length_overflow.load(Ordering::Acquire) {
                    Err(ManagedCloudError::IntegrityFailed(
                        "staged object length changed during streaming PUT".to_string(),
                    ))
                } else {
                    Err(ManagedCloudError::Network(format!("PUT chunks failed: {e}")))
                }
            }
        },
        _ = idle_watchdog => Err(ManagedCloudError::Network(format!(
            "PUT chunks stalled: stream write/read idle timeout ({} ms) exceeded",
            idle_timeout.as_millis()
        ))),
    }
}

impl ManagedStorageClient {
    /// Stream-upload a single chunk or manifest page via `PUT /api/repository-storage/chunks`.
    ///
    /// - Streams directly from `tokio::fs::File` in bounded 64 KiB frames (peak RAM <= 256 KiB).
    /// - Uses `stream_http` with separated connect & read/write idle timeouts.
    /// - On `202 Accepted` (`pending`), transient network errors, or transient `503` responses,
    ///   re-sends `PUT` using the **exact same `Idempotency-Key`** while honoring `Retry-After`.
    /// - Preserves real `409` server error codes and appends `upload_id`/`idempotency_key` on exhaustion.
    pub async fn put_object_with_confirm(
        &self,
        upload_id: &str,
        handle: &str,
        file_path: &Path,
        expected_len: u64,
        negotiate_item: &serde_json::Value,
    ) -> ManagedResult<()> {
        let idem_key = format!("put-{}", uuid::Uuid::now_v7().hyphenated());
        let diag_ctx = format!("upload_id={upload_id}, idempotency_key={idem_key}");
        let mut pending_attempts = 0usize;
        let mut transient_attempts = 0usize;

        loop {
            let resp = match send_streaming_put(
                self,
                upload_id,
                handle,
                &idem_key,
                file_path,
                expected_len,
            )
            .await
            {
                Ok(r) => r,
                Err(net_err @ ManagedCloudError::Network(_)) => {
                    if transient_attempts < MAX_CONTROL_RETRIES {
                        transient_attempts += 1;
                        tokio::time::sleep(control_retry_backoff(transient_attempts)).await;
                        continue;
                    }
                    return Err(append_retry_context(net_err, &diag_ctx));
                }
                Err(other) => return Err(other),
            };

            let status = resp.status();
            let idle = self.stream_idle_timeout();
            if status == StatusCode::OK {
                let val = match read_bounded_json_with_timeout(
                    resp,
                    idle,
                    "PUT chunks 200 response JSON",
                )
                .await
                {
                    Ok(v) => v,
                    Err(net_err @ ManagedCloudError::Network(_)) => {
                        if transient_attempts < MAX_CONTROL_RETRIES {
                            transient_attempts += 1;
                            tokio::time::sleep(control_retry_backoff(transient_attempts)).await;
                            continue;
                        }
                        return Err(append_retry_context(net_err, &diag_ctx));
                    }
                    Err(other) => return Err(other),
                };
                if let Some(st) = val.get("status").and_then(|v| v.as_str())
                    && st != "confirmed"
                {
                    return Err(ManagedCloudError::ProtocolUnsupported(format!(
                        "PROTOCOL_UNSUPPORTED: PUT chunks 200 returned unexpected status '{st}'"
                    )));
                }
                return Ok(());
            }

            if status == StatusCode::ACCEPTED {
                let delay = parse_retry_after_delay(resp.headers(), Duration::from_millis(200));
                if let Err(err) = read_bounded_body_with_timeout(
                    resp,
                    MAX_JSON_RESPONSE_BYTES,
                    Some(idle),
                    "PUT chunks 202 response body",
                )
                .await
                {
                    match err {
                        net_err @ ManagedCloudError::Network(_) => {
                            if transient_attempts < MAX_CONTROL_RETRIES {
                                transient_attempts += 1;
                                let backoff = if !delay.is_zero() {
                                    delay
                                } else {
                                    control_retry_backoff(transient_attempts)
                                };
                                if !backoff.is_zero() {
                                    tokio::time::sleep(backoff).await;
                                }
                                continue;
                            }
                            return Err(append_retry_context(net_err, &diag_ctx));
                        }
                        other => return Err(other),
                    }
                }
                if pending_attempts < MAX_PENDING_POLLS {
                    pending_attempts += 1;
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    // Repeat PUT with the EXACT SAME Idempotency-Key so the backend settles the claim!
                    continue;
                }
                return Err(ManagedCloudError::OperationBlocked {
                    code: "PUT_PENDING".to_string(),
                    detail: format!(
                        "object upload remained pending after {MAX_PENDING_POLLS} confirmations ({diag_ctx}); resume the upload session after reconciliation"
                    ),
                });
            }

            if status == StatusCode::CONFLICT {
                let body = read_bounded_body_with_timeout(
                    resp,
                    MAX_ERROR_RESPONSE_BYTES,
                    Some(idle),
                    "HTTP 409 conflict response body",
                )
                .await?;
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body)
                    && v.get("error").and_then(|e| e.as_str()) == Some("IDEMPOTENCY_CONFLICT")
                    && v.get("reason").and_then(|r| r.as_str()) == Some("stored")
                {
                    // Object is already stored; negotiate once to acquire pin.
                    let (_, neg_val) = self
                        .post_json_idempotent(
                            "chunks",
                            &serde_json::json!({
                                "op": "negotiate",
                                "upload_id": upload_id,
                                "items": [negotiate_item],
                            }),
                            &diag_ctx,
                        )
                        .await?;
                    if let Ok(neg) = serde_json::from_value::<NegotiateResponse>(neg_val)
                        && neg.items.len() == 1
                        && neg.items.first().is_some_and(|i| {
                            matches!(i.status.as_str(), "pinned" | "confirmed" | "staged")
                        })
                    {
                        return Ok(());
                    }
                }
                return Err(classify_error_body(status, &body));
            }

            if status == StatusCode::SERVICE_UNAVAILABLE {
                let delay = parse_retry_after_delay(
                    resp.headers(),
                    control_retry_backoff(transient_attempts + 1),
                );
                let err = self.classify_error_response(resp).await;
                if is_retryable_503_error(&err) {
                    if transient_attempts < MAX_CONTROL_RETRIES {
                        transient_attempts += 1;
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return Err(append_retry_context(err, &diag_ctx));
                }
                return Err(err);
            }

            return Err(self.classify_error_response(resp).await);
        }
    }
}

/// CLI entrypoint for `libra cloud sync --managed`.
pub async fn execute_managed_sync(
    flags: &ManagedSyncFlags,
    output: &OutputConfig,
) -> CliResult<()> {
    if flags.abort_upload_id.is_some() {
        let aborted = run_managed_abort(flags)
            .await
            .map_err(|e| e.into_cli_error("sync"))?;
        if output.is_json() {
            emit_json_data("cloud.sync.managed.abort", &aborted, output)?;
        } else if !output.quiet {
            println!(
                "Managed upload session {} (upload_id={})",
                aborted.state, aborted.upload_id
            );
            if let Some(ref subject_id) = aborted.subject_id {
                println!("  Subject:    {subject_id}");
            }
            if let Some(ref repository_id) = aborted.repository_id {
                println!("  Repository: {repository_id}");
            }
            if let Some(ref cleanup) = aborted.cleanup {
                println!("  Cleanup:    {cleanup}");
            }
            if let Some(ref closed_at) = aborted.closed_at {
                println!("  Closed at:  {closed_at}");
            }
        }
        return Ok(());
    }

    let result = run_managed_sync(flags)
        .await
        .map_err(|e| e.into_cli_error("sync"))?;

    if output.is_json() {
        emit_json_data("cloud.sync.managed", &result, output)?;
    } else if !output.quiet {
        println!(
            "Managed sync published (repo={}, incarnation={}, generation={})",
            result.repository_id, result.incarnation, result.generation
        );
        println!("  Subject:       {}", result.subject_id);
        if let Some(ref name) = result.display_name {
            println!("  Name:          {name}");
        }
        println!(
            "  Profile:       {} (rev {})",
            result.profile_id, result.profile_revision
        );
        println!("  Manifest root: {}", result.manifest_root);
        println!("  Seal ID:       {}", result.seal_id);
        println!(
            "  Chunks:        {} uploaded, {} reused",
            result.chunks_uploaded, result.chunks_reused
        );
        println!(
            "  Pages:         {} uploaded, {} reused",
            result.pages_uploaded, result.pages_reused
        );
        if let Some(ref ts) = result.completed_at {
            println!("  Completed at:  {ts}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_ca_cert_policy_reject_non_loopback_without_explicit_test_flag() {
        assert!(host_is_loopback("localhost"));
        assert!(host_is_loopback("LOCALHOST"));
        assert!(host_is_loopback("127.0.0.1"));
        assert!(host_is_loopback("127.0.0.42"));
        assert!(host_is_loopback("[::1]"));
        assert!(host_is_loopback("::1"));

        assert!(!host_is_loopback("libra.tools"));
        assert!(!host_is_loopback("localhost.evil.test"));
        assert!(!host_is_loopback("127.0.0.1.evil.test"));
        assert!(!host_is_loopback("[::ffff:127.0.0.1]"));

        assert!(should_load_managed_ca_cert_with_env(true, None));
        assert!(should_load_managed_ca_cert_with_env(true, Some("0")));
        assert!(!should_load_managed_ca_cert_with_env(false, None));
        assert!(!should_load_managed_ca_cert_with_env(false, Some("")));
        assert!(!should_load_managed_ca_cert_with_env(false, Some("0")));
        assert!(!should_load_managed_ca_cert_with_env(false, Some("true")));
        assert!(should_load_managed_ca_cert_with_env(false, Some("1")));
    }

    #[test]
    fn sanitize_error_body_strips_html_and_terminal_escape_sequences() {
        let html_err = classify_error_body(
            StatusCode::BAD_GATEWAY,
            b"<html><body><h1>\x1b[31m502 Bad Gateway\x1b[0m</h1>\x1b]0;pwn\x07</body></html>",
        );
        let msg = html_err.to_string();
        assert_eq!(msg, "HTTP_502: server returned HTTP 502 (HTTP_502)");
        assert!(!msg.contains("<html"));
        assert!(!msg.contains('\x1b'));

        let json_ansi = classify_error_body(
            StatusCode::SERVICE_UNAVAILABLE,
            br#"{"error":"WRITE_CLOSED","message":"\u001b[31mGate\u001b[0m \u001b]0;title\u0007closed\r\n\u009b32mnow\u009b0m\u202e!"}"#,
        );
        let msg = json_ansi.to_string();
        assert_eq!(msg, "WRITE_CLOSED: Gate closed now!");
        assert!(!msg.contains('\x1b'));
        assert!(!msg.contains('\u{009b}'));
        assert!(!msg.contains('\u{202e}'));

        let poisoned = classify_error_body(
            StatusCode::BAD_REQUEST,
            br#"{"error":"\u001b[31mBAD","message":"<!DOCTYPE html><html>proxy</html>"}"#,
        );
        assert_eq!(
            poisoned.to_string(),
            "HTTP_400: server returned HTTP 400 (HTTP_400)"
        );

        // Multi-byte UTF-8 truncation must never panic and stays bounded.
        let long = "é".repeat(MAX_ERROR_DETAIL_CHARS + 50);
        let sanitized = sanitize_error_detail(&long);
        assert!(sanitized.as_deref().is_some_and(|s| s.ends_with("...")));
        assert!(
            sanitized
                .as_deref()
                .is_some_and(|s| s.chars().count() == MAX_ERROR_DETAIL_CHARS + 3)
        );
    }

    #[test]
    fn managed_storage_client_stores_bearer_token_in_zeroizing_string() {
        fn assert_zeroizing_field(_: &Zeroizing<String>) {}

        let http = Client::builder().build();
        let stream_http = Client::builder().build();
        let release_http = Client::builder().pool_max_idle_per_host(0).build();
        assert!(http.is_ok());
        assert!(stream_http.is_ok());
        assert!(release_http.is_ok());
        if let (Ok(http), Ok(stream_http), Ok(release_http)) = (http, stream_http, release_http) {
            let client = ManagedStorageClient {
                origin: "https://127.0.0.1:4443".to_string(),
                bearer_token: Zeroizing::new("secret-token-value".to_string()),
                http,
                stream_http,
                release_http,
                stream_idle_timeout: MANAGED_STREAM_IDLE_TIMEOUT,
            };
            assert_zeroizing_field(&client.bearer_token);
            assert_eq!(client.bearer_token.as_str(), "secret-token-value");
            drop(client);
        }
    }

    #[test]
    fn capability_allows_null_frozen_digest_for_reads_and_refuses_for_writes() {
        let unfrozen = serde_json::json!({
            "capability": {
                "protocol_version": MANAGED_STORAGE_PROTOCOL_VERSION,
                "frozen_doc_sha256": null,
                "writable_profiles": [],
                "readable_profiles": [],
                "policy_revision": "unfrozen",
            }
        });
        let cap = parse_and_validate_capability(&unfrozen)
            .expect("read discovery must tolerate frozen_doc_sha256: null")
            .expect("capability present");
        assert!(cap.frozen_doc_sha256.is_none());

        let flags = ManagedSyncFlags {
            managed: true,
            host: Some(DEFAULT_MANAGED_HOST.to_string()),
            subject: Some("subj-1".to_string()),
            repo_id: None,
            display_name: Some("demo".to_string()),
            incarnation: None,
            base_generation: None,
            capture_mode: Some(CaptureMode::Lock),
            external_writes_stopped: true,
            atomic_source: None,
            profile: Some(ManagedProfile::RepositoryV1),
            protocol_digest: None,
            policy_revision: None,
            profile_revision: None,
            chunk_size: Some(DEFAULT_CHUNK_SIZE),
            resume_upload_id: None,
            abort_upload_id: None,
            idempotency_key: None,
            clear_self_managed_metadata_cache: false,
        };
        let err = resolve_protocol_handshake(&flags, Some(&cap))
            .expect_err("write sync must refuse unfrozen null digest");
        assert!(matches!(err, ManagedCloudError::ProtocolUnsupported(_)));

        let bad_digest = serde_json::json!({
            "capability": {
                "protocol_version": MANAGED_STORAGE_PROTOCOL_VERSION,
                "frozen_doc_sha256": "not-hex-64",
                "writable_profiles": [],
                "readable_profiles": [],
                "policy_revision": "1",
            }
        });
        let err = parse_and_validate_capability(&bad_digest)
            .expect_err("malformed non-null frozen_doc_sha256 must be rejected");
        assert!(matches!(err, ManagedCloudError::ProtocolUnsupported(_)));
    }

    #[test]
    fn classify_error_body_preserves_real_409_codes_and_scope_quota_fields() {
        for code in [
            "SESSION_CLOSED",
            "STALE_EPOCH",
            "INCARNATION_CHANGED",
            "BASE_CHANGED",
            "RETIREMENT_PENDING",
            "IDEMPOTENCY_CONFLICT",
        ] {
            let body = serde_json::json!({ "error": code, "reason": "conflict_detail" });
            let err = classify_error_body(
                StatusCode::CONFLICT,
                serde_json::to_vec(&body).expect("json").as_slice(),
            );
            assert!(
                matches!(err, ManagedCloudError::OperationBlocked { code: ref c, .. } if c == code),
                "expected {code}, got {err:?}"
            );
        }

        let quota = classify_error_body(
            StatusCode::UNPROCESSABLE_ENTITY,
            br#"{"error":"QUOTA_EXCEEDED","reason":"entitlement_inactive","limit_bytes":"1000","used_bytes":"900","reserved_bytes":"200"}"#,
        );
        let qmsg = quota.to_string();
        assert!(qmsg.contains("QUOTA_EXCEEDED"), "{qmsg}");
        assert!(qmsg.contains("entitlement_inactive"), "{qmsg}");
        assert!(qmsg.contains("limit_bytes=1000"), "{qmsg}");
        assert!(qmsg.contains("used_bytes=900"), "{qmsg}");
        assert!(qmsg.contains("reserved_bytes=200"), "{qmsg}");

        let scoped = classify_error_body(
            StatusCode::PAYLOAD_TOO_LARGE,
            br#"{"error":"LIMIT_EXCEEDED","scope":"pins"}"#,
        );
        assert_eq!(scoped.to_string(), "LIMIT_EXCEEDED: scope=pins");
    }

    #[test]
    fn discovery_cursor_validator_rejects_cycles_and_1024_page_overflow() {
        let mut seen = HashSet::new();
        let c1 = serde_json::json!("cur-1");
        let c2 = serde_json::json!("cur-2");
        assert_eq!(
            validate_next_discovery_cursor(Some(&c1), &mut seen, 1, "test").expect("c1"),
            Some("cur-1".to_string())
        );
        assert_eq!(
            validate_next_discovery_cursor(Some(&c2), &mut seen, 2, "test").expect("c2"),
            Some("cur-2".to_string())
        );
        let cycle = validate_next_discovery_cursor(Some(&c1), &mut seen, 3, "test")
            .expect_err("duplicate cursor must fail closed");
        assert!(matches!(cycle, ManagedCloudError::ProtocolUnsupported(_)));

        let mut seen2 = HashSet::new();
        assert_eq!(
            validate_next_discovery_cursor(
                Some(&serde_json::Value::Null),
                &mut seen2,
                MAX_DISCOVERY_PAGES,
                "test"
            )
            .expect("page 1024 null terminates cleanly"),
            None
        );
        let overflow = validate_next_discovery_cursor(
            Some(&serde_json::json!("cur-1025")),
            &mut seen2,
            MAX_DISCOVERY_PAGES,
            "test",
        )
        .expect_err("next_cursor on page 1024 must fail closed");
        assert!(matches!(
            overflow,
            ManagedCloudError::ProtocolUnsupported(_)
        ));
    }

    #[test]
    fn retry_after_header_is_honored_and_clamped() {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("0"));
        assert_eq!(
            parse_retry_after_delay(&headers, Duration::from_millis(200)),
            Duration::ZERO
        );
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("3"));
        assert_eq!(
            parse_retry_after_delay(&headers, Duration::from_millis(200)),
            Duration::from_secs(3)
        );
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("999"));
        assert_eq!(
            parse_retry_after_delay(&headers, Duration::from_millis(200)),
            Duration::from_secs(MAX_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn validate_managed_abort_args_rejects_empty_and_conflicting_flags() {
        let base = ManagedSyncFlags {
            managed: true,
            host: None,
            subject: None,
            repo_id: None,
            display_name: None,
            incarnation: None,
            base_generation: None,
            capture_mode: None,
            external_writes_stopped: false,
            atomic_source: None,
            profile: None,
            protocol_digest: None,
            policy_revision: None,
            profile_revision: None,
            chunk_size: None,
            resume_upload_id: None,
            abort_upload_id: Some("  upload-abc  ".to_string()),
            idempotency_key: None,
            clear_self_managed_metadata_cache: false,
        };
        assert_eq!(
            validate_managed_abort_args(&base).expect("valid abort"),
            "upload-abc"
        );
        assert_eq!(
            base.explicit_managed_only_flag_names(),
            vec!["--abort-upload-id"]
        );

        let mut empty = base.clone();
        empty.abort_upload_id = Some("   ".to_string());
        assert!(matches!(
            validate_managed_abort_args(&empty),
            Err(ManagedCloudError::InvalidArguments(_))
        ));

        let mut with_resume = base.clone();
        with_resume.resume_upload_id = Some("upload-other".to_string());
        let err = validate_managed_abort_args(&with_resume).expect_err("abort + resume must fail");
        assert!(err.to_string().contains("--resume-upload-id"), "{err}");

        let mut with_subject = base.clone();
        with_subject.subject = Some("subj-1".to_string());
        let err =
            validate_managed_abort_args(&with_subject).expect_err("abort + subject must fail");
        assert!(err.to_string().contains("--subject"), "{err}");

        let mut with_cache = base.clone();
        with_cache.clear_self_managed_metadata_cache = true;
        assert!(matches!(
            validate_managed_abort_args(&with_cache),
            Err(ManagedCloudError::InvalidArguments(_))
        ));
    }

    fn new_repository_flags(display_name: &str) -> ManagedSyncFlags {
        ManagedSyncFlags {
            managed: true,
            host: None,
            subject: Some("subj-1".to_string()),
            repo_id: None,
            display_name: Some(display_name.to_string()),
            incarnation: None,
            base_generation: None,
            capture_mode: None,
            external_writes_stopped: false,
            atomic_source: None,
            profile: None,
            protocol_digest: None,
            policy_revision: None,
            profile_revision: None,
            chunk_size: None,
            resume_upload_id: None,
            abort_upload_id: None,
            idempotency_key: None,
            clear_self_managed_metadata_cache: false,
        }
    }

    #[test]
    fn managed_repository_name_normalization_folds_and_reports_first_violation() {
        let longest = "a".repeat(MANAGED_REPOSITORY_NAME_MAX_CHARS);
        for (raw, folded) in [
            ("a", "a"),
            ("0", "0"),
            ("my-repo", "my-repo"),
            ("My-Repo", "my-repo"),
            ("ABC-123", "abc-123"),
            ("a--b", "a--b"),
            ("xn-repo", "xn-repo"),
            ("x--n", "x--n"),
            (longest.as_str(), longest.as_str()),
        ] {
            assert_eq!(
                normalize_managed_repository_name(raw).as_deref(),
                Ok(folded),
                "{raw:?}"
            );
        }

        let too_long = "a".repeat(MANAGED_REPOSITORY_NAME_MAX_CHARS + 1);
        let astral = "\u{1f600}".repeat(32);
        let blank_too_long = " ".repeat(MANAGED_REPOSITORY_NAME_MAX_CHARS + 1);
        let wide_blank_too_long = "\u{3000}".repeat(MANAGED_REPOSITORY_NAME_MAX_CHARS + 1);
        for (raw, violation) in [
            ("", RepositoryNameViolation::Length),
            (too_long.as_str(), RepositoryNameViolation::Length),
            ("my_repo", RepositoryNameViolation::Characters),
            ("my repo", RepositoryNameViolation::Characters),
            // No trimming: surrounding whitespace is an invalid character.
            (" my-repo", RepositoryNameViolation::Characters),
            ("my-repo\n", RepositoryNameViolation::Characters),
            ("my.repo", RepositoryNameViolation::Characters),
            // Blank values are ordinary names that break the rule.
            ("   ", RepositoryNameViolation::Characters),
            ("\t\n", RepositoryNameViolation::Characters),
            ("\u{3000}\u{2003}", RepositoryNameViolation::Characters),
            (blank_too_long.as_str(), RepositoryNameViolation::Length),
            (
                wide_blank_too_long.as_str(),
                RepositoryNameViolation::Length,
            ),
            // Only ASCII A-Z is folded; other letters stay invalid.
            ("r\u{e9}po", RepositoryNameViolation::Characters),
            ("\u{4ed3}\u{5e93}", RepositoryNameViolation::Characters),
            // Length is measured as the service does (UTF-16 code units): 32 characters
            // outside the BMP are 64 units, so the reason is the length, not the characters.
            (astral.as_str(), RepositoryNameViolation::Length),
            ("-repo", RepositoryNameViolation::HyphenEdge),
            ("repo-", RepositoryNameViolation::HyphenEdge),
            ("-", RepositoryNameViolation::HyphenEdge),
            ("xn--repo", RepositoryNameViolation::ReservedPrefix),
            // The prefix is checked after folding.
            ("XN--Repo", RepositoryNameViolation::ReservedPrefix),
            ("xn--", RepositoryNameViolation::HyphenEdge),
        ] {
            assert_eq!(
                normalize_managed_repository_name(raw),
                Err(violation),
                "{raw:?}"
            );
        }

        for violation in [
            RepositoryNameViolation::Length,
            RepositoryNameViolation::Characters,
            RepositoryNameViolation::HyphenEdge,
            RepositoryNameViolation::ReservedPrefix,
        ] {
            assert_eq!(
                RepositoryNameViolation::from_reason(violation.reason()),
                Some(violation)
            );
        }
        assert_eq!(RepositoryNameViolation::from_reason("other"), None);
    }

    #[test]
    fn managed_repository_name_suggestion_is_derived_from_input_and_always_valid() {
        for (raw, suggestion) in [
            ("My_Repo!", Some("my-repo")),
            ("  my   repo  ", Some("my-repo")),
            ("-repo-", Some("repo")),
            ("xn--repo", Some("xn-repo")),
            ("a__--__b", Some("a-b")),
            ("Caf\u{e9} Notes", Some("caf-notes")),
            ("release/2026.12", Some("release-2026-12")),
            ("---", None),
            ("", None),
            ("\u{4ed3}\u{5e93}", None),
        ] {
            assert_eq!(
                suggest_managed_repository_name(raw).as_deref(),
                suggestion,
                "{raw:?}"
            );
        }

        // Cut to the limit, then drop a hyphen the cut left at the end.
        let long = format!("{}-{}", "a".repeat(62), "b".repeat(40));
        assert_eq!(suggest_managed_repository_name(&long), Some("a".repeat(62)));
        let long_plain = "Z".repeat(200);
        assert_eq!(
            suggest_managed_repository_name(&long_plain),
            Some("z".repeat(MANAGED_REPOSITORY_NAME_MAX_CHARS))
        );

        for raw in [
            "My_Repo!",
            "xn--repo",
            "-a-",
            "A B C",
            long.as_str(),
            long_plain.as_str(),
            "tab\there",
        ] {
            let suggestion = suggest_managed_repository_name(raw).expect("usable spelling");
            assert_eq!(
                normalize_managed_repository_name(&suggestion),
                Ok(suggestion.clone()),
                "suggestion for {raw:?} must already be valid and folded"
            );
        }
    }

    #[test]
    fn validate_managed_sync_args_folds_and_refuses_repository_name() {
        assert_eq!(
            validate_managed_sync_args(&new_repository_flags("My-Repo")),
            Ok(Some("my-repo".to_string()))
        );

        let rule = "A repository name is 1 to 63 characters of a-z, 0-9 and '-', does not begin or end with '-', and does not begin with 'xn--' (upper-case A-Z is folded to lower case)";
        let too_long = "a".repeat(64);
        for (raw, expected) in [
            (
                "My_Repo!".to_string(),
                format!(
                    "invalid --display-name 'My_Repo!': the character '_' is not allowed (reason: characters). {rule}. Try --display-name my-repo"
                ),
            ),
            (
                too_long.clone(),
                format!(
                    "invalid --display-name '{too_long}': the name is 64 characters long and the limit is 63 (reason: length). {rule}. Try --display-name {}",
                    "a".repeat(63)
                ),
            ),
            (
                "-repo-".to_string(),
                format!(
                    "invalid --display-name '-repo-': the name begins and ends with '-' (reason: hyphen_edge). {rule}. Try --display-name repo"
                ),
            ),
            (
                "repo-".to_string(),
                format!(
                    "invalid --display-name 'repo-': the name ends with '-' (reason: hyphen_edge). {rule}. Try --display-name repo"
                ),
            ),
            (
                "XN--Repo".to_string(),
                format!(
                    "invalid --display-name 'XN--Repo': the name begins with the reserved prefix 'xn--' (reason: reserved_prefix). {rule}. Try --display-name xn-repo"
                ),
            ),
            (
                "!!!".to_string(),
                format!(
                    "invalid --display-name '!!!': the character '!' is not allowed (reason: characters). {rule}. No usable name can be derived from this input; pass a --display-name that follows the rule, for example my-repo"
                ),
            ),
        ] {
            let err = validate_managed_sync_args(&new_repository_flags(&raw))
                .expect_err("invalid name must be refused");
            assert!(
                matches!(err, ManagedCloudError::InvalidRepositoryName { .. }),
                "{err:?}"
            );
            assert_eq!(err.to_string(), expected);
        }

        // The refusal carries the reason as a value of its own, next to the message.
        assert_eq!(
            validate_managed_sync_args(&new_repository_flags("-repo-")),
            Err(ManagedCloudError::InvalidRepositoryName {
                reason: "hyphen_edge".to_string(),
                detail: format!(
                    "invalid --display-name '-repo-': the name begins and ends with '-' (reason: hyphen_edge). {rule}. Try --display-name repo"
                ),
            })
        );

        // Control characters and very long names are echoed escaped and bounded.
        let hostile = format!("a\u{1b}[31m{}", "b".repeat(200));
        let msg = validate_managed_sync_args(&new_repository_flags(&hostile))
            .expect_err("long hostile name must be refused")
            .to_string();
        assert!(!msg.contains('\u{1b}'), "{msg}");
        assert!(msg.contains("'a\\u{1b}[31m"), "{msg}");
        assert!(msg.contains("...'"), "{msg}");
        assert!(msg.contains("(reason: length)"), "{msg}");

        // Runs that do not create a repository carry no name.
        let mut update = new_repository_flags("ignored");
        update.display_name = None;
        update.repo_id = Some("r1-testrepo".to_string());
        update.incarnation = Some(1);
        assert_eq!(validate_managed_sync_args(&update), Ok(None));
    }

    #[test]
    fn validate_managed_sync_args_judges_blank_repository_name_by_the_rule() {
        let rule = "A repository name is 1 to 63 characters of a-z, 0-9 and '-', does not begin or end with '-', and does not begin with 'xn--' (upper-case A-Z is folded to lower case)";
        let no_fix = "No usable name can be derived from this input; pass a --display-name that follows the rule, for example my-repo";

        // Only an absent flag is "missing".
        let mut absent = new_repository_flags("unused");
        absent.display_name = None;
        let err = validate_managed_sync_args(&absent).expect_err("absent name must be refused");
        assert!(
            matches!(err, ManagedCloudError::InvalidArguments(_)),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "provide --display-name <NAME> when creating a new managed repository, or pass --repo-id and --incarnation for an existing repository"
        );

        // Every value that was passed goes through the rule: it reports the rule, a
        // reason and a usable example, never the "flag missing" message.
        let blank_too_long = " ".repeat(64);
        let wide_blank_too_long = "\u{3000}".repeat(64);
        assert_eq!(wide_blank_too_long.encode_utf16().count(), 64);
        for (raw, reason, problem) in [
            ("", "length", "the name is empty".to_string()),
            (
                " ",
                "characters",
                "the character ' ' is not allowed".to_string(),
            ),
            (
                "   ",
                "characters",
                "the character ' ' is not allowed".to_string(),
            ),
            (
                "\t\n",
                "characters",
                "the character '\\t' is not allowed".to_string(),
            ),
            (
                "\u{3000}\u{2003}",
                "characters",
                format!(
                    "the character '{}' is not allowed",
                    '\u{3000}'.escape_debug()
                ),
            ),
            (
                "\u{a0}",
                "characters",
                format!("the character '{}' is not allowed", '\u{a0}'.escape_debug()),
            ),
            (
                blank_too_long.as_str(),
                "length",
                "the name is 64 characters long and the limit is 63".to_string(),
            ),
            (
                wide_blank_too_long.as_str(),
                "length",
                "the name is too long; the limit is 63 characters".to_string(),
            ),
        ] {
            let err = validate_managed_sync_args(&new_repository_flags(raw))
                .expect_err("blank name must be refused");
            assert!(
                matches!(
                    err,
                    ManagedCloudError::InvalidRepositoryName { reason: ref r, .. } if r == reason
                ),
                "{raw:?}: {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.starts_with("invalid --display-name '"),
                "{raw:?}: {msg}"
            );
            assert!(
                msg.ends_with(&format!(
                    "': {problem} (reason: {reason}). {rule}. {no_fix}"
                )),
                "{raw:?}: {msg}"
            );
            assert!(!msg.contains("provide --display-name"), "{raw:?}: {msg}");
        }
    }

    #[test]
    fn repository_name_length_message_prints_a_count_only_for_ascii_input() {
        let rule = "A repository name is 1 to 63 characters of a-z, 0-9 and '-', does not begin or end with '-', and does not begin with 'xn--' (upper-case A-Z is folded to lower case)";

        let ascii = "a".repeat(70);
        let msg = validate_managed_sync_args(&new_repository_flags(&ascii))
            .expect_err("too long")
            .to_string();
        assert!(
            msg.contains(": the name is 70 characters long and the limit is 63 (reason: length). "),
            "{msg}"
        );

        // 32 characters outside the BMP are 64 UTF-16 units: too long for the service,
        // but neither 64 nor 32 is printed as a number of characters.
        let astral = "\u{1f600}".repeat(32);
        // One accented letter and 63 letters: 64 units and 64 characters, still no count.
        let accented = format!("\u{e9}{}", "a".repeat(63));
        for (raw, fix) in [
            (
                astral.as_str(),
                "No usable name can be derived from this input; pass a --display-name that follows the rule, for example my-repo".to_string(),
            ),
            (
                accented.as_str(),
                format!("Try --display-name {}", "a".repeat(63)),
            ),
        ] {
            let err = validate_managed_sync_args(&new_repository_flags(raw)).expect_err("too long");
            assert!(
                matches!(
                    err,
                    ManagedCloudError::InvalidRepositoryName { ref reason, .. } if reason == "length"
                ),
                "{err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.ends_with(&format!(
                    "': the name is too long; the limit is 63 characters (reason: length). {rule}. {fix}"
                )),
                "{msg}"
            );
            assert!(!msg.contains("characters long"), "{msg}");
            assert!(!msg.contains("64") && !msg.contains("32"), "{msg}");
        }
    }

    #[test]
    fn repository_name_refusals_are_explained_and_keep_machine_code() {
        let rule = "A repository name is 1 to 63 characters of a-z, 0-9 and '-', does not begin or end with '-', and does not begin with 'xn--' (upper-case A-Z is folded to lower case)";
        let refused_with = |err: &ManagedCloudError, want_code: &str, want_reason: Option<&str>| {
            matches!(
                err,
                ManagedCloudError::RepositoryNameRefused { code, reason, .. }
                    if code == want_code && reason.as_deref() == want_reason
            )
        };

        let taken = || {
            classify_error_body(
                StatusCode::CONFLICT,
                br#"{"error":"REPOSITORY_NAME_TAKEN"}"#,
            )
        };
        let new_taken = explain_repository_name_refusal(taken(), "subj-1", Some("my-repo"), None);
        assert!(
            refused_with(&new_taken, "REPOSITORY_NAME_TAKEN", None),
            "{new_taken:?}"
        );
        assert_eq!(
            new_taken.to_string(),
            "REPOSITORY_NAME_TAKEN: another repository of subject 'subj-1' that is not released already uses the name 'my-repo' (names are compared after lower-casing). Pass a different --display-name, or delete that repository and retry after its release has completed"
        );

        let rebuild_taken =
            explain_repository_name_refusal(taken(), "subj-1", None, Some("r7-testrepo"));
        assert!(
            refused_with(&rebuild_taken, "REPOSITORY_NAME_TAKEN", None),
            "{rebuild_taken:?}"
        );
        assert_eq!(
            rebuild_taken.to_string(),
            "REPOSITORY_NAME_TAKEN: the stored name of repository 'r7-testrepo' is now used by another repository of subject 'subj-1'. A rebuild keeps the stored name and cannot change it: retry after that other repository has been deleted and its release has completed, or keep using that other repository"
        );

        let invalid = explain_repository_name_refusal(
            classify_error_body(
                StatusCode::BAD_REQUEST,
                br#"{"error":"REPOSITORY_NAME_INVALID","reason":"reserved_prefix"}"#,
            ),
            "subj-1",
            Some("my-repo"),
            None,
        );
        assert!(
            refused_with(&invalid, "REPOSITORY_NAME_INVALID", Some("reserved_prefix")),
            "{invalid:?}"
        );
        assert_eq!(
            invalid.to_string(),
            format!(
                "REPOSITORY_NAME_INVALID: the service refused the repository name 'my-repo' (reason: reserved_prefix; the name begins with the reserved prefix 'xn--'). {rule}. Pass a --display-name that follows the rule; if this name already does, the service applies a rule this version of Libra does not know: upgrade Libra and retry"
            )
        );

        let rebuild_invalid = explain_repository_name_refusal(
            classify_error_body(
                StatusCode::BAD_REQUEST,
                br#"{"error":"REPOSITORY_NAME_INVALID","reason":"characters"}"#,
            ),
            "subj-1",
            None,
            Some("r7-testrepo"),
        );
        assert_eq!(
            rebuild_invalid.to_string(),
            format!(
                "REPOSITORY_NAME_INVALID: the service refused the stored name of repository 'r7-testrepo' (reason: characters; the name contains a character other than a-z, 0-9 and '-'). {rule}. A rebuild keeps the stored name and cannot change it: create a new repository with a --display-name that follows the rule instead"
            )
        );

        // Every other error passes through untouched.
        let other = classify_error_body(StatusCode::CONFLICT, br#"{"error":"BASE_CHANGED"}"#);
        assert!(
            matches!(other, ManagedCloudError::OperationBlocked { .. }),
            "{other:?}"
        );
        assert_eq!(
            explain_repository_name_refusal(other.clone(), "subj-1", Some("my-repo"), None),
            other
        );
        let network = ManagedCloudError::Network("POST sessions failed".to_string());
        assert_eq!(
            explain_repository_name_refusal(network.clone(), "subj-1", Some("my-repo"), None),
            network
        );
    }

    #[test]
    fn repository_name_refusal_reason_is_the_reason_field_never_free_text() {
        let explain = |body: &[u8]| {
            explain_repository_name_refusal(
                classify_error_body(StatusCode::BAD_REQUEST, body),
                "subj-1",
                Some("my-repo"),
                None,
            )
        };
        let reason_of = |err: &ManagedCloudError| match err {
            ManagedCloudError::RepositoryNameRefused { reason, .. } => reason.clone(),
            other => panic!("expected a name refusal, got {other:?}"),
        };

        // Unexplained, the classified error keeps the flattened text it always had and
        // carries the reason field next to it.
        assert_eq!(
            classify_error_body(
                StatusCode::BAD_REQUEST,
                br#"{"error":"REPOSITORY_NAME_INVALID","message":"bad name","reason":"hyphen_edge"}"#,
            ),
            ManagedCloudError::RepositoryNameRefused {
                code: "REPOSITORY_NAME_INVALID".to_string(),
                reason: Some("hyphen_edge".to_string()),
                detail: "bad name (reason=hyphen_edge)".to_string(),
            }
        );

        // No `reason` field: nothing is guessed.
        let no_reason = explain(br#"{"error":"REPOSITORY_NAME_INVALID"}"#);
        assert_eq!(reason_of(&no_reason), None);
        let msg = no_reason.to_string();
        assert!(
            msg.starts_with(
                "REPOSITORY_NAME_INVALID: the service refused the repository name 'my-repo' (the service gave no reason). A repository name is 1 to 63 characters"
            ),
            "{msg}"
        );

        // `message` says one reason, the `reason` field another: the field wins.
        let conflicting = explain(
            br#"{"error":"REPOSITORY_NAME_INVALID","message":"reason=length","reason":"characters"}"#,
        );
        assert_eq!(reason_of(&conflicting).as_deref(), Some("characters"));
        let msg = conflicting.to_string();
        assert!(
            msg.contains(
                "(reason: characters; the name contains a character other than a-z, 0-9 and '-')"
            ),
            "{msg}"
        );
        assert!(!msg.contains("reason: length"), "{msg}");
        assert!(!msg.contains("empty or longer"), "{msg}");

        // Reason-shaped text in `message` and `scope` without a `reason` field selects nothing.
        let free_text_only = explain(
            br#"{"error":"REPOSITORY_NAME_INVALID","message":"reason=length","scope":"reason=hyphen_edge"}"#,
        );
        assert_eq!(reason_of(&free_text_only), None);
        let msg = free_text_only.to_string();
        assert!(msg.contains("(the service gave no reason)"), "{msg}");
        assert!(
            !msg.contains("reason: length") && !msg.contains("reason: hyphen_edge"),
            "{msg}"
        );

        // A reason this version does not know is shown as given, with no summary.
        let unknown = explain(br#"{"error":"REPOSITORY_NAME_INVALID","reason":"future_rule"}"#);
        assert_eq!(reason_of(&unknown).as_deref(), Some("future_rule"));
        assert!(
            unknown
                .to_string()
                .contains("(reason: 'future_rule', which this version of Libra does not know)"),
            "{unknown}"
        );

        // The code decides, not the HTTP status.
        assert!(matches!(
            classify_error_body(
                StatusCode::NOT_FOUND,
                br#"{"error":"REPOSITORY_NAME_TAKEN"}"#
            ),
            ManagedCloudError::RepositoryNameRefused { ref code, reason: None, .. }
                if code == "REPOSITORY_NAME_TAKEN"
        ));
    }

    #[test]
    fn managed_sync_output_repository_name_field_is_optional_on_the_wire() {
        let without_name = serde_json::json!({
            "host": "https://127.0.0.1:4443",
            "subject_id": "subj-1",
            "repository_id": "r1-testrepo",
            "incarnation": "1",
            "generation": "2",
            "upload_id": "upload-1",
            "seal_id": "seal-1",
            "manifest_root": "root",
            "profile_id": "repository-v1",
            "profile_revision": "1",
            "chunks_uploaded": 0,
            "chunks_reused": 1,
            "pages_uploaded": 0,
            "pages_reused": 1,
            "logical_bytes": 10,
            "completed_at": null,
            "replayed": false,
        });
        let mut output: ManagedSyncOutput =
            serde_json::from_value(without_name).expect("display_name may be absent");
        assert_eq!(output.display_name, None);
        let encoded = serde_json::to_value(&output).expect("encode");
        assert!(encoded.get("display_name").is_none(), "{encoded}");

        output.display_name = Some("my-repo".to_string());
        let encoded = serde_json::to_value(&output).expect("encode");
        assert_eq!(encoded["display_name"], serde_json::json!("my-repo"));
        let decoded: ManagedSyncOutput = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded.display_name.as_deref(), Some("my-repo"));
    }

    #[test]
    fn parse_canonical_wire_u64_and_cursors_reject_plus_sign_and_non_canonical_inputs() {
        assert_eq!(parse_canonical_wire_u64("0", "test").expect("0"), 0);
        assert_eq!(parse_canonical_wire_u64("42", "test").expect("42"), 42);
        assert_eq!(
            parse_canonical_wire_u64("9223372036854775807", "test").expect("i64 max"),
            i64::MAX as u64
        );
        for bad in [
            "",
            "+0",
            "+1",
            "-1",
            "00",
            "01",
            " 1",
            "1 ",
            "1a",
            "9223372036854775808",
        ] {
            assert!(
                matches!(
                    parse_canonical_wire_u64(bad, "test"),
                    Err(ManagedCloudError::ProtocolUnsupported(_))
                ),
                "expected canonical parse failure for {bad:?}"
            );
        }
        assert_eq!(
            parse_cursor_pair(&["0".to_string(), "16".to_string()], "cursor").expect("cursor"),
            [0, 16]
        );
        assert!(matches!(
            parse_cursor_pair(&["+0".to_string(), "1".to_string()], "cursor"),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));
        assert!(matches!(
            parse_cursor_pair(&["0".to_string(), "+2".to_string()], "cursor"),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));
    }

    #[test]
    fn parse_published_result_fields_rejects_missing_or_malformed_seal_fields() {
        let root = "a".repeat(64);
        let valid = serde_json::json!({
            "subject_id": "subj-1",
            "repository_id": "repo-1",
            "incarnation": "1",
            "generation": "2",
            "profile_id": "repository-v1",
            "profile_revision": "1",
            "completed_at": "2026-11-29T00:00:00Z",
            "seal": {
                "seal_id": "seal-abc",
                "manifest_root": root,
                "page_count": "1",
                "occurrence_count": "2",
                "logical_bytes": "1024",
                "frozen_doc_sha256": "b".repeat(64),
            }
        });
        let ok = parse_published_result_fields(
            &valid,
            "subj-1",
            "repo-1",
            "1",
            "2",
            Some("repository-v1"),
            Some("1"),
            None,
            None,
            Some(&"b".repeat(64)),
            "test",
        )
        .expect("valid published result");
        assert_eq!(ok.seal_id, "seal-abc");
        assert_eq!(ok.page_count, 1);
        assert_eq!(ok.occurrence_count, 2);
        assert_eq!(ok.logical_bytes, 1024);

        // Missing seal_id / manifest_root / counts must NEVER silently default to "" or 0.
        for field in [
            "seal_id",
            "manifest_root",
            "page_count",
            "occurrence_count",
            "logical_bytes",
        ] {
            let mut bad = valid.clone();
            bad["seal"].as_object_mut().expect("obj").remove(field);
            assert!(
                matches!(
                    parse_published_result_fields(
                        &bad,
                        "subj-1",
                        "repo-1",
                        "1",
                        "2",
                        Some("repository-v1"),
                        Some("1"),
                        None,
                        None,
                        None,
                        "test",
                    ),
                    Err(ManagedCloudError::ProtocolUnsupported(_))
                ),
                "missing seal.{field} must fail closed"
            );
        }

        // Non-canonical count ("+1") or zero page_count must fail closed.
        let mut bad_plus = valid.clone();
        bad_plus["seal"]["occurrence_count"] = serde_json::json!("+2");
        assert!(matches!(
            parse_published_result_fields(
                &bad_plus,
                "subj-1",
                "repo-1",
                "1",
                "2",
                Some("repository-v1"),
                Some("1"),
                None,
                None,
                None,
                "test",
            ),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));

        let mut bad_zero_pages = valid.clone();
        bad_zero_pages["seal"]["page_count"] = serde_json::json!("0");
        assert!(matches!(
            parse_published_result_fields(
                &bad_zero_pages,
                "subj-1",
                "repo-1",
                "1",
                "2",
                Some("repository-v1"),
                Some("1"),
                None,
                None,
                None,
                "test",
            ),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));

        // Unverified returned `stage_digest` (top-level or nested) MUST fail closed when
        // `expected_seal` is `None`.
        let mut unverified_top = valid.clone();
        unverified_top["stage_digest"] = serde_json::json!("c".repeat(64));
        assert!(matches!(
            parse_published_result_fields(
                &unverified_top,
                "subj-1",
                "repo-1",
                "1",
                "2",
                Some("repository-v1"),
                Some("1"),
                None,
                Some("seal-abc"),
                None,
                "test",
            ),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));

        let mut unverified_nested = valid.clone();
        unverified_nested["seal"]["stage_digest"] = serde_json::json!("c".repeat(64));
        assert!(matches!(
            parse_published_result_fields(
                &unverified_nested,
                "subj-1",
                "repo-1",
                "1",
                "2",
                Some("repository-v1"),
                Some("1"),
                None,
                Some("seal-abc"),
                None,
                "test",
            ),
            Err(ManagedCloudError::ProtocolUnsupported(_))
        ));
    }
}
