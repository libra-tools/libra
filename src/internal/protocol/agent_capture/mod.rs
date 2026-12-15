//! Mega remote Agent Capture HTTP wire protocol types, single-segment URL
//! builders, `event_uid` codec, and injectable `CaptureTransport` trait
//! (`plan-20260916.md` CAP-01, pinned to monoengine@`2b8f365`).
//!
//! Per the 2026-09-29 privacy override (`DEP-ACF-CAP`), this module defines
//! non-persisting, non-uploading wire contract types and transport interfaces
//! only. It performs no network I/O, does not persist or transmit raw data, and
//! does not register any public CLI subcommand.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub mod auth;
pub mod client;

/// Canonical API prefix for the mounted Agent Capture endpoints (ADR-CAP-02).
pub const API_V1_AGENT_CAPTURE_PREFIX: &str = "/api/v1/agent-capture";

/// Default per-operation request body limits (GC-CAP-06, aligned with
/// monoengine `agent_capture_router.rs:871-878`).
pub const MAX_CONTROL_BODY_BYTES: usize = 64 * 1024;
pub const MAX_BLOB_STAGING_BODY_BYTES: usize = 16_777_216 + 65_536;
pub const MAX_EVENTS_BATCH_BODY_BYTES: usize = 500 * 1_048_576 + 65_536;
pub const MAX_EVENTS_PER_BATCH: usize = 500;
pub const MAX_SINGLE_EVENT_ENVELOPE_BYTES: usize = 1_048_576;

/// Errors returned while validating wire URLs, repo paths, `event_uid` values,
/// error envelopes, or transport invocations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CaptureProtocolError {
    #[error("invalid base URL: {0}")]
    InvalidBaseUrl(String),

    #[error("invalid repository path: {0}")]
    InvalidRepoPath(String),

    #[error("invalid path segment '{field}': {reason}")]
    InvalidPathSegment { field: &'static str, reason: String },

    #[error("invalid event_uid '{raw}': {reason}")]
    InvalidEventUid { raw: String, reason: String },

    #[error("invalid error envelope: {0}")]
    InvalidErrorEnvelope(String),

    #[error("transport error: {0}")]
    Transport(String),
}

/// Wire session kind matching monoengine@`2b8f365` `api_model/agent_capture.rs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    ExternalCapture,
    InternalCode,
}

/// `GET /api/v1/agent-capture/discovery` 200 response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryResponse {
    pub raw_accepted: bool,
}

/// `PUT /api/v1/agent-capture/repos/{repo}/sessions/{client_session_id}`
/// request payload (`deny_unknown_fields` per monoengine@`2b8f365`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutSessionRequest {
    #[serde(default)]
    pub session_kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
}

/// `PUT /api/v1/agent-capture/repos/{repo}/sessions/{client_session_id}` 200
/// response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutSessionResponse {
    pub capture_id: i64,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/blobs/staging` 200
/// response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobStagingResponse {
    pub lease_id: String,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/blobs/{lease_id}/finalize`
/// request payload. Deliberately omits `object_key` (ADR-CAP-02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobFinalizeRequest {
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/blobs/{lease_id}/finalize`
/// 200 response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobFinalizeResponse {
    pub digest: String,
    pub object_key: String,
}

/// Completeness enum for `events:batch` and checkpoint payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventCompleteness {
    Complete,
    Incomplete,
}

/// Five-key event envelope item matching monoengine `agent_capture_router.rs:932-944`
/// (ADR-CAP-05). Does not include `stream_kind` (server hardcodes `"jsonl"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureEventItem {
    pub event_uid: String,
    pub event_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_seq: Option<i64>,
    pub payload: serde_json::Value,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/events:batch` request
/// payload (ADR-CAP-02 / ADR-CAP-05).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsBatchRequest {
    pub batch_id: String,
    pub events: Vec<CaptureEventItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<EventCompleteness>,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/events:batch` 200
/// response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsBatchResponse {
    pub accepted: bool,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/checkpoints` request
/// payload (ADR-CAP-02).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    pub checkpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

/// `POST /api/v1/agent-capture/sessions/{capture_id}/checkpoints` 200 response
/// payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub accepted: bool,
    pub completeness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_reason: Option<String>,
}

/// Wire error body inside `{ "error": { "code", "message" } }` (ADR-CAP-02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// Wire error envelope returned on 400/401/404/409/413 responses (ADR-CAP-02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// Parse a wire error envelope fail-closed: rejects non-object JSON or missing
/// `error` / `error.code` / `error.message` fields.
pub fn parse_error_envelope(bytes: &[u8]) -> Result<ErrorEnvelope, CaptureProtocolError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|err| CaptureProtocolError::InvalidErrorEnvelope(err.to_string()))?;
    let Some(root) = value.as_object() else {
        return Err(CaptureProtocolError::InvalidErrorEnvelope(
            "root JSON value must be an object".to_string(),
        ));
    };
    let Some(error_obj) = root.get("error").and_then(serde_json::Value::as_object) else {
        return Err(CaptureProtocolError::InvalidErrorEnvelope(
            "missing or non-object 'error' field".to_string(),
        ));
    };
    let Some(code) = error_obj.get("code").and_then(serde_json::Value::as_str) else {
        return Err(CaptureProtocolError::InvalidErrorEnvelope(
            "missing or non-string 'error.code' field".to_string(),
        ));
    };
    let Some(message) = error_obj.get("message").and_then(serde_json::Value::as_str) else {
        return Err(CaptureProtocolError::InvalidErrorEnvelope(
            "missing or non-string 'error.message' field".to_string(),
        ));
    };
    Ok(ErrorEnvelope {
        error: ErrorBody {
            code: code.to_string(),
            message: message.to_string(),
        },
    })
}

/// Normalize a repository path into the canonical leading-`/` form expected by
/// monoengine `normalize_repo_path` before single-segment percent-encoding
/// (ADR-CAP-02).
pub fn normalize_repo_path(repo: &str) -> Result<String, CaptureProtocolError> {
    if repo.is_empty() {
        return Err(CaptureProtocolError::InvalidRepoPath(
            "repository path must not be empty".to_string(),
        ));
    }
    if repo.contains('\0') {
        return Err(CaptureProtocolError::InvalidRepoPath(
            "repository path must not contain NUL".to_string(),
        ));
    }
    if repo.contains('\\') {
        return Err(CaptureProtocolError::InvalidRepoPath(
            "repository path must not contain backslashes".to_string(),
        ));
    }
    let trimmed = repo.trim_end_matches('/');
    let without_leading = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if without_leading.is_empty() {
        return Err(CaptureProtocolError::InvalidRepoPath(
            "repository path must contain at least one segment".to_string(),
        ));
    }
    for segment in without_leading.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(CaptureProtocolError::InvalidRepoPath(format!(
                "invalid path segment '{segment}' in '{repo}'"
            )));
        }
    }
    Ok(format!("/{without_leading}"))
}

/// Percent-encode an arbitrary UTF-8 string into a single RFC 3986 path
/// segment (encoding `/` as `%2F` and every byte outside `[A-Za-z0-9._~-]`).
pub fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            encoded.push(*byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

/// Normalize `repo` and percent-encode the entire canonical string (including
/// the leading `/`) as a single URL path segment (ADR-CAP-02).
pub fn encode_repo_segment(repo: &str) -> Result<String, CaptureProtocolError> {
    let normalized = normalize_repo_path(repo)?;
    Ok(encode_path_segment(&normalized))
}

fn encode_nonempty_segment(
    field: &'static str,
    value: &str,
) -> Result<String, CaptureProtocolError> {
    if value.is_empty() {
        return Err(CaptureProtocolError::InvalidPathSegment {
            field,
            reason: "must not be empty".to_string(),
        });
    }
    if value.contains('\0') {
        return Err(CaptureProtocolError::InvalidPathSegment {
            field,
            reason: "must not contain NUL".to_string(),
        });
    }
    Ok(encode_path_segment(value))
}

/// Parse and validate a base URL, forbidding userinfo, query, and fragment
/// (ADR-CAP-03), and stripping any trailing `/` or `/api/v1` so every endpoint
/// carries exactly one `/api/v1` prefix (ADR-CAP-02).
pub fn normalize_base_url(base_url: &str) -> Result<Url, CaptureProtocolError> {
    let mut parsed = Url::parse(base_url)
        .map_err(|err| CaptureProtocolError::InvalidBaseUrl(err.to_string()))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(CaptureProtocolError::InvalidBaseUrl(format!(
            "unsupported scheme '{}'",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CaptureProtocolError::InvalidBaseUrl(
            "base URL must not contain userinfo".to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CaptureProtocolError::InvalidBaseUrl(
            "base URL must not contain query or fragment".to_string(),
        ));
    }
    let mut base_path = parsed.path().trim_end_matches('/').to_string();
    while let Some(stripped) = base_path.strip_suffix("/api/v1") {
        base_path = stripped.trim_end_matches('/').to_string();
    }
    parsed.set_path(&base_path);
    Ok(parsed)
}

fn build_endpoint_url(base_url: &str, suffix: &str) -> Result<Url, CaptureProtocolError> {
    let mut url = normalize_base_url(base_url)?;
    let prefix = url.path().trim_end_matches('/');
    let full_path = format!("{prefix}{API_V1_AGENT_CAPTURE_PREFIX}{suffix}");
    url.set_path(&full_path);
    Ok(url)
}

/// 1. `GET /api/v1/agent-capture/discovery`
pub fn discovery_url(base_url: &str) -> Result<Url, CaptureProtocolError> {
    build_endpoint_url(base_url, "/discovery")
}

/// 2. `PUT /api/v1/agent-capture/repos/{repo}/sessions/{client_session_id}`
pub fn put_session_url(
    base_url: &str,
    repo: &str,
    client_session_id: &str,
) -> Result<Url, CaptureProtocolError> {
    let repo_seg = encode_repo_segment(repo)?;
    let session_seg = encode_nonempty_segment("client_session_id", client_session_id)?;
    build_endpoint_url(
        base_url,
        &format!("/repos/{repo_seg}/sessions/{session_seg}"),
    )
}

/// 3. `POST /api/v1/agent-capture/sessions/{capture_id}/blobs/staging`
pub fn blob_staging_url(base_url: &str, capture_id: i64) -> Result<Url, CaptureProtocolError> {
    build_endpoint_url(base_url, &format!("/sessions/{capture_id}/blobs/staging"))
}

/// 4. `POST /api/v1/agent-capture/sessions/{capture_id}/blobs/{lease_id}/finalize`
pub fn blob_finalize_url(
    base_url: &str,
    capture_id: i64,
    lease_id: &str,
) -> Result<Url, CaptureProtocolError> {
    let lease_seg = encode_nonempty_segment("lease_id", lease_id)?;
    build_endpoint_url(
        base_url,
        &format!("/sessions/{capture_id}/blobs/{lease_seg}/finalize"),
    )
}

/// 5. `POST /api/v1/agent-capture/sessions/{capture_id}/events:batch`
pub fn events_batch_url(base_url: &str, capture_id: i64) -> Result<Url, CaptureProtocolError> {
    build_endpoint_url(base_url, &format!("/sessions/{capture_id}/events:batch"))
}

/// 6. `POST /api/v1/agent-capture/sessions/{capture_id}/checkpoints`
pub fn checkpoints_url(base_url: &str, capture_id: i64) -> Result<Url, CaptureProtocolError> {
    build_endpoint_url(base_url, &format!("/sessions/{capture_id}/checkpoints"))
}

/// Structured `{generation}:{byte_offset}` identifier aligned with monoengine
/// `parse_event_uid` (`agent_capture_router.rs:366-384`) and ADR-CAP-05.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventUid {
    pub generation: i64,
    pub byte_offset: i64,
}

impl EventUid {
    pub fn new(generation: i64, byte_offset: i64) -> Result<Self, CaptureProtocolError> {
        if generation < 0 {
            return Err(CaptureProtocolError::InvalidEventUid {
                raw: format!("{generation}:{byte_offset}"),
                reason: "generation must be non-negative".to_string(),
            });
        }
        if byte_offset < 0 {
            return Err(CaptureProtocolError::InvalidEventUid {
                raw: format!("{generation}:{byte_offset}"),
                reason: "byte_offset must be non-negative".to_string(),
            });
        }
        Ok(Self {
            generation,
            byte_offset,
        })
    }

    pub fn parse(raw: &str) -> Result<Self, CaptureProtocolError> {
        let Some((gen_str, off_str)) = raw.split_once(':') else {
            return Err(CaptureProtocolError::InvalidEventUid {
                raw: raw.to_string(),
                reason: "expected '<generation>:<byte_offset>'".to_string(),
            });
        };
        if off_str.contains(':') {
            return Err(CaptureProtocolError::InvalidEventUid {
                raw: raw.to_string(),
                reason: "unexpected extra ':' separator".to_string(),
            });
        }
        let generation = parse_nonneg_i64_strict(gen_str, raw, "generation")?;
        let byte_offset = parse_nonneg_i64_strict(off_str, raw, "byte_offset")?;
        Ok(Self {
            generation,
            byte_offset,
        })
    }

    pub fn format_wire(&self) -> String {
        format!("{}:{}", self.generation, self.byte_offset)
    }
}

impl std::fmt::Display for EventUid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.generation, self.byte_offset)
    }
}

fn parse_nonneg_i64_strict(
    part: &str,
    raw: &str,
    field: &'static str,
) -> Result<i64, CaptureProtocolError> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CaptureProtocolError::InvalidEventUid {
            raw: raw.to_string(),
            reason: format!("{field} must consist solely of ASCII digits (no sign or whitespace)"),
        });
    }
    part.parse::<i64>()
        .map_err(|_| CaptureProtocolError::InvalidEventUid {
            raw: raw.to_string(),
            reason: format!("{field} overflows i64"),
        })
}

/// Scan raw JSONL bytes and compute `(EventUid, serde_json::Value)` pairs where
/// `byte_offset` is the byte offset of the first byte of each valid JSON line
/// in `raw_bytes` (ADR-CAP-05). Non-JSON or blank lines still advance the byte
/// offset and emit no event.
pub fn event_uids_from_raw_jsonl(
    generation: i64,
    raw_bytes: &[u8],
) -> Result<Vec<(EventUid, serde_json::Value)>, CaptureProtocolError> {
    if generation < 0 {
        return Err(CaptureProtocolError::InvalidEventUid {
            raw: format!("{generation}:0"),
            reason: "generation must be non-negative".to_string(),
        });
    }
    let mut results = Vec::new();
    let mut offset: usize = 0;
    while offset < raw_bytes.len() {
        let line_start = offset;
        let line_end = match raw_bytes[offset..].iter().position(|&b| b == b'\n') {
            Some(rel) => offset + rel,
            None => raw_bytes.len(),
        };
        let next_offset = if line_end < raw_bytes.len() {
            line_end + 1
        } else {
            line_end
        };
        let line_slice = &raw_bytes[line_start..line_end];
        let trimmed = line_slice.strip_suffix(b"\r").unwrap_or(line_slice);
        if !trimmed.is_empty()
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(trimmed)
        {
            let byte_offset =
                i64::try_from(line_start).map_err(|_| CaptureProtocolError::InvalidEventUid {
                    raw: format!("{generation}:{line_start}"),
                    reason: "byte_offset overflows i64".to_string(),
                })?;
            results.push((EventUid::new(generation, byte_offset)?, value));
        }
        offset = next_offset;
    }
    Ok(results)
}

/// HTTP methods used by the mounted Agent Capture endpoints (ADR-CAP-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMethod {
    Get,
    Put,
    Post,
}

/// Logical operation classification used to select per-operation request body
/// caps (GC-CAP-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOperation {
    Discovery,
    PutSession,
    BlobStaging,
    BlobFinalize,
    EventsBatch,
    Checkpoint,
}

impl CaptureOperation {
    pub const fn max_body_bytes(self) -> usize {
        match self {
            Self::Discovery | Self::PutSession | Self::BlobFinalize | Self::Checkpoint => {
                MAX_CONTROL_BODY_BYTES
            }
            Self::BlobStaging => MAX_BLOB_STAGING_BODY_BYTES,
            Self::EventsBatch => MAX_EVENTS_BATCH_BODY_BYTES,
        }
    }
}

/// Raw HTTP response returned by a [`CaptureTransport`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Single injectable HTTP exit boundary for Agent Capture protocol clients
/// (ADR-CAP-08). Production implementations use `reqwest`; contract tests use
/// in-memory fakes with no external mock crates.
#[async_trait]
pub trait CaptureTransport: Send + Sync {
    async fn send(
        &self,
        method: CaptureMethod,
        path: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<CaptureResponse, CaptureProtocolError>;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chrono::TimeZone;

    use super::*;

    #[test]
    fn session_kind_wire() {
        assert_eq!(
            serde_json::to_string(&SessionKind::ExternalCapture).unwrap(),
            "\"external_capture\""
        );
        assert_eq!(
            serde_json::to_string(&SessionKind::InternalCode).unwrap(),
            "\"internal_code\""
        );
        assert_eq!(
            serde_json::from_str::<SessionKind>("\"external_capture\"").unwrap(),
            SessionKind::ExternalCapture
        );
        assert_eq!(
            serde_json::from_str::<SessionKind>("\"internal_code\"").unwrap(),
            SessionKind::InternalCode
        );
        assert!(serde_json::from_str::<SessionKind>("\"unknown_kind\"").is_err());
    }

    #[test]
    fn default_session_kind_is_external() {
        assert_eq!(SessionKind::default(), SessionKind::ExternalCapture);
        let parsed: PutSessionRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.session_kind, SessionKind::ExternalCapture);
        assert_eq!(parsed.started_at, None);
        assert_eq!(parsed.ended_at, None);
    }

    #[test]
    fn put_request_deny_unknown() {
        let bad = r#"{"session_kind":"external_capture","extra_field":true}"#;
        let err = serde_json::from_str::<PutSessionRequest>(bad).unwrap_err();
        assert!(
            err.to_string().contains("unknown field"),
            "expected deny_unknown_fields error, got: {err}"
        );
    }

    #[test]
    fn request_keys_match_adr() {
        let ts = Utc.with_ymd_and_hms(2026, 9, 16, 12, 0, 0).unwrap();

        let put = serde_json::to_value(PutSessionRequest {
            session_kind: SessionKind::ExternalCapture,
            started_at: Some(ts),
            ended_at: Some(ts),
        })
        .unwrap();
        let put_keys: BTreeSet<&str> = put
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            put_keys,
            BTreeSet::from(["ended_at", "session_kind", "started_at"])
        );

        let finalize = serde_json::to_value(BlobFinalizeRequest {
            digest: "sha256:abcd".to_string(),
            size: Some(42),
        })
        .unwrap();
        let finalize_keys: BTreeSet<&str> = finalize
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(finalize_keys, BTreeSet::from(["digest", "size"]));
        assert!(
            !finalize_keys.contains("object_key"),
            "finalize request must omit client object_key (ADR-CAP-02)"
        );

        let events = serde_json::to_value(EventsBatchRequest {
            batch_id: "events:0:0:10:deadbeef".to_string(),
            events: vec![CaptureEventItem {
                event_uid: "0:0".to_string(),
                event_kind: "assistant".to_string(),
                native_id: Some("msg-1".to_string()),
                lifecycle_seq: Some(0),
                payload: serde_json::json!({"type": "assistant"}),
            }],
            completeness: Some(EventCompleteness::Complete),
        })
        .unwrap();
        let batch_keys: BTreeSet<&str> = events
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            batch_keys,
            BTreeSet::from(["batch_id", "completeness", "events"])
        );
        let item_keys: BTreeSet<&str> = events["events"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            item_keys,
            BTreeSet::from([
                "event_kind",
                "event_uid",
                "lifecycle_seq",
                "native_id",
                "payload"
            ])
        );

        let checkpoint = serde_json::to_value(CheckpointRequest {
            checkpoint_id: "cp-1".to_string(),
            transcript_digest: Some("sha256:1234".to_string()),
            redacted_digest: None,
            metadata: Some(serde_json::json!({"k": "v"})),
        })
        .unwrap();
        let cp_keys: BTreeSet<&str> = checkpoint
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            cp_keys,
            BTreeSet::from(["checkpoint_id", "metadata", "transcript_digest"])
        );
    }

    #[test]
    fn error_envelope_roundtrip() {
        let envelope = ErrorEnvelope {
            error: ErrorBody {
                code: "conflict".to_string(),
                message: "capture is tombstoned".to_string(),
            },
        };
        let wire = serde_json::to_vec(&envelope).unwrap();
        let parsed = parse_error_envelope(&wire).unwrap();
        assert_eq!(parsed, envelope);

        // Missing fields and non-object JSON must fail closed.
        assert!(parse_error_envelope(br#"{"error":{"code":"conflict"}}"#).is_err());
        assert!(parse_error_envelope(br#"{"error":"not-an-object"}"#).is_err());
        assert!(parse_error_envelope(br#"[]"#).is_err());
    }

    #[test]
    fn repo_segment_with_leading_slash() {
        assert_eq!(
            encode_repo_segment("/org/project").unwrap(),
            "%2Forg%2Fproject"
        );
        assert_eq!(
            encode_repo_segment("/team/my repo").unwrap(),
            "%2Fteam%2Fmy%20repo"
        );
        assert!(encode_repo_segment("/").is_err());
        assert!(encode_repo_segment("/org/../escape").is_err());
        assert!(encode_repo_segment("/org\\repo").is_err());
    }

    #[test]
    fn repo_segment_without_leading_slash() {
        assert_eq!(
            encode_repo_segment("org/project").unwrap(),
            "%2Forg%2Fproject"
        );
        assert_eq!(
            encode_repo_segment("org/sub/repo").unwrap(),
            "%2Forg%2Fsub%2Frepo"
        );
        assert!(encode_repo_segment("").is_err());
        assert!(encode_repo_segment("a\0b").is_err());
    }

    #[test]
    fn event_uid_rejects_overflow_and_sign() {
        assert_eq!(
            EventUid::parse("0:0").unwrap(),
            EventUid {
                generation: 0,
                byte_offset: 0
            }
        );
        assert_eq!(
            EventUid::parse(&format!("0:{}", i64::MAX)).unwrap(),
            EventUid {
                generation: 0,
                byte_offset: i64::MAX
            }
        );
        for invalid in [
            "-1:0",
            "0:-1",
            "+0:0",
            "0:+10",
            " 0:0",
            "0: 0",
            "9223372036854775808:0",
            "0:9223372036854775808",
            "0:",
            ":0",
            "0:1:2",
            "abc",
        ] {
            assert!(
                EventUid::parse(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }
        assert!(EventUid::new(-1, 0).is_err());
        assert!(EventUid::new(0, -1).is_err());
    }

    #[test]
    fn event_uid_from_raw_offsets() {
        // Includes multi-byte UTF-8 and a non-JSON line that advances offsets
        // without producing an event.
        let line0 = "{\"type\":\"user\",\"text\":\"你好\"}\n";
        let line1 = "not-json-skip-me\n";
        let line2 = "{\"type\":\"assistant\",\"id\":\"m2\"}\n";
        let raw = format!("{line0}{line1}{line2}");

        let events = event_uids_from_raw_jsonl(0, raw.as_bytes()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0.format_wire(), "0:0");
        assert_eq!(events[0].1["type"], "user");
        let expected_offset_2 = line0.len() + line1.len();
        assert_eq!(events[1].0.format_wire(), format!("0:{expected_offset_2}"));
        assert_eq!(events[1].1["id"], "m2");
    }

    #[test]
    fn urls_have_single_api_v1_prefix() {
        for base in [
            "https://mega.example.com",
            "https://mega.example.com/",
            "https://mega.example.com/api/v1",
            "https://mega.example.com/api/v1/",
            "https://mega.example.com/proxy/api/v1/",
        ] {
            let url = discovery_url(base).unwrap();
            let count = url.path().matches("/api/v1").count();
            assert_eq!(count, 1, "expected single /api/v1 prefix for {base}: {url}");
            assert!(
                url.path().ends_with("/api/v1/agent-capture/discovery"),
                "unexpected discovery path for {base}: {url}"
            );
        }
        // Userinfo, query, and fragment are forbidden (ADR-CAP-03).
        assert!(discovery_url("https://user:pass@mega.example.com").is_err());
        assert!(discovery_url("https://mega.example.com?q=1").is_err());
        assert!(discovery_url("https://mega.example.com#frag").is_err());
    }

    #[test]
    fn urls_cover_six_adr_paths() {
        let base = "https://mega.example.com";
        assert_eq!(
            discovery_url(base).unwrap().path(),
            "/api/v1/agent-capture/discovery"
        );
        assert_eq!(
            put_session_url(base, "/org/repo", "claude__sess/1")
                .unwrap()
                .path(),
            "/api/v1/agent-capture/repos/%2Forg%2Frepo/sessions/claude__sess%2F1"
        );
        assert_eq!(
            blob_staging_url(base, 42).unwrap().path(),
            "/api/v1/agent-capture/sessions/42/blobs/staging"
        );
        assert_eq!(
            blob_finalize_url(base, 42, "lease/7").unwrap().path(),
            "/api/v1/agent-capture/sessions/42/blobs/lease%2F7/finalize"
        );
        assert_eq!(
            events_batch_url(base, 42).unwrap().path(),
            "/api/v1/agent-capture/sessions/42/events:batch"
        );
        assert_eq!(
            checkpoints_url(base, 42).unwrap().path(),
            "/api/v1/agent-capture/sessions/42/checkpoints"
        );
        // Verify GC-CAP-06 per-operation body caps (events batch not capped at 16 MiB).
        assert_eq!(CaptureOperation::Discovery.max_body_bytes(), 64 * 1024);
        assert_eq!(
            CaptureOperation::BlobStaging.max_body_bytes(),
            16_777_216 + 65_536
        );
        assert_eq!(
            CaptureOperation::EventsBatch.max_body_bytes(),
            500 * 1_048_576 + 65_536
        );
    }
}
