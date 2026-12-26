//! LFS protocol client that negotiates batch/lock/verify endpoints, uploads or downloads objects in chunks with hashing, and caches auth endpoints.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, anyhow};
use bytes::Bytes;
use futures_util::StreamExt;
use git_internal::internal::{object::types::ObjectType, pack::entry::Entry};
use libra_core::{
    internal::{config::ConfigKv, head::Head},
    utils::{lfs, redact::redact_url_credentials, util},
};
use reqwest::{Client, StatusCode};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::OnceCell,
};
use url::Url;

use crate::{
    ProtocolClient,
    https_client::BasicAuth,
    lfs_structs::{
        Action, BatchRequest, ChunkDownloadObject, FetchchunkResponse, Link, LockList,
        LockListQuery, LockRequest, Operation, Ref, RequestObject, ResponseObject, UnlockRequest,
        VerifiableLockList, VerifiableLockRequest,
    },
};

/// Failure surface for the LFS push pipeline.
///
/// `Display` formats the error as `LFS push failed[ for <path>][ (oid <oid>)]: <detail>`,
/// so callers that propagate via `?` or call `.to_string()` get a meaningful
/// one-line message instead of having to manually destructure the fields.
/// Callers that need structured access (e.g., `src/command/push.rs` maps to
/// a typed `PushError::LfsUploadFailed`) continue to read the public fields
/// directly.
#[derive(Debug, Clone, thiserror::Error)]
pub struct LfsPushError {
    pub path: Option<String>,
    pub oid: Option<String>,
    pub detail: String,
}

impl std::fmt::Display for LfsPushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LFS push failed")?;
        if let Some(path) = &self.path {
            write!(f, " for {path}")?;
        }
        if let Some(oid) = &self.oid {
            write!(f, " (oid {oid})")?;
        }
        write!(f, ": {}", redact_url_credentials(&self.detail))
    }
}

/// Sanitized transport failure for LFS lock endpoints.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct LfsRequestError {
    message: String,
}

impl LfsRequestError {
    fn from_reqwest(error: &reqwest::Error) -> Self {
        Self {
            message: redact_url_credentials(&error.to_string()),
        }
    }
}

#[derive(Debug)]
pub struct LFSClient {
    pub batch_url: Url,
    pub lfs_url: Url,
    pub client: Client,
}

#[derive(Debug, thiserror::Error)]
pub enum LockListError {
    #[error("request failed: {0}")]
    Request(String),
    #[error("remote returned status {status}: {message}")]
    Http { status: StatusCode, message: String },
    #[error("failed to decode response: {0}")]
    Decode(String),
}

static LFS_CLIENT: OnceCell<LFSClient> = OnceCell::const_new();

const LFS_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const LFS_READ_TIMEOUT: Duration = Duration::from_secs(300);
const BATCH_ERROR_BODY_LIMIT: usize = 512;

fn batch_http_error_message(operation: &str, status: StatusCode, body: &str) -> String {
    let status_detail = match status.canonical_reason() {
        Some(reason) if !reason.is_empty() => {
            format!("HTTP status {} {reason}", status.as_u16())
        }
        _ => format!("HTTP status {}", status.as_u16()),
    };
    let summary = match status {
        StatusCode::UNAUTHORIZED => "authentication required",
        StatusCode::FORBIDDEN => "permission denied (insufficient access)",
        _ => "request failed",
    };
    let redacted_body = redact_url_credentials(body);
    let body = redacted_body.trim();
    let suffix = if body.is_empty() {
        String::new()
    } else {
        let mut clipped: String = body.chars().take(BATCH_ERROR_BODY_LIMIT).collect();
        if body.chars().count() > BATCH_ERROR_BODY_LIMIT {
            clipped.push_str("...");
        }
        format!(": {clipped}")
    };
    format!("LFS {operation} batch {summary} ({status_detail}){suffix}")
}

fn destination_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn create_staging_temp_path(parent: &Path, prefix: &str) -> std::io::Result<tempfile::TempPath> {
    #[cfg(windows)]
    let parent = libra_core::utils::path_ntfs::to_extended_length_path_if_needed(parent);
    #[cfg(not(windows))]
    let parent = parent.to_path_buf();
    std::fs::create_dir_all(&parent)?;
    let named = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile_in(&parent)?;
    Ok(named.into_temp_path())
}

#[cfg(not(windows))]
fn persist_staged_file(staged: tempfile::TempPath, target: &Path) -> std::io::Result<()> {
    staged
        .persist(target)
        .map(|_| ())
        .map_err(|error| error.error)
}

#[cfg(windows)]
const ERROR_ACCESS_DENIED: i32 = 5;
#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;
#[cfg(windows)]
const ERROR_LOCK_VIOLATION: i32 = 33;
#[cfg(windows)]
const PERSIST_RETRY_DELAYS_MS: &[u64] = &[5, 10, 20, 40, 80, 100, 100, 100];

#[cfg(windows)]
fn persist_staged_file(mut staged: tempfile::TempPath, target: &Path) -> std::io::Result<()> {
    let target = libra_core::utils::path_ntfs::to_extended_length_path_if_needed(target);
    let target = target.as_path();
    let mut cleared_readonly = false;
    let mut attempt = 0usize;
    loop {
        match staged.persist(target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let io_error = error.error;
                staged = error.path;
                if !cleared_readonly && clear_readonly_target(target, &io_error) {
                    cleared_readonly = true;
                    continue;
                }
                if attempt < PERSIST_RETRY_DELAYS_MS.len()
                    && is_retryable_windows_persist(target, &io_error)
                {
                    std::thread::sleep(std::time::Duration::from_millis(
                        PERSIST_RETRY_DELAYS_MS[attempt],
                    ));
                    attempt += 1;
                    continue;
                }
                return Err(io_error);
            }
        }
    }
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_target(target: &Path, error: &std::io::Error) -> bool {
    if error.kind() != std::io::ErrorKind::PermissionDenied
        && error.raw_os_error() != Some(ERROR_ACCESS_DENIED)
    {
        return false;
    }
    let Ok(metadata) = std::fs::symlink_metadata(target) else {
        return false;
    };
    let mut permissions = metadata.permissions();
    if !permissions.readonly() {
        return false;
    }
    permissions.set_readonly(false);
    std::fs::set_permissions(target, permissions).is_ok()
}

#[cfg(windows)]
fn is_retryable_windows_persist(target: &Path, error: &std::io::Error) -> bool {
    if std::fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    matches!(
        error.raw_os_error(),
        Some(raw)
            if raw == ERROR_ACCESS_DENIED
                || raw == ERROR_SHARING_VIOLATION
                || raw == ERROR_LOCK_VIOLATION
    ) || error.kind() == std::io::ErrorKind::PermissionDenied
}

fn absolute_normalized_path(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    Some(util::normalize_abs_path(&absolute))
}

fn paths_refer_to_same_location(left: &Path, right: &Path) -> bool {
    let (Some(left), Some(right)) = (
        absolute_normalized_path(left),
        absolute_normalized_path(right),
    ) else {
        return false;
    };
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn link_has_header(link: &crate::lfs_structs::Link, name: &str) -> bool {
    link.header
        .keys()
        .any(|header_name| header_name.eq_ignore_ascii_case(name))
}

async fn file_matches_lfs_object(path: &Path, oid: &str, size: u64) -> bool {
    let Ok(metadata) = tokio::fs::symlink_metadata(path).await else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.len() != size {
        return false;
    }
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut checksum = Context::new(&SHA256);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => checksum.update(&buffer[..read]),
            Err(_) => return false,
        }
    }
    hex::encode(checksum.finish().as_ref()) == oid
}

async fn write_pointer_fallback_atomic(path: &Path, oid: &str, size: u64) -> anyhow::Result<()> {
    let parent = destination_parent(path);
    let staged = create_staging_temp_path(parent, ".libra-lfs-pointer-").with_context(|| {
        format!(
            "failed to create staging file for LFS pointer fallback at {}",
            path.display()
        )
    })?;
    let staged_path: &Path = staged.as_ref();
    {
        let mut file = tokio::fs::File::create(staged_path)
            .await
            .with_context(|| {
                format!(
                    "failed to create staged LFS pointer fallback at {}",
                    staged_path.display()
                )
            })?;
        file.write_all(lfs::format_pointer_string(oid, size).as_bytes())
            .await
            .context("failed to write LFS pointer fallback")?;
        file.flush()
            .await
            .context("failed to flush LFS pointer fallback")?;
    }
    persist_staged_file(staged, path).map_err(|error| {
        anyhow!(
            "failed to publish LFS pointer fallback to {}: {error}",
            path.display()
        )
    })?;
    Ok(())
}

async fn persist_verified_cache(
    source: &Path,
    requested_destination: &Path,
    oid: &str,
    size: u64,
) -> anyhow::Result<()> {
    if util::try_get_storage_path(None).is_err() {
        return Ok(());
    }
    persist_verified_cache_to_path(
        source,
        requested_destination,
        &lfs::lfs_object_path(oid),
        oid,
        size,
    )
    .await
}

async fn persist_verified_cache_to_path(
    source: &Path,
    destination: &Path,
    cache_path: &Path,
    oid: &str,
    size: u64,
) -> anyhow::Result<()> {
    if paths_refer_to_same_location(destination, cache_path) {
        return Ok(());
    }
    if let Ok(metadata) = tokio::fs::metadata(cache_path).await
        && metadata.is_file()
        && metadata.len() == size
    {
        return Ok(());
    }
    let cache_parent = cache_path.parent().ok_or_else(|| {
        anyhow!(
            "LFS cache object path '{}' has no parent directory",
            cache_path.display()
        )
    })?;
    let staged = create_staging_temp_path(cache_parent, ".libra-lfs-cache-")
        .with_context(|| format!("failed to create LFS cache staging file for oid {oid}"))?;
    let staged_path: &Path = staged.as_ref();
    let mut source_file = tokio::fs::File::open(source)
        .await
        .with_context(|| format!("failed to open verified LFS object at {}", source.display()))?;
    let mut cache_file = tokio::fs::File::create(staged_path)
        .await
        .with_context(|| format!("failed to create staged LFS cache object for oid {oid}"))?;
    let copied = tokio::io::copy(&mut source_file, &mut cache_file)
        .await
        .with_context(|| format!("failed to copy verified LFS object {oid} into cache staging"))?;
    if copied != size {
        return Err(anyhow!(
            "verified LFS object {oid} has {copied} bytes, expected {size}"
        ));
    }
    cache_file
        .flush()
        .await
        .context("failed to flush staged LFS cache object")?;
    cache_file
        .sync_all()
        .await
        .context("failed to sync staged LFS cache object")?;
    drop(cache_file);
    drop(source_file);
    publish_verified_cache_file(staged, cache_path, oid, size).await?;
    tracing::debug!(oid = %oid, path = %cache_path.display(), "persisted verified LFS object in cache");
    Ok(())
}

async fn publish_verified_cache_file(
    staged: tempfile::TempPath,
    cache_path: &Path,
    oid: &str,
    size: u64,
) -> anyhow::Result<()> {
    if let Err(error) = persist_staged_file(staged, cache_path) {
        if file_matches_lfs_object(cache_path, oid, size).await {
            tracing::debug!(
                oid = %oid,
                path = %cache_path.display(),
                "another worker published the verified LFS cache object"
            );
            return Ok(());
        }
        return Err(anyhow!(
            "failed to publish verified LFS object {oid} to {}: {error}",
            cache_path.display()
        ));
    }
    Ok(())
}

impl LFSClient {
    #[cfg(feature = "fastcdc")]
    async fn media_client(
        &self,
        local_fallback: bool,
    ) -> anyhow::Result<Option<libra_core::utils::media::transfer::MediaClient>> {
        if libra_core::utils::util::try_get_storage_path(None).is_ok()
            && let Some(value) = ConfigKv::get_best_effort("lfs.fastcdc").await?
        {
            match value.value.to_ascii_lowercase().as_str() {
                "false" | "no" | "off" | "0" => return Ok(None),
                "true" | "yes" | "on" | "1" => (),
                _ => return Err(anyhow!("lfs.fastcdc must be a boolean")),
            }
        }
        libra_core::utils::media::transfer::MediaClient::discover(
            self.client.clone(),
            &self.lfs_url,
            local_fallback,
        )
        .await
    }

    #[cfg(feature = "fastcdc")]
    async fn try_media_upload(
        &self,
        oid: &str,
        size: i64,
        file: &Path,
        remote_has_full_object: bool,
    ) -> Result<bool, LfsPushError> {
        let result = async {
            let Some(media) = self.media_client(true).await? else {
                return Ok(false);
            };
            let size = u64::try_from(size).context("negative LFS object size")?;
            if remote_has_full_object {
                // A prior finalize may have persisted the standard object but
                // failed before publishing the manifest. Repair it only when
                // a complete local source is available; ordinary basic LFS
                // skips never require opening a local object.
                let Ok(metadata) = tokio::fs::metadata(file).await else {
                    return Ok(false);
                };
                if !metadata.is_file() || metadata.len() != size {
                    return Ok(false);
                }
            }
            media.upload(oid, size, file).await
        }
        .await;
        result.map_err(|error| LfsPushError {
            path: Some(file.display().to_string()),
            oid: Some(oid.to_owned()),
            detail: format!("FastCDC upload failed: {error:#}"),
        })
    }

    /// Get LFSClient instance
    /// - DO NOT use `async_static!`: No IDE Code Completion & lagging
    pub async fn get() -> anyhow::Result<&'static LFSClient> {
        LFS_CLIENT
            .get_or_try_init(|| async { LFSClient::new().await })
            .await
    }
}

/// see [successful-responses](https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md#successful-responses)
#[derive(Serialize, Deserialize)]
pub struct LfsBatchResponse {
    pub transfer: Option<String>,
    pub objects: Vec<ResponseObject>,
    pub hash_algo: Option<String>,
}

impl ProtocolClient for LFSClient {
    /// Construct LFSClient from a given Repo URL.
    ///
    /// INVARIANT (trait contract): the `ProtocolClient::from_url` trait
    /// returns `Self`, not Result, so failures here must panic. Use
    /// `LFSClient::new()` (returns `anyhow::Result<Self>`) for the
    /// graceful path that also handles SCP-style SSH URLs and surfaces
    /// errors with context.
    fn from_url(repo_url: &Url) -> Self {
        // INVARIANT (trait contract): this constructor cannot return errors;
        // callers needing recovery use `from_remote_url` or `new` instead.
        Self::from_remote_url(repo_url.as_str()).expect(
            "LFSClient::from_url: failed to construct LFS client (use from_remote_url for errors)",
        )
    }
}

impl LFSClient {
    /// Construct LFSClient from current remote URL.
    pub async fn new() -> anyhow::Result<Self> {
        let current_branch_url = ConfigKv::get_current_remote_url().await.ok().flatten();
        let origin_url = if current_branch_url.is_none() {
            ConfigKv::get("remote.origin.url")
                .await
                .ok()
                .flatten()
                .map(|entry| entry.value)
        } else {
            None
        };
        let url = current_branch_url.or(origin_url).ok_or_else(|| {
            anyhow!(
                "no remote set for current branch and no `remote.origin.url` configured; use \
                 `libra branch --set-upstream-to <remote>/<branch>`"
            )
        })?;
        Self::from_remote_url(&url)
    }

    /// Build a client from an EXPLICIT remote URL (lore.md 2.8): the lock
    /// gate must work on branches with no upstream yet (falling back to
    /// `remote.origin.url`), where [`Self::new`]'s current-branch resolution
    /// would refuse.
    pub fn from_remote_url(url: &str) -> anyhow::Result<Self> {
        // Convert SCP-style SSH before parsing and append to the URL path,
        // never after the query string. Keep the query on both endpoints.
        let lfs_server = lfs::generate_lfs_server_url(url.to_string());
        let mut lfs_server = Url::parse(&lfs_server).with_context(|| {
            format!(
                "failed to derive LFS server URL from remote '{}'",
                libra_core::utils::redact::redact_url_credentials(url)
            )
        })?;
        lfs_server.set_path(&format!("{}/", lfs_server.path().trim_end_matches('/')));
        let mut batch_url = lfs_server.clone();
        batch_url.set_path(&format!("{}objects/batch", lfs_server.path()));
        // Share Git/Libra HTTP transport config (proxy, TLS verification and
        // custom CA bundle) and the loopback/system-proxy guard with HttpsClient.
        let builder = Client::builder()
            .redirect(super::https_client::no_downgrade_redirect_policy())
            .connect_timeout(LFS_CONNECT_TIMEOUT)
            .read_timeout(LFS_READ_TIMEOUT)
            .default_headers(lfs::LFS_HEADERS.clone());
        let builder = super::https_client::apply_http_config_to_builder(builder, &lfs_server);
        let client = builder.build()?;
        Ok(Self {
            batch_url,
            lfs_url: lfs_server,
            client,
        })
    }

    /// Only attach Git/LFS-server credentials when the action URL is
    /// same-origin and does not already carry its own Authorization header.
    fn use_basic_auth_for_link(&self, link: &Link) -> bool {
        if link
            .header
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
        {
            return false;
        }
        Url::parse(&link.href)
            .is_ok_and(|target| super::https_client::same_origin(&self.lfs_url, &target))
    }

    /// Send an object-action request. Third-party presigned URLs and links
    /// with an explicit Authorization header bypass BasicAuth entirely so
    /// Git credentials are neither attached nor allowed to overwrite them.
    async fn send_link_request<F, Fut>(
        &self,
        link: &Link,
        request_builder: F,
    ) -> Result<reqwest::Response, reqwest::Error>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = reqwest::RequestBuilder>,
    {
        if self.use_basic_auth_for_link(link) {
            BasicAuth::send(request_builder).await
        } else {
            request_builder().await.send().await
        }
    }

    /// push LFS objects to remote server
    pub async fn push_objects<'a, I>(&self, objs: I) -> Result<usize, LfsPushError>
    where
        I: IntoIterator<Item = &'a Entry>,
    {
        // filter pointer file within blobs
        let mut lfs_oids = Vec::new();
        for blob in objs.into_iter().filter(|e| e.obj_type == ObjectType::Blob) {
            let oid = lfs::parse_pointer_data(&blob.data);
            if let Some(oid) = oid {
                lfs_oids.push(oid);
            }
        }

        let mut lfs_objs = Vec::new();
        for (oid, _) in &lfs_oids {
            let path = lfs::lfs_object_path(oid);
            if !path.exists() {
                return Err(LfsPushError {
                    path: Some(path.display().to_string()),
                    oid: Some(oid.clone()),
                    detail: "local LFS object not found".to_string(),
                });
            }
            let size = path.metadata().map_err(|e| LfsPushError {
                path: Some(path.display().to_string()),
                oid: Some(oid.clone()),
                detail: format!("failed to read local LFS object metadata: {e}"),
            })?;
            let size = size.len() as i64;
            lfs_objs.push(RequestObject {
                oid: oid.to_owned(),
                size,
                ..Default::default()
            })
        }

        if lfs_objs.is_empty() {
            tracing::info!("No LFS objects to push.");
            return Ok(0);
        }

        {
            // verify locks
            let refspec = match Head::current().await {
                Head::Branch(name) => Some(format!("refs/heads/{name}")),
                Head::Detached(_) => None,
            }
            .ok_or_else(|| LfsPushError {
                path: None,
                oid: None,
                detail: "HEAD is detached; check out a branch before pushing LFS objects so the \
                     remote can verify locks against a refspec."
                    .to_string(),
            })?;
            let (code, locks) = self
                .verify_locks(VerifiableLockRequest {
                    refs: Ref { name: refspec },
                    ..Default::default()
                })
                .await
                .map_err(|e| LfsPushError {
                    path: None,
                    oid: None,
                    detail: format!(
                        "LFS verify locks request failed: {}",
                        redact_url_credentials(&e.to_string())
                    ),
                })?;

            if code == StatusCode::FORBIDDEN {
                return Err(LfsPushError {
                    path: None,
                    oid: None,
                    detail: "forbidden: you must have push access to verify locks".to_string(),
                });
            } else if code == StatusCode::NOT_FOUND {
                // By default, an LFS server that doesn't implement any locking endpoints should return 404.
                // This response will not halt any Git pushes.
            } else if !code.is_success() {
                return Err(LfsPushError {
                    path: None,
                    oid: None,
                    detail: format!("LFS verify locks failed with status {code}"),
                });
            } else {
                // success
                tracing::debug!("LFS verify locks response:\n {:?}", locks);
                let oids: HashSet<String> = lfs_oids.iter().map(|(oid, _)| oid.clone()).collect();
                let ours = locks
                    .ours
                    .iter()
                    .filter(|l| {
                        lfs::get_oid_by_path(&l.path).is_some_and(|oid| oids.contains(&oid))
                    })
                    .collect::<Vec<_>>();
                if !ours.is_empty() {
                    println!("The following files are locked by you, consider unlocking them:");
                    for lock in ours {
                        println!("  - {}", lock.path);
                    }
                }
                let theirs = locks
                    .theirs
                    .iter()
                    .filter(|l| {
                        lfs::get_oid_by_path(&l.path).is_some_and(|oid| oids.contains(&oid))
                    })
                    .collect::<Vec<_>>();
                if !theirs.is_empty() {
                    let locked_paths = theirs
                        .iter()
                        .map(|lock| lock.path.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(LfsPushError {
                        path: None,
                        oid: None,
                        detail: format!(
                            "the following files are locked by another user: {locked_paths}"
                        ),
                    });
                }
            }
        }

        let batch_request = BatchRequest {
            operation: Operation::Upload,
            transfers: vec![lfs::LFS_TRANSFER_API.to_string()],
            objects: lfs_objs,
            hash_algo: lfs::LFS_HASH_ALGO.to_string(),
        };

        let response = BasicAuth::send(|| async {
            self.client
                .post(self.batch_url.clone())
                .json(&batch_request)
                .headers(lfs::LFS_HEADERS.clone())
        })
        .await
        .map_err(|e| LfsPushError {
            path: None,
            oid: None,
            detail: format!(
                "failed to request LFS batch upload: {}",
                redact_url_credentials(&e.to_string())
            ),
        })?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|error| format!("failed to read response body: {error}"));
            return Err(LfsPushError {
                path: None,
                oid: None,
                detail: batch_http_error_message("upload", status, &body),
            });
        }
        let resp = response
            .json::<LfsBatchResponse>()
            .await
            .map_err(|e| LfsPushError {
                path: None,
                oid: None,
                detail: format!(
                    "failed to decode LFS batch upload response: {}",
                    redact_url_credentials(&e.to_string())
                ),
            })?;
        tracing::debug!(
            objects = resp.objects.len(),
            errors = resp
                .objects
                .iter()
                .filter(|object| object.error.is_some())
                .count(),
            "LFS push response"
        );

        // TODO: parallel upload
        let mut uploaded = 0;
        for obj in resp.objects {
            let file_path = lfs::lfs_object_path(&obj.oid);
            if self.upload_object(obj, &file_path).await? {
                uploaded += 1;
            }
        }
        println!("LFS objects push completed.");
        Ok(uploaded)
    }

    /// push LFS object to remote server, didn't need local lfs storage
    pub async fn push_object(&self, oid: &str, file: &Path) -> Result<bool, LfsPushError> {
        let batch_request = BatchRequest {
            operation: Operation::Upload,
            transfers: vec![lfs::LFS_TRANSFER_API.to_string()],
            objects: vec![RequestObject {
                oid: oid.to_owned(),
                size: file
                    .metadata()
                    .map_err(|e| LfsPushError {
                        path: Some(file.display().to_string()),
                        oid: Some(oid.to_string()),
                        detail: format!("failed to read local LFS object metadata: {e}"),
                    })?
                    .len() as i64,
                ..Default::default()
            }],
            hash_algo: lfs::LFS_HASH_ALGO.to_string(),
        };

        let response = BasicAuth::send(|| async {
            self.client
                .post(self.batch_url.clone())
                .json(&batch_request)
                .headers(lfs::LFS_HEADERS.clone())
        })
        .await
        .map_err(|e| LfsPushError {
            path: Some(file.display().to_string()),
            oid: Some(oid.to_string()),
            detail: format!(
                "failed to request LFS batch upload: {}",
                redact_url_credentials(&e.to_string())
            ),
        })?;

        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|error| format!("failed to read response body: {error}"));
            return Err(LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid.to_string()),
                detail: batch_http_error_message("upload", status, &body),
            });
        }
        let resp = response
            .json::<LfsBatchResponse>()
            .await
            .map_err(|e| LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid.to_string()),
                detail: format!(
                    "failed to decode LFS batch upload response: {}",
                    redact_url_credentials(&e.to_string())
                ),
            })?;
        tracing::debug!(
            objects = resp.objects.len(),
            errors = resp
                .objects
                .iter()
                .filter(|object| object.error.is_some())
                .count(),
            "LFS push response"
        );
        if resp.objects.len() != 1 {
            return Err(LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid.to_string()),
                detail: format!(
                    "LFS batch upload returned {} objects, expected exactly 1",
                    resp.objects.len()
                ),
            });
        }
        let obj = resp
            .objects
            .into_iter()
            .next()
            .ok_or_else(|| LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid.to_string()),
                detail: "LFS batch upload returned no objects, expected exactly 1".to_string(),
            })?;
        let uploaded = self.upload_object(obj, file).await?;
        println!("LFS objects push completed.");
        Ok(uploaded)
    }

    /// upload (PUT) one LFS file to remote server
    pub async fn upload_object(
        &self,
        object: ResponseObject,
        file: &Path,
    ) -> Result<bool, LfsPushError> {
        let oid = object.oid.clone();
        if let Some(err) = object.error {
            return Err(LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid),
                detail: format!(
                    "remote reported error {}: {}",
                    err.code,
                    redact_url_credentials(&err.message)
                ),
            });
        }

        if let Some(actions) = object.actions {
            let link = actions.get(&Action::Upload).ok_or_else(|| LfsPushError {
                path: Some(file.display().to_string()),
                oid: Some(oid),
                detail: "remote did not provide an upload action".to_string(),
            })?;

            println!("Uploading LFS file: {}", object.oid);
            #[cfg(feature = "fastcdc")]
            if self
                .try_media_upload(&object.oid, object.size, file, false)
                .await?
            {
                return Ok(true);
            }
            let content_len = tokio::fs::metadata(file)
                .await
                .map_err(|e| LfsPushError {
                    path: Some(file.display().to_string()),
                    oid: Some(object.oid.clone()),
                    detail: format!("failed to read local LFS object metadata: {e}"),
                })?
                .len();
            let has_content_length =
                link_has_header(link, reqwest::header::CONTENT_LENGTH.as_str());
            let content_length_header = if has_content_length {
                None
            } else {
                Some(
                    reqwest::header::HeaderValue::from_str(&content_len.to_string()).map_err(
                        |error| LfsPushError {
                            path: Some(file.display().to_string()),
                            oid: Some(object.oid.clone()),
                            detail: format!("failed to encode LFS upload Content-Length: {error}"),
                        },
                    )?,
                )
            };

            let build_request = || async {
                let link_href = link.href.clone();
                let link_header = link.header.clone();
                let content_length_header = content_length_header.clone();
                let upload_path = file.to_path_buf();
                let mut request = self.client.put(&link_href);
                for (k, v) in &link_header {
                    request = request.header(k, v);
                }
                if let Some(value) = content_length_header {
                    request = request.header(reqwest::header::CONTENT_LENGTH, value);
                }

                // Recreate the stream for every authentication retry so uploads restart at byte zero.
                let content_stream =
                    futures_util::stream::once(
                        async move { tokio::fs::File::open(upload_path).await },
                    )
                    .flat_map(move |open_result| match open_result {
                        Ok(content) => {
                            let progress_bar = util::default_progress_bar(content_len);
                            tokio_util::io::ReaderStream::new(content)
                                .map(move |chunk| {
                                    if let Ok(ref data) = chunk {
                                        progress_bar.inc(data.len() as u64);
                                    }
                                    chunk
                                })
                                .boxed()
                        }
                        Err(error) => futures_util::stream::once(async move {
                            Err::<Bytes, std::io::Error>(error)
                        })
                        .boxed(),
                    });
                request.body(reqwest::Body::wrap_stream(content_stream))
            };
            let resp = self
                .send_link_request(link, build_request)
                .await
                .map_err(|e| LfsPushError {
                    path: Some(file.display().to_string()),
                    oid: Some(object.oid.clone()),
                    detail: format!(
                        "failed to send LFS upload request: {}",
                        redact_url_credentials(&e.to_string())
                    ),
                })?;

            if !resp.status().is_success() {
                let status = resp.status();
                let message = resp
                    .text()
                    .await
                    .map(|text| redact_url_credentials(&text))
                    .unwrap_or_else(|e| {
                        format!("<unavailable: {}>", redact_url_credentials(&e.to_string()))
                    });
                return Err(LfsPushError {
                    path: Some(file.display().to_string()),
                    oid: Some(object.oid.clone()),
                    detail: format!(
                        "upload request failed with status {status}: {}",
                        redact_url_credentials(&message)
                    ),
                });
            }
            println!("Uploaded.");
            Ok(true)
        } else {
            #[cfg(feature = "fastcdc")]
            if self
                .try_media_upload(&object.oid, object.size, file, true)
                .await?
            {
                return Ok(true);
            }
            tracing::debug!("LFS file {} already exists on remote server", object.oid);
            Ok(false)
        }
    }

    /// Re-hash the already-downloaded prefix of a resumed download so the running
    /// SHA-256 context matches the bytes on disk before more chunks are appended.
    async fn update_file_checksum(
        file: &mut tokio::fs::File,
        checksum: &mut Context,
    ) -> std::io::Result<()> {
        file.seek(tokio::io::SeekFrom::Start(0)).await?;
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            checksum.update(&buf[..n]);
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    /// download (GET) one LFS file from remote server
    pub async fn download_object(
        &self,
        oid: &str,
        size: u64,
        path: impl AsRef<Path>,
        mut reporter: Option<(
            &mut (dyn FnMut(f64) -> anyhow::Result<()> + Send), // progress callback
            f64,                                                // step
        )>,
    ) -> anyhow::Result<()> {
        let batch_request = BatchRequest {
            operation: Operation::Download,
            transfers: vec![lfs::LFS_TRANSFER_API.to_string()],
            objects: vec![RequestObject {
                oid: oid.to_owned(),
                size: size as i64,
                ..Default::default()
            }],
            hash_algo: lfs::LFS_HASH_ALGO.to_string(),
        };

        let response = BasicAuth::send(|| async {
            self.client
                .post(self.batch_url.clone())
                .json(&batch_request)
                .headers(lfs::LFS_HEADERS.clone())
        })
        .await
        .map_err(|e| anyhow!("{}", redact_url_credentials(&e.to_string())))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("{}", redact_url_credentials(&e.to_string())))?;
        if !status.is_success() {
            return Err(anyhow!(batch_http_error_message("download", status, &text)));
        }
        let resp = serde_json::from_str::<LfsBatchResponse>(&text).with_context(|| {
            format!("failed to decode LFS batch download response for oid {oid}")
        })?;
        tracing::debug!(
            objects = resp.objects.len(),
            errors = resp
                .objects
                .iter()
                .filter(|object| object.error.is_some())
                .count(),
            "LFS download response"
        );
        let obj = resp.objects.first().ok_or_else(|| {
            anyhow!(
                "LFS batch download response contained no objects for oid {oid}; \
                 the remote returned an empty `objects` array"
            )
        })?;
        if let Some(err) = obj.error.as_ref() {
            // 404 means the object doesn't exist on the LFS server.
            // Gracefully fall back to writing a pointer file, matching git behavior.
            if err.code == 404 {
                let cache_target = util::try_get_storage_path(None)
                    .ok()
                    .map(|_| lfs::lfs_object_path(oid));
                let is_cache_target = cache_target.as_deref().is_some_and(|cache_path| {
                    paths_refer_to_same_location(path.as_ref(), cache_path)
                });
                if is_cache_target {
                    return Err(anyhow!(
                        "LFS object {oid} was not found on the server (HTTP 404); refusing to \
                         write a pointer fallback into the LFS object cache at {}",
                        path.as_ref().display()
                    ));
                }
                libra_core::utils::error::emit_warning(format!(
                    "LFS object {oid} not found on server, keeping pointer file. \
                     Run `libra restore` to retry once the object is available on the server."
                ));
                tracing::warn!("LFS object {oid} not found on server (404), keeping pointer file.");
                write_pointer_fallback_atomic(path.as_ref(), oid, size).await?;
                return Ok(());
            }
            return Err(anyhow!(
                "LFS download failed with batch error {}: {}",
                err.code,
                redact_url_credentials(&err.message)
            ));
        }

        let actions = obj
            .actions
            .as_ref()
            .ok_or_else(|| anyhow!("LFS batch download response missing actions for oid {oid}"))?;
        let link = actions.get(&Action::Download).ok_or_else(|| {
            anyhow!("LFS batch download response missing 'download' action for oid {oid}")
        })?;

        #[cfg(feature = "fastcdc")]
        if util::try_get_storage_path(None).is_ok()
            && let Some(media) = self.media_client(false).await?
        {
            // The public LFSClient also supports callers outside a repository;
            // those use basic LFS instead of a repository-only cache that panics.
            // Chunks land in the algorithm namespace, not the legacy v1 cache.
            let store = libra_core::utils::media::chunk_store::MediaChunkStore::open();
            if media.download(oid, size, path.as_ref(), &store).await? {
                if file_matches_lfs_object(path.as_ref(), oid, size).await {
                    persist_verified_cache(path.as_ref(), path.as_ref(), oid, size).await?;
                }
                if let Some((report, _)) = reporter.as_mut() {
                    report(100.0)?;
                }
                return Ok(());
            }
        }

        let mut is_chunked = false;
        // Chunk API — infer that all chunks share the same size, falling back to the
        // total object size when the server reports a single-chunk download.
        let (chunk_size, links) = match self.fetch_chunks(link).await {
            Ok(chunks) => match chunks.first() {
                Some(first) => {
                    is_chunked = true;
                    let chunk_size = first.size;
                    tracing::info!("LFS Chunk API supported.");
                    (
                        chunk_size,
                        chunks.into_iter().map(|chunk| chunk.link).collect(),
                    )
                }
                None => (size as i64, vec![link.clone()]),
            },
            Err(()) => (size as i64, vec![link.clone()]),
        };

        let stage_fresh_download = links.len() <= 1 || lfs::parse_pointer_file(&path).is_ok();
        let staging = if stage_fresh_download {
            Some(
                create_staging_temp_path(destination_parent(path.as_ref()), ".libra-lfs-download-")
                    .with_context(|| {
                        format!(
                            "failed to create LFS download staging file for {}",
                            path.as_ref().display()
                        )
                    })?,
            )
        } else {
            None
        };

        let mut checksum = Context::new(&SHA256);
        let mut got_parts = 0;
        let mut file = if let Some(staging) = staging.as_ref() {
            let staging_path: &Path = staging.as_ref();
            tokio::fs::File::create(staging_path)
                .await
                .context("failed to create staged LFS download file")?
        } else {
            // for Chunks, calc offset to resume download
            let mut file = tokio::fs::File::options()
                .write(true)
                .read(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .await?;
            let file_len = file.metadata().await?.len();
            if file_len > size {
                println!("Local file size is larger than remote, truncate to 0.");
                file.set_len(0).await?; // clear
                file.seek(tokio::io::SeekFrom::Start(0)).await?;
            } else if file_len > 0 {
                let chunk_size = chunk_size as u64;
                got_parts = file_len / chunk_size;
                let file_offset = got_parts * chunk_size;
                println!(
                    "Resume download from offset: {}, part: {}",
                    file_offset,
                    got_parts + 1
                );
                file.set_len(file_offset).await?; // truncate
                Self::update_file_checksum(&mut file, &mut checksum).await?; // resume checksum
                file.seek(tokio::io::SeekFrom::End(0)).await?;
            }
            file
        };

        println!("Downloading LFS file: {oid}");
        let parts = links.len();
        let mut downloaded: u64 = file.metadata().await?.len();
        let mut last_progress = 0.0;
        let start_part = got_parts as usize;
        for link in links.iter().skip(start_part) {
            got_parts += 1;
            if is_chunked {
                println!("- part: {got_parts}/{parts}");
            }

            let build_request = || async {
                let mut request = self.client.get(&link.href);
                for (k, v) in &link.header {
                    request = request.header(k, v);
                }
                request
            };
            let response = self
                .send_link_request(link, build_request)
                .await
                .map_err(|e| anyhow!("{}", redact_url_credentials(&e.to_string())))?;
            let status = response.status();
            if !status.is_success() {
                let body = response
                    .text()
                    .await
                    .map(|body| redact_url_credentials(&body))
                    .unwrap_or_else(|error| {
                        format!(
                            "<unavailable: {}>",
                            redact_url_credentials(&error.to_string())
                        )
                    });
                return Err(anyhow!(
                    "LFS download failed with HTTP status {}: {body}",
                    status.as_u16()
                ));
            }

            let cur_chunk_size = if (got_parts as usize) < parts {
                chunk_size as u64
            } else {
                // last part
                size - (parts as u64 - 1) * chunk_size as u64
            };
            let pb = util::default_progress_bar(cur_chunk_size);
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                // TODO: progress bar TODO: multi-thread or async
                let chunk =
                    chunk.map_err(|e| anyhow!("{}", redact_url_credentials(&e.to_string())))?;
                file.write_all(&chunk).await?;
                checksum.update(&chunk);

                // report progress
                if let Some((ref mut report_fn, step)) = reporter {
                    downloaded += chunk.len() as u64;
                    let progress = (downloaded as f64 / size as f64) * 100.0;
                    if progress >= last_progress + step {
                        last_progress = progress;
                        report_fn(progress)?;
                    }
                } else {
                    // mutually exclusive with reporter
                    pb.inc(chunk.len() as u64);
                }
            }
            pb.finish_and_clear();
        }
        // Tokio may still be completing the last write on its blocking pool.
        // Do not report success until those bytes (and any write error) are visible.
        file.flush()
            .await
            .context("failed to finish writing downloaded LFS object")?;
        drop(file);
        let checksum = hex::encode(checksum.finish().as_ref());
        if checksum == oid {
            if let Some(staging) = staging {
                persist_verified_cache(staging.as_ref(), path.as_ref(), oid, size).await?;
                persist_staged_file(staging, path.as_ref()).map_err(|error| {
                    anyhow!(
                        "failed to publish verified LFS object to {}: {error}",
                        path.as_ref().display()
                    )
                })?;
            } else {
                persist_verified_cache(path.as_ref(), path.as_ref(), oid, size).await?;
            }
            println!("Downloaded.");
            Ok(())
        } else {
            drop(staging);
            let mismatch = format!(
                "LFS download checksum mismatch for oid {oid}: got {checksum}, expected {oid}"
            );
            if file_matches_lfs_object(path.as_ref(), oid, size).await {
                return Err(anyhow!(
                    "{mismatch}; existing verified destination was preserved"
                ));
            }
            let cache_target = util::try_get_storage_path(None)
                .ok()
                .map(|_| lfs::lfs_object_path(oid));
            let is_cache_target = cache_target
                .as_deref()
                .is_some_and(|cache_path| paths_refer_to_same_location(path.as_ref(), cache_path));
            if !is_cache_target {
                write_pointer_fallback_atomic(path.as_ref(), oid, size).await?;
            }
            Err(anyhow!("{mismatch}; fallback to pointer file"))
        }
    }

    /// Only for MonoRepo (mega)
    ///
    /// Returns `Err(())` whenever the chunks endpoint isn't usable for any reason —
    /// invalid URL, network error, 404/403 ("server doesn't support Chunks API"),
    /// non-success status, or undecodable JSON body. The caller already treats this
    /// as a fallback to the non-chunked download path, so we just log and bail
    /// instead of panicking.
    async fn fetch_chunks(&self, link: &Link) -> Result<Vec<ChunkDownloadObject>, ()> {
        let mut url = match Url::parse(&link.href) {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to parse LFS chunk URL, falling back to non-chunked download"
                );
                return Err(());
            }
        };
        let path = url.path().trim_end_matches('/');
        url.set_path(&(path.to_owned() + "/chunks")); // reserve query params (for GitHub link)

        let build_request = || async {
            let mut request = self.client.get(url.clone());
            for (k, v) in &link.header {
                request = request.header(k, v);
            }
            request
        };
        let resp = match self.send_link_request(link, build_request).await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::warn!(
                    error = %redact_url_credentials(&err.to_string()),
                    "LFS chunks request failed, falling back to non-chunked download"
                );
                return Err(());
            }
        };
        let code = resp.status();
        if code == StatusCode::NOT_FOUND || code == StatusCode::FORBIDDEN {
            // GitHub maybe return 403
            tracing::info!("Remote LFS Server not support Chunks API, or forbidden.");
            return Err(());
        } else if !code.is_success() {
            let body = resp.text().await.unwrap_or_else(|err| {
                format!(
                    "<unavailable: {}>",
                    redact_url_credentials(&err.to_string())
                )
            });
            tracing::debug!(
                "fatal: LFS get chunk hrefs failed. Status: {}, Message: {}",
                code,
                redact_url_credentials(&body)
            );
            return Err(());
        }
        let mut res = match resp.json::<FetchchunkResponse>().await {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(
                    error = %redact_url_credentials(&err.to_string()),
                    "failed to decode LFS chunks response, falling back to non-chunked download"
                );
                return Err(());
            }
        };
        // sort by offset
        res.chunks.sort_by_key(|a| a.offset);
        Ok(res.chunks)
    }
}

// LFS locks API
impl LFSClient {
    pub async fn get_locks(&self, query: LockListQuery) -> Result<LockList, LockListError> {
        let url = self.lfs_url.join("locks").map_err(|err| {
            LockListError::Request(format!(
                "failed to build LFS locks URL: {}",
                redact_url_credentials(&err.to_string())
            ))
        })?;
        let query = [
            ("id", query.id),
            ("path", query.path),
            ("limit", query.limit),
            ("cursor", query.cursor),
            ("refspec", query.refspec),
        ];
        let response = BasicAuth::send(|| async { self.client.get(url.clone()).query(&query) })
            .await
            .map_err(|err| LockListError::Request(redact_url_credentials(&err.to_string())))?;
        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .map(|text| redact_url_credentials(&text))
                .unwrap_or_else(|err| {
                    format!(
                        "failed to read response body: {}",
                        redact_url_credentials(&err.to_string())
                    )
                });
            return Err(LockListError::Http { status, message });
        }

        response
            .json::<LockList>()
            .await
            .map_err(|err| LockListError::Decode(redact_url_credentials(&err.to_string())))
    }

    /// lock an LFS file
    /// - `refspec` is must in Mega Server, but optional in Git Doc
    pub async fn lock(&self, path: String, refspec: String) -> Result<StatusCode, LfsRequestError> {
        let url = self.lfs_url.join("locks").map_err(|err| LfsRequestError {
            message: format!(
                "failed to build LFS lock URL: {}",
                redact_url_credentials(&err.to_string())
            ),
        })?;
        let resp = BasicAuth::send(|| async {
            self.client.post(url.clone()).json(&LockRequest {
                path: path.clone(),
                refs: Ref {
                    name: refspec.clone(),
                },
            })
        })
        .await
        .map_err(|err| LfsRequestError::from_reqwest(&err))?;
        let code = resp.status();
        if !resp.status().is_success() && code != StatusCode::FORBIDDEN {
            let body = resp
                .text()
                .await
                .map(|text| redact_url_credentials(&text))
                .unwrap_or_else(|err| {
                    format!(
                        "<unavailable: {}>",
                        redact_url_credentials(&err.to_string())
                    )
                });
            tracing::warn!(status = %code, body = %body, "LFS lock failed");
        }
        Ok(code)
    }

    pub async fn unlock(
        &self,
        id: String,
        refspec: String,
        force: bool,
    ) -> Result<StatusCode, LfsRequestError> {
        let url = self
            .lfs_url
            .join(&format!("locks/{id}/unlock"))
            .map_err(|err| LfsRequestError {
                message: format!(
                    "failed to build LFS unlock URL: {}",
                    redact_url_credentials(&err.to_string())
                ),
            })?;
        let resp = BasicAuth::send(|| async {
            self.client.post(url.clone()).json(&UnlockRequest {
                force: Some(force),
                refs: Ref {
                    name: refspec.clone(),
                },
            })
        })
        .await
        .map_err(|err| LfsRequestError::from_reqwest(&err))?;
        let code = resp.status();
        if !resp.status().is_success() && code != StatusCode::FORBIDDEN {
            let body = resp
                .text()
                .await
                .map(|text| redact_url_credentials(&text))
                .unwrap_or_else(|err| {
                    format!(
                        "<unavailable: {}>",
                        redact_url_credentials(&err.to_string())
                    )
                });
            tracing::warn!(status = %code, body = %body, "LFS unlock failed");
        }
        Ok(code)
    }

    /// List Locks for Verification
    pub async fn verify_locks(
        &self,
        query: VerifiableLockRequest,
    ) -> Result<(StatusCode, VerifiableLockList), LfsRequestError> {
        let url = self
            .lfs_url
            .join("locks/verify")
            .map_err(|err| LfsRequestError {
                message: format!(
                    "failed to build LFS verify-locks URL: {}",
                    redact_url_credentials(&err.to_string())
                ),
            })?;
        let resp = BasicAuth::send(|| async { self.client.post(url.clone()).json(&query) })
            .await
            .map_err(|err| LfsRequestError::from_reqwest(&err))?;
        let code = resp.status();
        // Only a 2xx response carries a lock list. Any non-success status -
        // 404 (server implements no locking endpoints; by default this must
        // NOT halt pushes), 403 (no push access), 5xx - is returned WITHOUT
        // decoding the body: a 404's body is typically empty or a plain
        // error object, so `resp.json::<VerifiableLockList>()` would fail and
        // turn a benign no-locking-API 404 into a hard error. A genuinely
        // unexpected non-2xx (not 404/403) still prints a sanitized note; the
        // caller decides whether an empty list on that status is acceptable.
        if !code.is_success() {
            if code != StatusCode::NOT_FOUND && code != StatusCode::FORBIDDEN {
                let message = resp
                    .text()
                    .await
                    .map(|text| redact_url_credentials(&text))
                    .unwrap_or_else(|err| {
                        format!(
                            "<unavailable: {}>",
                            redact_url_credentials(&err.to_string())
                        )
                    });
                eprintln!("fatal: LFS verify locks failed. Status: {code}, Message: {message}");
            }
            return Ok((
                code,
                VerifiableLockList {
                    ours: Vec::new(),
                    theirs: Vec::new(),
                    next_cursor: String::default(),
                },
            ));
        }
        let list = resp
            .json::<VerifiableLockList>()
            .await
            .map_err(|err| LfsRequestError::from_reqwest(&err))?;
        Ok((code, list))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_append_endpoints_before_the_query() {
        let remote = "ssh://git@host.example:8443/project/demo.git/?tenant=one#ref";
        let client = LFSClient::from_remote_url(remote).unwrap();
        assert_eq!(
            client.lfs_url.as_str(),
            "https://host.example:8443/project/demo.git/info/lfs/?tenant=one"
        );
        assert_eq!(
            client.batch_url.as_str(),
            "https://host.example:8443/project/demo.git/info/lfs/objects/batch?tenant=one"
        );
        let trait_client = LFSClient::from_url(&Url::parse(remote).unwrap());
        assert_eq!(trait_client.lfs_url, client.lfs_url);
        assert_eq!(trait_client.batch_url, client.batch_url);
    }

    #[test]
    fn test_request_vars() {
        let vars = RequestObject {
            oid: "123".to_string(),
            size: 123,
            ..Default::default()
        };
        println!("{:?}", serde_json::to_string(&vars).unwrap());
    }

    /// Regression for v0.17.269: pin the `Display` format contract for
    /// `LfsPushError`. The format is
    /// `LFS push failed[ for <path>][ (oid <oid>)]: <detail>` — both
    /// optional fields are elided if `None`. Callers that propagate via
    /// `?` or call `.to_string()` rely on this exact one-line shape.
    #[test]
    fn lfs_push_error_display_formats_all_combinations() {
        // path + oid + detail (the common case from upload_object)
        let err = LfsPushError {
            path: Some("/tmp/large.bin".to_string()),
            oid: Some("abc123".to_string()),
            detail: "remote did not provide an upload action".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "LFS push failed for /tmp/large.bin (oid abc123): \
             remote did not provide an upload action",
        );

        // path only
        let err = LfsPushError {
            path: Some("/tmp/large.bin".to_string()),
            oid: None,
            detail: "local LFS object not found".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "LFS push failed for /tmp/large.bin: local LFS object not found",
        );

        // oid only
        let err = LfsPushError {
            path: None,
            oid: Some("abc123".to_string()),
            detail: "remote rejected upload".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "LFS push failed (oid abc123): remote rejected upload",
        );

        // detail only (e.g. lock-verification failures with no path/oid)
        let err = LfsPushError {
            path: None,
            oid: None,
            detail: "HEAD is detached".to_string(),
        };
        assert_eq!(err.to_string(), "LFS push failed: HEAD is detached");
    }

    /// Pin the `Display` format contract for [`LockListError`]. The
    /// variants are produced via `thiserror` `#[error(...)]` attributes:
    ///   - `Request(msg)`         -> `request failed: <msg>`
    ///   - `Http { status, msg }` -> `remote returned status <status>: <message>`
    ///   - `Decode(msg)`          -> `failed to decode response: <msg>`
    ///
    /// `src/command/lfs.rs::map_lock_list_error` and downstream
    /// `LBR-NET-*` / `LBR-AUTH-002` mappings depend on this exact shape
    /// to keep human and JSON stable-code surfaces consistent.
    #[test]
    fn lock_list_error_display_pins_each_variant() {
        let req = LockListError::Request("connection refused".to_string());
        assert_eq!(req.to_string(), "request failed: connection refused");

        let http = LockListError::Http {
            status: StatusCode::FORBIDDEN,
            message: "you must have push access to verify locks".to_string(),
        };
        assert_eq!(
            http.to_string(),
            "remote returned status 403 Forbidden: \
             you must have push access to verify locks",
        );

        let decode = LockListError::Decode("expected `objects` field".to_string());
        assert_eq!(
            decode.to_string(),
            "failed to decode response: expected `objects` field",
        );
    }

    #[tokio::test]
    async fn test_push_object() {
        if std::env::var("LIBRA_TEST_MEGA_SERVER").map_or(true, |v| v.is_empty()) {
            eprintln!("skipped (LIBRA_TEST_MEGA_SERVER not set)");
            return;
        }
        use libra_core::utils::lfs;
        use tempfile::tempdir;

        // Create a temporary directory and test file
        let temp_dir = tempdir().unwrap();
        let test_file = temp_dir
            .path()
            .join("git-2d187177923cd618a75da6c6db45bb89d92bd504.pack");

        // Write test content (simulating a pack file)
        let test_content = b"Sample pack file content for LFS push testing";
        std::fs::write(&test_file, test_content).unwrap();

        // Create client and calculate OID
        let client = LFSClient::from_url(&Url::parse("http://localhost:8000").unwrap());
        let oid = lfs::calc_lfs_file_hash(&test_file).unwrap();

        // Test push
        match client.push_object(&oid, &test_file).await {
            Ok(_) => println!("Pushed successfully."),
            Err(err) => eprintln!("Push failed: {err:?}"),
        }

        // temp_dir automatically cleans up when dropped
    }

    /// Verify that a batch response with a 404 object error triggers the
    /// pointer-file fallback and returns `Ok`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_download_object_404_writes_pointer_file() {
        use std::io::ErrorKind;

        use axum::{Router, routing::post};

        let test_oid = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";
        let test_size: u64 = 1024;

        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => return,
            Err(err) => panic!("failed to bind local LFS test server: {err}"),
        };
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                r#"{"objects":[{"oid":"abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890","size":1024,"error":{"code":404,"message":"Object does not exist on the server"}}]}"#
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base_url = format!("http://{addr}/");
        let client = LFSClient {
            batch_url: Url::parse(&format!("{base_url}objects/batch")).unwrap(),
            lfs_url: Url::parse(&base_url).unwrap(),
            client: Client::builder().no_proxy().build().unwrap(),
        };

        let tmp_dir = tempfile::tempdir().unwrap();
        let out_path = tmp_dir.path().join("test_lfs_file");

        let result = client
            .download_object(test_oid, test_size, &out_path, None)
            .await;

        assert!(
            result.is_ok(),
            "download_object should return Ok on 404, got: {:?}",
            result.unwrap_err()
        );

        let contents = tokio::fs::read_to_string(&out_path).await.unwrap();
        let expected = lfs::format_pointer_string(test_oid, test_size);
        assert_eq!(contents, expected, "file should contain the LFS pointer");
        let warnings = libra_core::utils::output::pending_warning_messages();
        assert!(
            warnings.iter().any(|warning| warning.contains(test_oid)
                && warning.contains("libra restore")
                && !warning.contains("libra lfs pull")),
            "404 fallback must record an actionable warning, got: {warnings:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd)]
    async fn test_download_object_404_refuses_pointer_fallback_in_lfs_cache() {
        use std::io::ErrorKind;

        use axum::{Router, routing::post};

        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".libra")).unwrap();
        std::fs::write(repo.path().join(".libra").join(util::DATABASE), b"").unwrap();
        let _guard = libra_core::utils::test::ChangeDirGuard::new(repo.path());

        let test_oid = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";
        let cache_path = lfs::lfs_object_path(test_oid);
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => return,
            Err(err) => panic!("failed to bind local LFS test server: {err}"),
        };
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                r#"{"objects":[{"oid":"abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890","size":1024,"error":{"code":404,"message":"Object does not exist on the server"}}]}"#
            }),
        );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = test_lfs_client(&format!("http://{addr}/"));

        let error = client
            .download_object(test_oid, 1024, &cache_path, None)
            .await
            .expect_err("404 targeting the object cache must not report success");
        assert!(
            error.to_string().contains("404"),
            "unexpected error: {error:#}"
        );
        assert!(
            !cache_path.exists(),
            "404 pointer fallback must never be written into .libra/lfs/objects"
        );
        handle.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn persist_verified_cache_tolerates_verified_object_held_with_read_share() {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let repo = tempfile::tempdir().expect("create cache race test dir");
        let payload = b"verified lfs cache payload";
        let oid = hex::encode(ring::digest::digest(&SHA256, payload).as_ref());
        let cache_path = repo.path().join("cache").join(&oid);
        std::fs::create_dir_all(cache_path.parent().expect("cache parent"))
            .expect("create cache parent");
        std::fs::write(&cache_path, payload).expect("seed verified cache object");
        let shared = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&cache_path)
            .expect("open cache object with FILE_SHARE_READ");

        let source = repo.path().join("source.bin");
        std::fs::write(&source, payload).expect("write verified source");
        let destination = repo.path().join("worktree.bin");
        persist_verified_cache_to_path(
            &source,
            &destination,
            &cache_path,
            &oid,
            payload.len() as u64,
        )
        .await
        .expect("persist_verified_cache must tolerate a read-share holder");

        // Also exercise the publication error fallback while the verified
        // cache object is still held open with FILE_SHARE_READ.
        let staged = create_staging_temp_path(
            cache_path.parent().expect("cache parent"),
            ".libra-lfs-cache-",
        )
        .expect("create staged cache object");
        let staged_path: &Path = staged.as_ref();
        std::fs::write(staged_path, b"different staged bytes").expect("write staged cache object");
        publish_verified_cache_file(staged, &cache_path, &oid, payload.len() as u64)
            .await
            .expect("verified cache publication must tolerate a read-share holder");
        drop(shared);
        assert_eq!(std::fs::read(&cache_path).expect("read cache"), payload);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn write_pointer_fallback_atomic_replaces_readonly_destination() {
        let dir = tempfile::tempdir().expect("create readonly destination test dir");
        let target = dir.path().join("object.bin");
        std::fs::write(&target, b"stale readonly contents").expect("seed destination");
        let mut permissions = std::fs::metadata(&target)
            .expect("stat destination")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&target, permissions).expect("mark destination readonly");

        let oid = "4859402c258b836d02e955d1090e29f586e58b2040504d68afec3d8d43757bba";
        write_pointer_fallback_atomic(&target, oid, 10)
            .await
            .expect("pointer fallback must replace a readonly destination");
        assert_eq!(
            std::fs::read_to_string(&target).expect("read pointer fallback"),
            lfs::format_pointer_string(oid, 10)
        );
    }

    fn test_lfs_client(base_url: &str) -> LFSClient {
        let mut client = LFSClient::from_remote_url(base_url).unwrap();
        client.client = Client::builder().no_proxy().build().unwrap();
        client
    }

    async fn spawn_single_object_lfs_server(
        oid: &str,
        payload: Vec<u8>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use axum::{
            Json, Router,
            extract::Path,
            response::IntoResponse,
            routing::{get, post},
        };
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let batch_oid = oid.to_string();
        let batch_href = format!("{base_url}/blobs/{oid}");
        let batch_size = payload.len() as i64;
        let get_oid = oid.to_string();
        let get_payload = payload;
        let app = Router::new()
            .route(
                "/objects/batch",
                post(move || {
                    let oid = batch_oid.clone();
                    let href = batch_href.clone();
                    async move {
                        Json(json!({
                            "transfer": "basic",
                            "hash_algo": "sha256",
                            "objects": [{
                                "oid": oid,
                                "size": batch_size,
                                "actions": {
                                    "download": {
                                        "href": href,
                                        "header": {},
                                        "expires_at": "2099-01-01T00:00:00Z"
                                    }
                                }
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/blobs/{oid}",
                get(move |Path(requested): Path<String>| {
                    let expected = get_oid.clone();
                    let payload = get_payload.clone();
                    async move {
                        if requested == expected {
                            (StatusCode::OK, payload).into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    #[test]
    fn link_header_content_length_detection_is_case_insensitive() {
        let mut header = std::collections::HashMap::new();
        header.insert("CoNtEnT-LeNgTh".to_string(), "42".to_string());
        let link = crate::lfs_structs::Link {
            href: "http://example.invalid/upload".to_string(),
            header,
            expires_at: "2099-01-01T00:00:00Z".to_string(),
        };
        assert!(link_has_header(
            &link,
            reqwest::header::CONTENT_LENGTH.as_str()
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_status_errors_classify_authz_before_json_decoding() {
        use axum::{Router, routing::post};

        for (status, expected_classification) in [
            (StatusCode::UNAUTHORIZED, "authentication required"),
            (
                StatusCode::FORBIDDEN,
                "permission denied (insufficient access)",
            ),
        ] {
            let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                Ok(listener) => listener,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
                Err(error) => panic!("failed to bind mock LFS listener: {error}"),
            };
            let addr = listener.local_addr().unwrap();
            let app = Router::new().route(
                "/objects/batch",
                post(move || async move { (status, "plain-text error body") }),
            );
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let client = test_lfs_client(&format!("http://{addr}/"));
            let tmp = tempfile::tempdir().unwrap();
            let download_path = tmp.path().join("download.bin");
            let error = client
                .download_object(
                    "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                    4,
                    &download_path,
                    None,
                )
                .await
                .expect_err("non-2xx batch status must not be decoded as JSON");
            let status_code = status.as_u16().to_string();
            let message = error.to_string();
            assert!(message.contains(&status_code), "missing status: {message}");
            assert!(
                message.contains(expected_classification),
                "missing classification: {message}"
            );
            assert!(
                !message.contains("decode") && !message.contains("expected value"),
                "status error was misclassified as decode error: {message}"
            );

            let upload_path = tmp.path().join("upload.bin");
            tokio::fs::write(&upload_path, b"hello").await.unwrap();
            let push_error = client
                .push_object(
                    "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                    &upload_path,
                )
                .await
                .expect_err("push batch non-2xx status must be returned directly");
            assert!(push_error.detail.contains(&status_code));
            assert!(push_error.detail.contains(expected_classification));
            assert!(!push_error.detail.contains("decode"));
            handle.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upload_object_sends_content_length_for_streaming_put() {
        use std::sync::{Arc, Mutex};

        use axum::{
            Router,
            body::Bytes,
            extract::State,
            http::{HeaderMap, StatusCode},
            routing::put,
        };

        type Captured = Arc<Mutex<Option<(Option<u64>, Vec<u8>)>>>;
        let captured: Captured = Arc::new(Mutex::new(None));
        let handler = move |State(captured): State<Captured>, headers: HeaderMap, body: Bytes| async move {
            let content_length = headers
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            *captured.lock().unwrap() = Some((content_length, body.to_vec()));
            StatusCode::OK
        };
        let app = Router::new()
            .route("/upload", put(handler))
            .with_state(captured.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("payload.bin");
        let payload: Vec<u8> = (0..80_000).map(|index| (index % 251) as u8).collect();
        tokio::fs::write(&file, &payload).await.unwrap();
        let oid = lfs::calc_lfs_file_hash(&file).unwrap();
        let client = test_lfs_client(&format!("http://{addr}/"));
        let link = crate::lfs_structs::Link {
            href: format!("http://{addr}/upload"),
            header: std::collections::HashMap::new(),
            expires_at: "2099-01-01T00:00:00Z".to_string(),
        };
        let object = ResponseObject {
            oid,
            size: payload.len() as i64,
            authenticated: None,
            actions: Some(std::collections::HashMap::from([(Action::Upload, link)])),
            error: None,
        };
        assert!(client.upload_object(object, &file).await.unwrap());
        let (sent_length, received) = captured
            .lock()
            .unwrap()
            .clone()
            .expect("upload handler must receive the streaming PUT");
        assert_eq!(sent_length, Some(payload.len() as u64));
        assert_eq!(received, payload);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd)]
    async fn download_object_persists_verified_object_in_lfs_cache() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".libra")).unwrap();
        std::fs::write(repo.path().join(".libra").join(util::DATABASE), b"").unwrap();
        let source = repo.path().join("source.bin");
        let payload: Vec<u8> = (0..4096).map(|index| (index % 239) as u8).collect();
        std::fs::write(&source, &payload).unwrap();
        let oid = lfs::calc_lfs_file_hash(&source).unwrap();
        let _guard = libra_core::utils::test::ChangeDirGuard::new(repo.path());

        let (addr, handle) = spawn_single_object_lfs_server(&oid, payload.clone()).await;
        let client = test_lfs_client(&format!("http://{addr}/"));
        let destination = repo.path().join("downloaded.bin");
        client
            .download_object(&oid, payload.len() as u64, &destination, None)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), payload);
        let cache_path = repo
            .path()
            .join(".libra")
            .join("lfs")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid);
        assert_eq!(std::fs::read(&cache_path).unwrap(), payload);
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd)]
    async fn download_object_checksum_mismatch_preserves_verified_target_and_never_caches() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".libra")).unwrap();
        std::fs::write(repo.path().join(".libra").join(util::DATABASE), b"").unwrap();
        let expected_payload = vec![0x31u8; 2048];
        let wrong_payload = vec![0x72u8; 2048];
        let source = repo.path().join("expected-source.bin");
        std::fs::write(&source, &expected_payload).unwrap();
        let oid = lfs::calc_lfs_file_hash(&source).unwrap();
        let _guard = libra_core::utils::test::ChangeDirGuard::new(repo.path());

        let (addr, handle) = spawn_single_object_lfs_server(&oid, wrong_payload).await;
        let client = test_lfs_client(&format!("http://{addr}/"));
        let destination = repo.path().join("existing.bin");
        std::fs::write(&destination, &expected_payload).unwrap();
        let error = client
            .download_object(&oid, expected_payload.len() as u64, &destination, None)
            .await
            .expect_err("checksum mismatch must return an error");
        assert!(
            error.to_string().contains("checksum mismatch"),
            "unexpected error: {error:#}"
        );
        assert_eq!(std::fs::read(&destination).unwrap(), expected_payload);
        let cache_path = repo
            .path()
            .join(".libra")
            .join("lfs")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid);
        assert!(!cache_path.exists(), "wrong bytes must never enter cache");

        std::fs::remove_file(&destination).unwrap();
        let error = client
            .download_object(&oid, expected_payload.len() as u64, &destination, None)
            .await
            .expect_err("checksum mismatch must still return an error");
        assert!(
            error.to_string().contains("fallback to pointer file"),
            "unexpected error: {error:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            lfs::format_pointer_string(&oid, expected_payload.len() as u64)
        );
        assert!(
            !cache_path.exists(),
            "pointer fallback must never enter cache"
        );
        handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_locks_returns_lock_list_from_mock_server() {
        use axum::{Json, Router, routing::get};
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/locks",
            get(|| async {
                Json(json!({
                    "locks": [{
                        "id": "lock-1",
                        "path": "tracked.txt",
                        "locked_at": "2026-01-01T00:00:00Z",
                        "owner": { "name": "tester" }
                    }],
                    "next_cursor": ""
                }))
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let result = client
            .get_locks(LockListQuery {
                path: "tracked.txt".to_string(),
                id: String::new(),
                cursor: String::new(),
                limit: "10".to_string(),
                refspec: "refs/heads/main".to_string(),
            })
            .await
            .expect("get_locks should parse successful mock response");
        assert_eq!(result.locks.len(), 1);
        assert_eq!(result.locks[0].id, "lock-1");
        assert_eq!(result.locks[0].path, "tracked.txt");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_locks_maps_forbidden_to_http_error() {
        use axum::{Router, routing::get};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/locks", get(|| async { StatusCode::FORBIDDEN }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let err = client
            .get_locks(LockListQuery {
                path: String::new(),
                id: String::new(),
                cursor: String::new(),
                limit: String::new(),
                refspec: String::new(),
            })
            .await
            .expect_err("forbidden lock list should return an HTTP error");
        match err {
            LockListError::Http { status, .. } => assert_eq!(status, StatusCode::FORBIDDEN),
            other => panic!("expected LockListError::Http, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lock_returns_conflict_status_from_mock_server() {
        use axum::{Router, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/locks", post(|| async { StatusCode::CONFLICT }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let code = client
            .lock("tracked.txt".to_string(), "refs/heads/main".to_string())
            .await
            .expect("lock should reach mock server and return a status");
        assert_eq!(code, StatusCode::CONFLICT);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlock_returns_unexpected_status_from_mock_server() {
        use axum::{Router, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/locks/{id}/unlock",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let code = client
            .unlock("lock-1".to_string(), "refs/heads/main".to_string(), false)
            .await
            .expect("unlock should reach mock server and return a status");
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// Pre-v0.17.1063 `LFSClient::lock` / `::unlock` called
    /// `.expect("LFS … request failed after retries (...)")` on the
    /// `BasicAuth::send` result, which panicked on any network error.
    /// They now return `Result<StatusCode, reqwest::Error>` so callers
    /// can propagate a typed CliError instead. Pinning the new contract
    /// by pointing the client at a closed loopback port: the request
    /// must surface as an `Err`, not a panic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lock_returns_err_on_connection_refused_instead_of_panicking() {
        // Bind, capture the port, then drop the listener so the port
        // is closed before the request runs. This produces a clean
        // ECONNREFUSED that reqwest surfaces as a `reqwest::Error`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);

        let result = client
            .lock("tracked.txt".to_string(), "refs/heads/main".to_string())
            .await;
        assert!(
            result.is_err(),
            "expected Err on closed port, got Ok({:?})",
            result.ok()
        );

        let result = client
            .unlock("lock-1".to_string(), "refs/heads/main".to_string(), false)
            .await;
        assert!(
            result.is_err(),
            "expected Err on closed port, got Ok({:?})",
            result.ok()
        );
    }

    /// Same fix shape as `lock_returns_err_on_connection_refused_*` but
    /// for `verify_locks`. Pre-v0.17.1064 `verify_locks` returned
    /// `(StatusCode, VerifiableLockList)` and panicked on a network
    /// error or a malformed JSON body via two separate `.expect(...)`s.
    /// It now returns `Result<(...), reqwest::Error>` so `push_objects`
    /// can surface a `LfsPushError` instead of crashing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verify_locks_returns_err_on_connection_refused_instead_of_panicking() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);

        let result = client
            .verify_locks(VerifiableLockRequest {
                refs: Ref {
                    name: "refs/heads/main".to_string(),
                },
                ..Default::default()
            })
            .await;
        assert!(
            result.is_err(),
            "expected Err on closed port, got Ok({:?})",
            result.ok()
        );
    }

    /// Regression for v0.17.194: `LFSClient::download_object` previously
    /// `obj.actions.as_ref().unwrap().get(&Action::Download).unwrap()` and
    /// would crash if the LFS server returned a valid batch response but
    /// omitted the `download` action (for example, an upload-only mirror,
    /// or a partial-permission token). After v0.17.194 the inner unwrap is
    /// `ok_or_else(|| anyhow!("…missing 'download' action for oid {oid}"))`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn download_object_rejects_batch_response_missing_download_action() {
        use axum::{Router, routing::post};

        let test_oid = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                // Object is present, no error, but `actions` only carries an upload
                // action — the download action is intentionally missing.
                r#"{"objects":[{"oid":"abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890","size":4,"actions":{"upload":{"href":"http://example.invalid/up","header":{},"expires_at":"2099-01-01T00:00:00Z"}}}]}"#
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let out_path = tmp_dir.path().join("missing_download");
        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);

        let err = client
            .download_object(test_oid, 4, &out_path, None)
            .await
            .expect_err("missing download action should surface a typed error");
        let msg = err.to_string();
        assert!(
            msg.contains("missing 'download' action") && msg.contains(test_oid),
            "unexpected error: {msg}"
        );
    }

    /// Regression for v0.17.193: `LFSClient::push_object` previously
    /// `assert_eq!(resp.objects.len(), 1, ...)` and would crash the entire
    /// binary if the LFS server returned a batch response with the wrong
    /// number of objects. After v0.17.193 it returns a typed `LfsPushError`
    /// whose detail names the actual object count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_object_rejects_batch_response_with_zero_objects() {
        use axum::{Router, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                // Server-side bug: returns an empty objects array.
                r#"{"transfer":"basic","objects":[],"hash_algo":"sha256"}"#
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let file_path = tmp_dir.path().join("payload.bin");
        tokio::fs::write(&file_path, b"hello").await.unwrap();

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let err = client
            .push_object("deadbeef", &file_path)
            .await
            .expect_err("empty objects array should be rejected by push_object");
        assert!(
            err.detail.contains("LFS batch upload returned 0 objects"),
            "unexpected detail: {}",
            err.detail
        );
    }

    /// Regression for the upload-side missing-action branch in
    /// `LFSClient::upload_object` (src/internal/protocol/lfs_client.rs:365):
    /// when the LFS batch endpoint returns a well-formed response whose
    /// object lacks an `upload` action (for example, a download-only mirror
    /// or a partial-permission token), `push_object` must surface a typed
    /// `LfsPushError` whose detail names the missing action, not panic.
    /// Mirrors the analogous `download_object_rejects_batch_response_missing_download_action`
    /// regression test, inverting upload↔download.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_object_rejects_batch_response_missing_upload_action() {
        use axum::{Router, routing::post};

        let test_oid = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                // Object is present, no error, but `actions` only carries a download
                // action — the upload action is intentionally missing.
                r#"{"objects":[{"oid":"deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef","size":5,"actions":{"download":{"href":"http://example.invalid/dl","header":{},"expires_at":"2099-01-01T00:00:00Z"}}}]}"#
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let file_path = tmp_dir.path().join("payload.bin");
        tokio::fs::write(&file_path, b"hello").await.unwrap();

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let err = client
            .push_object(test_oid, &file_path)
            .await
            .expect_err("missing upload action should surface a typed LfsPushError");
        assert!(
            err.detail
                .contains("remote did not provide an upload action"),
            "unexpected detail: {}",
            err.detail
        );
        assert_eq!(err.oid.as_deref(), Some(test_oid));
    }

    /// Batch protocol contract (lfs.md): when the `objects/batch` response
    /// carries an explicit `error` object for the requested oid, `push_object`
    /// must surface a typed [`LfsPushError`] whose detail echoes the remote
    /// code/message and whose `oid` is the requested object — never panic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_object_rejects_batch_response_with_error_object() {
        use axum::{Router, routing::post};

        let test_oid = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        // Restricted sandboxes may forbid binding a loopback port; skip
        // rather than fail, mirroring the guarded lock-API mock test above.
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipped (loopback bind not permitted in this environment)");
                return;
            }
            Err(err) => panic!("failed to bind mock LFS listener: {err}"),
        };
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/objects/batch",
            post(|| async {
                // The object is returned with an explicit error block (e.g. the
                // remote rejected the upload). No actions are provided.
                r#"{"objects":[{"oid":"deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef","size":5,"error":{"code":422,"message":"object is invalid"}}]}"#
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let file_path = tmp_dir.path().join("payload.bin");
        tokio::fs::write(&file_path, b"hello").await.unwrap();

        let base_url = format!("http://{addr}/");
        let client = test_lfs_client(&base_url);
        let err = client.push_object(test_oid, &file_path).await.expect_err(
            "an error object in the batch response should surface a typed LfsPushError",
        );
        assert!(
            err.detail.contains("remote reported error 422")
                && err.detail.contains("object is invalid"),
            "unexpected detail: {}",
            err.detail
        );
        assert_eq!(err.oid.as_deref(), Some(test_oid));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(auth)]
    async fn cross_origin_presigned_links_never_receive_git_basic_auth() {
        use std::{
            collections::HashMap,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            routing::{get, post, put},
        };
        use base64::Engine as _;

        use crate::https_client::BasicAuthTestGuard;

        let upload_seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        type RecordedDownloads = Arc<Mutex<Vec<(String, Option<String>)>>>;
        let download_seen: RecordedDownloads = Arc::new(Mutex::new(Vec::new()));
        let storage_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind storage mock");
        let storage_addr = storage_listener.local_addr().expect("storage mock addr");

        let upload_route_seen = Arc::clone(&upload_seen);
        let chunks_route_seen = Arc::clone(&download_seen);
        let download_route_seen = Arc::clone(&download_seen);
        let storage_app = Router::new()
            .route(
                "/upload",
                put(move |headers: HeaderMap| {
                    let seen = Arc::clone(&upload_route_seen);
                    async move {
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        seen.lock().expect("upload recorder lock").push(auth);
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/download/chunks",
                get(move |headers: HeaderMap| {
                    let seen = Arc::clone(&chunks_route_seen);
                    async move {
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        seen.lock()
                            .expect("download recorder lock")
                            .push(("chunks".to_string(), auth));
                        StatusCode::NOT_FOUND
                    }
                }),
            )
            .route(
                "/download",
                get(move |headers: HeaderMap| {
                    let seen = Arc::clone(&download_route_seen);
                    async move {
                        let auth = headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        seen.lock()
                            .expect("download recorder lock")
                            .push(("download".to_string(), auth));
                        (StatusCode::OK, b"hello".to_vec())
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(storage_listener, storage_app)
                .await
                .expect("serve storage mock");
        });

        let _auth = BasicAuthTestGuard::install(BasicAuth {
            username: "git-user".to_string(),
            password: "git-secret".to_string(),
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let upload_file = temp.path().join("payload.bin");
        tokio::fs::write(&upload_file, b"hello")
            .await
            .expect("write upload payload");

        let make_upload_object = |authorization: Option<&str>| {
            let mut header = HashMap::new();
            if let Some(value) = authorization {
                header.insert("Authorization".to_string(), value.to_string());
            }
            ResponseObject {
                oid: "upload-oid".to_string(),
                size: 5,
                authenticated: None,
                actions: Some(HashMap::from([(
                    Action::Upload,
                    Link {
                        href: format!("http://{storage_addr}/upload?X-Amz-Signature=upload-secret"),
                        header,
                        expires_at: "2099-01-01T00:00:00Z".to_string(),
                    },
                )])),
                error: None,
            }
        };

        let cross_origin = LFSClient {
            batch_url: Url::parse("http://127.0.0.1:9/repo/info/lfs/objects/batch")
                .expect("parse batch url"),
            lfs_url: Url::parse("http://127.0.0.1:9/repo/info/lfs/").expect("parse lfs url"),
            client: Client::builder().no_proxy().build().expect("http client"),
        };
        assert!(
            cross_origin
                .upload_object(
                    make_upload_object(Some("Bearer presigned-tok")),
                    &upload_file
                )
                .await
                .expect("presigned upload")
        );
        assert!(
            cross_origin
                .upload_object(make_upload_object(None), &upload_file)
                .await
                .expect("cross-origin upload without link auth")
        );

        let same_origin = LFSClient {
            batch_url: Url::parse(&format!("http://{storage_addr}/objects/batch"))
                .expect("parse same-origin batch url"),
            lfs_url: Url::parse(&format!("http://{storage_addr}/"))
                .expect("parse same-origin lfs url"),
            client: Client::builder().no_proxy().build().expect("http client"),
        };
        assert!(
            same_origin
                .upload_object(make_upload_object(None), &upload_file)
                .await
                .expect("same-origin upload")
        );

        let expected_basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("git-user:git-secret")
        );
        {
            let uploads = upload_seen.lock().expect("upload recorder lock");
            assert_eq!(
                uploads.len(),
                3,
                "two cross-origin and one same-origin upload"
            );
            assert_eq!(
                uploads[0].as_deref(),
                Some("Bearer presigned-tok"),
                "link.header Authorization must be preserved verbatim"
            );
            assert!(
                uploads[1].is_none(),
                "a cross-origin presigned upload must not receive Git BasicAuth"
            );
            assert_eq!(
                uploads[2].as_deref(),
                Some(expected_basic.as_str()),
                "a same-origin LFS link may use the interactive Git credential"
            );
        }

        let oid = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let batch_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind batch mock");
        let batch_addr = batch_listener.local_addr().expect("batch mock addr");
        let batch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let batch_auth_seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let batch_calls_route = Arc::clone(&batch_calls);
        let batch_auth_route = Arc::clone(&batch_auth_seen);
        let batch_app = Router::new().route(
            "/objects/batch",
            post(move |headers: HeaderMap| {
                let calls = Arc::clone(&batch_calls_route);
                let seen = Arc::clone(&batch_auth_route);
                async move {
                    let auth = headers
                        .get(reqwest::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    seen.lock().expect("batch auth recorder lock").push(auth);
                    let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut header = serde_json::Map::new();
                    if call == 0 {
                        header.insert(
                            "Authorization".to_string(),
                            serde_json::Value::String("Bearer presigned-tok".to_string()),
                        );
                    }
                    let body = serde_json::json!({
                        "transfer": "basic",
                        "hash_algo": "sha256",
                        "objects": [{
                            "oid": oid,
                            "size": 5,
                            "actions": {
                                "download": {
                                    "href": format!("http://{storage_addr}/download?X-Amz-Signature=download-secret"),
                                    "header": serde_json::Value::Object(header),
                                    "expires_at": "2099-01-01T00:00:00Z"
                                }
                            }
                        }]
                    });
                    (StatusCode::OK, axum::Json(body))
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(batch_listener, batch_app)
                .await
                .expect("serve batch mock");
        });

        let download_client = LFSClient {
            batch_url: Url::parse(&format!("http://{batch_addr}/objects/batch"))
                .expect("parse download batch url"),
            lfs_url: Url::parse(&format!("http://{batch_addr}/repo/info/lfs/"))
                .expect("parse download lfs url"),
            client: Client::builder().no_proxy().build().expect("http client"),
        };
        let bearer_out = temp.path().join("bearer.bin");
        download_client
            .download_object(oid, 5, &bearer_out, None)
            .await
            .expect("presigned download");
        assert_eq!(
            tokio::fs::read(&bearer_out)
                .await
                .expect("read downloaded bearer payload"),
            b"hello"
        );
        let plain_out = temp.path().join("plain.bin");
        download_client
            .download_object(oid, 5, &plain_out, None)
            .await
            .expect("cross-origin download without link auth");
        assert_eq!(
            tokio::fs::read(&plain_out)
                .await
                .expect("read downloaded plain payload"),
            b"hello"
        );

        let batch_auth = batch_auth_seen.lock().expect("batch auth recorder lock");
        assert_eq!(batch_auth.len(), 2, "two batch requests");
        for auth in batch_auth.iter() {
            assert_eq!(
                auth.as_deref(),
                Some(expected_basic.as_str()),
                "the same-origin LFS batch endpoint still receives Git BasicAuth"
            );
        }
        drop(batch_auth);

        let downloads = download_seen.lock().expect("download recorder lock");
        assert_eq!(downloads.len(), 4, "chunks probe + object GET per download");
        assert_eq!(
            downloads[0],
            (
                "chunks".to_string(),
                Some("Bearer presigned-tok".to_string())
            )
        );
        assert_eq!(
            downloads[1],
            (
                "download".to_string(),
                Some("Bearer presigned-tok".to_string())
            )
        );
        assert_eq!(
            downloads[2],
            ("chunks".to_string(), None),
            "the cross-origin chunks probe must not receive Git BasicAuth"
        );
        assert_eq!(
            downloads[3],
            ("download".to_string(), None),
            "the cross-origin download must not receive Git BasicAuth"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lfs_errors_redact_credentials_and_query_tokens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind closed port reserve");
        let addr = listener.local_addr().expect("reserved addr");
        drop(listener);

        let password = "lfs-password-secret";
        let query_secret = "query-token-secret";
        let remote = format!(
            "http://lfs-user:{password}@127.0.0.1:{}/repo.git?access_token={query_secret}",
            addr.port()
        );
        let mut client = LFSClient::from_remote_url(&remote).expect("build LFS client");
        client.client = Client::builder().no_proxy().build().expect("http client");

        let temp = tempfile::tempdir().expect("tempdir");
        let upload_file = temp.path().join("payload.bin");
        tokio::fs::write(&upload_file, b"hello")
            .await
            .expect("write upload payload");

        let push_error = client
            .push_object("deadbeef", &upload_file)
            .await
            .expect_err("closed port must fail push_object");
        let rendered = push_error.to_string();
        assert!(
            !rendered.contains(password),
            "push error leaked password: {rendered}"
        );
        assert!(
            !rendered.contains(query_secret),
            "push error leaked query token: {rendered}"
        );
        assert!(
            rendered.contains("<REDACTED>"),
            "expected redacted query value: {rendered}"
        );

        let output = temp.path().join("download.bin");
        let download_error = client
            .download_object("deadbeef", 5, &output, None)
            .await
            .expect_err("closed port must fail download_object");
        let rendered = format!("{download_error:#}");
        assert!(
            !rendered.contains(password),
            "download error leaked password: {rendered}"
        );
        assert!(
            !rendered.contains(query_secret),
            "download error leaked query token: {rendered}"
        );
        assert!(
            rendered.contains("<REDACTED>"),
            "expected redacted query value: {rendered}"
        );

        let lock_error = client
            .lock("tracked.txt".to_string(), "refs/heads/main".to_string())
            .await
            .expect_err("closed port must fail lock");
        let rendered = lock_error.to_string();
        assert!(
            !rendered.contains(password),
            "lock error leaked password: {rendered}"
        );

        let verify_error = client
            .verify_locks(VerifiableLockRequest {
                refs: Ref {
                    name: "refs/heads/main".to_string(),
                },
                ..Default::default()
            })
            .await
            .expect_err("closed port must fail verify_locks");
        let rendered = verify_error.to_string();
        assert!(
            !rendered.contains(password),
            "verify_locks error leaked password: {rendered}"
        );

        let synthetic = LfsPushError {
            path: None,
            oid: None,
            detail: format!(
                "request failed for http://user:{password}@host.example/repo?access_token={query_secret}"
            ),
        };
        let rendered = synthetic.to_string();
        assert!(
            !rendered.contains(password),
            "LfsPushError Display leaked password: {rendered}"
        );
        assert!(
            !rendered.contains(query_secret),
            "LfsPushError Display leaked query token: {rendered}"
        );
    }
}
