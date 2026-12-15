//! HTTPS transport, discovery, and session PUT client for Mega remote Agent
//! Capture (`plan-20260916.md` CAP-03, ADR-CAP-02 / ADR-CAP-03 / ADR-CAP-06 /
//! ADR-CAP-08, pinned to monoengine@`2b8f365`).
//!
//! Per the 2026-09-29 privacy override (`DEP-ACF-CAP`), this module implements
//! non-persisting, non-raw-uploading protocol/auth/discovery and session
//! control mechanics only. It does not stage, finalize, persist, or upload raw
//! blobs, events, or checkpoints, does not write local config/disk state, and
//! does not register any public CLI subcommand.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
use thiserror::Error;
use url::{Host, Url};

use super::{
    CaptureMethod, CaptureOperation, CaptureProtocolError, CaptureResponse, CaptureTransport,
    DiscoveryResponse, PutSessionRequest, PutSessionResponse, SessionKind,
    auth::{IngestToken, redact_secrets},
    discovery_url, normalize_base_url, parse_error_envelope, put_session_url,
};

/// Connect timeout enforced on `ReqwestCaptureTransport` (CAP-03 / performance
/// budget: 10s connect).
pub const CAPTURE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Total request timeout enforced on `ReqwestCaptureTransport` (CAP-03 /
/// performance budget: 60s request).
pub const CAPTURE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum HTTP response body size buffered by [`ReqwestCaptureTransport`] for
/// JSON control-plane and error responses (1 MiB).
pub const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Immutable transport security/timeout policy enforced by
/// [`ReqwestCaptureTransport`] (ADR-CAP-03, GC-CAP-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTransportPolicy {
    pub no_proxy: bool,
    pub follow_redirects: bool,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_response_bytes: usize,
}

impl CaptureTransportPolicy {
    pub const fn enforced() -> Self {
        Self {
            no_proxy: true,
            follow_redirects: false,
            connect_timeout: CAPTURE_CONNECT_TIMEOUT,
            request_timeout: CAPTURE_REQUEST_TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }

    /// Return the per-operation request body limit in bytes (GC-CAP-06).
    pub const fn max_body_bytes(self, operation: CaptureOperation) -> usize {
        operation.max_body_bytes()
    }

    /// Return the per-operation response body limit in bytes.
    pub const fn max_response_bytes_for(self, _operation: CaptureOperation) -> usize {
        self.max_response_bytes
    }
}

/// Classification of HTTP 409 conflict causes per ADR-CAP-06.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    SessionTimestampImmutable,
    PayloadFingerprintMismatch,
    Tombstoned,
    Other,
}

/// Domain errors returned by [`AgentCaptureClient`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CaptureClientError {
    #[error(transparent)]
    Protocol(#[from] CaptureProtocolError),

    #[error("request body for {operation:?} exceeds limit ({actual} bytes > {limit} bytes)")]
    BodyTooLarge {
        operation: CaptureOperation,
        actual: usize,
        limit: usize,
    },

    #[error("session kind 'internal_code' is not permitted on this endpoint")]
    UnsupportedSessionKind,

    #[error("discovery reported raw_accepted=false; refusing to continue")]
    RawNotAccepted,

    #[error("unauthorized ({}): {message}", code.as_deref().unwrap_or("unauthorized"))]
    Unauthorized {
        code: Option<String>,
        message: String,
    },

    #[error("not found ({}): {message}", code.as_deref().unwrap_or("not_found"))]
    NotFound {
        code: Option<String>,
        message: String,
    },

    #[error("conflict: {message}")]
    Conflict { kind: ConflictKind, message: String },

    #[error("request rejected with HTTP {status} ({code}): {message}")]
    BadRequestOrPayloadTooLarge {
        status: u16,
        code: String,
        message: String,
    },

    #[error("unexpected HTTP status {status}: {message}")]
    UnexpectedStatus { status: u16, message: String },

    #[error("invalid response payload: {message}")]
    InvalidResponse { message: String },
}

/// Validate a client base URL per ADR-CAP-03:
/// - rejects userinfo, query, and fragment (via [`normalize_base_url`]);
/// - permits `https://` for any host;
/// - permits plain `http://` ONLY for loopback hosts (`localhost`, `127.0.0.0/8`,
///   `::1`);
/// - rejects all other schemes and non-loopback plain HTTP.
pub fn validate_client_base_url(base_url: &str) -> Result<Url, CaptureProtocolError> {
    let parsed = normalize_base_url(base_url)?;
    let Some(host) = parsed.host() else {
        return Err(CaptureProtocolError::InvalidBaseUrl(
            "base URL must include a host".to_string(),
        ));
    };

    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" => {
            if is_loopback_host(&host) {
                Ok(parsed)
            } else {
                Err(CaptureProtocolError::InvalidBaseUrl(
                    "plain http is only allowed for loopback hosts; use https".to_string(),
                ))
            }
        }
        other => Err(CaptureProtocolError::InvalidBaseUrl(format!(
            "unsupported scheme '{other}'"
        ))),
    }
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ipv4) => ipv4.is_loopback(),
        Host::Ipv6(ipv6) => ipv6.is_loopback(),
    }
}

/// Validate that a request body fits within the per-operation byte cap
/// (GC-CAP-06).
pub fn validate_request_body_size(
    operation: CaptureOperation,
    body_len: usize,
) -> Result<(), CaptureClientError> {
    let limit = operation.max_body_bytes();
    if body_len > limit {
        return Err(CaptureClientError::BodyTooLarge {
            operation,
            actual: body_len,
            limit,
        });
    }
    Ok(())
}

/// Bounded `std::io::Write` sink that rejects writes before they would exceed
/// `limit`, preventing oversized JSON requests from allocating beyond the cap.
struct CappedVecWriter {
    buf: Vec<u8>,
    limit: usize,
    attempted_bytes: usize,
    exceeded: bool,
}

impl CappedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            attempted_bytes: 0,
            exceeded: false,
        }
    }
}

impl std::io::Write for CappedVecWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next_len = self.buf.len().saturating_add(data.len());
        if next_len > self.limit {
            self.exceeded = true;
            self.attempted_bytes = next_len;
            return Err(std::io::Error::other(
                "serialized request body exceeds maximum allowed size",
            ));
        }
        if self.buf.capacity() < next_len {
            let target_cap = self
                .buf
                .capacity()
                .saturating_mul(2)
                .max(next_len)
                .min(self.limit);
            self.buf.reserve_exact(target_cap - self.buf.len());
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serialize `value` as JSON directly into a byte buffer capped at the
/// per-operation request body limit (GC-CAP-06), aborting immediately before
/// any allocation would exceed the cap.
pub fn serialize_bounded_json<T: serde::Serialize>(
    operation: CaptureOperation,
    value: &T,
) -> Result<Vec<u8>, CaptureClientError> {
    serialize_bounded_json_with_limit(operation, operation.max_body_bytes(), value)
}

fn serialize_bounded_json_with_limit<T: serde::Serialize>(
    operation: CaptureOperation,
    limit: usize,
    value: &T,
) -> Result<Vec<u8>, CaptureClientError> {
    let mut writer = CappedVecWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(writer.buf),
        Err(_) if writer.exceeded => Err(CaptureClientError::BodyTooLarge {
            operation,
            actual: writer.attempted_bytes,
            limit,
        }),
        Err(err) => Err(CaptureClientError::Protocol(
            CaptureProtocolError::Transport(format!(
                "failed to serialize {operation:?} request: {err}"
            )),
        )),
    }
}

async fn read_bounded_response_body(
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, CaptureProtocolError> {
    if let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(CaptureProtocolError::Transport(format!(
            "response body length {content_len} exceeds maximum allowed {max_bytes} bytes"
        )));
    }

    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| CaptureProtocolError::Transport(err.to_string()))?
    {
        if chunk.len() > max_bytes.saturating_sub(buf.len()) {
            return Err(CaptureProtocolError::Transport(format!(
                "response body exceeds maximum allowed {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

/// Production [`CaptureTransport`] backed by `reqwest::Client` with proxy
/// disabled, redirects disabled, and fixed connect/request timeouts
/// (ADR-CAP-03, ADR-CAP-08).
#[derive(Debug, Clone)]
pub struct ReqwestCaptureTransport {
    base_url: Url,
    http: reqwest::Client,
    policy: CaptureTransportPolicy,
}

impl ReqwestCaptureTransport {
    pub fn new(base_url: &str) -> Result<Self, CaptureProtocolError> {
        let validated = validate_client_base_url(base_url)?;
        let policy = CaptureTransportPolicy::enforced();
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(policy.connect_timeout)
            .timeout(policy.request_timeout)
            .build()
            .map_err(|err| {
                CaptureProtocolError::Transport(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            base_url: validated,
            http,
            policy,
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub const fn policy(&self) -> CaptureTransportPolicy {
        self.policy
    }

    pub const fn max_body_bytes_for(&self, operation: CaptureOperation) -> usize {
        self.policy.max_body_bytes(operation)
    }

    fn resolve_request_url(&self, path: &str) -> Result<Url, CaptureProtocolError> {
        if !path.starts_with('/') {
            return Err(CaptureProtocolError::InvalidBaseUrl(
                "request path must start with '/'".to_string(),
            ));
        }
        if path.contains('?') || path.contains('#') {
            return Err(CaptureProtocolError::InvalidBaseUrl(
                "request path must not contain query or fragment".to_string(),
            ));
        }
        let mut target = self.base_url.clone();
        target.set_path(path);
        target.set_query(None);
        target.set_fragment(None);
        Ok(target)
    }
}

#[async_trait]
impl CaptureTransport for ReqwestCaptureTransport {
    async fn send(
        &self,
        method: CaptureMethod,
        path: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<CaptureResponse, CaptureProtocolError> {
        let url = self.resolve_request_url(path)?;
        let reqwest_method = match method {
            CaptureMethod::Get => reqwest::Method::GET,
            CaptureMethod::Put => reqwest::Method::PUT,
            CaptureMethod::Post => reqwest::Method::POST,
        };

        let mut builder = self.http.request(reqwest_method, url);
        for (name, value) in headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                CaptureProtocolError::Transport(format!("invalid header name '{name}': {err}"))
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|err| {
                CaptureProtocolError::Transport(format!("invalid header value for '{name}': {err}"))
            })?;
            builder = builder.header(header_name, header_value);
        }

        if !body.is_empty() {
            builder = builder.body(body);
        }

        let mut response = builder
            .send()
            .await
            .map_err(|err| CaptureProtocolError::Transport(err.to_string()))?;

        let status = response.status().as_u16();
        let resp_headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_string(),
                    v.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let resp_body =
            read_bounded_response_body(&mut response, self.policy.max_response_bytes).await?;

        Ok(CaptureResponse {
            status,
            headers: resp_headers,
            body: resp_body,
        })
    }
}

/// High-level Agent Capture control-plane client for discovery and session PUT
/// over any [`CaptureTransport`].
#[derive(Debug, Clone)]
pub struct AgentCaptureClient<T: CaptureTransport> {
    base_url: Url,
    token: IngestToken,
    transport: T,
}

impl<T: CaptureTransport> AgentCaptureClient<T> {
    pub fn new(
        base_url: &str,
        token: IngestToken,
        transport: T,
    ) -> Result<Self, CaptureProtocolError> {
        let validated = validate_client_base_url(base_url)?;
        Ok(Self {
            base_url: validated,
            token,
            transport,
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// `GET /api/v1/agent-capture/discovery` (ADR-CAP-02).
    ///
    /// Fails closed unless HTTP status is 200 and `raw_accepted == true`.
    pub async fn discovery(&self) -> Result<DiscoveryResponse, CaptureClientError> {
        let url = discovery_url(self.base_url.as_str())?;
        validate_request_body_size(CaptureOperation::Discovery, 0)?;

        let headers = vec![
            (
                "Authorization".to_string(),
                self.token.authorization_header(),
            ),
            ("Accept".to_string(), "application/json".to_string()),
        ];

        let response = self
            .transport
            .send(CaptureMethod::Get, url.path(), &headers, Vec::new())
            .await
            .map_err(|err| redact_protocol_error(err, &self.token))?;

        if response.status != 200 {
            return Err(map_error_response(
                CaptureOperation::Discovery,
                response.status,
                &response.body,
                &self.token,
            ));
        }

        let parsed: DiscoveryResponse = serde_json::from_slice(&response.body).map_err(|err| {
            CaptureClientError::InvalidResponse {
                message: redact_secrets(&err.to_string(), self.token.as_str()),
            }
        })?;

        if !parsed.raw_accepted {
            return Err(CaptureClientError::RawNotAccepted);
        }

        Ok(parsed)
    }

    /// `PUT /api/v1/agent-capture/repos/{repo}/sessions/{client_session_id}`
    /// (ADR-CAP-02, ADR-CAP-06, ADR-CAP-07).
    pub async fn put_session(
        &self,
        repo: &str,
        client_session_id: &str,
        request: &PutSessionRequest,
    ) -> Result<PutSessionResponse, CaptureClientError> {
        if request.session_kind == SessionKind::InternalCode {
            return Err(CaptureClientError::UnsupportedSessionKind);
        }

        let url = put_session_url(self.base_url.as_str(), repo, client_session_id)?;
        let body = serialize_bounded_json(CaptureOperation::PutSession, request)?;

        let headers = vec![
            (
                "Authorization".to_string(),
                self.token.authorization_header(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];

        let response = self
            .transport
            .send(CaptureMethod::Put, url.path(), &headers, body)
            .await
            .map_err(|err| redact_protocol_error(err, &self.token))?;

        if response.status != 200 {
            return Err(map_error_response(
                CaptureOperation::PutSession,
                response.status,
                &response.body,
                &self.token,
            ));
        }

        let parsed: PutSessionResponse = serde_json::from_slice(&response.body).map_err(|err| {
            CaptureClientError::InvalidResponse {
                message: redact_secrets(&err.to_string(), self.token.as_str()),
            }
        })?;

        Ok(parsed)
    }
}

fn redact_protocol_error(err: CaptureProtocolError, token: &IngestToken) -> CaptureClientError {
    let redacted = match err {
        CaptureProtocolError::InvalidBaseUrl(msg) => {
            CaptureProtocolError::InvalidBaseUrl(redact_secrets(&msg, token.as_str()))
        }
        CaptureProtocolError::InvalidRepoPath(msg) => {
            CaptureProtocolError::InvalidRepoPath(redact_secrets(&msg, token.as_str()))
        }
        CaptureProtocolError::InvalidPathSegment { field, reason } => {
            CaptureProtocolError::InvalidPathSegment {
                field,
                reason: redact_secrets(&reason, token.as_str()),
            }
        }
        CaptureProtocolError::InvalidEventUid { raw, reason } => {
            CaptureProtocolError::InvalidEventUid {
                raw: redact_secrets(&raw, token.as_str()),
                reason: redact_secrets(&reason, token.as_str()),
            }
        }
        CaptureProtocolError::InvalidErrorEnvelope(msg) => {
            CaptureProtocolError::InvalidErrorEnvelope(redact_secrets(&msg, token.as_str()))
        }
        CaptureProtocolError::Transport(msg) => {
            CaptureProtocolError::Transport(redact_secrets(&msg, token.as_str()))
        }
    };
    CaptureClientError::Protocol(redacted)
}

fn map_error_response(
    operation: CaptureOperation,
    status: u16,
    body: &[u8],
    token: &IngestToken,
) -> CaptureClientError {
    let redact = |s: &str| redact_secrets(s, token.as_str());
    let envelope = parse_error_envelope(body).ok().map(|mut env| {
        env.error.code = redact(&env.error.code);
        env.error.message = redact(&env.error.message);
        env
    });

    match status {
        401 => {
            let (code, message) = match envelope {
                Some(env) => (Some(env.error.code), env.error.message),
                None => (
                    None,
                    "authentication failed; check ingest token".to_string(),
                ),
            };
            CaptureClientError::Unauthorized { code, message }
        }
        404 => {
            let (code, message) = match envelope {
                Some(env) => (Some(env.error.code), env.error.message),
                None => (
                    None,
                    "agent-capture endpoint is not mounted or resource was not found".to_string(),
                ),
            };
            CaptureClientError::NotFound { code, message }
        }
        409 => {
            let Some(env) = envelope else {
                return CaptureClientError::Protocol(CaptureProtocolError::InvalidErrorEnvelope(
                    "409 conflict response missing valid error envelope".to_string(),
                ));
            };
            let raw_msg = env.error.message;
            let lower = raw_msg.to_ascii_lowercase();
            let code_lower = env.error.code.to_ascii_lowercase();
            if lower.contains("tombstone") || code_lower.contains("tombstone") {
                CaptureClientError::Conflict {
                    kind: ConflictKind::Tombstoned,
                    message: format!("capture is tombstoned ({raw_msg})"),
                }
            } else {
                match operation {
                    CaptureOperation::PutSession => CaptureClientError::Conflict {
                        kind: ConflictKind::SessionTimestampImmutable,
                        message: format!(
                            "session timestamps changed; PUT fingerprint is immutable ({raw_msg})"
                        ),
                    },
                    CaptureOperation::EventsBatch | CaptureOperation::Checkpoint => {
                        CaptureClientError::Conflict {
                            kind: ConflictKind::PayloadFingerprintMismatch,
                            message: format!(
                                "payload changed for the same uid/checkpoint_id; do not bump generation ({raw_msg})"
                            ),
                        }
                    }
                    _ => CaptureClientError::Conflict {
                        kind: ConflictKind::Other,
                        message: raw_msg,
                    },
                }
            }
        }
        400 | 413 => match envelope {
            Some(env) => CaptureClientError::BadRequestOrPayloadTooLarge {
                status,
                code: env.error.code,
                message: env.error.message,
            },
            None => CaptureClientError::Protocol(CaptureProtocolError::InvalidErrorEnvelope(
                format!("HTTP {status} response missing valid error envelope"),
            )),
        },
        other => {
            let message = match envelope {
                Some(env) => format!("{}: {}", env.error.code, env.error.message),
                None => {
                    let snippet = String::from_utf8_lossy(body);
                    let trimmed = snippet.trim();
                    if trimmed.is_empty() {
                        "empty response body".to_string()
                    } else {
                        redact(trimmed)
                    }
                }
            };
            CaptureClientError::UnexpectedStatus {
                status: other,
                message,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use chrono::{TimeZone, Utc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::internal::protocol::agent_capture::{
        MAX_BLOB_STAGING_BODY_BYTES, MAX_CONTROL_BODY_BYTES, MAX_EVENTS_BATCH_BODY_BYTES,
        auth::resolve_ingest_token,
    };

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: CaptureMethod,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    #[derive(Clone, Default)]
    struct FakeCaptureTransport {
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        responses: Arc<Mutex<VecDeque<Result<CaptureResponse, CaptureProtocolError>>>>,
    }

    impl FakeCaptureTransport {
        fn with_responses(
            responses: impl IntoIterator<Item = Result<CaptureResponse, CaptureProtocolError>>,
        ) -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                responses: Arc::new(Mutex::new(responses.into_iter().collect())),
            }
        }

        fn recorded(&self) -> Vec<RecordedRequest> {
            self.requests.lock().expect("lock requests").clone()
        }
    }

    #[async_trait]
    impl CaptureTransport for FakeCaptureTransport {
        async fn send(
            &self,
            method: CaptureMethod,
            path: &str,
            headers: &[(String, String)],
            body: Vec<u8>,
        ) -> Result<CaptureResponse, CaptureProtocolError> {
            self.requests
                .lock()
                .expect("lock requests")
                .push(RecordedRequest {
                    method,
                    path: path.to_string(),
                    headers: headers.to_vec(),
                    body,
                });
            self.responses
                .lock()
                .expect("lock responses")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(CaptureProtocolError::Transport(
                        "no fake response queued".to_string(),
                    ))
                })
        }
    }

    fn test_token() -> IngestToken {
        resolve_ingest_token(None, Some("cap_test_tok_fake_001"), None).expect("resolve test token")
    }

    #[test]
    fn rejects_userinfo_url() {
        for url in [
            "https://user:pass@mega.example.com",
            "https://user@mega.example.com",
            "http://user:pass@127.0.0.1:8080",
            "http://user@localhost:8080",
        ] {
            let err = validate_client_base_url(url).expect_err("userinfo must be rejected");
            assert!(
                matches!(err, CaptureProtocolError::InvalidBaseUrl(_)),
                "unexpected error for {url}: {err}"
            );
            assert!(
                ReqwestCaptureTransport::new(url).is_err(),
                "transport must reject userinfo URL: {url}"
            );
        }
    }

    #[test]
    fn rejects_query_and_fragment() {
        for url in [
            "https://mega.example.com?token=abc",
            "https://mega.example.com/api#frag",
            "http://127.0.0.1:8080/?x=1",
            "http://localhost:8080/#section",
        ] {
            let err = validate_client_base_url(url).expect_err("query/fragment must be rejected");
            assert!(
                matches!(err, CaptureProtocolError::InvalidBaseUrl(_)),
                "unexpected error for {url}: {err}"
            );
            assert!(
                ReqwestCaptureTransport::new(url).is_err(),
                "transport must reject query/fragment URL: {url}"
            );
        }
    }

    #[test]
    fn rejects_non_https_non_loopback() {
        for rejected in [
            "http://mega.example.com",
            "http://10.0.0.1:8080",
            "http://192.168.1.5:8080",
            "ftp://mega.example.com",
        ] {
            let err = validate_client_base_url(rejected)
                .expect_err("non-https non-loopback must be rejected");
            assert!(
                matches!(err, CaptureProtocolError::InvalidBaseUrl(_)),
                "unexpected error for {rejected}: {err}"
            );
            assert!(ReqwestCaptureTransport::new(rejected).is_err());
        }

        for accepted in [
            "https://mega.example.com",
            "https://mega.example.com/prefix",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(
                validate_client_base_url(accepted).is_ok(),
                "expected {accepted} to be accepted"
            );
            assert!(
                ReqwestCaptureTransport::new(accepted).is_ok(),
                "transport should accept {accepted}"
            );
        }
    }

    #[tokio::test]
    async fn disables_proxy_and_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://{addr}");

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let response = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write redirect response");
        });

        let transport = ReqwestCaptureTransport::new(&base_url).expect("build transport");
        assert!(transport.policy().no_proxy, "proxy must be disabled");
        assert!(
            !transport.policy().follow_redirects,
            "redirects must be disabled"
        );

        let resp = transport
            .send(
                CaptureMethod::Get,
                "/api/v1/agent-capture/discovery",
                &[("Authorization".to_string(), "Bearer tok".to_string())],
                Vec::new(),
            )
            .await
            .expect("transport should return raw 302 without following redirect");
        assert_eq!(resp.status, 302);
        server.await.expect("server join");
    }

    #[test]
    fn timeouts_connect_10s_request_60s() {
        let transport =
            ReqwestCaptureTransport::new("https://mega.example.com").expect("build transport");
        let policy = transport.policy();
        assert_eq!(policy.connect_timeout, Duration::from_secs(10));
        assert_eq!(policy.request_timeout, Duration::from_secs(60));
        assert_eq!(CAPTURE_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(CAPTURE_REQUEST_TIMEOUT, Duration::from_secs(60));
    }

    #[test]
    fn body_limit_is_per_operation() {
        let transport =
            ReqwestCaptureTransport::new("https://mega.example.com").expect("build transport");

        let expected_blob_limit = 16_777_216 + 65_536;
        let expected_events_limit = 500 * 1_048_576 + 65_536;

        assert_eq!(
            transport.max_body_bytes_for(CaptureOperation::BlobStaging),
            expected_blob_limit
        );
        assert_eq!(MAX_BLOB_STAGING_BODY_BYTES, expected_blob_limit);

        assert_eq!(
            transport.max_body_bytes_for(CaptureOperation::EventsBatch),
            expected_events_limit
        );
        assert_eq!(MAX_EVENTS_BATCH_BODY_BYTES, expected_events_limit);

        assert!(transport.max_body_bytes_for(CaptureOperation::Discovery) <= 65_536);
        assert!(transport.max_body_bytes_for(CaptureOperation::PutSession) <= 65_536);
        assert_eq!(MAX_CONTROL_BODY_BYTES, 65_536);

        // Must NOT cap events batches at 16 MiB (GC-CAP-06).
        let twenty_mib = 20 * 1_048_576;
        assert!(validate_request_body_size(CaptureOperation::EventsBatch, twenty_mib).is_ok());
        assert!(matches!(
            validate_request_body_size(CaptureOperation::BlobStaging, twenty_mib),
            Err(CaptureClientError::BodyTooLarge {
                operation: CaptureOperation::BlobStaging,
                ..
            })
        ));
        assert!(matches!(
            validate_request_body_size(CaptureOperation::PutSession, 65_537),
            Err(CaptureClientError::BodyTooLarge {
                operation: CaptureOperation::PutSession,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn sends_authorization_bearer() {
        let fake = FakeCaptureTransport::with_responses([
            Ok(CaptureResponse {
                status: 200,
                headers: vec![],
                body: br#"{"raw_accepted":true}"#.to_vec(),
            }),
            Ok(CaptureResponse {
                status: 200,
                headers: vec![],
                body: br#"{"capture_id":7}"#.to_vec(),
            }),
        ]);
        let client =
            AgentCaptureClient::new("https://mega.example.com", test_token(), fake.clone())
                .expect("build client");

        client.discovery().await.expect("discovery ok");
        client
            .put_session(
                "/org/repo",
                "claude__sess-1",
                &PutSessionRequest {
                    session_kind: SessionKind::ExternalCapture,
                    started_at: None,
                    ended_at: None,
                },
            )
            .await
            .expect("put_session ok");

        let recorded = fake.recorded();
        assert_eq!(recorded.len(), 2);
        for req in &recorded {
            let auth = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.as_str());
            assert_eq!(auth, Some("Bearer cap_test_tok_fake_001"));
        }
    }

    #[tokio::test]
    async fn no_idempotency_key_header() {
        let fake = FakeCaptureTransport::with_responses([
            Ok(CaptureResponse {
                status: 200,
                headers: vec![],
                body: br#"{"raw_accepted":true}"#.to_vec(),
            }),
            Ok(CaptureResponse {
                status: 200,
                headers: vec![],
                body: br#"{"capture_id":99}"#.to_vec(),
            }),
        ]);
        let client =
            AgentCaptureClient::new("https://mega.example.com", test_token(), fake.clone())
                .expect("build client");

        client.discovery().await.expect("discovery ok");
        client
            .put_session(
                "org/repo",
                "sess-no-idem",
                &PutSessionRequest {
                    session_kind: SessionKind::ExternalCapture,
                    started_at: None,
                    ended_at: None,
                },
            )
            .await
            .expect("put ok");

        for req in fake.recorded() {
            assert!(
                !req.headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("idempotency-key")),
                "must never send Idempotency-Key header (ADR-CAP-02)"
            );
        }
    }

    #[tokio::test]
    async fn discovery_requires_raw_accepted() {
        let fake_ok = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 200,
            headers: vec![],
            body: br#"{"raw_accepted":true}"#.to_vec(),
        })]);
        let client_ok = AgentCaptureClient::new("https://mega.example.com", test_token(), fake_ok)
            .expect("build client");
        let resp = client_ok.discovery().await.expect("raw_accepted=true ok");
        assert!(resp.raw_accepted);

        let fake_false = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 200,
            headers: vec![],
            body: br#"{"raw_accepted":false}"#.to_vec(),
        })]);
        let client_false =
            AgentCaptureClient::new("https://mega.example.com", test_token(), fake_false)
                .expect("build client");
        let err = client_false
            .discovery()
            .await
            .expect_err("raw_accepted=false must fail closed");
        assert_eq!(err, CaptureClientError::RawNotAccepted);
    }

    #[tokio::test]
    async fn discovery_401() {
        let fake = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 401,
            headers: vec![],
            body: br#"{"error":{"code":"unauthorized","message":"invalid Bearer cap_test_tok_fake_001"}}"#
                .to_vec(),
        })]);
        let client = AgentCaptureClient::new("https://mega.example.com", test_token(), fake)
            .expect("build client");

        let err = client.discovery().await.expect_err("401 must fail");
        match err {
            CaptureClientError::Unauthorized { code, message } => {
                assert_eq!(code.as_deref(), Some("unauthorized"));
                assert!(
                    !message.contains("cap_test_tok_fake_001"),
                    "secret leaked in 401 error message: {message}"
                );
            }
            other => panic!("expected Unauthorized, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn discovery_bare_404() {
        let fake = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 404,
            headers: vec![],
            body: b"404 page not found".to_vec(),
        })]);
        let client = AgentCaptureClient::new("https://mega.example.com", test_token(), fake)
            .expect("build client");

        let err = client.discovery().await.expect_err("bare 404 must fail");
        assert!(
            matches!(err, CaptureClientError::NotFound { code: None, .. }),
            "expected NotFound for unmounted bare 404, got {err:?}"
        );
    }

    #[tokio::test]
    async fn put_session_omits_completeness() {
        let fake = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 200,
            headers: vec![],
            body: br#"{"capture_id":123}"#.to_vec(),
        })]);
        let client =
            AgentCaptureClient::new("https://mega.example.com", test_token(), fake.clone())
                .expect("build client");

        let started = Utc.with_ymd_and_hms(2026, 9, 16, 10, 0, 0).unwrap();
        let ended = Utc.with_ymd_and_hms(2026, 9, 16, 10, 5, 0).unwrap();
        client
            .put_session(
                "/org/repo",
                "claude__sess-omit",
                &PutSessionRequest {
                    session_kind: SessionKind::ExternalCapture,
                    started_at: Some(started),
                    ended_at: Some(ended),
                },
            )
            .await
            .expect("put_session ok");

        let req = fake.recorded().pop().expect("recorded request");
        let json: serde_json::Value =
            serde_json::from_slice(&req.body).expect("valid JSON request body");
        let obj = json.as_object().expect("JSON object");
        assert!(
            !obj.contains_key("completeness"),
            "PUT session body must omit completeness: {json}"
        );
        assert_eq!(obj.len(), 3);
        assert_eq!(obj["session_kind"], "external_capture");
    }

    #[tokio::test]
    async fn put_session_returns_capture_id() {
        let fake = FakeCaptureTransport::with_responses([Ok(CaptureResponse {
            status: 200,
            headers: vec![],
            body: br#"{"capture_id":4242}"#.to_vec(),
        })]);
        let client = AgentCaptureClient::new(
            "https://mega.example.com/api/v1",
            test_token(),
            fake.clone(),
        )
        .expect("build client");

        let resp = client
            .put_session(
                "org/repo",
                "claude__sess-42",
                &PutSessionRequest {
                    session_kind: SessionKind::ExternalCapture,
                    started_at: None,
                    ended_at: None,
                },
            )
            .await
            .expect("put_session ok");

        assert_eq!(resp, PutSessionResponse { capture_id: 4242 });
        let req = fake.recorded().pop().expect("recorded request");
        assert_eq!(req.method, CaptureMethod::Put);
        assert_eq!(
            req.path,
            "/api/v1/agent-capture/repos/%2Forg%2Frepo/sessions/claude__sess-42"
        );
    }

    #[tokio::test]
    async fn put_409_is_conflict() {
        let fake = FakeCaptureTransport::with_responses([
            Ok(CaptureResponse {
                status: 409,
                headers: vec![],
                body: br#"{"error":{"code":"conflict","message":"receipt fingerprint mismatch"}}"#
                    .to_vec(),
            }),
            Ok(CaptureResponse {
                status: 409,
                headers: vec![],
                body: br#"{"error":{"code":"conflict","message":"capture is tombstoned"}}"#
                    .to_vec(),
            }),
        ]);
        let client = AgentCaptureClient::new("https://mega.example.com", test_token(), fake)
            .expect("build client");

        let req = PutSessionRequest {
            session_kind: SessionKind::ExternalCapture,
            started_at: None,
            ended_at: None,
        };

        let err_ts = client
            .put_session("/org/repo", "sess-conflict-1", &req)
            .await
            .expect_err("409 fingerprint mismatch must fail");
        match err_ts {
            CaptureClientError::Conflict { kind, message } => {
                assert_eq!(kind, ConflictKind::SessionTimestampImmutable);
                assert!(
                    message.contains("PUT fingerprint is immutable"),
                    "unexpected conflict message: {message}"
                );
            }
            other => panic!("expected Conflict(SessionTimestampImmutable), got {other:?}"),
        }

        let err_tomb = client
            .put_session("/org/repo", "sess-conflict-2", &req)
            .await
            .expect_err("409 tombstone must fail");
        match err_tomb {
            CaptureClientError::Conflict { kind, message } => {
                assert_eq!(kind, ConflictKind::Tombstoned);
                assert!(
                    message.contains("capture is tombstoned"),
                    "unexpected tombstone message: {message}"
                );
            }
            other => panic!("expected Conflict(Tombstoned), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn error_code_redacts_ingest_token_across_status_paths() {
        let token = "cap_test_tok_fake_001";
        let payload = format!(
            r#"{{"error":{{"code":"err_for_{token}_Bearer {token}","message":"bad request"}}}}"#
        )
        .into_bytes();

        let statuses = [401u16, 404, 400, 413, 500];
        let fake = FakeCaptureTransport::with_responses(statuses.into_iter().map(|status| {
            Ok(CaptureResponse {
                status,
                headers: vec![],
                body: payload.clone(),
            })
        }));
        let client = AgentCaptureClient::new("https://mega.example.com", test_token(), fake)
            .expect("build client");

        for expected_status in statuses {
            let err = client
                .discovery()
                .await
                .expect_err("non-200 status must fail");
            let rendered = err.to_string();
            assert!(
                !rendered.contains(token),
                "ingest token leaked in Display output for HTTP {expected_status}: {rendered}"
            );
            assert!(
                rendered.contains("[REDACTED]"),
                "expected redaction marker in Display output for HTTP {expected_status}: {rendered}"
            );

            match (&err, expected_status) {
                (CaptureClientError::Unauthorized { code, .. }, 401)
                | (CaptureClientError::NotFound { code, .. }, 404) => {
                    let code = code.as_deref().expect("error code must be present");
                    assert!(
                        !code.contains(token),
                        "ingest token leaked in stored code for HTTP {expected_status}: {code}"
                    );
                    assert!(
                        code.contains("[REDACTED]"),
                        "stored code must contain redaction marker for HTTP {expected_status}: {code}"
                    );
                }
                (
                    CaptureClientError::BadRequestOrPayloadTooLarge { status, code, .. },
                    400 | 413,
                ) => {
                    assert_eq!(*status, expected_status);
                    assert!(
                        !code.contains(token),
                        "ingest token leaked in stored code for HTTP {expected_status}: {code}"
                    );
                    assert!(
                        code.contains("[REDACTED]"),
                        "stored code must contain redaction marker for HTTP {expected_status}: {code}"
                    );
                }
                (CaptureClientError::UnexpectedStatus { status, message }, 500) => {
                    assert_eq!(*status, 500);
                    assert!(
                        !message.contains(token),
                        "ingest token leaked in UnexpectedStatus message: {message}"
                    );
                    assert!(
                        message.contains("[REDACTED]"),
                        "UnexpectedStatus message must contain redaction marker: {message}"
                    );
                }
                (other, _) => {
                    panic!("unexpected error variant for HTTP {expected_status}: {other:?}")
                }
            }
        }
    }

    #[tokio::test]
    async fn rejects_oversized_response_by_content_length_and_chunked_stream() {
        // Case 1: Early rejection when Content-Length exceeds MAX_RESPONSE_BYTES.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf).await;
            let declared_len = MAX_RESPONSE_BYTES + 1;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(headers.as_bytes()).await;
        });

        let transport =
            ReqwestCaptureTransport::new(&format!("http://{addr}")).expect("build transport");
        let err = transport
            .send(
                CaptureMethod::Get,
                "/api/v1/agent-capture/discovery",
                &[],
                Vec::new(),
            )
            .await
            .expect_err("oversized Content-Length response must fail closed");
        match err {
            CaptureProtocolError::Transport(msg) => {
                assert!(
                    msg.contains("exceeds maximum allowed"),
                    "unexpected error message: {msg}"
                );
            }
            other => panic!("expected Transport error, got {other:?}"),
        }
        server.await.expect("content-length server join");

        // Case 2: Incremental rejection for chunked response without Content-Length.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind chunked loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let chunk_size = 64 * 1024;
        let max_chunks_to_attempt = 128usize; // 8 MiB if never aborted
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf).await;
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(headers.as_bytes()).await.is_err() {
                return 0usize;
            }
            let chunk_header = format!("{chunk_size:x}\r\n");
            let chunk_payload = vec![b'a'; chunk_size];
            let mut chunks_written = 0usize;
            for _ in 0..max_chunks_to_attempt {
                if stream.write_all(chunk_header.as_bytes()).await.is_err()
                    || stream.write_all(&chunk_payload).await.is_err()
                    || stream.write_all(b"\r\n").await.is_err()
                {
                    break;
                }
                chunks_written += 1;
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
            chunks_written
        });

        let transport =
            ReqwestCaptureTransport::new(&format!("http://{addr}")).expect("build transport");
        let err = transport
            .send(
                CaptureMethod::Get,
                "/api/v1/agent-capture/discovery",
                &[],
                Vec::new(),
            )
            .await
            .expect_err("oversized chunked response must fail closed");
        match err {
            CaptureProtocolError::Transport(msg) => {
                assert!(
                    msg.contains("exceeds maximum allowed"),
                    "unexpected chunked error message: {msg}"
                );
            }
            other => panic!("expected Transport error for chunked overflow, got {other:?}"),
        }
        let chunks_written = server.await.expect("chunked server join");
        assert!(
            chunks_written < max_chunks_to_attempt,
            "client should abort connection before buffering entire 8 MiB stream (wrote {chunks_written} chunks)"
        );
    }

    #[test]
    fn oversized_request_aborts_serialization_at_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use serde::ser::{Serialize, SerializeSeq, Serializer};

        struct CountingOversizedSeq {
            total_items: usize,
            visited: Arc<AtomicUsize>,
        }

        impl Serialize for CountingOversizedSeq {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(self.total_items))?;
                let item = "x".repeat(64);
                for _ in 0..self.total_items {
                    self.visited.fetch_add(1, Ordering::Relaxed);
                    seq.serialize_element(&item)?;
                }
                seq.end()
            }
        }

        let visited = Arc::new(AtomicUsize::new(0));
        let payload = CountingOversizedSeq {
            total_items: 100_000,
            visited: Arc::clone(&visited),
        };
        let err = serialize_bounded_json(CaptureOperation::PutSession, &payload)
            .expect_err("oversized payload must fail with BodyTooLarge");
        match err {
            CaptureClientError::BodyTooLarge {
                operation,
                actual,
                limit,
            } => {
                assert_eq!(operation, CaptureOperation::PutSession);
                assert_eq!(limit, MAX_CONTROL_BODY_BYTES);
                assert!(
                    actual > limit,
                    "actual ({actual}) should exceed limit ({limit})"
                );
            }
            other => panic!("expected BodyTooLarge, got {other:?}"),
        }
        let serialized_items = visited.load(Ordering::Relaxed);
        assert!(
            serialized_items < 2_000,
            "serialization must abort at the byte cap instead of serializing all 100,000 items (visited {serialized_items})"
        );

        // Exact-limit boundary succeeds, limit + 1 fails.
        let small = serde_json::json!({"ok": true});
        let exact_bytes = serde_json::to_vec(&small).expect("serialize small");
        let ok = serialize_bounded_json_with_limit(
            CaptureOperation::PutSession,
            exact_bytes.len(),
            &small,
        )
        .expect("exact limit must succeed");
        assert_eq!(ok, exact_bytes);
        let too_big = serialize_bounded_json_with_limit(
            CaptureOperation::PutSession,
            exact_bytes.len() - 1,
            &small,
        )
        .expect_err("one byte over limit must fail");
        assert!(matches!(
            too_big,
            CaptureClientError::BodyTooLarge {
                operation: CaptureOperation::PutSession,
                ..
            }
        ));
    }
}
