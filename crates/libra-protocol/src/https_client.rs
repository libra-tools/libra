//! HTTPS smart protocol client that discovers refs, negotiates upload-pack/receive-pack, streams pack data, and supports basic authentication.

use std::{
    io::Error as IoError,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use futures_util::{StreamExt, TryStreamExt};
use git_internal::{errors::GitError, hash::HashKind};
use libra_core::{
    internal::{
        config::{
            LocalIdentityTarget, capture_cli_config_override_lease,
            read_cascaded_config_value_tolerant_outer_standalone, with_cli_config_override_lease,
        },
        worktree_scope::WorktreeScope,
    },
    utils::{
        backoff::{RetryOutcome, RetryPolicy, parse_retry_after, retry_idempotent},
        error::emit_warning,
        redact::redact_url_credentials,
        util::try_get_storage_path,
    },
};
use reqwest::{
    RequestBuilder, Response, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use url::Url;

use super::{
    DiscoveryResult, FetchStream, ProtocolClient, ProtocolVersion, current_active_network_filter,
    generate_upload_pack_content_with_capabilities_and_filter, parse_discovered_references,
    v2::{self, GIT_PROTOCOL_HEADER, GIT_PROTOCOL_VERSION_2},
};
use crate::git_protocol::ServiceType;

/// Process-global interactive BasicAuth prompter registered by the root CLI.
///
/// Standalone library callers without a registered prompter remain
/// non-interactive and receive the 401 response directly without reading stdin.
static BASIC_AUTH_PROMPTER: OnceLock<fn() -> BasicAuth> = OnceLock::new();

/// Register the interactive BasicAuth prompter used when an HTTP 401 occurs on
/// a TTY (invoked by root CLI startup; first registration wins).
#[doc(hidden)]
pub fn register_basic_auth_prompter(prompter: fn() -> BasicAuth) {
    let _ = BASIC_AUTH_PROMPTER.set(prompter);
}

fn prompt_basic_auth_with_lock() -> bool {
    let Some(prompter) = BASIC_AUTH_PROMPTER.get() else {
        return false;
    };
    emit_warning("authentication required, retrying...");
    AUTH.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .replace(prompter());
    true
}

/// Ordinary HTTPS transports do not carry a Mega2 traces locator.
pub(crate) fn ordinary_code_transport_allows(url: &str) -> Result<(), String> {
    super::mega2_traces::reject_traces_locator_on_code_transport(url)
}

/// A Git protocol client that communicates with a Git server over HTTPS.
/// Only support `SmartProtocol` now, see [http-protocol](https://www.git-scm.com/docs/http-protocol) for protocol details.
pub struct HttpsClient {
    pub(crate) url: Url,
    pub(crate) client: reqwest::Client,
    http_config: HttpTransportConfig,
}

/// Default connection timeout for initial TCP+TLS handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Configuration key selecting the wire protocol version (issues/15).
///
/// `2` (the default) negotiates protocol v2 and falls back to v0/v1 when the
/// server answers with a legacy advertisement; `0` or `1` forces the legacy
/// path for troubleshooting.
pub(crate) const PROTOCOL_VERSION_CONFIG_KEY: &str = "protocol.version";

/// Default idle (read) timeout — triggers when no bytes arrive for this duration.
/// This acts as an "idle timeout" rather than a total-request timeout: as long as
/// the server keeps sending data the timer resets, but if the connection stalls for
/// longer than this the request is aborted.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

impl ProtocolClient for HttpsClient {
    fn from_url(url: &Url) -> Self {
        // INVARIANT: the default timeout constants are valid reqwest durations;
        // if construction fails, the process lacks a usable TLS/backend setup.
        Self::from_url_with_timeouts(url, CONNECT_TIMEOUT, READ_TIMEOUT)
            .expect("reqwest client builder failed (likely missing TLS backend)")
    }
}

/// simply authentication: `username` and `password`
#[derive(Debug, Clone, PartialEq)]
pub struct BasicAuth {
    pub(crate) username: String,
    pub(crate) password: String,
}
static AUTH: Mutex<Option<BasicAuth>> = Mutex::new(None);
impl BasicAuth {
    /// set username & password manually
    pub async fn set_auth(auth: BasicAuth) {
        AUTH.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .replace(auth);
    }

    /// send request with basic auth, retry 3 times
    pub async fn send<Fut>(request_builder: impl Fn() -> Fut) -> Result<Response, reqwest::Error>
    where
        Fut: std::future::Future<Output = RequestBuilder>,
    {
        const MAX_TRY: usize = 3;
        let mut res;
        let mut try_cnt = 0;
        let mut prompted = false;
        loop {
            let request = request_builder().await; // RequestBuilder can't be cloned
            // Build before attaching auth so an explicit Authorization header
            // (for example a presigned bearer token) always wins.
            let (client, built) = request.build_split();
            let mut built = built?;
            if built.headers().get(AUTHORIZATION).is_none() {
                // Poison-tolerant: the guarded data is a plain Option swap, so a
                // panicked writer cannot leave it inconsistent - never crash the
                // network hot path over a poisoned mutex.
                let interactive = AUTH
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone();
                if let Some(auth) = interactive {
                    insert_basic_auth_header(&mut built, &auth.username, &auth.password);
                } else if let Some(scope) =
                    libra_core::internal::auth::HostScope::from_request_url(built.url())
                {
                    // Stored-token attach (lore.md 1.6): host-scoped and only
                    // when no Authorization header is already present.
                    match libra_core::internal::auth::lookup(&scope).await {
                        libra_core::internal::auth::Lookup::Valid { username, token } => {
                            insert_basic_auth_header(&mut built, &username, &token);
                        }
                        libra_core::internal::auth::Lookup::Expired { .. } => {
                            emit_warning(format!(
                                "stored token for {} is EXPIRED; run 'libra auth login --host {}'",
                                scope.display(),
                                scope.display()
                            ));
                        }
                        libra_core::internal::auth::Lookup::Undecryptable => {
                            emit_warning(format!(
                                "stored token for {} cannot be decrypted (key changed?); \
                                 run 'libra auth login --host {}'",
                                scope.display(),
                                scope.display()
                            ));
                        }
                        libra_core::internal::auth::Lookup::Miss => {}
                    }
                }
            }
            res = client.execute(built).await?;
            if res.status() == StatusCode::FORBIDDEN {
                // 403: no access, no need to retry. The caller receives the
                // response and decides how to handle it - some callers (e.g.
                // LFS Chunks API) expect 403 as a normal "not supported" signal,
                // so do not print an alarming message here.
                tracing::warn!("HTTP 403 Forbidden from server; caller will decide how to handle");
                break;
            } else if res.status() != StatusCode::UNAUTHORIZED {
                break;
            }
            // 401 (Unauthorized): username or password is incorrect
            if try_cnt >= MAX_TRY {
                eprintln!("fatal: failed to authenticate after {MAX_TRY} attempts");
                break;
            }
            // 401 auto-guidance (lore.md 2.7): a non-TTY caller (or a
            // standalone protocol caller with no interactive prompter
            // registered) must never read stdin/TTY - fail fast with the
            // auth-login hint instead.
            if !std::io::IsTerminal::is_terminal(&std::io::stdin())
                || BASIC_AUTH_PROMPTER.get().is_none()
            {
                let scope = libra_core::internal::auth::HostScope::from_request_url(res.url());
                let hint = scope
                    .map(|scope| scope.display())
                    .unwrap_or_else(|| "<host>".to_string());
                eprintln!(
                    "fatal: authentication required; run 'libra auth login --host {hint}' \
                     (or 'libra auth status --host {hint}' to inspect the stored token)"
                );
                break;
            }
            if try_cnt == 0
                && let Some(scope) =
                    libra_core::internal::auth::HostScope::from_request_url(res.url())
            {
                eprintln!(
                    "tip: 'libra auth login --host {}' stores a token so you are not \
                     prompted again",
                    scope.display()
                );
            }
            if !prompt_basic_auth_with_lock() {
                break;
            }
            prompted = true;
            try_cnt += 1;
        }
        // Persist-on-success offer (lore.md 2.7): after a PROMPTED attempt
        // genuinely succeeds (2xx - a 403 may be rate-limiting with WRONG
        // credentials, never an identity proof), offer ONCE per scope per
        // process to store the credential through the auth machinery.
        // Consent-based: default No; `auth.saveOnPrompt` = ask|always|never.
        if prompted && res.status().is_success() {
            maybe_offer_persist(res.url()).await;
        }
        Ok(res)
    }
}

fn insert_basic_auth_header(request: &mut reqwest::Request, username: &str, password: &str) {
    use base64::Engine;

    let value = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    );
    if let Ok(mut header) = reqwest::header::HeaderValue::from_str(&value) {
        header.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, header);
    }
}

#[cfg(test)]
pub(crate) struct BasicAuthTestGuard {
    previous: Option<BasicAuth>,
}

#[cfg(test)]
impl BasicAuthTestGuard {
    pub(crate) fn install(auth: BasicAuth) -> Self {
        let previous = AUTH
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .replace(auth);
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for BasicAuthTestGuard {
    fn drop(&mut self) {
        let mut slot = AUTH.lock().unwrap_or_else(|poison| poison.into_inner());
        *slot = self.previous.clone();
    }
}

/// The consent flow for storing an interactively-entered credential. Never
/// silent: `always` skips the question but still prints what it stored
/// (scope only — no secret ever reaches output or logs).
async fn maybe_offer_persist(url: &url::Url) {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return;
    }
    let Some(scope) = libra_core::internal::auth::HostScope::from_request_url(url) else {
        return; // non-https (non-loopback) would never attach anyway
    };
    // Once per scope per process.
    static OFFERED: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    {
        let mut offered = OFFERED.lock().unwrap_or_else(|poison| poison.into_inner());
        let set = offered.get_or_insert_with(Default::default);
        if !set.insert(scope.display()) {
            return;
        }
    }
    let policy = libra_core::internal::config::ConfigKv::get("auth.saveOnPrompt")
        .await
        .ok()
        .flatten()
        .map(|entry| entry.value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "ask".to_string());
    let store = match policy.as_str() {
        "never" => return,
        "always" => true,
        _ => {
            eprint!(
                "Store this credential for {} (encrypted at rest)? [y/N] ",
                scope.display()
            );
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_err() {
                return;
            }
            matches!(answer.trim(), "y" | "Y" | "yes")
        }
    };
    if !store {
        return;
    }
    let credentials = AUTH
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let Some(credentials) = credentials else {
        return;
    };
    // The same validation the auth-login path applies (token rules PLUS the
    // username rules: non-empty, no ':', no control characters).
    if credentials.password.is_empty()
        || credentials.password.len() > 8192
        || credentials.password.chars().any(|c| c.is_control())
        || credentials.username.is_empty()
        || credentials.username.contains(':')
        || credentials.username.chars().any(|c| c.is_control())
    {
        return;
    }
    match libra_core::internal::auth::store_token(
        &scope,
        &credentials.username,
        &credentials.password,
        None,
    )
    .await
    {
        Ok(()) => eprintln!("Stored token for {}", scope.display()),
        Err(error) => eprintln!("warning: could not store the credential: {error}"),
    }
}

// Client communicates with the remote git repository over SMART protocol.
// protocol details: https://www.git-scm.com/docs/http-protocol
// capability declarations: https://www.git-scm.com/docs/protocol-capabilities
impl HttpsClient {
    pub fn from_url_with_timeouts(
        url: &Url,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, String> {
        let url = normalize_url(url);
        let http_config = load_http_transport_config_best_effort();
        let client = build_client(connect_timeout, read_timeout, &url, &http_config)?;
        Ok(Self {
            url,
            client,
            http_config,
        })
    }

    pub fn with_timeouts(
        mut self,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Result<Self, String> {
        let client = build_client(connect_timeout, read_timeout, &self.url, &self.http_config)?;
        self.client = client;
        Ok(self)
    }

    /// GET $GIT_URL/info/refs?service=git-upload-pack HTTP/1.0<br>
    /// Discover the references of the remote repository before fetching the objects.
    /// the first ref named HEAD as default ref.
    /// ## Args
    /// - auth: (username, password)
    pub async fn discovery_reference(
        &self,
        service: ServiceType,
    ) -> Result<DiscoveryResult, GitError> {
        let version = preferred_protocol_version(service).await;
        let service_name = service.to_string();
        // INVARIANT: service_name is always a static "git-upload-pack" / "git-receive-pack"
        // value and self.url is validated by from_url.
        let url = self
            .url
            .join(&format!("info/refs?service={service_name}"))
            .expect("info/refs?service=... is a valid relative URL");

        // The info/refs discovery is a pure GET, so it is safe to retry with
        // bounded backoff when the server rate-limits (`429`) or is temporarily
        // unavailable (`503`), honouring `Retry-After`. Error messages are
        // credential-redacted so a `user:token@host` URL never reaches logs.
        let policy = RetryPolicy::default();
        let client = &self.client;
        let url_ref = &url;
        let res = retry_idempotent(&policy, move |_attempt| async move {
            let send_result = BasicAuth::send(|| async {
                let mut request = client.get(url_ref.clone());
                if version.is_v2() {
                    request = request.header(GIT_PROTOCOL_HEADER, GIT_PROTOCOL_VERSION_2);
                }
                request
            })
            .await;
            let res = match send_result {
                Ok(res) => res,
                Err(err) => {
                    let message = format!(
                        "Failed to send request: {}",
                        redact_url_credentials(&err.to_string())
                    );
                    // A connection-level failure never reached the server, so a
                    // retry cannot duplicate any effect.
                    if err.is_connect() {
                        return RetryOutcome::Retry {
                            retry_after: None,
                            last_err: GitError::NetworkError(message),
                        };
                    }
                    return RetryOutcome::Done(Err(GitError::NetworkError(message)));
                }
            };
            if matches!(res.status().as_u16(), 429 | 503) {
                let retry_after = res
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_retry_after);
                return RetryOutcome::Retry {
                    retry_after,
                    last_err: GitError::NetworkError(format!(
                        "server rate-limited or unavailable (HTTP {})",
                        res.status().as_u16()
                    )),
                };
            }
            RetryOutcome::Done(Ok(res))
        })
        .await?;
        // Do NOT log the `Response` via `Debug`: it embeds the request URL,
        // which can carry `user:token@host` credentials. Log status + a
        // credential-redacted URL instead.
        tracing::debug!(
            "discovery response: status={}, url={}",
            res.status(),
            redact_url_credentials(res.url().as_str())
        );

        if res.status() == 401 {
            return Err(GitError::UnAuthorized(
                "May need to provide username and password".to_string(),
            ));
        }
        // check status code MUST be 200 or 304
        if res.status() != 200 && res.status() != 304 {
            return Err(GitError::NetworkError(format!(
                "Error Response format, status code: {}",
                res.status()
            )));
        }

        // check Content-Type MUST be application/x-$servicename-advertisement
        let content_type = res
            .headers()
            .get("Content-Type")
            .ok_or_else(|| GitError::NetworkError("Missing Content-Type header".to_string()))?
            .to_str()
            .map_err(|e| GitError::NetworkError(format!("Invalid Content-Type header: {}", e)))?;
        let expected = format!("application/x-{service_name}-advertisement");
        let content_type = content_type
            .split(';')
            .next()
            .unwrap_or(content_type)
            .trim();
        if content_type != expected {
            return Err(GitError::NetworkError(format!(
                "Content-type must be `{expected}`, but got: {content_type}"
            )));
        }

        let response_content = res.bytes().await.map_err(|e| {
            GitError::NetworkError(format!(
                "Failed to read response body: {}",
                redact_url_credentials(&e.to_string())
            ))
        })?;
        // Log only the size, never the full body bytes (lore.md §0.2: do not
        // echo complete response bodies).
        tracing::debug!("discovery response body: {} bytes", response_content.len());

        if version.is_v2() && v2::is_v2_advertisement(&response_content) {
            return self.discover_v2(response_content).await;
        }
        // The server answered with a v0/v1 advertisement: keep the legacy parser
        // (and its self-reported version) untouched.
        parse_discovered_references(response_content, service)
    }

    /// Complete a protocol v2 discovery: parse the capability advertisement and
    /// ask the server for references with a `ls-refs` command.
    async fn discover_v2(&self, body: bytes::Bytes) -> Result<DiscoveryResult, GitError> {
        let advertisement = v2::parse_advertisement(body)?;
        tracing::debug!(
            "protocol v2 advertisement: {} capability lines, object-format={}",
            advertisement.capabilities.len(),
            libra_core::internal::object_format::as_str(advertisement.hash_kind)
        );
        let request =
            v2::ls_refs::build_request(&advertisement, &v2::ls_refs::LsRefsOptions::complete());
        let response = self.post_ls_refs(request).await?;
        let refs = v2::ls_refs::parse_response(response, advertisement.hash_kind)?;
        v2::ls_refs::validate_ref_names(&refs)?;
        // v0 advertises `symref=HEAD:<target>` alongside the refs; deriving the
        // same capability keeps default-branch resolution and `--symref` output
        // identical across protocol versions.
        let mut capabilities = advertisement.capabilities.clone();
        capabilities.extend(refs.derived_capabilities());
        Ok(DiscoveryResult {
            refs: refs.refs,
            capabilities,
            // A v2 advertisement carries no shallow boundary list; boundaries
            // arrive in each fetch response's `shallow-info` section instead.
            shallow_boundaries: Vec::new(),
            hash_kind: advertisement.hash_kind,
            version: ProtocolVersion::V2,
        })
    }

    /// POST a protocol v2 `ls-refs` request and return the raw response body.
    async fn post_ls_refs(&self, body: bytes::Bytes) -> Result<bytes::Bytes, GitError> {
        // INVARIANT: "git-upload-pack" is a valid relative URL onto self.url.
        let url = self
            .url
            .join("git-upload-pack")
            .expect("'git-upload-pack' is a valid relative URL");
        let res = BasicAuth::send(|| {
            let url = url.clone();
            let body = body.clone();
            async move {
                self.client
                    .post(url)
                    .header(GIT_PROTOCOL_HEADER, GIT_PROTOCOL_VERSION_2)
                    .header(CONTENT_TYPE, "application/x-git-upload-pack-request")
                    .header(
                        reqwest::header::ACCEPT,
                        "application/x-git-upload-pack-result",
                    )
                    .body(body)
            }
        })
        .await
        .map_err(|error| {
            GitError::NetworkError(format!(
                "Failed to send ls-refs request: {}",
                redact_url_credentials(&error.to_string())
            ))
        })?;
        if res.status() != 200 && res.status() != 304 {
            return Err(GitError::NetworkError(format!(
                "ls-refs request failed with status code: {}",
                res.status()
            )));
        }
        let body = res.bytes().await.map_err(|error| {
            GitError::NetworkError(format!(
                "Failed to read ls-refs response body: {}",
                redact_url_credentials(&error.to_string())
            ))
        })?;
        tracing::debug!("ls-refs response body: {} bytes", body.len());
        Ok(body)
    }

    /// POST a protocol v2 `command=bundle-uri` request and return parsed
    /// `(key, value)` pairs (`CFP-01` / `DEFER-CLN-06`), strictly capped at 1 MiB.
    #[doc(hidden)]
    pub async fn fetch_bundle_uri_list(&self) -> Result<Vec<(String, String)>, GitError> {
        const MAX_BUNDLE_URI_BYTES: usize = 1 << 20;
        let url = self
            .url
            .join("git-upload-pack")
            .map_err(|error| GitError::NetworkError(error.to_string()))?;
        let req_body = v2::bundle_uri::build_request();
        super::packet_trace::trace_pkt_line_bytes('>', &req_body);
        let mut res = BasicAuth::send(|| {
            let url = url.clone();
            let body = req_body.clone();
            async move {
                self.client
                    .post(url)
                    .header(GIT_PROTOCOL_HEADER, GIT_PROTOCOL_VERSION_2)
                    .header(CONTENT_TYPE, "application/x-git-upload-pack-request")
                    .header(
                        reqwest::header::ACCEPT,
                        "application/x-git-upload-pack-result",
                    )
                    .body(body)
            }
        })
        .await
        .map_err(|error| {
            GitError::NetworkError(format!(
                "Failed to send bundle-uri request: {}",
                redact_url_credentials(&error.to_string())
            ))
        })?;
        if res.status() != 200 && res.status() != 304 {
            return Err(GitError::NetworkError(format!(
                "bundle-uri request failed with status code: {}",
                res.status()
            )));
        }
        if let Some(len) = res.content_length()
            && len > MAX_BUNDLE_URI_BYTES as u64
        {
            return Err(GitError::NetworkError(
                "protocol v2 bundle-uri response exceeds 1 MiB limit".to_string(),
            ));
        }
        let mut collected = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|error| {
            GitError::NetworkError(format!(
                "Failed to read bundle-uri response body: {}",
                redact_url_credentials(&error.to_string())
            ))
        })? {
            if collected.len().saturating_add(chunk.len()) > MAX_BUNDLE_URI_BYTES {
                return Err(GitError::NetworkError(
                    "protocol v2 bundle-uri response exceeds 1 MiB limit".to_string(),
                ));
            }
            collected.extend_from_slice(&chunk);
        }
        let raw = bytes::Bytes::from(collected);
        super::packet_trace::trace_pkt_line_bytes('<', &raw);
        v2::bundle_uri::parse_response(raw)
    }

    /// POST $GIT_URL/git-upload-pack HTTP/1.0<br>
    /// Fetch the objects from the remote repository, which is specified by `have` and `want`.<br>
    /// `have` is the list of objects' hashes that the client already has, and `want` is the list of objects that the client wants.
    /// Obtain the `want` references from the `discovery_reference` method.<br>
    /// If the returned stream is empty, it may be due to incorrect refs or an incorrect format.
    /// `depth` is optional, if `Some(n)`, create a shallow clone with history truncated to n commits.
    pub async fn fetch_objects(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
    ) -> Result<FetchStream, IoError> {
        let discovery = self
            .discovery_reference(ServiceType::UploadPack)
            .await
            .map_err(|error| {
                IoError::other(format!(
                    "failed to discover HTTPS upload-pack capabilities: {error}"
                ))
            })?;
        self.fetch_objects_with_capabilities(
            have,
            want,
            shallow,
            depth,
            &discovery.capabilities,
            discovery.version,
            discovery.hash_kind,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fetch_objects_with_capabilities(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        advertised_capabilities: &[String],
        version: ProtocolVersion,
        hash_kind: HashKind,
    ) -> Result<FetchStream, IoError> {
        let active_filter = current_active_network_filter();
        self.fetch_objects_with_capabilities_and_filter(
            have,
            want,
            shallow,
            depth,
            advertised_capabilities,
            version,
            hash_kind,
            active_filter.as_deref(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub async fn fetch_objects_with_capabilities_and_filter(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        advertised_capabilities: &[String],
        version: ProtocolVersion,
        hash_kind: HashKind,
        filter: Option<&str>,
    ) -> Result<FetchStream, IoError> {
        if version.is_v2() {
            // v2 replaced the want/have request line grammar with a `fetch`
            // command whose sections are delimited explicitly; the advertised
            // capability list is the same input the v0 builder consumes.
            let advertisement = v2::Advertisement {
                capabilities: advertised_capabilities.to_vec(),
                hash_kind,
            };
            let request = v2::fetch::FetchRequest {
                wants: want.to_vec(),
                haves: have.to_vec(),
                shallow: shallow.to_vec(),
                depth,
                filter: filter.map(str::to_string),
            };
            let body = v2::fetch::build_request(&advertisement, &request)?;
            return self.post_upload_pack_v2(body).await;
        }
        // POST $GIT_URL/git-upload-pack HTTP/1.0
        let body = generate_upload_pack_content_with_capabilities_and_filter(
            have,
            want,
            shallow,
            depth,
            advertised_capabilities,
            filter,
        )?;
        self.post_upload_pack(body).await
    }

    /// POST a protocol v2 `fetch` request and adapt the sectioned response into
    /// the v0-shaped frame sequence the fetch pipeline consumes.
    pub(crate) async fn post_upload_pack_v2(
        &self,
        body: bytes::Bytes,
    ) -> Result<FetchStream, IoError> {
        let stream = self
            .post_upload_pack_inner(body, ProtocolVersion::V2)
            .await?;
        Ok(v2::fetch::adapt_response_stream(stream))
    }

    /// POST a caller-built upload-pack request and stream the raw response.
    #[doc(hidden)]
    pub async fn post_upload_pack(&self, body: bytes::Bytes) -> Result<FetchStream, IoError> {
        self.post_upload_pack_inner(body, ProtocolVersion::V0).await
    }

    async fn post_upload_pack_inner(
        &self,
        body: bytes::Bytes,
        version: ProtocolVersion,
    ) -> Result<FetchStream, IoError> {
        // INVARIANT: "git-upload-pack" is a valid relative URL onto self.url.
        let url = self
            .url
            .join("git-upload-pack")
            .expect("'git-upload-pack' is a valid relative URL");
        tracing::debug!("fetch_objects with body: {:?}", body);
        super::packet_trace::trace_pkt_line_bytes('>', &body);

        let res = BasicAuth::send(|| {
            let url = url.clone();
            let body = body.clone();
            async move {
                let mut request = self
                    .client
                    .post(url)
                    .header("Content-Type", "application/x-git-upload-pack-request");
                if version.is_v2() {
                    // v2 POST bodies are only understood when the request also
                    // announces the version; the header is not implied by the body.
                    request = request.header(GIT_PROTOCOL_HEADER, GIT_PROTOCOL_VERSION_2);
                }
                request.body(body)
            }
        })
        .await
        .map_err(|e| {
            IoError::other(format!(
                "Failed to send request: {}",
                redact_url_credentials(&e.to_string())
            ))
        })?;
        // Never log the `Response` via `Debug` (embeds a possibly credentialed
        // URL); log status + a redacted URL instead.
        tracing::debug!(
            "upload-pack response: status={}, url={}",
            res.status(),
            redact_url_credentials(res.url().as_str())
        );

        if res.status() != 200 && res.status() != 304 {
            tracing::error!(
                "upload-pack request failed: status={}, url={}",
                res.status(),
                redact_url_credentials(res.url().as_str())
            );
            return Err(IoError::other(format!(
                "Error Response format, status code: {}",
                res.status()
            )));
        }
        let result = res
            .bytes_stream()
            .map_err(|e| std::io::Error::other(redact_url_credentials(&e.to_string())))
            .boxed();

        Ok(result)
    }

    pub async fn send_pack(&self, data: bytes::Bytes) -> Result<Response, reqwest::Error> {
        // INVARIANT: "git-receive-pack" is a valid relative URL onto self.url.
        let receive_pack_url = self
            .url
            .join("git-receive-pack")
            .expect("'git-receive-pack' is a valid relative URL");
        BasicAuth::send(|| async {
            self.client
                .post(receive_pack_url.clone())
                .header(CONTENT_TYPE, "application/x-git-receive-pack-request")
                .header(
                    reqwest::header::ACCEPT,
                    "application/x-git-receive-pack-result",
                )
                .header(reqwest::header::USER_AGENT, "git/2.43.0 libra")
                .header(reqwest::header::CONTENT_LENGTH, data.len())
                .body(data.clone())
        })
        .await
    }
}

/// Resolve the wire protocol version to negotiate for `service`.
///
/// receive-pack keeps using v0/v1 unconditionally: protocol v2 defines no push
/// commands, so announcing it there would change nothing a server can honour.
/// upload-pack consults the [`PROTOCOL_VERSION_CONFIG_KEY`] switch, defaulting to
/// v2 with automatic fallback when the server answers with a legacy
/// advertisement.
async fn preferred_protocol_version(service: ServiceType) -> ProtocolVersion {
    if service != ServiceType::UploadPack {
        return ProtocolVersion::V0;
    }
    let configured =
        match libra_core::internal::config::ConfigKv::get_best_effort(PROTOCOL_VERSION_CONFIG_KEY)
            .await
        {
            Ok(entry) => entry.map(|entry| entry.value.trim().to_string()),
            Err(error) => {
                // A config read failure must not silently disable v2: log and keep
                // the documented default so the fetch still works.
                tracing::debug!("could not read {PROTOCOL_VERSION_CONFIG_KEY}: {error}");
                None
            }
        };
    match configured.as_deref() {
        Some(other) if protocol_version_for_value(other).is_none() => {
            emit_warning(format!(
                "unrecognized {PROTOCOL_VERSION_CONFIG_KEY} value '{other}' (expected 0, 1 or 2); using protocol v2"
            ));
            ProtocolVersion::V2
        }
        value => protocol_version_for_value(value.unwrap_or("2")).unwrap_or(ProtocolVersion::V2),
    }
}

/// Map a `protocol.version` value to the wire version it selects.
///
/// `None` means the value is not a recognized version selector.
fn protocol_version_for_value(value: &str) -> Option<ProtocolVersion> {
    match value.trim() {
        "0" | "1" => Some(ProtocolVersion::V0),
        "2" => Some(ProtocolVersion::V2),
        _ => None,
    }
}

fn normalize_url(url: &Url) -> Url {
    if url.path().ends_with('/') {
        url.clone()
    } else {
        let mut url = url.clone();
        url.set_path(&format!("{}/", url.path()));
        url
    }
}

/// Redirect policy that refuses an https→http downgrade: reqwest strips
/// Authorization only when the HOST or PORT changes — a same-host cleartext
/// downgrade would re-send credentials over http (lore.md 1.6 review
/// finding). Same-scheme redirects keep reqwest's default 10-hop limit.
pub(crate) use libra_core::utils::http_policy::no_downgrade_redirect_policy;

/// Loopback must bypass the OS/system HTTP proxy.
///
/// `Cargo.toml` sets `reqwest` `default-features = false`, but feature
/// unification with other crates re-enables `system-proxy`. Without this
/// guard, macOS system proxies (e.g. Clash/mihomo on `127.0.0.1:7897`)
/// intercept mock-server tests and return `502 Bad Gateway`.
/// Compare two HTTP(S) origins using scheme, normalized host, and effective port.
pub(crate) fn same_origin(left: &Url, right: &Url) -> bool {
    let (Some(left_host), Some(right_host)) = (left.host(), right.host()) else {
        return false;
    };
    left.scheme().eq_ignore_ascii_case(right.scheme())
        && left_host == right_host
        && left.port_or_known_default() == right.port_or_known_default()
}

pub(crate) fn url_is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

const HTTP_PROXY_CONFIG_KEY: &str = "http.proxy";
const HTTP_SSL_VERIFY_CONFIG_KEY: &str = "http.sslVerify";
const HTTP_SSL_CA_INFO_CONFIG_KEY: &str = "http.sslCAInfo";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct HttpTransportConfig {
    proxy: Option<String>,
    ssl_verify: Option<String>,
    ssl_ca_info: Option<String>,
}

impl HttpTransportConfig {
    fn from_raw(
        proxy: Option<String>,
        ssl_verify: Option<String>,
        ssl_ca_info: Option<String>,
    ) -> Self {
        Self {
            proxy: proxy.map(|value| value.trim().to_string()),
            ssl_verify: ssl_verify.map(|value| value.trim().to_string()),
            ssl_ca_info: ssl_ca_info
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
        }
    }
}

fn load_http_transport_config_values() -> Result<[Option<String>; 3], String> {
    let override_lease = capture_cli_config_override_lease();
    let request_scope = WorktreeScope::request_scope();
    let worker = std::thread::Builder::new()
        .name("libra-http-config".to_string())
        .spawn(move || -> Result<[Option<String>; 3], String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("failed to initialize config reader: {error}"))?;
            runtime.block_on(async move {
                let read = async move {
                    let local_target = if try_get_storage_path(None).is_ok() {
                        LocalIdentityTarget::CurrentRepo
                    } else {
                        LocalIdentityTarget::None
                    };
                    let proxy = match read_cascaded_config_value_tolerant_outer_standalone(
                        local_target,
                        HTTP_PROXY_CONFIG_KEY,
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::debug!(
                                key = HTTP_PROXY_CONFIG_KEY,
                                %error,
                                "could not read HTTP transport configuration key"
                            );
                            None
                        }
                    };
                    let ssl_verify = match read_cascaded_config_value_tolerant_outer_standalone(
                        local_target,
                        HTTP_SSL_VERIFY_CONFIG_KEY,
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::debug!(
                                key = HTTP_SSL_VERIFY_CONFIG_KEY,
                                %error,
                                "could not read HTTP transport configuration key"
                            );
                            None
                        }
                    };
                    let ssl_ca_info = match read_cascaded_config_value_tolerant_outer_standalone(
                        local_target,
                        HTTP_SSL_CA_INFO_CONFIG_KEY,
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::debug!(
                                key = HTTP_SSL_CA_INFO_CONFIG_KEY,
                                %error,
                                "could not read HTTP transport configuration key"
                            );
                            None
                        }
                    };
                    Ok([proxy, ssl_verify, ssl_ca_info])
                };
                with_cli_config_override_lease(override_lease, async move {
                    match request_scope {
                        Some(scope) => {
                            libra_core::internal::worktree_scope::with_request_scope(
                                Some(scope),
                                read,
                            )
                            .await
                        }
                        None => read.await,
                    }
                })
                .await
            })
        })
        .map_err(|error| format!("failed to start HTTP config reader: {error}"))?;
    worker
        .join()
        .map_err(|_| "HTTP config reader thread panicked".to_string())?
}

fn load_http_transport_config_best_effort() -> HttpTransportConfig {
    match load_http_transport_config_values() {
        Ok([proxy, ssl_verify, ssl_ca_info]) => {
            HttpTransportConfig::from_raw(proxy, ssl_verify, ssl_ca_info)
        }
        Err(error) => {
            tracing::debug!(
                error = %error,
                "could not read HTTP transport configuration; using defaults"
            );
            HttpTransportConfig::default()
        }
    }
}

fn normalize_http_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

fn expand_http_config_path(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let Some(home) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return if rest.is_empty() {
            home
        } else {
            home.join(rest)
        };
    }
    PathBuf::from(raw)
}

fn load_http_ca_certificates(path: &Path) -> Result<Vec<reqwest::Certificate>, String> {
    let pem = std::fs::read(path)
        .map_err(|error| format!("failed to read PEM certificate bundle: {error}"))?;
    let certificates = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|error| format!("invalid PEM certificate bundle: {error}"))?;
    if certificates.is_empty() {
        return Err("PEM certificate bundle contains no certificates".to_string());
    }
    Ok(certificates)
}

pub(crate) fn apply_http_config_to_builder(
    builder: reqwest::ClientBuilder,
    url: &Url,
) -> reqwest::ClientBuilder {
    let config = load_http_transport_config_best_effort();
    apply_http_transport_config_to_builder(builder, url, &config)
}

fn apply_http_transport_config_to_builder(
    mut builder: reqwest::ClientBuilder,
    url: &Url,
    config: &HttpTransportConfig,
) -> reqwest::ClientBuilder {
    if url_is_loopback(url) {
        builder = builder.no_proxy();
    } else if let Some(raw_proxy) = config.proxy.as_deref() {
        let trimmed = raw_proxy.trim();
        if trimmed.is_empty() {
            // Git treats an explicitly empty http.proxy as disabling proxies.
            builder = builder.no_proxy();
        } else {
            let proxy_url = normalize_http_proxy_url(trimmed);
            match reqwest::Proxy::all(&proxy_url) {
                Ok(proxy) => builder = builder.proxy(proxy),
                Err(error) => emit_warning(format!(
                    "ignoring invalid http.proxy configuration: {}",
                    redact_url_credentials(&error.to_string())
                )),
            }
        }
    }

    if let Some(raw_verify) = config.ssl_verify.as_deref() {
        match libra_core::internal::config::parse_git_config_bool(raw_verify) {
            Some(false) => builder = builder.tls_danger_accept_invalid_certs(true),
            Some(true) => {}
            None => emit_warning(format!(
                "invalid boolean value '{raw_verify}' for 'http.sslVerify'; keeping TLS certificate verification enabled"
            )),
        }
    }

    if let Some(raw_ca_path) = config.ssl_ca_info.as_deref() {
        let ca_path = expand_http_config_path(raw_ca_path);
        match load_http_ca_certificates(&ca_path) {
            Ok(certificates) => {
                for certificate in certificates {
                    builder = builder.add_root_certificate(certificate);
                }
            }
            Err(error) => emit_warning(format!(
                "ignoring http.sslCAInfo '{}': {error}",
                ca_path.display()
            )),
        }
    }

    builder
}

fn base_client_builder(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .http1_only()
        .redirect(no_downgrade_redirect_policy())
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
}

fn build_client(
    connect_timeout: Duration,
    read_timeout: Duration,
    url: &Url,
    http_config: &HttpTransportConfig,
) -> Result<reqwest::Client, String> {
    let configured = apply_http_transport_config_to_builder(
        base_client_builder(connect_timeout, read_timeout),
        url,
        http_config,
    );
    match configured.build() {
        Ok(client) => Ok(client),
        Err(error) if http_config != &HttpTransportConfig::default() => {
            // A syntactically valid but unusable CA/proxy setting (for example
            // a certificate rejected by the TLS root store) must not turn the
            // infallible legacy ProtocolClient constructor into a panic.
            emit_warning(format!(
                "failed to apply HTTP transport configuration ({}); retrying with system defaults",
                redact_url_credentials(&error.to_string())
            ));
            base_client_builder(connect_timeout, read_timeout)
                .build()
                .map_err(|fallback| {
                    format!(
                        "failed to build HTTPS client: {}",
                        redact_url_credentials(&fallback.to_string())
                    )
                })
        }
        Err(error) => Err(format!(
            "failed to build HTTPS client: {}",
            redact_url_credentials(&error.to_string())
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use axum::{
        Router,
        body::Bytes as BodyBytes,
        extract::State,
        http::{HeaderMap, HeaderValue, header},
        routing::{get, post},
    };
    use bytes::BytesMut;
    use git_internal::hash::HashKind;
    use libra_core::utils::test::{ChangeDirGuard, ConfigDbFixture};
    use url::Url;

    use super::*;
    use crate::git_protocol::{add_delim_pkt, add_flush_pkt, add_pkt_line_string};

    const TEST_CA_PEM_BUNDLE: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIIBtjCCAVugAwIBAgITBmyf1XSXNmY/Owua2eiedgPySjAKBggqhkjOPQQDAjA5\n",
        "MQswCQYDVQQGEwJVUzEPMA0GA1UEChMGQW1hem9uMRkwFwYDVQQDExBBbWF6b24g\n",
        "Um9vdCBDQSAzMB4XDTE1MDUyNjAwMDAwMFoXDTQwMDUyNjAwMDAwMFowOTELMAkG\n",
        "A1UEBhMCVVMxDzANBgNVBAoTBkFtYXpvbjEZMBcGA1UEAxMQQW1hem9uIFJvb3Qg\n",
        "Q0EgMzBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABCmXp8ZBf8ANm+gBG1bG8lKl\n",
        "ui2yEujSLtf6ycXYqm0fc4E7O5hrOXwzpcVOho6AF2hiRVd9RFgdszflZwjrZt6j\n",
        "QjBAMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgGGMB0GA1UdDgQWBBSr\n",
        "ttvXBp43rDCGB5Fwx5zEGbF4wDAKBggqhkjOPQQDAgNJADBGAiEA4IWSoxe3jfkr\n",
        "BqWTrBqYaGFy+uGh0PsceGCmQ5nFuMQCIQCcAu/xlJyzlvnrxir4tiz+OpAUFteM\n",
        "YyRIHN8wfdVoOw==\n",
        "-----END CERTIFICATE-----\n",
        "-----BEGIN CERTIFICATE-----\n",
        "MIIB8jCCAXigAwIBAgITBmyf18G7EEwpQ+Vxe3ssyBrBDjAKBggqhkjOPQQDAzA5\n",
        "MQswCQYDVQQGEwJVUzEPMA0GA1UEChMGQW1hem9uMRkwFwYDVQQDExBBbWF6b24g\n",
        "Um9vdCBDQSA0MB4XDTE1MDUyNjAwMDAwMFoXDTQwMDUyNjAwMDAwMFowOTELMAkG\n",
        "A1UEBhMCVVMxDzANBgNVBAoTBkFtYXpvbjEZMBcGA1UEAxMQQW1hem9uIFJvb3Qg\n",
        "Q0EgNDB2MBAGByqGSM49AgEGBSuBBAAiA2IABNKrijdPo1MN/sGKe0uoe0ZLY7Bi\n",
        "9i0b2whxIdIA6GO9mif78DluXeo9pcmBqqNbIJhFXRbb/egQbeOc4OO9X4Ri83Bk\n",
        "M6DLJC9wuoihKqB1+IGuYgbEgds5bimwHvouXKNCMEAwDwYDVR0TAQH/BAUwAwEB\n",
        "/zAOBgNVHQ8BAf8EBAMCAYYwHQYDVR0OBBYEFNPsxzplbszh2naaVvuc84ZtV+WB\n",
        "MAoGCCqGSM49BAMDA2gAMGUCMDqLIfG9fhGt0O9Yli/W651+kI0rz2ZVwyzjKKlw\n",
        "CkcO8DdZEv8tmZQoTipPNU0zWgIxAOp1AE47xDqUEpHJWEadIRNyp4iciuRMStuW\n",
        "1KyLa2tJElMzrdfkviT8tQp21KW8EA==\n",
        "-----END CERTIFICATE-----\n",
    );

    #[test]
    fn http_transport_config_applies_proxy_tls_verification_and_ca_bundle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ca_path = dir.path().join("corp-ca.pem");
        std::fs::write(&ca_path, TEST_CA_PEM_BUNDLE).expect("write CA bundle");

        let certificates = load_http_ca_certificates(&ca_path).expect("parse CA bundle");
        assert_eq!(certificates.len(), 2, "each PEM certificate must be loaded");

        let config = HttpTransportConfig {
            proxy: Some("http://127.0.0.1:3128".to_string()),
            ssl_verify: Some("false".to_string()),
            ssl_ca_info: Some(ca_path.to_string_lossy().into_owned()),
        };
        let url = Url::parse("https://example.com/org/repo.git").expect("valid URL");
        let builder =
            apply_http_transport_config_to_builder(reqwest::Client::builder(), &url, &config);
        let debug = format!("{builder:?}");
        let has_proxies = debug.contains("proxies");
        let has_danger_flag = debug.contains("tls_danger_accept_invalid_certs");
        assert!(has_proxies, "http.proxy must configure reqwest proxy state");
        assert!(
            has_danger_flag,
            "http.sslVerify=false must disable certificate verification"
        );
        builder
            .build()
            .expect("configured client builder must build");
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn http_transport_config_reads_scoped_git_settings() {
        let _config = ConfigDbFixture::new().expect("isolated config");
        let repo = tempfile::tempdir().expect("tempdir");
        libra_core::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let ca_path = repo.path().join("corp-ca.pem");
        std::fs::write(&ca_path, TEST_CA_PEM_BUNDLE).expect("write CA bundle");
        let ca_path = ca_path.to_string_lossy().into_owned();

        libra_core::internal::config::ConfigKv::set(
            "http.proxy",
            "http://proxy.corp.example:8080",
            false,
        )
        .await
        .expect("set http.proxy");
        libra_core::internal::config::ConfigKv::set("http.sslVerify", "false", false)
            .await
            .expect("set http.sslVerify");
        libra_core::internal::config::ConfigKv::set("http.sslCAInfo", &ca_path, false)
            .await
            .expect("set http.sslCAInfo");

        let loaded = load_http_transport_config_best_effort();
        assert_eq!(
            loaded.proxy.as_deref(),
            Some("http://proxy.corp.example:8080")
        );
        assert_eq!(loaded.ssl_verify.as_deref(), Some("false"));
        assert_eq!(loaded.ssl_ca_info.as_deref(), Some(ca_path.as_str()));
    }

    /// Records the `Git-Protocol` request header of every inbound request.
    #[derive(Clone, Default)]
    struct Recorded {
        headers: Arc<std::sync::Mutex<Vec<Option<String>>>>,
        bodies: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl Recorded {
        fn record(&self, headers: &HeaderMap, body: &[u8]) {
            let value = headers
                .get(GIT_PROTOCOL_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            self.headers
                .lock()
                .expect("header recorder lock")
                .push(value);
            self.bodies
                .lock()
                .expect("body recorder lock")
                .push(body.to_vec());
        }

        fn headers(&self) -> Vec<Option<String>> {
            self.headers.lock().expect("header recorder lock").clone()
        }

        fn bodies(&self) -> Vec<Vec<u8>> {
            self.bodies.lock().expect("body recorder lock").clone()
        }
    }

    #[derive(Clone)]
    struct MockState {
        recorded: Recorded,
        advertisement: Vec<u8>,
        ls_refs: Vec<u8>,
        fetch: Vec<u8>,
    }

    fn v2_advertisement() -> Vec<u8> {
        let mut body = BytesMut::new();
        add_pkt_line_string(&mut body, "# service=git-upload-pack\n".to_string());
        add_flush_pkt(&mut body);
        add_pkt_line_string(&mut body, "version 2\n".to_string());
        add_pkt_line_string(&mut body, "agent=git/2.43.0\n".to_string());
        add_pkt_line_string(&mut body, "ls-refs=unborn\n".to_string());
        add_pkt_line_string(&mut body, "fetch=shallow wait-for-done\n".to_string());
        add_pkt_line_string(&mut body, "object-format=sha1\n".to_string());
        add_flush_pkt(&mut body);
        body.to_vec()
    }

    fn v0_advertisement() -> Vec<u8> {
        let mut body = BytesMut::new();
        add_pkt_line_string(&mut body, "# service=git-upload-pack\n".to_string());
        add_flush_pkt(&mut body);
        add_pkt_line_string(
            &mut body,
            format!(
                "{} HEAD\0side-band-64k symref=HEAD:refs/heads/main agent=git/2.43.0\n",
                "a".repeat(40)
            ),
        );
        add_pkt_line_string(&mut body, format!("{} refs/heads/main\n", "a".repeat(40)));
        add_flush_pkt(&mut body);
        body.to_vec()
    }

    fn ls_refs_response() -> Vec<u8> {
        let mut body = BytesMut::new();
        add_pkt_line_string(
            &mut body,
            format!("{} HEAD symref-target:refs/heads/main\n", "a".repeat(40)),
        );
        add_pkt_line_string(&mut body, format!("{} refs/heads/main\n", "a".repeat(40)));
        add_pkt_line_string(
            &mut body,
            format!(
                "{} refs/tags/v1 peeled:{}\n",
                "b".repeat(40),
                "c".repeat(40)
            ),
        );
        add_flush_pkt(&mut body);
        body.to_vec()
    }

    fn v2_fetch_response() -> Vec<u8> {
        let mut body = BytesMut::new();
        add_pkt_line_string(&mut body, "acknowledgments\n".to_string());
        add_pkt_line_string(&mut body, "NAK\n".to_string());
        add_delim_pkt(&mut body);
        add_pkt_line_string(&mut body, "packfile\n".to_string());
        let pack = b"\x01PACKpayload";
        body.extend_from_slice(format!("{:04x}", pack.len() + 4).as_bytes());
        body.extend_from_slice(pack);
        add_flush_pkt(&mut body);
        body.to_vec()
    }

    async fn serve(state: MockState) -> (Url, Recorded) {
        let recorded = state.recorded.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock smart HTTP server");
        let addr = listener.local_addr().expect("mock server address");
        let app = Router::new()
            .route(
                "/repo/info/refs",
                get(
                    |State(state): State<MockState>, headers: HeaderMap| async move {
                        state.recorded.record(&headers, &[]);
                        (
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static(
                                    "application/x-git-upload-pack-advertisement",
                                ),
                            )],
                            state.advertisement,
                        )
                    },
                ),
            )
            .route(
                "/repo/git-upload-pack",
                post(
                    |State(state): State<MockState>,
                     headers: HeaderMap,
                     body: BodyBytes| async move {
                        state.recorded.record(&headers, &body);
                        let is_fetch = body
                            .windows(b"command=fetch".len())
                            .any(|window| window == b"command=fetch");
                        let response = if is_fetch {
                            state.fetch
                        } else {
                            state.ls_refs
                        };
                        (
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/x-git-upload-pack-result"),
                            )],
                            response,
                        )
                    },
                ),
            )
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve mock smart HTTP");
        });
        (
            Url::parse(&format!("http://{addr}/repo/")).expect("mock repository URL"),
            recorded,
        )
    }

    fn client(url: &Url) -> HttpsClient {
        HttpsClient::from_url_with_timeouts(url, Duration::from_secs(5), Duration::from_secs(5))
            .expect("https client")
    }

    fn mock_state(recorded: Recorded, advertisement: Vec<u8>) -> MockState {
        MockState {
            recorded,
            advertisement,
            ls_refs: ls_refs_response(),
            fetch: v2_fetch_response(),
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn v2_discovery_sends_git_protocol_header_and_runs_ls_refs() {
        let _config = ConfigDbFixture::new().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let _cwd = ChangeDirGuard::new(repo.path());
        let state = mock_state(Recorded::default(), v2_advertisement());
        let (url, recorded) = serve(state).await;
        let client = client(&url);

        let discovery = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("v2 discovery");

        assert_eq!(discovery.version, ProtocolVersion::V2);
        assert_eq!(discovery.hash_kind, HashKind::Sha1);
        // HEAD, refs/heads/main, the tag and its synthesized peeled entry.
        assert_eq!(discovery.refs.len(), 4);
        assert_eq!(discovery.refs[0].name(), "HEAD");
        assert_eq!(discovery.refs[1].name(), "refs/heads/main");
        assert_eq!(discovery.refs[2].name(), "refs/tags/v1");
        assert_eq!(discovery.refs[3].name(), "refs/tags/v1^{}");
        assert!(
            discovery
                .capabilities
                .iter()
                .any(|cap| cap == "symref=HEAD:refs/heads/main"),
            "derived symref capability: {:?}",
            discovery.capabilities
        );
        assert!(
            discovery
                .capabilities
                .iter()
                .any(|cap| cap == "fetch=shallow wait-for-done"),
            "advertised capabilities are preserved"
        );
        assert!(
            discovery
                .capabilities
                .iter()
                .any(|cap| cap == "ls-refs=unborn"),
            "advertised capabilities are preserved"
        );

        let headers = recorded.headers();
        assert_eq!(headers.len(), 2, "GET discovery plus POST ls-refs");
        assert_eq!(headers[0].as_deref(), Some(GIT_PROTOCOL_VERSION_2));
        assert_eq!(headers[1].as_deref(), Some(GIT_PROTOCOL_VERSION_2));
        let bodies = recorded.bodies();
        assert!(
            String::from_utf8_lossy(&bodies[1]).contains("command=ls-refs"),
            "POST body must be a ls-refs request"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn v0_advertisement_falls_back_to_the_legacy_parser() {
        let _config = ConfigDbFixture::new().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let _cwd = ChangeDirGuard::new(repo.path());
        let state = mock_state(Recorded::default(), v0_advertisement());
        let (url, recorded) = serve(state).await;
        let client = client(&url);

        let discovery = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("legacy advertisement");

        assert_eq!(discovery.version, ProtocolVersion::V0);
        assert!(discovery.refs.iter().any(|r| r.name() == "HEAD"));
        assert!(
            discovery
                .capabilities
                .iter()
                .any(|cap| cap == "symref=HEAD:refs/heads/main"),
            "v0 capabilities stay untouched: {:?}",
            discovery.capabilities
        );
        // The client still announces v2 on the GET: fallback is the server's choice.
        assert_eq!(recorded.headers().len(), 1);
        assert_eq!(
            recorded.headers()[0].as_deref(),
            Some(GIT_PROTOCOL_VERSION_2)
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn v2_fetch_posts_command_and_adapts_the_response_stream() {
        let _config = ConfigDbFixture::new().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let _cwd = ChangeDirGuard::new(repo.path());
        let state = mock_state(Recorded::default(), v2_advertisement());
        let (url, recorded) = serve(state).await;
        let client = client(&url);
        let discovery = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect("v2 discovery");

        let capabilities = discovery.capabilities.clone();
        let mut stream = client
            .fetch_objects_with_capabilities(
                &["b".repeat(40)],
                &["a".repeat(40)],
                &[],
                None,
                &capabilities,
                ProtocolVersion::V2,
                discovery.hash_kind,
            )
            .await
            .expect("v2 fetch");
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk.expect("streamed fetch frame"));
        }

        let headers = recorded.headers();
        assert_eq!(headers.len(), 3, "GET discovery, POST ls-refs, POST fetch");
        assert_eq!(
            headers[2].as_deref(),
            Some(GIT_PROTOCOL_VERSION_2),
            "the fetch POST must announce protocol v2"
        );
        let fetch_body = String::from_utf8_lossy(&recorded.bodies()[2]).to_string();
        assert!(fetch_body.contains("command=fetch"), "{fetch_body}");
        assert!(fetch_body.contains("done\n"), "{fetch_body}");
        assert!(!fetch_body.contains("thin-pack"), "{fetch_body}");

        // The adapted stream carries the packfile sideband frame and drops the
        // section headers the v0 consumer cannot parse.
        assert!(body.windows(5).any(|window| window == b"PACKp"), "{body:?}");
        assert!(!body.windows(8).any(|window| window == b"packfile"));
    }

    #[test]
    fn protocol_version_config_mapping() {
        assert_eq!(protocol_version_for_value("0"), Some(ProtocolVersion::V0));
        assert_eq!(protocol_version_for_value("1"), Some(ProtocolVersion::V0));
        assert_eq!(protocol_version_for_value("2"), Some(ProtocolVersion::V2));
        assert_eq!(protocol_version_for_value(" 2 "), Some(ProtocolVersion::V2));
        assert_eq!(protocol_version_for_value("v2"), None);
        assert_eq!(protocol_version_for_value(""), None);
    }

    #[tokio::test]
    async fn receive_pack_never_negotiates_v2() {
        // The version resolver is the only place that decides; receive-pack is
        // pinned to v0 because protocol v2 defines no receive-pack commands.
        assert_eq!(
            preferred_protocol_version(ServiceType::ReceivePack).await,
            ProtocolVersion::V0
        );
    }
    #[test]
    fn same_origin_matches_scheme_host_and_effective_port() {
        let base = Url::parse("http://127.0.0.1:80/repo").expect("base URL");
        assert!(same_origin(
            &base,
            &Url::parse("http://127.0.0.1/other").expect("same-origin URL")
        ));
        assert!(!same_origin(
            &base,
            &Url::parse("http://127.0.0.1:81/other").expect("different port URL")
        ));
        assert!(!same_origin(
            &base,
            &Url::parse("https://127.0.0.1/other").expect("different scheme URL")
        ));
        assert!(!same_origin(
            &base,
            &Url::parse("http://localhost/other").expect("different host URL")
        ));

        let v6 = Url::parse("http://[::1]:8080/a").expect("IPv6 URL");
        assert!(same_origin(
            &v6,
            &Url::parse("http://[0:0:0:0:0:0:0:1]:8080/b").expect("canonical IPv6 URL")
        ));
        assert!(!same_origin(
            &v6,
            &Url::parse("http://[::1]:8081/b").expect("different IPv6 port URL")
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(auth)]
    async fn basic_auth_send_preserves_explicit_authorization_header() {
        use std::sync::Mutex;

        use axum::{Router, http::StatusCode, routing::get};
        use base64::Engine as _;

        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_route = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind basic-auth mock");
        let addr = listener.local_addr().expect("basic-auth mock addr");
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let seen = Arc::clone(&seen_route);
                async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    seen.lock().expect("auth recorder lock").push(auth);
                    StatusCode::OK
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve basic-auth mock");
        });

        let _auth = BasicAuthTestGuard::install(BasicAuth {
            username: "git-user".to_string(),
            password: "git-secret".to_string(),
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");
        let url = format!("http://{addr}/");

        let explicit = BasicAuth::send(|| {
            let client = client.clone();
            let url = url.clone();
            async move {
                client
                    .get(url)
                    .header(AUTHORIZATION, "Bearer presigned-tok")
            }
        })
        .await
        .expect("explicit-auth request");
        assert!(explicit.status().is_success());

        let interactive = BasicAuth::send(|| {
            let client = client.clone();
            let url = url.clone();
            async move { client.get(url) }
        })
        .await
        .expect("interactive-auth request");
        assert!(interactive.status().is_success());

        let seen = seen.lock().expect("auth recorder lock");
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].as_deref(),
            Some("Bearer presigned-tok"),
            "an explicit Authorization header must never be overwritten"
        );
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("git-user:git-secret")
        );
        assert_eq!(
            seen[1].as_deref(),
            Some(expected.as_str()),
            "interactive BasicAuth still applies when no Authorization header is set"
        );
    }
}
