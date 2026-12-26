//! Fetch command to negotiate with remotes, download pack data, update
//! mapped local refs, and honor refspec configuration, `--depth`, tag policy,
//! and transactional prune/update semantics.

mod shallow_response_validation;

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    io::{self, BufReader, BufWriter, Error as IoError, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use clap::Parser;
use futures_util::FutureExt;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::object::commit::Commit,
    utils::HashAlgorithm,
};
use indicatif::ProgressBar;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, TransactionError,
};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt};
use tokio_util::io::StreamReader;
use url::Url;

use crate::{
    command::{index_pack_support::ReceivedObjects, index_pack_v1, index_pack_v2, load_object},
    git_protocol::{
        PKT_LINE_PROTOCOL_ERROR_PREFIX, PktLineError,
        ServiceType::{self, UploadPack},
        decode_pkt_line_header, pkt_frame_payload_len,
    },
    internal::{
        branch::Branch,
        config::{ConfigKv, ConfigKvEntry, RemoteConfig},
        head::Head,
        model::reference as ref_model,
        protocol::{
            DiscRef, DiscoveryResult, FetchStream, ObjectFilter, ProtocolClient, ProtocolVersion,
            bundle_client::BundleClient,
            git_client::GitClient,
            https_client::HttpsClient,
            is_missing_shallow_capability, is_shallow_advertisement_changed,
            local_client::{GitSourceConfigError, LocalClient, git_repo_hash_kind},
            repository_arg, set_wire_hash_kind,
            ssh_client::{HostKeyConfirmation, SshClient, is_ssh_spec},
        },
        reflog::{HEAD, Reflog, ReflogAction, ReflogContext},
        tag::{self, TagObject},
        vault::{decrypt_token, load_unseal_key},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_warning},
        output::{
            OutputConfig, ProgressMode, ProgressPreference, ProgressReporter, emit_json_data,
        },
        path, util,
        util::try_get_storage_path,
    },
};

const FETCH_EXAMPLES: &str = "\
EXAMPLES:
    libra fetch                            Fetch the current branch's upstream
    libra fetch origin                     Fetch from a specific remote
    libra fetch origin main                Fetch only one branch from a remote
    libra fetch --all                      Fetch every configured remote
    libra fetch origin --depth 1           Shallow fetch (latest commit only)
    libra fetch --all --depth 3            Shallow fetch across all remotes
    libra fetch origin --tags              Fetch all tags into refs/tags/* as well
    libra fetch origin --dry-run           Preview ref updates without downloading
    libra fetch origin --porcelain         Machine-readable per-ref update lines
    libra fetch origin -v                  Announce the remote on stderr
    libra fetch origin --notes             Also fetch the file-dependency graph (local Libra source)
    libra --json fetch origin              Structured JSON output for agents";

/// Config key controlling OpenSSH `StrictHostKeyChecking` policy (ADR-SHK-02).
pub(crate) const SSH_STRICT_HOST_KEY_CHECKING_KEY: &str = "ssh.strictHostKeyChecking";

/// Scope/source where `ssh.strictHostKeyChecking` was resolved or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshPolicyScope {
    Env,
    CliOverride,
    Local,
    Global,
    System,
}

impl SshPolicyScope {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Env => "environment variable LIBRA_SSH_STRICT_HOST_KEY_CHECKING",
            Self::CliOverride => "command-line (-c) config override",
            Self::Local => "local repository config",
            Self::Global => "global config",
            Self::System => "system config",
        }
    }

    pub(crate) fn repair_hint(self, is_read_error: bool) -> &'static str {
        match (self, is_read_error) {
            (Self::Env, _) => {
                "unset LIBRA_SSH_STRICT_HOST_KEY_CHECKING or set it to 'ask', 'yes', 'accept-new', or 'no'"
            }
            (Self::CliOverride, _) => {
                "pass '-c ssh.strictHostKeyChecking=<ask|yes|accept-new|no>' with a valid policy value"
            }
            (Self::Local, true) => {
                "inspect permissions and integrity of the local repository config store for ssh.strictHostKeyChecking"
            }
            (Self::Local, false) => {
                "run 'libra config set --local ssh.strictHostKeyChecking <ask|yes|accept-new|no>' or unset it"
            }
            (Self::Global, true) => {
                "inspect permissions and integrity of the global config store (or LIBRA_CONFIG_GLOBAL_DB) for ssh.strictHostKeyChecking"
            }
            (Self::Global, false) => {
                "run 'libra config set --global ssh.strictHostKeyChecking <ask|yes|accept-new|no>' or unset it"
            }
            (Self::System, true) => {
                "inspect permissions and integrity of the system config store (or LIBRA_CONFIG_SYSTEM_DB) for ssh.strictHostKeyChecking"
            }
            (Self::System, false) => {
                "fix or unset ssh.strictHostKeyChecking in system config ('libra config set --system ssh.strictHostKeyChecking <ask|yes|accept-new|no>')"
            }
        }
    }
}

/// Typed fail-closed error for `ssh.strictHostKeyChecking` resolution (ADR-SHK-02, SHK-04).
///
/// Deliberately omits raw config values, secrets, and raw private filesystem
/// paths while preserving the config key, identifiable scope/source, and an
/// actionable check/repair hint.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SshHostKeyPolicyError {
    #[error(
        "failed to read 'ssh.strictHostKeyChecking' from {scope}; {hint}",
        scope = .scope.label(),
        hint = .scope.repair_hint(true)
    )]
    ReadFailed { scope: SshPolicyScope },
    #[error(
        "invalid value for 'ssh.strictHostKeyChecking' in {scope} (expected 'ask', 'yes', 'accept-new', or 'no'); {hint}",
        scope = .scope.label(),
        hint = .scope.repair_hint(false)
    )]
    InvalidValue { scope: SshPolicyScope },
}

impl SshHostKeyPolicyError {
    pub(crate) fn key(&self) -> &'static str {
        SSH_STRICT_HOST_KEY_CHECKING_KEY
    }

    pub(crate) fn hint(&self) -> &'static str {
        match self {
            Self::ReadFailed { scope } => scope.repair_hint(true),
            Self::InvalidValue { scope } => scope.repair_hint(false),
        }
    }

    pub(crate) fn to_cli_error(&self) -> CliError {
        match self {
            Self::ReadFailed { .. } => CliError::fatal(self.to_string())
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint(self.hint()),
            Self::InvalidValue { .. } => CliError::fatal(self.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(self.hint()),
        }
    }
}

/// Typed error returned when initializing a [`RemoteClient`] from a remote spec
/// so callers preserve SSH host-key policy configuration errors instead of
/// misclassifying them as malformed remote URLs (ADR-SHK-02, SHK-04).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RemoteClientInitError {
    #[error("{0}")]
    SshHostKeyPolicy(#[from] SshHostKeyPolicyError),
    #[error("{0}")]
    InvalidSpec(String),
}

/// Shared mapping from `FetchError::ConfigRead` to `CliError`, preserving
/// typed `ssh.strictHostKeyChecking` read/invalid-value classification and hint
/// across `fetch` and `clone`.
pub(crate) fn map_fetch_config_read_error(key: &str, message: &str, rendered: String) -> CliError {
    if key == SSH_STRICT_HOST_KEY_CHECKING_KEY {
        let is_invalid = message.starts_with("invalid value for 'ssh.strictHostKeyChecking'");
        let code = if is_invalid {
            StableErrorCode::CliInvalidArguments
        } else {
            StableErrorCode::IoReadFailed
        };
        let hint = if message.contains("LIBRA_SSH_STRICT_HOST_KEY_CHECKING") {
            SshPolicyScope::Env.repair_hint(!is_invalid)
        } else if message.contains("command-line (-c)") {
            SshPolicyScope::CliOverride.repair_hint(!is_invalid)
        } else if message.contains("local repository config") {
            SshPolicyScope::Local.repair_hint(!is_invalid)
        } else if message.contains("global config") {
            SshPolicyScope::Global.repair_hint(!is_invalid)
        } else if message.contains("system config") {
            SshPolicyScope::System.repair_hint(!is_invalid)
        } else {
            "inspect or fix ssh.strictHostKeyChecking in your Libra configuration"
        };
        return CliError::fatal(message.to_string())
            .with_stable_code(code)
            .with_hint(hint);
    }
    CliError::fatal(rendered).with_stable_code(StableErrorCode::IoReadFailed)
}

pub(crate) enum RemoteClient {
    Http(HttpsClient),
    Local(LocalClient),
    Git(GitClient),
    Ssh(SshClient),
    Bundle(BundleClient),
}

impl RemoteClient {
    /// Create a `RemoteClient` from a URL spec, optionally providing the
    /// logical remote name so that vault-backed SSH keys can be resolved
    /// via `vault.ssh.<remote>.privkey`.
    /// Create a `RemoteClient` from a URL spec, optionally attaching an
    /// interactive host-key confirmation to the SSH transport (HKT-02).
    ///
    /// The logical remote name is used to resolve vault-backed SSH keys
    /// (`vault.ssh.<remote>.privkey`).
    pub(crate) async fn from_spec_with_remote_and_confirmation(
        spec: &str,
        remote: Option<&str>,
        host_key_confirmation: Option<HostKeyConfirmation>,
    ) -> Result<Self, RemoteClientInitError> {
        // ADR-I1048-01: intercept `ext::` before `is_ssh_spec` so denied or
        // external specs never fall through to SCP-style SSH (`host=ext`).
        if crate::internal::protocol::allow_policy::is_ext_spec(spec) {
            let local_target = if util::try_get_storage_path(None).is_ok() {
                crate::internal::config::LocalIdentityTarget::CurrentRepo
            } else {
                crate::internal::config::LocalIdentityTarget::None
            };
            match crate::internal::protocol::allow_policy::evaluate_ext_policy(local_target).await {
                Ok(crate::internal::protocol::allow_policy::ProtocolPolicyDecision::Deny) => {
                    return Err(RemoteClientInitError::InvalidSpec(
                        "transport 'ext' not allowed".to_string(),
                    ));
                }
                Ok(crate::internal::protocol::allow_policy::ProtocolPolicyDecision::Allow) => {
                    let client = SshClient::from_ext_spec(spec)
                        .map_err(RemoteClientInitError::InvalidSpec)?;
                    return Ok(Self::Ssh(client));
                }
                Err(err) => return Err(RemoteClientInitError::InvalidSpec(err.to_string())),
            }
        }

        // Check for SSH-style URLs first (before Url::parse which doesn't handle SCP-style)
        if is_ssh_spec(spec) {
            let client = configure_ssh_client(
                SshClient::from_ssh_spec(spec).map_err(RemoteClientInitError::InvalidSpec)?,
                remote,
                host_key_confirmation,
            )
            .await?;
            return Ok(Self::Ssh(client));
        }

        #[cfg(windows)]
        {
            let bytes = spec.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                return local_or_bundle_client(
                    trim_trailing_local_separators(PathBuf::from(spec)),
                    spec,
                )
                .map_err(RemoteClientInitError::InvalidSpec);
            }
        }

        if let Ok(mut url) = Url::parse(spec) {
            // Convert Windows path like "D:\test\1" to "file:///d:/test/1"
            if url.scheme().len() == 1 {
                url = Url::parse(&format!("file:///{}:{}", url.scheme(), url.path())).map_err(
                    |_| {
                        RemoteClientInitError::InvalidSpec(format!(
                            "invalid Windows file url: {spec}"
                        ))
                    },
                )?;
            }
            match url.scheme() {
                "http" | "https" => Ok(Self::Http(HttpsClient::from_url(&url))),
                "file" => {
                    let path = url.to_file_path().map_err(|_| {
                        RemoteClientInitError::InvalidSpec(format!("invalid file url: {spec}"))
                    })?;
                    let path = trim_trailing_local_separators(path);
                    local_or_bundle_client(path, spec).map_err(RemoteClientInitError::InvalidSpec)
                }
                "git" => {
                    if url.host_str().is_none() {
                        return Err(RemoteClientInitError::InvalidSpec(format!(
                            "invalid git url '{spec}': missing host"
                        )));
                    }
                    Ok(Self::Git(GitClient::from_url(&url)))
                }
                "ssh" => {
                    let client = configure_ssh_client(
                        SshClient::from_ssh_spec(spec)
                            .map_err(RemoteClientInitError::InvalidSpec)?,
                        remote,
                        host_key_confirmation,
                    )
                    .await?;
                    Ok(Self::Ssh(client))
                }
                other => Err(RemoteClientInitError::InvalidSpec(format!(
                    "unsupported remote scheme '{other}'"
                ))),
            }
        } else {
            local_or_bundle_client(trim_trailing_local_separators(PathBuf::from(spec)), spec)
                .map_err(RemoteClientInitError::InvalidSpec)
        }
    }
}

fn trim_trailing_local_separators(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy().into_owned();

    #[cfg(windows)]
    {
        let trimmed = raw.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            return if raw.is_empty() {
                PathBuf::new()
            } else {
                PathBuf::from(std::path::MAIN_SEPARATOR_STR)
            };
        }
        if trimmed.ends_with(':') {
            return PathBuf::from(format!("{trimmed}\\"));
        }
        PathBuf::from(trimmed)
    }

    #[cfg(not(windows))]
    {
        let trimmed = raw.trim_end_matches('/');
        let trimmed = if trimmed.is_empty() && !raw.is_empty() {
            "/"
        } else {
            trimmed
        };
        PathBuf::from(trimmed)
    }
}

/// A local filesystem spec is a Git/Libra repo first; otherwise a bundle file
/// (`<path>.bundle`, then `<path>`), matching git clone's recognition order.
fn local_or_bundle_client(path: PathBuf, spec: &str) -> Result<RemoteClient, String> {
    match LocalClient::from_path(&path) {
        Ok(client) => Ok(RemoteClient::Local(client)),
        Err(error) => {
            // Git falls back to `<path>.git` when the requested path itself is
            // not a repository (`git clone foo` finds the bare `foo.git`). Clone
            // normalizes remote specs with a trailing separator, so trim it
            // before appending the suffix.
            let trimmed = path.to_string_lossy();
            let trimmed = trimmed.trim_end_matches(['/', '\\']);
            let mut suffixed = std::ffi::OsString::from(trimmed);
            suffixed.push(".git");
            let suffixed = PathBuf::from(suffixed);
            if suffixed != path
                && let Ok(client) = LocalClient::from_path(&suffixed)
            {
                return Ok(RemoteClient::Local(client));
            }
            match BundleClient::open_resolved(&path) {
                Ok(client) => Ok(RemoteClient::Bundle(client)),
                Err(bundle_error) => {
                    if looks_like_missing_bundle(&path, spec) {
                        Err(format!("bundle file does not exist: {spec}"))
                    } else if path.is_file() {
                        Err(format!("invalid local repository '{spec}': {bundle_error}"))
                    } else {
                        Err(format!("invalid local repository '{spec}': {error}"))
                    }
                }
            }
        }
    }
}

impl RemoteClient {
    pub(crate) fn with_upload_pack(self, upload_pack: Option<String>) -> Self {
        match self {
            Self::Local(client) => Self::Local(client.with_upload_pack(upload_pack)),
            Self::Ssh(client) => Self::Ssh(client.with_upload_pack(upload_pack)),
            other => other,
        }
    }

    pub(crate) fn with_network_timeouts(
        self,
        connect_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<Self, String> {
        match self {
            Self::Http(client) => Ok(Self::Http(
                client.with_timeouts(connect_timeout, idle_timeout)?,
            )),
            Self::Ssh(client) => Ok(Self::Ssh(client.with_idle_timeout(idle_timeout))),
            Self::Git(client) => Ok(Self::Git(
                client.with_network_timeouts(connect_timeout, idle_timeout),
            )),
            // Local remotes read from disk — no network timeouts apply.
            other => Ok(other),
        }
    }

    /// Apply the connect/idle timeouts resolved from the environment, config, and
    /// built-in defaults for this remote. A no-op for local remotes.
    pub(crate) async fn with_resolved_fetch_timeouts(
        self,
        remote: Option<&str>,
    ) -> Result<Self, String> {
        let is_local = matches!(self, Self::Local(_) | Self::Bundle(_));
        if is_local {
            return Ok(self);
        }
        let connect = resolve_fetch_timeout(
            remote,
            "connectTimeout",
            "LIBRA_FETCH_CONNECT_TIMEOUT_MS",
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
        )
        .await;
        let idle = resolve_fetch_timeout(
            remote,
            "idleTimeout",
            "LIBRA_FETCH_IDLE_TIMEOUT_MS",
            Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
        )
        .await;
        let first_byte = resolve_fetch_timeout(
            remote,
            "firstByteTimeout",
            "LIBRA_FETCH_FIRST_BYTE_TIMEOUT_MS",
            Duration::from_secs(DEFAULT_FIRST_BYTE_TIMEOUT_SECS),
        )
        .await;
        let client = self.with_network_timeouts(connect, idle)?;
        // The first-byte timeout only applies to the git:// path today; http/ssh
        // bound the first response through their own read timeouts.
        Ok(match client {
            Self::Git(git) => Self::Git(git.with_first_byte_timeout(first_byte)),
            other => other,
        })
    }

    pub(crate) async fn discovery_reference(
        &self,
        service: ServiceType,
    ) -> Result<DiscoveryResult, GitError> {
        match self {
            RemoteClient::Http(client) => client.discovery_reference(service).await,
            RemoteClient::Local(client) => client.discovery_reference(service).await,
            RemoteClient::Git(client) => client.discovery_reference(service).await,
            RemoteClient::Ssh(client) => client.discovery_reference(service).await,
            RemoteClient::Bundle(client) => client.discovery_reference(service).await,
        }
    }

    /// Negotiate the protocol v2 `bundle-uri` command on remotes that support it
    /// (`CFP-01` / `DEFER-CLN-06`).
    pub(crate) async fn fetch_bundle_uri_list(&self) -> Result<Vec<(String, String)>, GitError> {
        match self {
            RemoteClient::Http(client) => client.fetch_bundle_uri_list().await,
            _ => Err(GitError::NetworkError(
                "protocol v2 bundle-uri command requires an HTTP(S) remote".to_string(),
            )),
        }
    }

    /// Send a caller-built upload-pack request (HTTP or SSH only).
    pub(crate) async fn upload_pack_raw(&self, body: bytes::Bytes) -> Result<FetchStream, IoError> {
        match self {
            RemoteClient::Http(client) => client.post_upload_pack(body).await,
            RemoteClient::Ssh(client) => client.upload_pack_raw(body).await,
            _ => Err(IoError::other(
                "a raw upload-pack request needs an HTTP(S) or SSH remote",
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_objects(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        unshallow: bool,
        advertised_capabilities: &[String],
        expected_shallow_boundaries: &[String],
        version: ProtocolVersion,
        hash_kind: HashKind,
        filter: Option<ObjectFilter>,
    ) -> Result<FetchStream, IoError> {
        let filter_spec = filter.as_ref().map(ObjectFilter::config_value);
        match self {
            RemoteClient::Http(client) => {
                client
                    .fetch_objects_with_capabilities_and_filter(
                        have,
                        want,
                        shallow,
                        depth,
                        advertised_capabilities,
                        version,
                        hash_kind,
                        filter_spec.as_deref(),
                    )
                    .await
            }
            RemoteClient::Local(client) => {
                client
                    .fetch_objects_with_unshallow(have, want, shallow, depth, unshallow, filter)
                    .await
            }
            RemoteClient::Git(client) => {
                client
                    .fetch_objects_with_expected_shallow_boundaries_and_filter(
                        have,
                        want,
                        shallow,
                        depth,
                        Some(expected_shallow_boundaries),
                        filter_spec.as_deref(),
                    )
                    .await
            }
            RemoteClient::Ssh(client) => {
                client
                    .fetch_objects_with_expected_shallow_boundaries_and_filter(
                        have,
                        want,
                        shallow,
                        depth,
                        Some(expected_shallow_boundaries),
                        filter_spec.as_deref(),
                    )
                    .await
            }
            RemoteClient::Bundle(client) => client.fetch_objects(have, want, shallow, depth).await,
        }
    }
}

const SSH_KEY_TEMP_FILE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

async fn configure_ssh_client(
    mut client: SshClient,
    remote: Option<&str>,
    host_key_confirmation: Option<HostKeyConfirmation>,
) -> Result<SshClient, RemoteClientInitError> {
    if let Err(error) = cleanup_expired_vault_ssh_temp_files() {
        tracing::warn!("failed to clean up expired SSH key temp files: {error}");
    }
    if let Some(mode) = load_ssh_host_key_checking_mode().await? {
        client = client
            .with_strict_host_key_checking(mode)
            .map_err(RemoteClientInitError::InvalidSpec)?;
    }
    if let Some(confirmation) = host_key_confirmation {
        client = client.with_host_key_confirmation(confirmation);
    }
    // Try to load vault SSH key for authentication.
    // Priority:
    // 1. vault.ssh.<remote>.privkey (vault-encrypted, decrypted to temp file)
    // 2. Legacy filesystem path ~/.libra/ssh-keys/<repo-id>/id_ed25519
    // 3. No explicit key (fall back to system default SSH agent/keys)
    if let Some(key_file) = try_load_vault_ssh_key_for_remote(remote)
        .await
        .map_err(RemoteClientInitError::InvalidSpec)?
    {
        client = client.with_temp_key_file(key_file);
    } else if let Some(key_path) = try_load_legacy_ssh_key_path().await {
        client = client.with_key_path(key_path);
    }
    Ok(client)
}

/// Try to load SSH private key for a specific remote from vault config.
///
/// Reads `vault.ssh.<remote>.privkey` from config, decrypts it, writes
/// to a secure temporary file, and keeps that file alive for the lifetime
/// of the SSH client. On abnormal process termination, the 24h GC pass will
/// clean up stale `.tmp` files under `~/.libra/tmp/`.
async fn try_load_vault_ssh_key_for_remote(
    remote: Option<&str>,
) -> Result<Option<tempfile::NamedTempFile>, String> {
    let Some(remote) = remote else {
        return Ok(None);
    };

    // Only try vault key lookup inside a Libra repository.
    if try_get_storage_path(None).is_err() {
        return Ok(None);
    }

    let privkey_key = format!("vault.ssh.{remote}.privkey");
    let Some(entry) = load_config_entry(&privkey_key).await? else {
        return Ok(None);
    };

    if !entry.encrypted {
        return Err(format!(
            "vault SSH private key '{privkey_key}' must be encrypted"
        ));
    }

    // Decrypt the private key using the vault unseal key.
    let unseal_key = load_unseal_key()
        .await
        .ok_or_else(|| format!("failed to load vault unseal key for remote '{remote}'"))?;
    let ciphertext = hex::decode(&entry.value)
        .map_err(|e| format!("failed to decode vault SSH private key '{privkey_key}': {e}"))?;
    let private_key = decrypt_token(&unseal_key, &ciphertext)
        .map_err(|e| format!("failed to decrypt vault SSH private key '{privkey_key}': {e}"))?;

    // Write to a secure temporary file in ~/.libra/tmp/
    let tmp_dir = ensure_vault_ssh_tmp_dir()?;
    let mut tmp_file = tempfile::Builder::new()
        .prefix("ssh-key-")
        .suffix(".tmp")
        .tempfile_in(&tmp_dir)
        .map_err(|e| {
            format!(
                "failed to create temporary SSH key file in '{}': {e}",
                tmp_dir.display()
            )
        })?;
    tmp_file.write_all(private_key.as_bytes()).map_err(|e| {
        format!(
            "failed to write temporary SSH key file '{}': {e}",
            tmp_file.path().display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp_file.path(), std::fs::Permissions::from_mode(0o600)).map_err(
            |e| {
                format!(
                    "failed to set permissions on temporary SSH key file '{}': {e}",
                    tmp_file.path().display()
                )
            },
        )?;
    }

    Ok(Some(tmp_file))
}

/// Load a full config entry (including the `encrypted` flag) without blocking
/// the runtime worker that returns connections to the shared SQLite pool.
async fn load_config_entry(dotted_key: &str) -> Result<Option<ConfigKvEntry>, String> {
    use crate::internal::config::ConfigKv;

    ConfigKv::get_best_effort(dotted_key)
        .await
        .map_err(|e| format!("failed to read config key '{dotted_key}': {e}"))
}

fn resolve_home_directory() -> Result<PathBuf, String> {
    crate::utils::util::home_dir().ok_or_else(|| "cannot determine home directory".to_string())
}

fn ensure_vault_ssh_tmp_dir() -> Result<PathBuf, String> {
    let home = resolve_home_directory()?;
    let tmp_dir = home.join(".libra").join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| {
        format!(
            "failed to create SSH temp directory '{}': {e}",
            tmp_dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |e| {
                format!(
                    "failed to set permissions on SSH temp directory '{}': {e}",
                    tmp_dir.display()
                )
            },
        )?;
    }
    Ok(tmp_dir)
}

fn cleanup_expired_vault_ssh_temp_files() -> Result<usize, String> {
    let home = match crate::utils::util::home_dir() {
        Some(home) => home,
        None => return Ok(0),
    };
    cleanup_expired_vault_ssh_temp_files_in(&home.join(".libra").join("tmp"), SystemTime::now())
}

fn cleanup_expired_vault_ssh_temp_files_in(
    tmp_dir: &Path,
    now: SystemTime,
) -> Result<usize, String> {
    if !tmp_dir.exists() {
        return Ok(0);
    }

    let entries = fs::read_dir(tmp_dir).map_err(|e| {
        format!(
            "failed to read SSH temp directory '{}': {e}",
            tmp_dir.display()
        )
    })?;

    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|e| {
            format!(
                "failed to iterate SSH temp directory '{}': {e}",
                tmp_dir.display()
            )
        })?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to inspect SSH temp entry '{}': {e}", path.display()))?;
        if !file_type.is_file() {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("tmp") {
            continue;
        }

        let metadata = entry.metadata().map_err(|e| {
            format!(
                "failed to read metadata for SSH temp entry '{}': {e}",
                path.display()
            )
        })?;
        let modified = metadata.modified().map_err(|e| {
            format!(
                "failed to read modification time for SSH temp entry '{}': {e}",
                path.display()
            )
        })?;
        let age = now.duration_since(modified).unwrap_or_default();
        if age < SSH_KEY_TEMP_FILE_MAX_AGE {
            continue;
        }

        fs::remove_file(&path).map_err(|e| {
            format!(
                "failed to remove expired SSH temp file '{}': {e}",
                path.display()
            )
        })?;
        removed += 1;
    }

    Ok(removed)
}

/// Try to load SSH key from the legacy filesystem path
/// `~/.libra/ssh-keys/<repo-id>/id_ed25519`.
async fn try_load_legacy_ssh_key_path() -> Option<String> {
    // Only try vault key lookup inside a Libra repository.
    if try_get_storage_path(None).is_err() {
        return None;
    }

    let repo_id = load_config("libra", None, "repoid").await?;
    let home = crate::utils::util::home_dir()?;
    let key_path = home
        .join(".libra")
        .join("ssh-keys")
        .join(repo_id)
        .join("id_ed25519");

    if key_path.exists() {
        Some(key_path.to_string_lossy().to_string())
    } else {
        None
    }
}

fn normalize_ssh_policy_mode(mode: &str) -> Option<&'static str> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "ask" => Some("ask"),
        "yes" => Some("yes"),
        "accept-new" => Some("accept-new"),
        "no" => Some("no"),
        _ => None,
    }
}

fn resolve_global_config_path_strict() -> Result<Option<PathBuf>, SshHostKeyPolicyError> {
    if let Some(raw) = std::env::var_os("LIBRA_CONFIG_GLOBAL_DB")
        && !raw.is_empty()
    {
        return Ok(Some(PathBuf::from(raw)));
    }
    let Some(dir) = crate::internal::config::global_config_dir() else {
        return Ok(None);
    };
    let new_path = dir.join("config.db");
    match new_path.try_exists() {
        Ok(true) => Ok(Some(new_path)),
        Ok(false) => {
            let Some(legacy_path) = crate::internal::config::legacy_global_config_path() else {
                return Ok(Some(new_path));
            };
            match legacy_path.try_exists() {
                Ok(true) => Ok(Some(legacy_path)),
                Ok(false) => Ok(Some(new_path)),
                Err(_) => Err(SshHostKeyPolicyError::ReadFailed {
                    scope: SshPolicyScope::Global,
                }),
            }
        }
        Err(_) => Err(SshHostKeyPolicyError::ReadFailed {
            scope: SshPolicyScope::Global,
        }),
    }
}

fn resolve_system_config_path_strict() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LIBRA_CONFIG_SYSTEM_DB") {
        return Some(PathBuf::from(path));
    }
    Some(crate::storage::config_store::default_system_config_db_path())
}

/// Fail-closed cascade resolver for `ssh.strictHostKeyChecking` taking explicit
/// environment input and database sources (ADR-SHK-02, SHK-04).
///
/// Precedence (highest first):
/// 1. non-empty `LIBRA_SSH_STRICT_HOST_KEY_CHECKING`
/// 2. `-c` command-line override
/// 3. local repository config (if in a repository)
/// 4. global config
/// 5. system config
/// 6. unset -> `Ok(None)` (`SshClient` default `ask`)
///
/// Both config read failures and invalid policy values fail closed with a typed
/// [`SshHostKeyPolicyError`] naming `ssh.strictHostKeyChecking`, the failing
/// scope/source, and an actionable hint; neither falls back to `ask`.
async fn load_ssh_host_key_checking_mode_from_sources(
    env_value: Option<&str>,
    sources: crate::internal::config::ProtocolPolicyConfigSources<'_>,
) -> Result<Option<String>, SshHostKeyPolicyError> {
    use crate::internal::config::{
        LocalIdentityTarget, ProtocolPolicyConfigSources, current_cli_config_override_last,
        read_protocol_policy_config_value_strict_from_sources,
    };

    if let Some(raw) = env_value {
        let mode = raw.trim();
        if !mode.is_empty() {
            let normalized =
                normalize_ssh_policy_mode(mode).ok_or(SshHostKeyPolicyError::InvalidValue {
                    scope: SshPolicyScope::Env,
                })?;
            return Ok(Some(normalized.to_string()));
        }
    }

    if let Some(entry) = current_cli_config_override_last(SSH_STRICT_HOST_KEY_CHECKING_KEY) {
        let normalized =
            normalize_ssh_policy_mode(&entry.value).ok_or(SshHostKeyPolicyError::InvalidValue {
                scope: SshPolicyScope::CliOverride,
            })?;
        return Ok(Some(normalized.to_string()));
    }

    if !matches!(sources.local, LocalIdentityTarget::None) {
        let local_sources = ProtocolPolicyConfigSources {
            local: sources.local,
            global: None,
            system: None,
        };
        match read_protocol_policy_config_value_strict_from_sources(
            local_sources,
            SSH_STRICT_HOST_KEY_CHECKING_KEY,
        )
        .await
        {
            Ok(Some(raw)) => {
                let normalized =
                    normalize_ssh_policy_mode(&raw).ok_or(SshHostKeyPolicyError::InvalidValue {
                        scope: SshPolicyScope::Local,
                    })?;
                return Ok(Some(normalized.to_string()));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    "fail-closed ssh.strictHostKeyChecking read error in local scope: {error:#}"
                );
                return Err(SshHostKeyPolicyError::ReadFailed {
                    scope: SshPolicyScope::Local,
                });
            }
        }
    }

    if let Some(global) = sources.global {
        let global_sources = ProtocolPolicyConfigSources {
            local: LocalIdentityTarget::None,
            global: Some(global),
            system: None,
        };
        match read_protocol_policy_config_value_strict_from_sources(
            global_sources,
            SSH_STRICT_HOST_KEY_CHECKING_KEY,
        )
        .await
        {
            Ok(Some(raw)) => {
                let normalized =
                    normalize_ssh_policy_mode(&raw).ok_or(SshHostKeyPolicyError::InvalidValue {
                        scope: SshPolicyScope::Global,
                    })?;
                return Ok(Some(normalized.to_string()));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    "fail-closed ssh.strictHostKeyChecking read error in global scope: {error:#}"
                );
                return Err(SshHostKeyPolicyError::ReadFailed {
                    scope: SshPolicyScope::Global,
                });
            }
        }
    }

    if let Some(system) = sources.system {
        let system_sources = ProtocolPolicyConfigSources {
            local: LocalIdentityTarget::None,
            global: None,
            system: Some(system),
        };
        match read_protocol_policy_config_value_strict_from_sources(
            system_sources,
            SSH_STRICT_HOST_KEY_CHECKING_KEY,
        )
        .await
        {
            Ok(Some(raw)) => {
                let normalized =
                    normalize_ssh_policy_mode(&raw).ok_or(SshHostKeyPolicyError::InvalidValue {
                        scope: SshPolicyScope::System,
                    })?;
                return Ok(Some(normalized.to_string()));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(
                    "fail-closed ssh.strictHostKeyChecking read error in system scope: {error:#}"
                );
                return Err(SshHostKeyPolicyError::ReadFailed {
                    scope: SshPolicyScope::System,
                });
            }
        }
    }

    Ok(None)
}

/// Load host key checking mode from env/config for SSH transport (ADR-HKT-02, ADR-SHK-02).
async fn load_ssh_host_key_checking_mode() -> Result<Option<String>, SshHostKeyPolicyError> {
    let env_raw = std::env::var("LIBRA_SSH_STRICT_HOST_KEY_CHECKING").ok();
    // Short-circuit on non-empty env var before touching global/system paths.
    if let Some(raw) = env_raw.as_deref()
        && !raw.trim().is_empty()
    {
        let normalized =
            normalize_ssh_policy_mode(raw).ok_or(SshHostKeyPolicyError::InvalidValue {
                scope: SshPolicyScope::Env,
            })?;
        return Ok(Some(normalized.to_string()));
    }

    // Check CLI override and local repository scope before inspecting global/system paths,
    // so a valid higher-precedence value shadows an unreadable lower scope.
    use crate::internal::config::{
        LocalIdentityTarget, ProtocolPolicyConfigSources, current_cli_config_override_last,
    };
    if let Some(entry) = current_cli_config_override_last(SSH_STRICT_HOST_KEY_CHECKING_KEY) {
        let normalized =
            normalize_ssh_policy_mode(&entry.value).ok_or(SshHostKeyPolicyError::InvalidValue {
                scope: SshPolicyScope::CliOverride,
            })?;
        return Ok(Some(normalized.to_string()));
    }

    let local_only = ProtocolPolicyConfigSources {
        local: LocalIdentityTarget::CurrentRepo,
        global: None,
        system: None,
    };
    if let Some(local_mode) = load_ssh_host_key_checking_mode_from_sources(None, local_only).await?
    {
        return Ok(Some(local_mode));
    }

    let global_path = resolve_global_config_path_strict()?;
    let system_path = resolve_system_config_path_strict();
    load_ssh_host_key_checking_mode_from_sources(
        None,
        ProtocolPolicyConfigSources {
            local: LocalIdentityTarget::None,
            global: global_path.as_deref(),
            system: system_path.as_deref(),
        },
    )
    .await
}

/// Default connect timeout for a network fetch (seconds).
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 30;
/// Default idle (per-read) timeout for a network fetch (seconds).
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
/// Default first-byte timeout for a network fetch (seconds) — the wait from
/// sending the `want` list to the first `NAK` / pack byte.
const DEFAULT_FIRST_BYTE_TIMEOUT_SECS: u64 = 30;

/// Resolve one fetch timeout, in precedence order:
///   1. the `LIBRA_FETCH_*_MS` environment variable (milliseconds);
///   2. the `fetch.<remote>.<key>` then `fetch.<key>` config value (whole seconds);
///   3. the supplied built-in default.
///
/// An unparseable OR non-positive (`0`) value at any source is ignored — it
/// falls through to the *next* source (not straight to the default) — so a typo
/// or a `0` can never leave a fetch with a zero-duration timeout, and a bad
/// remote-scoped value never masks a valid un-scoped `fetch.<key>`.
async fn resolve_fetch_timeout(
    remote: Option<&str>,
    config_key: &str,
    env_var: &str,
    default: Duration,
) -> Duration {
    // A whole-seconds config value is valid only when it parses AND is positive.
    let parse_secs = |raw: Option<String>| -> Option<Duration> {
        raw.and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
    };

    // 1. env (milliseconds).
    if let Ok(raw) = std::env::var(env_var)
        && let Ok(ms) = raw.trim().parse::<u64>()
        && ms > 0
    {
        return Duration::from_millis(ms);
    }
    // 2. remote-scoped config `fetch.<remote>.<key>` (seconds), validated on its own.
    if let Some(remote) = remote
        && let Some(duration) = parse_secs(load_config("fetch", Some(remote), config_key).await)
    {
        return duration;
    }
    // 3. un-scoped config `fetch.<key>` (seconds).
    if let Some(duration) = parse_secs(load_config("fetch", None, config_key).await) {
        return duration;
    }
    default
}

async fn load_config(configuration: &str, name: Option<&str>, key: &str) -> Option<String> {
    use crate::internal::config::ConfigKv;

    let dotted_key = match name {
        Some(n) => format!("{configuration}.{n}.{key}"),
        None => format!("{configuration}.{key}"),
    };

    // Await on the caller's runtime: blocking a worker can strand the task
    // returning the cached pool's only connection (see internal::db).
    // Preserve best-effort configuration when an enclosing repo is unusable.
    match ConfigKv::get_best_effort(&dotted_key).await {
        Ok(entry) => entry.map(|e| e.value),
        Err(err) => {
            tracing::debug!("skipping config read for '{dotted_key}': {err}");
            None
        }
    }
}

#[derive(Parser, Debug, Clone)]
#[command(after_help = FETCH_EXAMPLES)]
pub struct FetchArgs {
    /// Repository to fetch from
    pub repository: Option<String>,

    /// Source ref or `<src>:<dst>` mapping to fetch. May be repeated: every
    /// listed refspec is fetched and recorded in `FETCH_HEAD` in order.
    #[clap(requires("repository"))]
    pub refspecs: Vec<String>,

    /// Fetch all remotes.
    #[clap(long, short, overrides_with = "no_all", conflicts_with("repository"))]
    pub all: bool,

    /// Undo a previous `--all` (and ignore `fetch.all`), fetching the default
    /// remote instead.
    #[clap(long, overrides_with = "all")]
    pub no_all: bool,

    /// Treat every positional argument as a remote name (Git's `--multiple`):
    /// each listed remote is fetched in order.
    #[clap(long, short = 'm')]
    pub multiple: bool,

    /// Accepted for Git parity: Libra fetches the listed remotes serially. `0`
    /// resolves to the CPU count, an absent or negative value to 1; the value
    /// only shapes the `GIT_TRACE` line.
    #[clap(long, short = 'j', value_name = "N")]
    pub jobs: Option<String>,

    /// Limit fetching to the specified number of commits from the tip of each remote branch
    #[clap(long, value_name = "N")]
    pub depth: Option<usize>,

    /// Show what would be fetched without downloading objects or writing any
    /// refs, reflog, FETCH_HEAD, or shallow metadata.
    #[clap(long = "dry-run")]
    pub dry_run: bool,

    /// Do not write `FETCH_HEAD` after the fetch, matching
    /// `git fetch --no-write-fetch-head`: update objects and refs but leave
    /// `FETCH_HEAD` untouched. `--dry-run` always implies this.
    #[clap(long = "no-write-fetch-head", overrides_with = "write_fetch_head")]
    pub no_write_fetch_head: bool,

    /// Undo a previous `--no-write-fetch-head` (the last flag wins); still
    /// ignored under `--dry-run`.
    #[clap(long = "write-fetch-head", overrides_with = "no_write_fetch_head")]
    pub write_fetch_head: bool,

    /// Append fetched ref records to `.libra/FETCH_HEAD` instead of overwriting
    /// it. Long-only: `-a` is reserved for `--all` (Git's `-a` is `--append`).
    #[clap(long)]
    pub append: bool,

    /// Print extra diagnostics (the remote being contacted) to stderr, leaving
    /// the stdout result contract unchanged.
    #[clap(long, short = 'v')]
    pub verbose: bool,

    /// Print a machine-readable, single-space-separated line per ref update:
    /// `<flag> <old-oid> <new-oid> <local-ref>`. Mutually exclusive with `--json`.
    #[clap(long, overrides_with = "no_porcelain")]
    pub porcelain: bool,

    /// Undo an earlier `--porcelain`, restoring the human report (last one wins).
    #[clap(long = "no-porcelain", overrides_with = "porcelain")]
    pub no_porcelain: bool,

    /// Allow updates that are not fast-forward and overwrite (clobber) a local
    /// tag that points elsewhere. Without it, conflicting tags are kept.
    #[clap(long, short = 'f')]
    pub force: bool,

    /// Rewrite refspec destinations below `refs/prefetch/`, ignoring
    /// destination-less and tag-source refspecs while preserving negatives.
    #[clap(long)]
    pub prefetch: bool,

    /// Fetch every tag from the remote into `refs/tags/*` (in addition to the
    /// selected branches). Overrides the default auto-follow and
    /// `remote.<name>.tagOpt`.
    #[clap(long, overrides_with = "no_tags")]
    pub tags: bool,

    /// After a successful fetch of a single branch source from a named remote,
    /// set the current branch's upstream (`branch.<name>.remote` /
    /// `branch.<name>.merge`) to that remote and branch. The remote is written
    /// as the configured name, or as the URL when the remote was given as a URL.
    #[clap(long = "set-upstream")]
    pub set_upstream: bool,

    /// Allow an explicit refspec to update the currently checked-out branch
    /// (`fetch <remote> <src>:<head>`), matching Git's `--update-head-ok`.
    #[clap(long = "update-head-ok")]
    pub update_head_ok: bool,

    /// Replace the configured `remote.<name>.fetch` mapping used to derive the
    /// tracking destination for a command-line refspec. An empty value
    /// (`--refmap=`) updates no tracking ref (FETCH_HEAD only). Requires a
    /// command-line refspec.
    #[clap(long = "refmap", value_name = "REFSPEC")]
    pub refmap: Option<String>,

    /// Atomically update all fetched refs: any rejected (non-fast-forward)
    /// update rolls back every ref, reflog, and FETCH_HEAD write. Libra's fetch
    /// already updates refs in a single transaction, so this is accepted for
    /// git parity and asserts the all-or-nothing behaviour.
    #[clap(long = "atomic")]
    pub atomic: bool,

    /// Prune local tags that the remote no longer advertises. Only effective
    /// together with `--prune` (or the `fetch.prune` / `remote.<name>.prune`
    /// config defaults); ignored when an explicit refspec is given.
    #[clap(long = "prune-tags", short = 'P')]
    pub prune_tags: bool,

    /// Restrict the negotiation `have` set to commits reachable from the given
    /// commit or ref (repeatable). Avoids sending irrelevant have refs; the
    /// local transport computes the object difference from the narrowed set.
    #[clap(long = "negotiation-tip", value_name = "COMMIT")]
    pub negotiation_tip: Vec<String>,

    /// Convert a shallow repository to a complete one: fetch the full history
    /// and drop the shallow boundary records. A local Libra source is refused
    /// (D20); a repository without shallow history errors (Git parity).
    #[clap(long = "unshallow")]
    pub unshallow: bool,

    /// Do not fetch any tags (not even tags reachable from fetched commits).
    /// Overrides the default auto-follow and an earlier `--tags`.
    #[clap(long = "no-tags", overrides_with = "tags")]
    pub no_tags: bool,

    /// Do not run the `gc --auto` maintenance pass after fetching. Without it a
    /// successful, non-dry-run fetch triggers the same decision as `libra gc
    /// --auto` once the command's maintenance lock is released.
    #[clap(long = "no-auto-gc")]
    pub no_auto_gc: bool,

    /// Do not show the progress meter (the "Receiving objects" spinner /
    /// remote progress) on stderr, matching `git fetch --no-progress`.
    #[clap(long = "no-progress")]
    pub no_progress: bool,

    /// After the fetch, delete any remote-tracking ref under
    /// `refs/remotes/<remote>/*` that the remote no longer advertises (a
    /// `refs/heads/*` or `refs/mr/*` ref). Reuses `remote prune`'s stale
    /// classification. With `--dry-run`, the stale refs are reported but not
    /// deleted. Mutually exclusive with `--no-prune` on a last-one-wins basis
    /// (matching Git). Overrides the `remote.<name>.prune` and `fetch.prune`
    /// config defaults. Local branches, tags, and other remotes are never
    /// touched.
    #[clap(short = 'p', long = "prune", overrides_with = "no_prune")]
    pub prune: bool,

    /// Do not prune remote-tracking refs that no longer exist on the remote,
    /// overriding the `remote.<name>.prune` and `fetch.prune` config defaults
    /// (the built-in default is no pruning). When both flags are given, the
    /// last one on the command line wins (Git semantics).
    #[clap(long = "no-prune", overrides_with = "prune")]
    pub no_prune: bool,

    /// Also fetch the file-dependency graph (`refs/notes/deps`, lore.md 3.2) from
    /// the remote. Default OFF (Git never auto-fetches notes). v1 travels notes
    /// only from a local Libra source over the local protocol; a network or plain
    /// Git remote emits an honest "not supported yet" warning and fetches no
    /// graph (see `_compatibility.md` D17). Persist the opt-in per remote with
    /// `remote.<name>.fetchNotesDeps=true`.
    #[clap(long = "notes")]
    pub notes: bool,

    /// Omit objects from the fetched pack according to a partial-clone filter
    /// specification (for example `blob:none`, `blob:limit=<n>`, `tree:<depth>`,
    /// `object:type=<type>`, `sparse:oid=<spec>`, or `combine:<f1>+<f2>`).
    /// Can be repeated; repeated `--filter` flags combine cleanly.
    #[clap(long = "filter", value_name = "spec", action = clap::ArgAction::Append)]
    pub filter: Vec<String>,
}

/// How tags are handled for a fetch, resolved per-remote from CLI flags then
/// `remote.<name>.tagOpt` then the Git default (auto-follow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagFetchMode {
    /// Fetch no tags at all (`--no-tags` / `tagOpt = --no-tags`).
    NoTags,
    /// Auto-follow: persist tags whose objects/targets are present after the
    /// branch fetch (Git's default; `include-tag` brings annotated tag objects).
    AutoFollow,
    /// Fetch every advertised tag (`--tags` / `tagOpt = --tags`).
    All,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchRefUpdate {
    pub remote_ref: String,
    pub old_oid: Option<String>,
    pub new_oid: String,
    /// True when the update was not a fast-forward (a branch that moved
    /// non-linearly, or a tag that was force-clobbered).
    #[serde(default)]
    pub forced: bool,
}

/// A ref update rejected during fetch (non-fast-forward update, checked-out
/// branch destination without `--update-head-ok`, or conflicting tag without
/// `--force`), retained so `--porcelain` emits `! <old> <new> <ref>` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRefRejection {
    pub remote_ref: String,
    pub old_oid: Option<String>,
    pub new_oid: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchRepositoryResult {
    pub remote: String,
    pub url: String,
    /// Human-readable remote spelling for `From <remote>` and `FETCH_HEAD`
    /// descriptions: preserves CLI spelling (e.g. `.` or `../repo2`) for
    /// anonymous fetches and the redacted configured URL without `/.libra`.
    #[serde(skip)]
    display_remote: Option<String>,
    /// `.keep` sentinel pinning this fetch's pack until the caller records
    /// FETCH_HEAD (internal plumbing, never serialized). Release via
    /// [`FetchRepositoryResult::release_pack_pin`] AFTER the last root
    /// record for this fetch has landed.
    #[serde(skip)]
    pub pack_keep_sentinel: Option<std::path::PathBuf>,
    /// Clone-safe ownership of the pin lease. A second fetch of the same pack
    /// cannot reuse and then lose our shared `.keep` sentinel before both
    /// callers have recorded their roots.
    #[serde(skip)]
    pack_keep_lock: Option<Arc<Mutex<Option<PackKeepLease>>>>,
    pub refs_updated: Vec<FetchRefUpdate>,
    /// Ref updates refused during this fetch, surfaced by `--porcelain` as
    /// `! <old-oid> <new-oid> <local-ref>` before returning the error.
    #[serde(skip)]
    pub rejected: Vec<FetchRefRejection>,
    pub objects_fetched: usize,
    /// Bytes received in the fetch pack stream (the `.pack` payload size). Zero
    /// when nothing was transferred (already up to date / nothing to fetch).
    pub bytes_received: usize,
    /// Stale remote-tracking refs removed by `--prune`/`-p` (or, with
    /// `--dry-run`, the refs that *would* be removed). Empty unless pruning was
    /// requested. Serialized only when non-empty so a plain fetch keeps its
    /// original JSON shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned: Vec<FetchPruneEntry>,
    /// Every selected remote ref, including refs that were already up to date.
    /// Git records these in FETCH_HEAD even when no local destination moved.
    #[serde(skip)]
    fetch_head_records: Vec<FetchHeadRecord>,
    /// `(source_ref, destination_ref)` pairs for planned tracking updates
    /// (`plan.update_tracking == true`), used by `pull -v` (`= [up to date]`)
    /// and configured-remote branch resolution (`DEFER-PL-07`/`DEFER-PL-10`).
    #[serde(skip)]
    tracked_ref_mappings: Vec<(String, String)>,
}

impl FetchRepositoryResult {
    /// A result for a clone that borrowed every object from a `--reference`
    /// store instead of transferring anything.
    pub fn borrowed(remote: String, url: String) -> Self {
        let display_remote = Some(format_display_remote(&url));
        Self {
            remote,
            url,
            display_remote,
            pack_keep_sentinel: None,
            pack_keep_lock: None,
            refs_updated: Vec::new(),
            rejected: Vec::new(),
            objects_fetched: 0,
            bytes_received: 0,
            pruned: Vec::new(),
            fetch_head_records: Vec::new(),
            tracked_ref_mappings: Vec::new(),
        }
    }

    fn display_remote(&self) -> &str {
        self.display_remote.as_deref().unwrap_or(&self.url)
    }

    pub(crate) fn display_remote_name(&self) -> &str {
        self.display_remote()
    }

    pub(crate) fn direct_fetch_head_lines(&self) -> Vec<String> {
        self.fetch_head_records
            .iter()
            .filter(|record| !record.wrote_local_ref)
            .map(format_fetch_head_plan_line)
            .collect()
    }

    pub(crate) fn ref_update_lines(&self) -> Vec<String> {
        self.refs_updated
            .iter()
            .map(format_fetch_ref_update_line)
            .collect()
    }

    pub(crate) fn verbose_up_to_date_lines(&self) -> Vec<String> {
        self.tracked_ref_mappings
            .iter()
            .filter(|(_, dst)| !self.refs_updated.iter().any(|u| u.remote_ref == *dst))
            .map(|(src_ref, dst_ref)| {
                let src = src_ref
                    .strip_prefix("refs/heads/")
                    .or_else(|| src_ref.strip_prefix("refs/tags/"))
                    .unwrap_or(src_ref);
                let dst = dst_ref
                    .strip_prefix("refs/remotes/")
                    .or_else(|| dst_ref.strip_prefix("refs/tags/"))
                    .unwrap_or(dst_ref);
                format!(" = {:<17} {:<10} -> {dst}", "[up to date]", src)
            })
            .collect()
    }

    pub(crate) fn resolved_tracking_target(&self, source_ref: &str) -> Option<String> {
        self.tracked_ref_mappings
            .iter()
            .find(|(src, _)| src == source_ref)
            .map(|(_, dst)| dst.clone())
    }

    pub(crate) fn first_tracked_destination(&self) -> Option<&str> {
        self.tracked_ref_mappings
            .first()
            .map(|(_, dst)| dst.as_str())
    }

    pub(crate) fn has_merge_candidates(&self) -> bool {
        self.fetch_head_records
            .iter()
            .any(|record| record.merge_candidate)
    }

    /// Release the fetch pack's `.keep` pin — call ONLY after the caller has
    /// recorded every root for this fetch (refs/tags inside `run_fetch`,
    /// plus FETCH_HEAD where the surface writes one). Idempotent.
    pub fn release_pack_pin(&self) {
        if let Some(lock) = &self.pack_keep_lock {
            let mut held = match lock.lock() {
                Ok(held) => held,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(lease) = held.take() {
                if let Some(keep) = &lease.owned_sentinel
                    && let Err(source) = fs::remove_file(keep)
                    && source.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(path = %keep.display(), %source, "failed to release fetch pack pin");
                }
                drop(lease);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchHeadRecord {
    oid: String,
    source_ref: String,
    merge_candidate: bool,
    /// True when this record updates a local ref destination (configured
    /// tracking ref or explicit `<src>:<dst>` refspec); false when its primary
    /// target is `FETCH_HEAD` (anonymous fetch, `--refmap=`, unmapped refspec,
    /// or CLI refspec without an explicit `:dst`).
    wrote_local_ref: bool,
}

struct FetchRunOutcome {
    output: FetchOutput,
    has_succeeded_remote: bool,
    first_failure: Option<CliError>,
}

/// A remote-tracking ref removed (or, in `--dry-run`, slated for removal) by
/// `fetch --prune`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FetchPruneEntry {
    /// Full local ref name, e.g. `refs/remotes/origin/feature`.
    pub remote_ref: String,
    /// Display form `<remote>/<branch>`, e.g. `origin/feature`.
    pub branch: String,
    /// The object id the ref pointed at before deletion, when it could be read.
    /// Populated for the porcelain old-oid column and JSON audit output.
    pub old_oid: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchOutput {
    pub all: bool,
    pub requested_remote: Option<String>,
    pub refspec: Option<String>,
    pub remotes: Vec<FetchRepositoryResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchRefspec {
    source: String,
    /// Negative refspecs exclude matching advertised source refs after all
    /// positive refspecs have been expanded. They never have a destination.
    negative: bool,
    /// Explicit destination ref (`Some(...)` when `<src>:<dst>` was supplied),
    /// or `None` when the refspec omitted `:dst` so the destination is derived
    /// after source resolution (configured refmap / default tracking ref /
    /// `FETCH_HEAD`-only for tags and non-branch refs).
    destination: Option<String>,
    force: bool,
    /// The user wrote a short source name (no `refs/` prefix); resolve it as
    /// branch, then tag, then `refs/<name>`, then advertised full OID (ADR-I997-01).
    source_was_short: bool,
    /// The user wrote a short destination (`heads/`, `tags/`, `remotes/`, or a
    /// bare name); a tag source maps a bare destination into `refs/tags/`.
    destination_was_short: bool,
}

#[derive(Debug, Clone)]
struct FetchRefPlan {
    reference: DiscRef,
    destination: String,
    force: bool,
    /// Extra objects to want alongside `reference` (e.g. the annotated tag
    /// object when a tag source targets a branch destination or `FETCH_HEAD`).
    extra_wants: Vec<String>,
    /// When false, objects and FETCH_HEAD still update, but no tracking ref is
    /// written. `git fetch <remote> <ref>` does this when the remote's
    /// configured refspec does not map the requested ref (single-branch clone,
    /// anonymous repo, or destination-less tag/non-branch refspec).
    update_tracking: bool,
    /// True when this plan came from an explicit CLI `<src>:<dst>` refspec
    /// (suppresses the redundant `-> FETCH_HEAD` stderr line while still
    /// writing the mergeable `FETCH_HEAD` entry).
    explicit_destination: bool,
}

/// Typed classification for [`FetchError::InvalidRemoteSpec`] so that callers
/// can map each sub-category to a distinct stable error code without parsing
/// the `reason` string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteSpecErrorKind {
    /// The local path does not exist.
    MissingLocalRepo,
    /// The local path exists but is not a valid libra/git repository.
    InvalidLocalRepo,
    /// The URL is syntactically malformed.
    MalformedUrl,
    /// The URL scheme is not supported (e.g. `ftp://`).
    UnsupportedScheme,
}

#[derive(thiserror::Error, Debug)]
pub enum FetchError {
    #[error("{reason}")]
    InvalidRemoteSpec {
        spec: String,
        kind: RemoteSpecErrorKind,
        reason: String,
    },
    #[error("failed to discover references from '{remote}': {source}")]
    Discovery { remote: String, source: GitError },
    #[error(
        "shallow boundaries advertised by '{remote}' changed during HTTP fetch; retry the fetch"
    )]
    ShallowAdvertisementChanged { remote: String },
    #[error("remote sent invalid shallow response: {reason}")]
    InvalidShallowResponse { reason: String },
    #[error("remote advertised an invalid shallow commit: {reason}")]
    InvalidAdvertisedShallowBoundary { reason: String },
    #[error("remote returned incomplete commit history: {message}")]
    IncompleteFetchedHistory { message: String },
    #[error("remote object format '{remote}' does not match local '{local}'")]
    ObjectFormatMismatch { remote: HashKind, local: HashKind },
    #[error("couldn't find remote ref {branch}")]
    RemoteBranchNotFound { branch: String, remote: String },
    #[error("invalid fetch refspec '{refspec}': {reason}")]
    InvalidRefspec { refspec: String, reason: String },
    #[error("refusing to clobber the existing tag(s): {tags} (use --force to overwrite)")]
    TagConflict { tags: String },
    #[error("failed to read fetch configuration '{key}': {message}")]
    ConfigRead { key: String, message: String },
    #[error("failed to fetch objects from '{remote}': {source}")]
    FetchObjects { remote: String, source: io::Error },
    #[error("failed to read fetch stream: {source}")]
    PacketRead { source: io::Error },
    #[error("invalid packet line header '{header}'")]
    InvalidPktHeader { header: String },
    #[error("remote reported an error: {message}")]
    RemoteSideband { message: String },
    #[error(
        "incomplete pack received: the stream ended after {received} bytes before the pack was complete"
    )]
    IncompletePack { received: usize },
    #[error("pack checksum mismatch")]
    ChecksumMismatch,
    #[error("failed to locate objects directory: {source}")]
    ObjectsDirNotFound { source: io::Error },
    #[error("failed to create pack directory '{path}': {source}")]
    PackDirCreate { path: PathBuf, source: io::Error },
    #[error("failed to write pack file '{path}': {source}")]
    PackWrite { path: PathBuf, source: io::Error },
    #[error("failed to build pack index for '{path}': {source}")]
    IndexPack { path: String, source: GitError },
    #[error("failed to update references after fetch: {message}")]
    UpdateRefs { message: String },
    #[error("fetch destination update rejected: {message}")]
    RefUpdateRejected { message: String },
    #[error(
        "local Libra remotes do not support --depth: they cannot advertise shallow boundaries (declined by design, register D20)"
    )]
    UnsupportedShallowLocalLibra,
    #[error("failed to inspect local repository state: {message}")]
    LocalState { message: String },
    /// Local-path Git source advertises `objectformat=sha256` (ADR-B3-01 / B3-12).
    #[error("local Git repositories with objectformat=sha256 are not supported")]
    UnsupportedLocalGitSha256,
    /// Local-path Git `config` objectformat unknown/corrupt or unreadable (B3-12).
    #[error("{0}")]
    GitSourceConfig(GitSourceConfigError),
    /// AutoFollow could not tell whether a tag object is present.
    #[error("failed to read object storage while checking fetched tags: {message}")]
    TagObjectProbe { message: String },
    /// Lazy promisor fetch could not verify whether a fetched object is present locally.
    #[error("failed to verify lazy-fetched object '{oid}' from remote '{remote}': {source}")]
    LazyObjectProbe {
        remote: String,
        oid: String,
        source: GitError,
    },
    /// Confirmed object-storage settings could not be completed, or the
    /// repository database remained busy past the storage wait budget.
    #[error("{}", format_fetch_storage_error(failure))]
    StorageConfig {
        failure: crate::utils::client_storage::StorageConfigFailure,
    },
    /// Restoring prior local configuration after a failed partial-clone fetch failed.
    #[error(
        "{original}; additionally failed to roll back partial-clone configuration for remote '{remote}': {rollback_error}"
    )]
    PartialCloneRollbackFailed {
        remote: String,
        original: Box<FetchError>,
        rollback_error: String,
        written_keys: Vec<String>,
    },
}

fn format_fetch_storage_error(
    failure: &crate::utils::client_storage::StorageConfigFailure,
) -> String {
    if failure.is_repository_busy() {
        failure.to_string()
    } else {
        format!(
            "failed to read object storage configuration for {}",
            failure.variable()
        )
    }
}

impl From<FetchError> for CliError {
    fn from(error: FetchError) -> Self {
        match &error {
            FetchError::InvalidRemoteSpec { kind, reason, .. } => match kind {
                RemoteSpecErrorKind::MissingLocalRepo => CliError::fatal(reason.clone())
                    .with_stable_code(StableErrorCode::RepoNotFound)
                    .with_hint("check that the remote path exists"),
                RemoteSpecErrorKind::InvalidLocalRepo
                | RemoteSpecErrorKind::MalformedUrl
                | RemoteSpecErrorKind::UnsupportedScheme => CliError::command_usage(reason.clone())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("check the remote URL with 'libra remote get-url <name>'")},
            FetchError::Discovery { source, .. } => {
                map_fetch_discovery_error(error.to_string(), source)
            }
            FetchError::ShallowAdvertisementChanged { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry after the remote repository stops changing"),
            FetchError::InvalidShallowResponse { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("fix or deepen the remote shallow repository and retry"),
            FetchError::InvalidAdvertisedShallowBoundary { .. } =>
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("reduce advertised refs or fix and deepen the remote shallow repository"),
            FetchError::IncompleteFetchedHistory { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry the fetch or use a Git server with consistent shallow history"),
            FetchError::FetchObjects { source, .. } if is_missing_shallow_capability(source) => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("use a Git server that advertises shallow support")
            }
            FetchError::FetchObjects { source, .. } if is_shallow_advertisement_changed(source) => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("retry after the remote repository stops changing")
            }
            FetchError::FetchObjects { source, .. }
                if let Some(failure) =
                    crate::internal::protocol::ssh_client::ssh_connection_failed(source) =>
            {
                CliError::fatal(failure.to_string())
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint(failure.hint())
            }
            FetchError::FetchObjects { source, .. } if is_pkt_line_io_error(source) => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
            }
            FetchError::FetchObjects { source, .. } => map_fetch_io_error(
                error.to_string(),
                source,
                StableErrorCode::NetworkUnavailable,
            )
            .with_hint("check network connectivity and retry"),
            FetchError::PacketRead { source } => {
                if is_pkt_line_io_error(source) {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkProtocol)
                } else {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkUnavailable)
                        .with_hint("check network connectivity and retry")
                }
            }
            FetchError::RemoteBranchNotFound { .. } => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("verify the remote branch name and try again"),
            FetchError::TagConflict { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("pass --force to overwrite the local tag"),
            FetchError::InvalidRefspec { .. } => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "use '<src>:<dst>' with full refs, for example \
                     'refs/heads/main:refs/remotes/origin/main'",
                ),
            FetchError::ConfigRead { key, message } => {
                map_fetch_config_read_error(key, message, error.to_string())
            }
            FetchError::StorageConfig { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            FetchError::ObjectFormatMismatch { remote, local } => {
                let mut err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid);
                if matches!(local, HashKind::Blake3) || matches!(remote, HashKind::Blake3) {
                    err = err.with_hint(
                        "BLAKE3 object format is a Libra extension; standard Git does not support blake3",
                    );
                }
                err
            }
            FetchError::IncompletePack { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("the connection dropped mid-transfer — retry the fetch"),
            FetchError::InvalidPktHeader { .. }
            | FetchError::RemoteSideband { .. }
            | FetchError::ChecksumMismatch => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol),
            FetchError::IndexPack { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("if this pack has no .idx, remove the orphan .pack file and retry"),
            FetchError::ObjectsDirNotFound { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            FetchError::PackDirCreate { .. }
            | FetchError::PackWrite { .. }
            | FetchError::UpdateRefs { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            FetchError::RefUpdateRejected { .. } => CliError::conflict(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("adjust the destination refspec or use --force for an intentional non-fast-forward update"),
            FetchError::UnsupportedShallowLocalLibra => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(
                    "omit --depth for local Libra remotes, or fetch from a Git remote that \
                     negotiates shallow boundaries",
                ),
            FetchError::LocalState { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
            }
            FetchError::UnsupportedLocalGitSha256 => map_unsupported_local_git_sha256(),
            FetchError::GitSourceConfig(source) => map_git_source_config_error(source),
            FetchError::TagObjectProbe { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            FetchError::LazyObjectProbe { source, .. } => {
                map_lazy_object_probe_error(&error, source)
            }
            FetchError::PartialCloneRollbackFailed {
                remote,
                written_keys,
                ..
            } => map_partial_clone_rollback_error(&error, remote, written_keys),
        }
    }
}

pub(crate) fn map_lazy_object_probe_error(error: &FetchError, source: &GitError) -> CliError {
    let code = match crate::utils::client_storage::ClientStorage::classify_read_failure(source) {
        crate::utils::client_storage::ObjectReadFailure::Corrupt => StableErrorCode::RepoCorrupt,
        _ => StableErrorCode::IoReadFailed,
    };
    CliError::fatal(error.to_string()).with_stable_code(code)
}

pub(crate) fn map_partial_clone_rollback_error(
    error: &FetchError,
    remote: &str,
    written_keys: &[String],
) -> CliError {
    let keys_hint = if written_keys.is_empty() {
        format!(
            "core.repositoryformatversion, extensions.partialClone, remote.{remote}.promisor, remote.{remote}.partialclonefilter"
        )
    } else {
        written_keys.join(", ")
    };
    CliError::fatal(error.to_string())
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_hint(format!(
            "inspect local config with 'libra config --list --local' and revert/unset [{keys_hint}] via 'libra config unset --local <key>', or retry 'libra fetch --filter=... {remote}' once storage is writable"
        ))
}

/// Shared hint for ADR-B3-01 local Git sha256 reject (clone/fetch/pull).
pub(crate) const LOCAL_GIT_SHA256_FRESH_INIT_HINT: &str = "SHA-256/BLAKE3 Libra repositories can only be created with a fresh \
     `libra init --object-format <format>` (local Git sha256 sources cannot be \
     cloned, fetched, or pulled)";

pub(crate) fn map_unsupported_local_git_sha256() -> CliError {
    CliError::command_usage("local Git repositories with objectformat=sha256 are not supported")
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint(LOCAL_GIT_SHA256_FRESH_INIT_HINT)
}

pub(crate) fn map_git_source_config_error(error: &GitSourceConfigError) -> CliError {
    match error {
        // Align with Convert's UnknownObjectFormat → LBR-REPO-002 (RepoCorrupt).
        GitSourceConfigError::UnknownOrCorrupt { detail } => CliError::fatal(detail.clone())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "fix the source Git repository's config objectformat, or use a SHA-1 Git source",
            ),
        GitSourceConfigError::Unreadable { detail } => CliError::fatal(detail.clone())
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_hint("check filesystem permissions on the source Git repository config"),
    }
}

fn map_fetch_discovery_error(message: String, source: &GitError) -> CliError {
    match source {
        GitError::UnAuthorized(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::AuthPermissionDenied)
            .with_hint("check SSH key / HTTP credentials and repository access rights"),
        GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) => {
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
        }
        GitError::NetworkError(detail)
            if crate::internal::protocol::is_protocol_v2_unsupported(detail) =>
        {
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint(crate::internal::protocol::PROTOCOL_V2_UNSUPPORTED_HINT)
        }
        GitError::IOError(error)
            if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(error) =>
        {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthPermissionDenied)
                .with_hint(crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_HINT)
        }
        GitError::IOError(error)
            if let Some(failure) =
                crate::internal::protocol::ssh_client::ssh_connection_failed(error) =>
        {
            CliError::fatal(failure.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint(failure.hint())
        }
        GitError::IOError(error)
            if let Some(config_error) = error.get_ref().and_then(|inner| {
                inner.downcast_ref::<GitSourceConfigError>()
            }) =>
        {
            map_git_source_config_error(config_error)
        }
        GitError::NetworkError(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::NetworkUnavailable)
            .with_hint("check network connectivity and retry"),
        GitError::IOError(error) => {
            map_fetch_io_error(message, error, StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity and retry")
        }
        _ => CliError::fatal(message).with_stable_code(StableErrorCode::NetworkProtocol)}
}

// Keep existing command callers on the shared bounded protocol classifier.
pub(crate) use crate::git_protocol::is_pkt_line_io_error;

fn map_fetch_io_error(
    message: String,
    error: &std::io::Error,
    default_code: StableErrorCode,
) -> CliError {
    if is_timeout_io_error(error) {
        CliError::fatal(message).with_stable_code(StableErrorCode::NetworkUnavailable)
    } else {
        CliError::fatal(message).with_stable_code(default_code)
    }
}

// `redact_url_credentials` was hoisted to `utils::redact` so `utils`-level
// network clients (D1, git-over-HTTPS) can reuse it. Re-exported here so the
// many existing `fetch::redact_url_credentials` call sites keep working.
pub(crate) use crate::utils::redact::redact_url_credentials;

fn is_timeout_io_error(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::TimedOut {
        return true;
    }
    let lower = error.to_string().to_lowercase();
    lower.contains("timeout") || lower.contains("timed out")
}

pub async fn execute(args: FetchArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Reads remote configuration and negotiates refs with one or more remotes.
/// - Downloads pack data and writes received objects into local storage.
/// - Updates remote-tracking refs for fetched branches.
/// - Renders fetch status in the requested output format.
///
/// # Errors
/// Returns [`CliError`] when remote configuration is invalid or missing,
/// authentication/network/pack negotiation fails, object writes fail, or
/// remote-tracking refs cannot be updated.
pub async fn execute_safe(mut args: FetchArgs, output: &OutputConfig) -> CliResult<()> {
    Box::pin(async move {
        // `--porcelain` and `--json` are both machine formats; `--json` is a global
        // flag so this exclusion is enforced here (usage error 129), not by clap.
        if args.porcelain && output.is_json() {
            return Err(
                CliError::command_usage("--porcelain and --json are mutually exclusive")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        // `--refmap` overrides the mapping for a command-line refspec; without one
        // it is meaningless (Git errors).
        if args.refmap.is_some() && args.refspecs.is_empty() {
            return Err(
                CliError::command_usage("--refmap requires a command-line refspec")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        // Git's `all < 0` fallback: without `--all`/`--no-all` and without a
        // repository argument, `fetch.all=true` behaves like `--all`; an explicit
        // repository always overrides the configuration.
        if !args.all && !args.no_all && args.repository.is_none() && configured_fetch_all().await? {
            args.all = true;
        }
        args.no_all = false;

        let parsed_filter = ObjectFilter::parse_many(&args.filter).map_err(|err| {
            CliError::command_usage(format!(
                "invalid filter-spec '{}': {}",
                err.filter, err.kind
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        if (args.all || args.multiple) && parsed_filter.is_some() {
            return Err(CliError::fatal(if args.all {
                "--filter cannot be combined with --all"
            } else {
                "--filter cannot be combined with --multiple"
            })
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }

        // Part C W1 (§C.4.2): `FETCH_HEAD` is now worktree-local (see
        // `fetch_head_path`), and fetch's other writes — the shared object store and
        // `refs/remotes/*` — are repository-scoped by design, so a standalone fetch
        // no longer touches another worktree's state. The W0 linked-worktree guard
        // is therefore lifted here. (Fetching INTO a local branch checked out in
        // another worktree is still refused by `reject_checked_out_destination`, and
        // `pull` remains guarded because its merge/rebase state is still shared.)
        let porcelain = args.porcelain;
        let dry_run = args.dry_run;
        let append = args.append;
        let no_write_fetch_head = args.no_write_fetch_head;
        if args.multiple {
            return run_multiple_remote_fetch(args, output).await;
        }
        let outcome = run_fetch(args, output).await?;
        let result = outcome.output;
        // FETCH_HEAD records fetched refs for succeeding remotes; `--dry-run`,
        // `--no-write-fetch-head`, and total failure leave `FETCH_HEAD` untouched.
        if !dry_run && !no_write_fetch_head && outcome.has_succeeded_remote {
            write_fetch_head(&result, append).map_err(CliError::from)?;
        }
        // Release each pack's `.keep` pin once roots have landed (or on failure) so
        // a later repack can consolidate the pack.
        for remote in &result.remotes {
            remote.release_pack_pin();
        }
        if porcelain {
            render_fetch_porcelain(&result, output)?;
        } else if outcome.first_failure.is_none()
            || (!output.is_json() && outcome.has_succeeded_remote)
        {
            render_fetch_output(&result, output, dry_run, !no_write_fetch_head)?;
        }
        if let Some(error) = outcome.first_failure {
            return Err(error);
        }
        Ok(())
    })
    .await
}

/// Effective concurrency for `--jobs` (Libra runs the fetches serially, so this
/// only feeds the `GIT_TRACE` line).
fn effective_job_count(jobs: Option<&str>) -> CliResult<usize> {
    let Some(raw) = jobs else {
        return Ok(1);
    };
    let parsed = raw.trim().parse::<i64>().map_err(|_| {
        CliError::command_usage(format!("invalid --jobs value '{raw}'"))
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
    })?;
    if parsed == 0 {
        return Ok(std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1));
    }
    if parsed < 0 {
        return Ok(1);
    }
    Ok(parsed as usize)
}

/// Emit Git's `preparing to run up to <n> tasks` trace line through the shared
/// `LIBRA_TRACE`/`GIT_TRACE` sink when more than one remote is fetched.
fn trace_parallel_fetch(tasks: usize) {
    if tasks <= 1 {
        return;
    }
    crate::utils::trace::emit_trace_message(&format!("preparing to run up to {tasks} tasks"));
}

/// `fetch --multiple one two`: every positional argument is a remote name.
async fn run_multiple_remote_fetch(args: FetchArgs, output: &OutputConfig) -> CliResult<()> {
    let tasks = effective_job_count(args.jobs.as_deref())?;
    let mut remotes = Vec::new();
    if let Some(repository) = &args.repository {
        remotes.push(repository.clone());
    }
    remotes.extend(args.refspecs.clone());
    if remotes.is_empty() {
        return Err(
            CliError::command_usage("--multiple requires at least one remote name")
                .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments),
        );
    }
    // Every name must be a configured remote, checked before any transfer.
    let configured = ConfigKv::all_remote_configs()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|remote| remote.name)
        .collect::<std::collections::HashSet<_>>();
    for remote in &remotes {
        if !configured.contains(remote) {
            return Err(
                CliError::fatal(format!("no such remote or remote group '{remote}'"))
                    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra remote -v' to inspect configured remotes"),
            );
        }
    }
    trace_parallel_fetch(tasks);

    let dry_run = args.dry_run;
    let append = args.append;
    let no_write_fetch_head = args.no_write_fetch_head;
    let porcelain = args.porcelain;
    let mut combined: Option<FetchOutput> = None;
    let mut has_succeeded_remote = false;
    let mut first_failure: Option<CliError> = None;
    for remote in &remotes {
        let mut single = args.clone();
        single.repository = Some(remote.clone());
        single.refspecs = Vec::new();
        single.multiple = false;
        match run_fetch(single, output).await {
            Ok(partial) => {
                if partial.has_succeeded_remote {
                    has_succeeded_remote = true;
                }
                if let Some(error) = partial.first_failure {
                    eprintln!(
                        "error: could not fetch '{remote}' (exit code: {})",
                        error.exit_code()
                    );
                    if first_failure.is_none() {
                        first_failure = Some(error);
                    }
                    if porcelain {
                        combined = Some(match combined {
                            None => partial.output,
                            Some(mut accumulated) => {
                                accumulated.remotes.extend(partial.output.remotes);
                                accumulated
                            }
                        });
                    } else {
                        for item in &partial.output.remotes {
                            item.release_pack_pin();
                        }
                    }
                } else {
                    combined = Some(match combined {
                        None => partial.output,
                        Some(mut accumulated) => {
                            accumulated.remotes.extend(partial.output.remotes);
                            accumulated
                        }
                    });
                }
            }
            Err(error) => {
                // One failing remote must not abort the others (Git parity).
                eprintln!(
                    "error: could not fetch '{remote}' (exit code: {})",
                    error.exit_code()
                );
                if first_failure.is_none() {
                    first_failure = Some(error);
                }
            }
        }
    }
    let mut result = match combined {
        Some(result) => result,
        None => {
            return Err(
                first_failure.unwrap_or_else(|| CliError::command_usage("no remote to fetch"))
            );
        }
    };
    result.refspec = None;

    if !dry_run && !no_write_fetch_head && has_succeeded_remote {
        write_fetch_head(&result, append).map_err(CliError::from)?;
    }
    for remote in &result.remotes {
        remote.release_pack_pin();
    }
    if porcelain {
        render_fetch_porcelain(&result, output)?;
    } else if first_failure.is_none() || (!output.is_json() && has_succeeded_remote) {
        render_fetch_output(&result, output, dry_run, !no_write_fetch_head)?;
    }
    if let Some(error) = first_failure {
        return Err(error);
    }
    Ok(())
}

/// Render Git's `--porcelain` format: one `<flag> <old-oid> <new-oid>
/// <local-ref>` line per ref update, single-space separated, with no human
/// summary columns.
fn render_fetch_porcelain(result: &FetchOutput, output: &OutputConfig) -> CliResult<()> {
    if output.quiet {
        return Ok(());
    }
    let rendered = format_fetch_porcelain(result);
    if rendered.is_empty() {
        return Ok(());
    }
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "{rendered}")
        .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))
}

fn format_fetch_porcelain(result: &FetchOutput) -> String {
    let mut lines = Vec::new();
    for remote in &result.remotes {
        for update in &remote.refs_updated {
            let (flag, old_oid) = match &update.old_oid {
                // New ref: space-flag is reserved for fast-forward; new refs use
                // `*` with an all-zero old object id sized to the hash kind.
                None => ('*', "0".repeat(update.new_oid.len())),
                // `+` marks a forced (non-fast-forward / clobbered) update.
                Some(old) if update.forced => ('+', old.clone()),
                Some(old) => (' ', old.clone()),
            };
            lines.push(format!(
                "{flag} {old_oid} {} {}",
                update.new_oid, update.remote_ref
            ));
        }
        // `--prune`/`-p`: a removed ref uses the `-` flag with an all-zero
        // new-oid (the ref no longer exists), structurally isomorphic with the
        // `{flag} {old} {new} {ref}` update lines above. A missing old-oid falls
        // back to the hash-kind-correct zero id (40 hex for SHA-1, 64 for
        // SHA-256); the new-oid zero always matches the old-oid width.
        for entry in &remote.pruned {
            let old_oid = entry.old_oid.clone().unwrap_or_else(|| {
                ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
            });
            let zero = "0".repeat(old_oid.len());
            lines.push(format!("- {old_oid} {zero} {}", entry.remote_ref));
        }
        // Rejected ref updates (non-fast-forward, checked-out local branch, or
        // conflicting tag) use the `!` flag with `<old-oid> <new-oid> <ref>`.
        for rejection in &remote.rejected {
            let old_oid = rejection.old_oid.clone().unwrap_or_else(|| {
                if !rejection.new_oid.is_empty() {
                    "0".repeat(rejection.new_oid.len())
                } else {
                    ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                }
            });
            lines.push(format!(
                "! {old_oid} {} {}",
                rejection.new_oid, rejection.remote_ref
            ));
        }
    }
    lines.join("\n")
}

/// Git parity for `fetch --set-upstream <remote> <branch>`: after a successful
/// single-branch fetch from a named remote, record the current branch's
/// upstream (`branch.<name>.remote` / `branch.<name>.merge`). A colon refspec
/// (`src:dst`), a negative-only refspec, or a refspec filtered out by prefetch
/// has no single source branch, so Git warns and writes nothing; omitting the
/// branch writes nothing.
async fn apply_fetch_set_upstream(
    remote: &str,
    refspec: Option<&str>,
    prefetch: bool,
    _output: &OutputConfig,
) -> CliResult<()> {
    let Some(raw) = refspec else {
        // No branch argument: Git does not set an upstream.
        return Ok(());
    };
    if raw.starts_with('^') || raw.contains(':') {
        emit_warning(
            "no source branch found; you need to specify exactly one branch with the --set-upstream option",
        );
        return Ok(());
    }
    if prefetch
        && parse_prefetch_fetch_refspec(raw, remote)
            .map_err(CliError::from)?
            .is_none()
    {
        emit_warning(
            "no source branch found; you need to specify exactly one branch with the --set-upstream option",
        );
        return Ok(());
    }
    let branch = match Head::current().await {
        Head::Branch(name) => name,
        // Detached HEAD has no branch to point upstream.
        Head::Detached(_) => return Ok(()),
    };
    let merge = format!("refs/heads/{raw}");
    ConfigKv::set(&format!("branch.{branch}.remote"), remote, false)
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to set branch.{branch}.remote: {error}"))
        })?;
    ConfigKv::set(&format!("branch.{branch}.merge"), &merge, false)
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to set branch.{branch}.merge: {error}"))
        })?;

    // Match git's status text, but keep stderr-clean under structured output.
    if !crate::utils::output::structured_output_active() {
        eprintln!(
            "branch '{}' set up to track '{}'.",
            branch,
            format_remote_tracking(remote, raw)
        );
    }
    Ok(())
}

fn format_remote_tracking(remote: &str, branch: &str) -> String {
    if remote == "." {
        branch.to_string()
    } else {
        format!("{remote}/{branch}")
    }
}

/// Force progress reporting off when `--no-progress` is set (mirroring
/// `git fetch --no-progress`), preserving every other output setting. Returns
/// `Some(modified)` when something changed, or `None` when progress was already
/// off — letting the caller keep borrowing the original `OutputConfig`. Shared
/// with `pull --no-progress`, which forwards the same suppression to its fetch.
pub(crate) fn apply_no_progress(output: &OutputConfig, no_progress: bool) -> Option<OutputConfig> {
    if no_progress && !matches!(output.progress, ProgressMode::None) {
        let mut suppressed = output.clone();
        suppressed.progress = ProgressMode::None;
        suppressed.progress_preference = ProgressPreference::None;
        Some(suppressed)
    } else {
        None
    }
}

async fn run_fetch(args: FetchArgs, output: &OutputConfig) -> CliResult<FetchRunOutcome> {
    tracing::debug!("`fetch` args: {:?}", args);

    let FetchArgs {
        repository,
        refspecs,
        all,
        depth,
        dry_run,
        no_write_fetch_head: _,
        append: _,
        verbose,
        porcelain,
        no_porcelain: _,
        force,
        prefetch,
        tags,
        no_tags,
        set_upstream,
        update_head_ok,
        refmap,
        atomic,
        prune_tags,
        negotiation_tip,
        unshallow,
        no_auto_gc: _,
        no_progress,
        prune,
        no_prune,
        notes,
        filter,
        multiple,
        jobs: _,
        no_all: _,
        write_fetch_head: _,
    } = args;
    let object_filter = ObjectFilter::parse_many(&filter).map_err(|err| {
        CliError::command_usage(format!(
            "invalid filter-spec '{}': {}",
            err.filter, err.kind
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    if (all || multiple) && object_filter.is_some() {
        return Err(CliError::fatal(if all {
            "--filter cannot be combined with --all"
        } else {
            "--filter cannot be combined with --multiple"
        })
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    let is_multi_refspec = refspecs.len() > 1;
    let refspec = (!is_multi_refspec)
        .then(|| refspecs.first().cloned())
        .flatten();

    // `--no-progress` forces progress reporting off (the "Receiving objects"
    // spinner and any NDJSON progress events), mirroring `git fetch
    // --no-progress`. All other output settings are preserved.
    let suppressed_output = apply_no_progress(output, no_progress);
    let output = suppressed_output.as_ref().unwrap_or(output);

    // Resolve the CLI tag intent: `--tags` -> All, `--no-tags` -> NoTags, neither
    // -> None (let each remote fall back to `remote.<name>.tagOpt` then the Git
    // default auto-follow). `overrides_with` guarantees the two flags can't both
    // be set.
    let tag_cli = if tags {
        Some(TagFetchMode::All)
    } else if no_tags {
        Some(TagFetchMode::NoTags)
    } else {
        None
    };

    // Resolve the CLI prune intent the same way: `--prune`/`-p` -> Some(true),
    // `--no-prune` -> Some(false), neither -> None (fall back to the
    // Git-compatible `remote.<name>.prune` then `fetch.prune` defaults, read
    // per remote below). `overrides_with` guarantees the two flags can't both
    // be set.
    let prune_cli = if prune {
        Some(true)
    } else if no_prune {
        Some(false)
    } else {
        None
    };

    if all {
        let all_remotes = retry_transient_busy_config_read("remote configuration", || {
            ConfigKv::all_remote_configs()
        })
        .await?;

        // Respect `remote.<name>.skipFetchAll` (BR-24 / #866): fail closed on
        // invalid booleans/read errors before any network transfer, and skip
        // remotes with `skipFetchAll = true`.
        let mut remotes = Vec::with_capacity(all_remotes.len());
        for remote in all_remotes {
            if !configured_remote_skip_fetch_all(&remote.name).await? {
                remotes.push(remote);
            }
        }

        // Fail closed BEFORE the first network fetch: resolve every remote's
        // effective prune mode up front so an invalid `fetch.prune` /
        // `remote.<name>.prune` value cannot leave a partially fetched set.
        let mut prune_modes = Vec::with_capacity(remotes.len());
        for remote in &remotes {
            prune_modes.push(resolve_prune_mode(&remote.name, prune_cli).await?);
            validate_configured_fetch_refspecs_for_mode(&remote.name, prefetch)
                .await
                .map_err(CliError::from)?;
        }

        let mut results = Vec::with_capacity(remotes.len());
        let mut has_succeeded_remote = false;
        let mut first_failure: Option<CliError> = None;
        for (remote, prune) in remotes.into_iter().zip(prune_modes) {
            if verbose {
                eprintln!(
                    "Fetching {} from {}",
                    remote.name,
                    redact_url_credentials(&remote.url)
                );
            }
            let remote_name = remote.name.clone();
            let fetched = fetch_repository_with_result_reusing_with_rejections(
                remote,
                None,
                false,
                prefetch,
                true,
                depth,
                dry_run,
                tag_cli,
                force,
                prune,
                prune_tags,
                notes,
                output,
                update_head_ok,
                refmap.as_deref(),
                &negotiation_tip,
                unshallow,
                &results,
                object_filter.clone(),
                None,
                atomic,
                porcelain,
                !dry_run,
            )
            .await
            .map_err(CliError::from);
            match fetched {
                Ok((fetched, None)) => {
                    results.push(fetched);
                    has_succeeded_remote = true;
                }
                Ok((mut rejected_partial, Some(rejection_err))) => {
                    rejected_partial.fetch_head_records.clear();
                    let error = CliError::from(rejection_err);
                    eprintln!(
                        "error: could not fetch '{remote_name}' (exit code: {})",
                        error.exit_code()
                    );
                    if first_failure.is_none() {
                        first_failure = Some(error);
                    }
                    if porcelain {
                        results.push(rejected_partial);
                    } else {
                        rejected_partial.release_pack_pin();
                    }
                }
                Err(error) => {
                    // Keep going: one unreachable remote must not hide the rest.
                    eprintln!(
                        "error: could not fetch '{remote_name}' (exit code: {})",
                        error.exit_code()
                    );
                    if first_failure.is_none() {
                        first_failure = Some(error);
                    }
                }
            }
        }

        return Ok(FetchRunOutcome {
            output: FetchOutput {
                all: true,
                requested_remote: None,
                refspec: None,
                remotes: results,
            },
            has_succeeded_remote,
            first_failure,
        });
    }

    let remote = match repository {
        Some(remote) => remote,
        // Git's `remotes_remote_for_branch`: a configured upstream wins; a
        // branch without one (or a detached HEAD, or a bare/mirror HEAD with no
        // upstream) falls back to the only configured remote, then `origin`.
        None => match resolve_current_branch_remote().await? {
            // A local upstream (`branch.<b>.remote=.`) is treated as the
            // current repository as an anonymous fetch source (issues/480
            // HP-16), replacing the earlier fail-closed refusal.
            Some(remote) => remote,
            None => match default_fetch_remote().await? {
                Some(remote) => remote,
                None => {
                    return Err(
                        CliError::fatal("no configured remote for the current branch")
                            .with_stable_code(StableErrorCode::RepoStateInvalid)
                            .with_hint("use 'libra remote add <name> <url>' to configure a remote"),
                    );
                }
            },
        },
    };

    let configured_remote = retry_transient_busy_config_read("remote configuration", || {
        ConfigKv::remote_config(&remote)
    })
    .await?;
    // `fetch <path|file://url> <branch>` (or a local upstream `.`): an anonymous
    // local-repo spec that is not a configured remote. It negotiates directly
    // against the target, writes only `FETCH_HEAD` (no tracking ref), and
    // records no `remote.*` config.
    // `ADR-FP-01`: a bare directory name that resolves to a Libra repository is
    // fetched as an anonymous local repository (a configured remote of the same
    // name still wins, and `pull` keeps the stricter helper).
    let anonymous = configured_remote.is_none()
        && (repository_arg::is_anonymous_repository_spec(&remote)
            || repository_arg::is_anonymous_repository_spec_with_bare_dir(&remote));
    let remote_config = if let Some(cfg) = configured_remote {
        cfg
    } else if anonymous {
        RemoteConfig {
            name: repository_arg::anonymous_remote_name(&remote),
            url: repository_arg::resolve_anonymous_local_spec(&remote),
        }
    } else {
        return Err(CliError::fatal(format!(
            "remote '{}' not found",
            redact_url_credentials(&remote)
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_hint("use 'libra remote -v' to inspect configured remotes"));
    };
    // For an anonymous spec we suppress tracking-ref updates (matching
    // `--refmap=`), so only `FETCH_HEAD` is written — unless a command-line
    // refspec names an explicit destination, which `single_branch_fetch_plans`
    // always writes as asked.
    let cli_has_explicit_destination = !is_multi_refspec
        && refspec.as_deref().is_some_and(|spec| {
            let body = spec.strip_prefix('+').unwrap_or(spec);
            body.split_once(':').is_some()
        });
    let effective_refmap = if anonymous && refmap.is_none() && !cli_has_explicit_destination {
        Some(String::new())
    } else {
        refmap
    };

    if is_multi_refspec {
        for requested in &refspecs {
            parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)
                .map(|_| ())
                .map_err(CliError::from)?;
        }
        if set_upstream {
            emit_warning("multiple branches detected, incompatible with --set-upstream");
        }
    } else if let Some(requested) = refspec.as_deref() {
        parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)
            .map(|_| ())
            .map_err(CliError::from)?;
    } else if !effective_refmap.as_ref().is_some_and(|m| m.is_empty()) {
        // For anonymous no-refspec fetches we do not validate a configured
        // refset; the implicit default mapping applies.
        validate_configured_fetch_refspecs_for_mode(&remote_config.name, prefetch)
            .await
            .map_err(CliError::from)?;
    }

    if verbose {
        eprintln!(
            "Fetching {} from {}",
            remote_config.name,
            redact_url_credentials(&remote_config.url)
        );
    }

    let prune = resolve_prune_mode(&remote_config.name, prune_cli).await?;
    let remote_name_for_set_upstream = remote.clone();
    let (mut result, _, rejection_err) = fetch_repository_with_result_internal(
        remote_config,
        if is_multi_refspec {
            FetchPlanMode::MultiRefspec {
                refspecs: refspecs.clone(),
                refmap: effective_refmap.as_deref(),
                prefetch,
            }
        } else {
            FetchPlanMode::Standard {
                branch: refspec.clone(),
                single_branch: refspec.is_some(),
                refmap: effective_refmap.as_deref(),
                empty_config_fetches_head_only: true,
                prefetch,
            }
        },
        depth,
        dry_run,
        tag_cli,
        force,
        prune,
        prune_tags,
        notes,
        output,
        update_head_ok,
        &negotiation_tip,
        unshallow,
        &[],
        object_filter,
        None,
        atomic,
        porcelain,
        !anonymous && !dry_run,
        None,
    )
    .await
    .map_err(CliError::from)?;
    if anonymous {
        result.display_remote = Some(format_display_remote(&remote));
    }

    if let Some(err) = rejection_err {
        result.fetch_head_records.clear();
        return Ok(FetchRunOutcome {
            output: FetchOutput {
                all: false,
                requested_remote: Some(redact_url_credentials(&remote)),
                refspec: (!refspecs.is_empty()).then(|| refspecs.join(" ")),
                remotes: vec![result],
            },
            has_succeeded_remote: false,
            first_failure: Some(CliError::from(err)),
        });
    }

    // `--set-upstream`: after a successful single-branch fetch from a named
    // remote, record the current branch's upstream, matching Git's
    // `fetch --set-upstream`. Writes are suppressed under `--dry-run` and
    // multi-refspec fetches (warned above).
    if set_upstream && !is_multi_refspec && !dry_run {
        apply_fetch_set_upstream(
            &remote_name_for_set_upstream,
            refspec.as_deref(),
            prefetch,
            output,
        )
        .await?;
    }

    Ok(FetchRunOutcome {
        output: FetchOutput {
            all: false,
            requested_remote: Some(redact_url_credentials(&remote)),
            // Every command-line refspec, in order, as one space-joined value.
            refspec: (!refspecs.is_empty()).then(|| refspecs.join(" ")),
            remotes: vec![result],
        },
        has_succeeded_remote: true,
        first_failure: None,
    })
}

/// Format a `FETCH_HEAD` plan line aligned with Git's `display_ref_update`
/// layout (` <flag> <summary:<17> <src:<10> -> FETCH_HEAD`).
fn format_fetch_head_plan_line(record: &FetchHeadRecord) -> String {
    if let Some(tag_name) = record.source_ref.strip_prefix("refs/tags/") {
        format!(" * {:<17} {:<10} -> FETCH_HEAD", "tag", tag_name)
    } else {
        let short_src = record
            .source_ref
            .strip_prefix("refs/heads/")
            .or_else(|| record.source_ref.strip_prefix("refs/mr/"))
            .unwrap_or(&record.source_ref);
        format!(" * {:<17} {:<10} -> FETCH_HEAD", "branch", short_src)
    }
}

/// Format a human-facing remote spelling for `From <remote>` and `FETCH_HEAD`
/// descriptions: redacts credentials, preserves `.`/`..` verbatim, trims
/// trailing slashes, and strips any trailing `/.libra` metadata directory.
fn format_display_remote(raw: &str) -> String {
    let redacted = redact_url_credentials(raw);
    if matches!(redacted.as_str(), "." | ".." | "/") {
        return redacted;
    }
    let trimmed = redacted.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() && redacted.starts_with('/') {
        return "/".to_string();
    }
    let without_libra = trimmed
        .strip_suffix("/.libra")
        .or_else(|| trimmed.strip_suffix("\\.libra"))
        .unwrap_or(trimmed);
    if without_libra.is_empty() {
        ".".to_string()
    } else {
        without_libra.to_string()
    }
}

/// Short source name shown in the fetch report (`main`, `t1`, …).
fn fetch_display_src(update: &FetchRefUpdate) -> String {
    if let Some(rest) = update.remote_ref.strip_prefix("refs/heads/") {
        return rest.to_string();
    }
    if let Some(rest) = update.remote_ref.strip_prefix("refs/tags/") {
        return rest.to_string();
    }
    // `refs/remotes/<remote>/<branch>` shows the branch name in the src column.
    if let Some(rest) = update.remote_ref.strip_prefix("refs/remotes/") {
        return rest
            .split_once('/')
            .map(|(_, branch)| branch.to_string())
            .unwrap_or_else(|| rest.to_string());
    }
    update.remote_ref.clone()
}

/// Destination shown after `->` (`origin/main`, a tag name, …).
fn fetch_display_dst(update: &FetchRefUpdate, is_tag: bool) -> String {
    if is_tag {
        return update
            .remote_ref
            .strip_prefix("refs/tags/")
            .unwrap_or(&update.remote_ref)
            .to_string();
    }
    update
        .remote_ref
        .strip_prefix("refs/remotes/")
        .unwrap_or(&update.remote_ref)
        .to_string()
}

/// Format a single ref-update line in Git's `display_ref_update` layout
/// (` <flag> <summary:<17> <src:<10> -> <dst>`).
fn format_fetch_ref_update_line(update: &FetchRefUpdate) -> String {
    let is_tag = update.remote_ref.starts_with("refs/tags/");
    let src = fetch_display_src(update);
    let dst = fetch_display_dst(update, is_tag);
    let (flag, summary) = match &update.old_oid {
        None if is_tag => ('*', "[new tag]".to_string()),
        None if update.remote_ref.starts_with("refs/remotes/") => ('*', "[new branch]".to_string()),
        None => ('*', "[new ref]".to_string()),
        Some(old_oid) => {
            let old_short = &old_oid[..7.min(old_oid.len())];
            let new_short = &update.new_oid[..7.min(update.new_oid.len())];
            if update.forced && is_tag {
                // Git renders a forced tag move as ` t [tag update]`.
                ('t', "[tag update]".to_string())
            } else if update.forced {
                ('+', format!("{old_short}...{new_short}"))
            } else {
                (' ', format!("{old_short}..{new_short}"))
            }
        }
    };
    format!(" {flag} {summary:<17} {src:<10} -> {dst}")
}

fn render_fetch_output(
    result: &FetchOutput,
    output: &OutputConfig,
    dry_run: bool,
    write_fetch_head: bool,
) -> CliResult<()> {
    if output.is_json() {
        // An anonymous local path/URL has no configured remote name: its
        // `remote` field is the URL and `name` is omitted, matching the
        // repository-argument contract (issues/480 HP-06 V6).
        if result
            .requested_remote
            .as_deref()
            .is_some_and(crate::internal::protocol::repository_arg::is_anonymous_repository_spec)
        {
            let mut value = serde_json::to_value(result).map_err(|error| {
                CliError::failure(format!("failed to serialize fetch output: {error}"))
            })?;
            if let Some(remotes) = value
                .get_mut("remotes")
                .and_then(|value| value.as_array_mut())
            {
                for remote in remotes {
                    if let Some(object) = remote.as_object_mut() {
                        let url = object.get("url").cloned().unwrap_or_default();
                        object.insert("remote".to_string(), url);
                        object.remove("name");
                    }
                }
            }
            return emit_json_data("fetch", &value, output);
        }
        return emit_json_data("fetch", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    // FP-13: the human-readable fetch report goes to stderr; stdout stays empty
    // for `--porcelain`/`--json`/`--machine` only (ADR-FP-05).
    // Git shows `-> FETCH_HEAD` lines whenever `write_fetch_head || dry_run`.
    let show_fetch_head = write_fetch_head || dry_run;
    fn displayable_fetch_head(
        remote: &FetchRepositoryResult,
        show_fetch_head: bool,
        dry_run: bool,
    ) -> Vec<&FetchHeadRecord> {
        if !show_fetch_head {
            return Vec::new();
        }
        let direct: Vec<&FetchHeadRecord> = remote
            .fetch_head_records
            .iter()
            .filter(|record| !record.wrote_local_ref)
            .collect();
        if !direct.is_empty() {
            direct
        } else if dry_run {
            remote.fetch_head_records.iter().collect()
        } else {
            Vec::new()
        }
    }

    let stderr = io::stderr();
    let mut writer = stderr.lock();
    let mut emitted_any = false;

    for remote in &result.remotes {
        let fh_lines = displayable_fetch_head(remote, show_fetch_head, dry_run);
        // Without `--verbose`, a remote with nothing to report stays silent.
        if remote.refs_updated.is_empty() && remote.pruned.is_empty() && fh_lines.is_empty() {
            continue;
        }
        if emitted_any {
            writeln!(writer)
                .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))?;
        }
        emitted_any = true;

        // `display_remote()` is already credential-redacted and preserves CLI
        // spelling (`.` / `../repo2` / redacted remote URL without `/.libra`).
        writeln!(writer, "From {}", remote.display_remote())
            .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))?;

        // Refs whose primary destination is `FETCH_HEAD` (or planned
        // `FETCH_HEAD` entries under `--dry-run`) print aligned
        // ` * branch/tag <src:<10> -> FETCH_HEAD` lines.
        for record in fh_lines {
            writeln!(writer, "{}", format_fetch_head_plan_line(record))
                .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))?;
        }

        // Git's `display_ref_update` layout (ADR-FP-05):
        // ` <flag> <summary:<17> <src:<10> -> <dst>`.
        for update in &remote.refs_updated {
            writeln!(writer, "{}", format_fetch_ref_update_line(update))
                .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))?;
        }

        // `--prune`/`-p`: report each removed stale remote-tracking ref, in the
        // `<remote>/<branch>` display form used for the other ref lines.
        for entry in &remote.pruned {
            writeln!(
                writer,
                " - [deleted]         (none)     -> {}",
                entry.branch
            )
            .map_err(|error| CliError::io(format!("failed to write fetch output: {error}")))?;
        }
    }

    Ok(())
}

/// Accepts an optional logical remote name so that vault-backed SSH keys
/// (`vault.ssh.<remote>.privkey`) can be resolved during transport setup.
pub(crate) async fn discover_remote_with_name(
    remote_spec: &str,
    remote_name: Option<&str>,
) -> Result<(RemoteClient, DiscoveryResult), FetchError> {
    discover_remote_with_name_and_confirmation(remote_spec, remote_name, None).await
}

/// Like [`discover_remote_with_name`] but attaches an optional interactive
/// host-key confirmation to the SSH transport (HKT-02).
pub(crate) async fn discover_remote_with_name_and_confirmation(
    remote_spec: &str,
    remote_name: Option<&str>,
    host_key_confirmation: Option<HostKeyConfirmation>,
) -> Result<(RemoteClient, DiscoveryResult), FetchError> {
    discover_remote_with_name_and_confirmation_and_upload_pack(
        remote_spec,
        remote_name,
        host_key_confirmation,
        None,
    )
    .await
}

async fn resolve_configured_upload_pack<F, Fut>(
    remote_name: Option<&str>,
    upload_pack_override: Option<&str>,
    has_repo_storage: bool,
    read_config: F,
) -> Result<Option<String>, FetchError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>, String>>,
{
    if let Some(cmd) = upload_pack_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(cmd.to_string()));
    }
    let Some(name) = remote_name else {
        return Ok(None);
    };
    if !has_repo_storage {
        return Ok(None);
    }
    let key = format!("remote.{name}.uploadpack");
    let raw = read_config(key.clone())
        .await
        .map_err(|message| FetchError::ConfigRead { key, message })?;
    Ok(raw
        .map(|value| value.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// Like [`discover_remote_with_name_and_confirmation`] but also accepts an
/// explicit `--upload-pack` override (`CFP-09`); falls back to
/// `remote.<name>.uploadpack` when configured in the current repository.
pub(crate) async fn discover_remote_with_name_and_confirmation_and_upload_pack(
    remote_spec: &str,
    remote_name: Option<&str>,
    host_key_confirmation: Option<HostKeyConfirmation>,
    upload_pack_override: Option<&str>,
) -> Result<(RemoteClient, DiscoveryResult), FetchError> {
    let effective_upload_pack = resolve_configured_upload_pack(
        remote_name,
        upload_pack_override,
        util::try_get_storage_path(None).is_ok(),
        |key| async move {
            ConfigKv::get(&key)
                .await
                .map(|entry| entry.map(|e| e.value))
                .map_err(|error| error.to_string())
        },
    )
    .await?;
    let remote_client = match RemoteClient::from_spec_with_remote_and_confirmation(
        remote_spec,
        remote_name,
        host_key_confirmation,
    )
    .await
    {
        Ok(client) => client
            .with_upload_pack(effective_upload_pack)
            .with_resolved_fetch_timeouts(remote_name)
            .await
            .map_err(|message| {
                let redacted_spec = redact_url_credentials(remote_spec);
                let redacted_message = redact_url_credentials(&message);
                let (kind, reason) = classify_remote_spec_error(&redacted_spec, &redacted_message);
                FetchError::InvalidRemoteSpec {
                    spec: redacted_spec,
                    kind,
                    reason,
                }
            })?,
        Err(RemoteClientInitError::SshHostKeyPolicy(policy)) => {
            return Err(FetchError::ConfigRead {
                key: policy.key().to_string(),
                message: policy.to_string(),
            });
        }
        Err(RemoteClientInitError::InvalidSpec(message)) => {
            let redacted_spec = redact_url_credentials(remote_spec);
            let redacted_message = redact_url_credentials(&message);
            let (kind, reason) = classify_remote_spec_error(&redacted_spec, &redacted_message);
            return Err(FetchError::InvalidRemoteSpec {
                spec: redacted_spec,
                kind,
                reason,
            });
        }
    };
    // B3-12: reject local-path Git sha256 / unknown / unreadable config before
    // discovery mutates anything. Network Git sha256 remains DEFER-B3-10.
    if let RemoteClient::Local(client) = &remote_client
        && !client.is_libra_source()
        && !client.uses_custom_upload_pack()
    {
        match git_repo_hash_kind(client.repo_path()) {
            Ok(HashKind::Sha256) => return Err(FetchError::UnsupportedLocalGitSha256),
            Ok(_) => {}
            Err(error) => return Err(FetchError::GitSourceConfig(error)),
        }
    }
    let discovery = remote_client
        .discovery_reference(UploadPack)
        .await
        .map_err(|source| FetchError::Discovery {
            remote: redact_url_credentials(remote_spec),
            source,
        })?;
    crate::internal::protocol::packet_trace::trace_discovery_refs(&discovery.refs);
    Ok((remote_client, discovery))
}

/// Classify a remote-spec construction failure into a typed kind and a
/// human-readable reason string.
fn looks_like_missing_bundle(path: &Path, spec: &str) -> bool {
    let mut with_suffix = path.as_os_str().to_os_string();
    with_suffix.push(".bundle");
    let with_suffix = PathBuf::from(with_suffix);
    let named_bundle =
        path.extension().is_some_and(|ext| ext == "bundle") || spec.contains(".bundle");
    named_bundle && !path.is_file() && !with_suffix.is_file()
}

fn classify_remote_spec_error(remote_spec: &str, message: &str) -> (RemoteSpecErrorKind, String) {
    if message.starts_with("bundle file does not exist") {
        let display = if remote_spec == "/" {
            "/".to_string()
        } else {
            remote_spec.trim_end_matches('/').to_string()
        };
        return (
            RemoteSpecErrorKind::MissingLocalRepo,
            format!("bundle '{display}' does not exist"),
        );
    }
    if message.starts_with("invalid local repository") {
        let display = if remote_spec == "/" {
            "/".to_string()
        } else {
            remote_spec.trim_end_matches('/').to_string()
        };
        let lower = message.to_ascii_lowercase();
        if lower.contains("no such file or directory")
            || lower.contains("does not exist")
            || lower.contains("not found")
        {
            return (
                RemoteSpecErrorKind::MissingLocalRepo,
                format!("repository '{}' does not exist", display),
            );
        }
        return (
            RemoteSpecErrorKind::InvalidLocalRepo,
            format!("'{}' does not appear to be a libra repository", display),
        );
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("unsupported") && lower.contains("scheme") {
        return (RemoteSpecErrorKind::UnsupportedScheme, message.to_string());
    }
    // Default to MalformedUrl for other spec errors (bad syntax, etc.)
    (RemoteSpecErrorKind::MalformedUrl, message.to_string())
}

pub(crate) fn normalize_branch_ref(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    }
}

/// Strip a `refs/heads/` prefix for a missing-remote-ref diagnostic, matching
/// Git's `couldn't find remote ref <name>` phrasing.
fn short_remote_ref(branch: &str) -> &str {
    branch.strip_prefix("refs/heads/").unwrap_or(branch)
}

fn refspec_ref_is_valid(value: &str) -> bool {
    let wildcard_count = value.matches('*').count();
    wildcard_count <= 1 && util::is_valid_refname(&value.replace('*', "wildcard"))
}

fn default_fetch_destination(remote: &str, source: &str) -> Result<String, FetchError> {
    if let Some(branch) = source.strip_prefix("refs/heads/") {
        return Ok(format!("refs/remotes/{remote}/{branch}"));
    }
    if let Some(mr) = source.strip_prefix("refs/mr/") {
        return Ok(format!("refs/remotes/{remote}/mr/{mr}"));
    }
    Err(FetchError::InvalidRefspec {
        refspec: source.to_string(),
        reason: "a source without an explicit destination must name refs/heads/* or refs/mr/*"
            .to_string(),
    })
}

fn is_mirror_wildcard_refspec(source: &str, destination: &str) -> bool {
    source == "refs/*" && destination == "refs/*"
}

fn validate_fetch_destination(destination: &str, refspec: &str) -> Result<(), FetchError> {
    if is_mirror_wildcard_refspec("refs/*", destination)
        || (refspec.contains("refs/*:refs/*")
            && destination.starts_with("refs/")
            && destination != "HEAD"
            && !destination.ends_with("/HEAD"))
    {
        return Ok(());
    }
    // `refs/heads/<branch>` and `refs/remotes/<remote>/<branch>` keep their
    // reserved `HEAD` restriction; every other `refs/<ns>/...` destination is a
    // custom namespace and is accepted as long as the refname itself is valid.
    let last_segment = destination.rsplit('/').next().unwrap_or("");
    let wildcard_prefix = last_segment.trim_end_matches('*');
    let wildcard_hits_head = last_segment.contains('*')
        && !wildcard_prefix.is_empty()
        && wildcard_prefix.len() < "HEAD".len()
        && "HEAD".starts_with(wildcard_prefix);
    let reserved_head = destination == "refs/heads/HEAD"
        || (destination
            .strip_prefix("refs/remotes/")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(remote, branch)| !remote.is_empty() && branch == "HEAD"))
        || wildcard_hits_head;
    if reserved_head {
        return Err(FetchError::InvalidRefspec {
            refspec: refspec.to_string(),
            reason: "destination must not be the reserved HEAD ref; use refs/heads/* or \
                     refs/remotes/<remote>/*"
                .to_string(),
        });
    }
    if destination.starts_with("refs/notes/") {
        return Err(FetchError::InvalidRefspec {
            refspec: refspec.to_string(),
            reason: "destination must match refs/heads/* or refs/remotes/<remote>/*".to_string(),
        });
    }
    let valid_namespace = destination
        .strip_prefix("refs/")
        .is_some_and(|rest| !rest.is_empty() && !rest.ends_with('/'));
    if valid_namespace && refspec_ref_is_valid(destination) {
        Ok(())
    } else {
        Err(FetchError::InvalidRefspec {
            refspec: refspec.to_string(),
            reason: "destination must be a valid ref matching refs/heads/* or \
                     refs/remotes/<remote>/* (and must not be a reserved HEAD ref)"
                .to_string(),
        })
    }
}

/// Complete a command-line refspec destination the way Git's `get_local_ref`
/// does: already-`refs/` names are kept, the `heads/`, `tags/` and `remotes/`
/// prefixes gain `refs/`, and everything else becomes `refs/heads/<name>`.
fn complete_refspec_destination(destination: &str) -> String {
    if destination.starts_with("refs/")
        || destination == "HEAD"
        || destination.contains('*')
        || destination.is_empty()
    {
        return destination.to_string();
    }
    for prefix in ["heads/", "tags/", "remotes/"] {
        if destination.starts_with(prefix) {
            return format!("refs/{destination}");
        }
    }
    format!("refs/heads/{destination}")
}

fn parse_fetch_refspec(raw: &str, _remote: &str) -> Result<FetchRefspec, FetchError> {
    if let Some(pattern) = raw.strip_prefix('^') {
        let source_was_short = !pattern.starts_with("refs/") && pattern != "HEAD";
        let short_pattern_ok = source_was_short
            && !pattern.contains('*')
            && refspec_ref_is_valid(&format!("refs/heads/{pattern}"));
        if pattern.is_empty()
            || pattern.starts_with('^')
            || pattern.starts_with('+')
            || pattern.contains(':')
            || (pattern.len() == 40 && pattern.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || !(refspec_ref_is_valid(pattern) || short_pattern_ok)
        {
            return Err(FetchError::InvalidRefspec {
                refspec: raw.to_string(),
                reason: "a negative refspec must be '^' followed by one source ref or glob"
                    .to_string(),
            });
        }
        return Ok(FetchRefspec {
            source: pattern.to_string(),
            negative: true,
            destination: None,
            force: false,
            source_was_short,
            destination_was_short: false,
        });
    }

    if raw.is_empty() || raw.matches(':').count() > 1 {
        return Err(FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason: "expected one source and at most one destination".to_string(),
        });
    }

    let (force, body) = match raw.strip_prefix('+') {
        Some(body) => (true, body),
        None => (false, raw),
    };
    if body.is_empty() {
        return Err(FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason: "source ref must not be empty".to_string(),
        });
    }

    let (source_raw, destination_raw) = match body.split_once(':') {
        Some((source, destination)) if !source.is_empty() && !destination.is_empty() => {
            (source, Some(destination))
        }
        Some(_) => {
            return Err(FetchError::InvalidRefspec {
                refspec: raw.to_string(),
                reason: "both source and destination refs are required".to_string(),
            });
        }
        None => (body, None),
    };
    // Keep short source names verbatim regardless of whether a destination was
    // supplied (CFP-24 / MP2-08 / DEFER-I997-01): `resolve_refspec_source`
    // always runs Git's DWIM order: `refs/heads/<name>` -> `refs/tags/<name>`
    // -> `refs/<name>` -> advertised full OID.
    let source_was_short = !source_raw.starts_with("refs/") && source_raw != "HEAD";
    let source = source_raw.to_string();
    let short_source_ok = source_was_short
        && !source_raw.contains('*')
        && refspec_ref_is_valid(&format!("refs/heads/{source_raw}"));
    if !(refspec_ref_is_valid(&source) || short_source_ok) {
        return Err(FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason:
                "source/destination must be valid full refs with matching optional '*' wildcards"
                    .to_string(),
        });
    }

    let Some(destination_raw) = destination_raw else {
        return Ok(FetchRefspec {
            source,
            negative: false,
            destination: None,
            force,
            source_was_short,
            destination_was_short: false,
        });
    };

    // Git's `get_local_ref` completes a short destination: `heads/`, `tags/` and
    // `remotes/` gain a `refs/` prefix, anything else becomes a local branch
    // (`remote.c:2118-2132`).
    let destination = complete_refspec_destination(destination_raw);
    let destination_was_short = !destination_raw.starts_with("refs/")
        && destination_raw != "HEAD"
        && !destination_raw.contains('*')
        && !["heads/", "tags/", "remotes/"]
            .iter()
            .any(|prefix| destination_raw.starts_with(prefix));

    let source_wildcards = source.matches('*').count();
    let destination_wildcards = destination.matches('*').count();
    if !refspec_ref_is_valid(&destination) || source_wildcards != destination_wildcards {
        return Err(FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason:
                "source/destination must be valid full refs with matching optional '*' wildcards"
                    .to_string(),
        });
    }
    if is_mirror_wildcard_refspec(&source, &destination) {
        return Ok(FetchRefspec {
            source,
            negative: false,
            destination: Some(destination),
            force,
            source_was_short,
            destination_was_short,
        });
    }
    if destination.starts_with("refs/tags/")
        && !source_was_short
        && !source.starts_with("refs/tags/")
    {
        return Err(FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason: "a refs/tags/* destination requires a refs/tags/* source".to_string(),
        });
    }
    validate_fetch_destination(&destination, raw)?;

    Ok(FetchRefspec {
        source,
        negative: false,
        destination: Some(destination),
        force,
        source_was_short,
        destination_was_short,
    })
}

/// Apply Git's `filter_prefetch_refspec` before source expansion. Rewriting the
/// raw destination before normal parsing also accepts an unqualified wildcard
/// destination such as `bogus/*`, which becomes `refs/prefetch/bogus/*`.
fn parse_prefetch_fetch_refspec(
    raw: &str,
    remote: &str,
) -> Result<Option<FetchRefspec>, FetchError> {
    if raw.starts_with('^') {
        return parse_fetch_refspec(raw, remote).map(Some);
    }

    let body = raw.strip_prefix('+').unwrap_or(raw);
    let Some((source, destination)) = body.split_once(':') else {
        parse_fetch_refspec(raw, remote)?;
        return Ok(None);
    };
    let destination = destination.strip_prefix("refs/").unwrap_or(destination);
    let force = if raw.starts_with('+') { "+" } else { "" };
    let rewritten = format!("{force}{source}:refs/prefetch/{destination}");
    let mut spec = parse_fetch_refspec(&rewritten, remote).map_err(|error| match error {
        FetchError::InvalidRefspec { reason, .. } => FetchError::InvalidRefspec {
            refspec: raw.to_string(),
            reason,
        },
        other => other,
    })?;
    if spec.source.starts_with("refs/tags/") {
        return Ok(None);
    }
    spec.force = true;
    Ok(Some(spec))
}

fn parse_fetch_refspec_for_mode(
    raw: &str,
    remote: &str,
    prefetch: bool,
) -> Result<Option<FetchRefspec>, FetchError> {
    if prefetch {
        parse_prefetch_fetch_refspec(raw, remote)
    } else {
        parse_fetch_refspec(raw, remote).map(Some)
    }
}

struct ConfiguredFetchRefspecs {
    specs: Vec<FetchRefspec>,
    /// Distinguishes an absent remote fetch mapping (which uses the caller's
    /// existing implicit default) from an explicitly negative-only mapping.
    has_remote_entries: bool,
}

async fn configured_fetch_refspecs(remote: &str) -> Result<ConfiguredFetchRefspecs, FetchError> {
    configured_fetch_refspecs_for_mode(remote, false).await
}

async fn configured_fetch_refspecs_for_mode(
    remote: &str,
    prefetch: bool,
) -> Result<ConfiguredFetchRefspecs, FetchError> {
    let prefix = format!("remote.{remote}.");
    let key = format!("{prefix}fetch");
    let entries = ConfigKv::get_var_all_case_insensitive(&prefix, "fetch")
        .await
        .map_err(|error| FetchError::ConfigRead {
            key: key.clone(),
            message: error.to_string(),
        })?;
    let has_remote_entries = !entries.is_empty();
    let mut specs = Vec::new();
    for entry in entries {
        if let Some(spec) = parse_fetch_refspec_for_mode(&entry.value, remote, prefetch)? {
            specs.push(spec);
        }
    }

    // Issue #1265 explicitly accepts this Libra configuration surface. Git
    // 2.52.0 ignores the key, so it is intentionally additive rather than a
    // claim about that installed Git version's behavior.
    let global_entries = ConfigKv::get_var_all_case_insensitive("fetch.", "negativeRefSpec")
        .await
        .map_err(|error| FetchError::ConfigRead {
            key: "fetch.negativeRefSpec".to_string(),
            message: error.to_string(),
        })?;
    for entry in global_entries {
        let spec = parse_fetch_refspec(&entry.value, remote)?;
        if !spec.negative {
            return Err(FetchError::InvalidRefspec {
                refspec: entry.value,
                reason: "fetch.negativeRefSpec requires a negative refspec".to_string(),
            });
        }
        specs.push(spec);
    }
    Ok(ConfiguredFetchRefspecs {
        specs,
        has_remote_entries,
    })
}

pub(crate) async fn validate_configured_fetch_refspecs(remote: &str) -> Result<(), FetchError> {
    configured_fetch_refspecs(remote).await.map(|_| ())
}

async fn validate_configured_fetch_refspecs_for_mode(
    remote: &str,
    prefetch: bool,
) -> Result<(), FetchError> {
    configured_fetch_refspecs_for_mode(remote, prefetch)
        .await
        .map(|_| ())
}

pub(crate) async fn configured_fetch_has_negative_refspecs(
    remote: &str,
) -> Result<bool, FetchError> {
    Ok(configured_fetch_refspecs(remote)
        .await?
        .specs
        .iter()
        .any(|spec| spec.negative))
}

/// Resolve a non-wildcard refspec source (ADR-I997-01 / CFP-24):
/// explicit `refs/*` / `HEAD`, or short name in Git's DWIM order
/// (`refs/heads/<name>` -> `refs/tags/<name>` -> `refs/<name>` -> advertised
/// full OID), returning the base ref and its peeled commit (annotated tags).
fn resolve_refspec_source<'a>(
    spec: &FetchRefspec,
    refs: &'a [DiscRef],
) -> Result<(&'a DiscRef, Option<String>), FetchError> {
    let base = if spec.source_was_short && !spec.source.starts_with("refs/") {
        let branch = format!("refs/heads/{}", spec.source);
        let tag = format!("refs/tags/{}", spec.source);
        let generic = format!("refs/{}", spec.source);
        refs.iter()
            .find(|reference| reference.name() == branch)
            .or_else(|| refs.iter().find(|reference| reference.name() == tag))
            .or_else(|| refs.iter().find(|reference| reference.name() == generic))
            .or_else(|| {
                refs.iter().find(|reference| {
                    !reference.name().ends_with("^{}") && reference.hash() == spec.source
                })
            })
            .or_else(|| {
                refs.iter()
                    .find(|reference| reference.hash() == spec.source)
            })
    } else {
        refs.iter()
            .find(|reference| reference.name() == spec.source)
    }
    .ok_or_else(|| FetchError::RemoteBranchNotFound {
        branch: short_remote_ref(&spec.source).to_string(),
        remote: String::new(),
    })?;
    let peeled = refs
        .iter()
        .find(|reference| reference.name() == format!("{}^{{}}", base.name()))
        .map(|reference| reference.hash().to_string());
    Ok((base, peeled))
}

fn build_single_fetch_ref_plan(
    spec: &FetchRefspec,
    base: &DiscRef,
    peeled: Option<String>,
    remote: &str,
) -> Result<FetchRefPlan, FetchError> {
    let is_tag = base.name().starts_with("refs/tags/");
    if let Some(mut destination) = spec.destination.clone() {
        if is_tag && spec.destination_was_short {
            let short = destination
                .strip_prefix("refs/heads/")
                .unwrap_or(&destination)
                .to_string();
            destination = format!("refs/tags/{short}");
        }
        let tag_destination = destination.starts_with("refs/tags/");
        if tag_destination && !is_tag {
            return Err(FetchError::InvalidRefspec {
                refspec: format!("{}:{}", spec.source, destination),
                reason: "a refs/tags/* destination requires a refs/tags/* source".to_string(),
            });
        }
        let effective_hash = if is_tag && !tag_destination {
            peeled.clone().unwrap_or_else(|| base.hash().to_string())
        } else {
            base.hash().to_string()
        };
        let mut extra_wants = Vec::new();
        if is_tag {
            if tag_destination {
                if let Some(peeled_hash) = peeled {
                    extra_wants.push(peeled_hash);
                }
            } else {
                extra_wants.push(base.hash().to_string());
            }
        }
        return Ok(FetchRefPlan {
            reference: libra_protocol::root_internal::new_discovered_reference(
                effective_hash,
                base.name().to_string(),
            ),
            destination,
            force: spec.force,
            extra_wants,
            update_tracking: true,
            explicit_destination: true,
        });
    }

    // No explicit `:dest`: branches/MRs derive their default tracking ref
    // (which callers may suppress via `--refmap=` or anonymous fetch), while
    // tags and other refs fetch into `FETCH_HEAD` only (`update_tracking = false`),
    // peeling annotated tags to their commit OID for `FETCH_HEAD` while wanting
    // both the tag object and peeled commit.
    if is_tag {
        let effective_hash = peeled.clone().unwrap_or_else(|| base.hash().to_string());
        let mut extra_wants = Vec::new();
        if peeled.is_some() {
            extra_wants.push(base.hash().to_string());
        }
        return Ok(FetchRefPlan {
            reference: libra_protocol::root_internal::new_discovered_reference(
                effective_hash,
                base.name().to_string(),
            ),
            destination: base.name().to_string(),
            force: spec.force,
            extra_wants,
            update_tracking: false,
            explicit_destination: false,
        });
    }

    if let Ok(destination) = default_fetch_destination(remote, base.name()) {
        return Ok(FetchRefPlan {
            reference: base.clone(),
            destination,
            force: spec.force,
            extra_wants: Vec::new(),
            update_tracking: true,
            explicit_destination: false,
        });
    }

    Ok(FetchRefPlan {
        reference: base.clone(),
        destination: base.name().to_string(),
        force: spec.force,
        extra_wants: Vec::new(),
        update_tracking: false,
        explicit_destination: false,
    })
}

fn expand_refspec(
    spec: &FetchRefspec,
    refs: &[DiscRef],
    remote: &str,
) -> Result<Vec<FetchRefPlan>, FetchError> {
    let mut plans = Vec::new();
    if let Some((source_prefix, source_suffix)) = spec.source.split_once('*') {
        if let Some(spec_destination) = spec.destination.as_deref() {
            let (destination_prefix, destination_suffix) = spec_destination
                .split_once('*')
                .ok_or_else(|| FetchError::InvalidRefspec {
                    refspec: format!("{}:{spec_destination}", spec.source),
                    reason: "destination wildcard is missing".to_string(),
                })?;
            for reference in refs {
                if reference.name().ends_with("^{}") || reference.name() == "HEAD" {
                    continue;
                }
                if is_mirror_wildcard_refspec(&spec.source, spec_destination)
                    && reference.name().starts_with("refs/tags/")
                {
                    continue;
                }
                if let Some(middle) = reference
                    .name()
                    .strip_prefix(source_prefix)
                    .and_then(|value| value.strip_suffix(source_suffix))
                {
                    let destination = format!("{destination_prefix}{middle}{destination_suffix}");
                    if !refspec_ref_is_valid(&destination) {
                        return Err(FetchError::InvalidRefspec {
                            refspec: format!("{}:{spec_destination}", spec.source),
                            reason: format!(
                                "wildcard expansion produced invalid destination '{destination}'"
                            ),
                        });
                    }
                    validate_fetch_destination(
                        &destination,
                        &format!("{}:{spec_destination}", spec.source),
                    )?;
                    plans.push(FetchRefPlan {
                        reference: reference.clone(),
                        destination,
                        force: spec.force,
                        extra_wants: Vec::new(),
                        update_tracking: true,
                        explicit_destination: true,
                    });
                }
            }
        } else {
            for reference in refs {
                if reference.name().ends_with("^{}") || reference.name() == "HEAD" {
                    continue;
                }
                if reference
                    .name()
                    .strip_prefix(source_prefix)
                    .and_then(|value| value.strip_suffix(source_suffix))
                    .is_some()
                {
                    let peeled = refs
                        .iter()
                        .find(|entry| entry.name() == format!("{}^{{}}", reference.name()))
                        .map(|entry| entry.hash().to_string());
                    plans.push(build_single_fetch_ref_plan(
                        spec, reference, peeled, remote,
                    )?);
                }
            }
        }
    } else {
        let (base, peeled) = resolve_refspec_source(spec, refs).map_err(|err| match err {
            FetchError::RemoteBranchNotFound { branch, .. } => FetchError::RemoteBranchNotFound {
                branch,
                remote: remote.to_string(),
            },
            other => other,
        })?;
        plans.push(build_single_fetch_ref_plan(spec, base, peeled, remote)?);
    }
    Ok(plans)
}

fn filter_negative_fetch_ref_plans(
    plans: Vec<FetchRefPlan>,
    specs: &[FetchRefspec],
) -> Vec<FetchRefPlan> {
    let negative_patterns = specs
        .iter()
        .filter(|spec| spec.negative)
        .map(|spec| spec.source.as_str())
        .collect::<Vec<_>>();
    plans
        .into_iter()
        .filter(|plan| {
            !negative_patterns
                .iter()
                .any(|pattern| refspec_pattern_matches(pattern, plan.reference.name()))
        })
        .collect()
}

fn remote_head_only_fetch_plans(remote: &str, refs: &[DiscRef]) -> Vec<FetchRefPlan> {
    refs.iter()
        .find(|reference| reference.name() == HEAD)
        .cloned()
        .map(|head_ref| {
            vec![FetchRefPlan {
                reference: head_ref,
                destination: format!("refs/remotes/{remote}/HEAD"),
                force: true,
                extra_wants: Vec::new(),
                update_tracking: false,
                explicit_destination: false,
            }]
        })
        .unwrap_or_default()
}

async fn build_fetch_ref_plans(
    remote: &str,
    refs: &[DiscRef],
    branch: Option<&str>,
    single_branch: bool,
    refmap: Option<&str>,
    empty_config_fetches_head_only: bool,
    prefetch: bool,
) -> Result<Vec<FetchRefPlan>, FetchError> {
    if single_branch {
        return single_branch_fetch_plans(remote, refs, branch, refmap, prefetch).await;
    }
    if branch.is_none() && refmap == Some("") {
        // Anonymous repository fetch with no explicit refspec (e.g.
        // `libra fetch .` or `libra fetch --dry-run .`): fetch only remote
        // HEAD into FETCH_HEAD without creating any remote-tracking refs.
        // Prefetch is the exception: an empty selection stays empty.
        return Ok(if prefetch {
            Vec::new()
        } else {
            remote_head_only_fetch_plans(remote, refs)
        });
    }
    let (specs, has_remote_entries) = if branch.is_some() {
        (Vec::new(), false)
    } else {
        let configured = configured_fetch_refspecs_for_mode(remote, prefetch).await?;
        (configured.specs, configured.has_remote_entries)
    };

    let plans = if !has_remote_entries {
        if prefetch {
            // Prefetch never synthesizes the ordinary remote-HEAD fallback when
            // filtering (or configuration) leaves no positive refspec.
            Vec::new()
        } else if branch.is_none() && empty_config_fetches_head_only {
            // CFP-16 / Git semantics: when a configured remote has no
            // `remote.<name>.fetch` refspecs (for example after `clone
            // --single-branch` from a detached HEAD), fetch remote `HEAD` into
            // `FETCH_HEAD` only without inventing `refs/remotes/<remote>/*`.
            remote_head_only_fetch_plans(remote, refs)
        } else {
            refs.iter()
                .filter_map(|reference| {
                    default_fetch_destination(remote, reference.name())
                        .ok()
                        .map(|destination| FetchRefPlan {
                            reference: reference.clone(),
                            destination,
                            force: true,
                            extra_wants: Vec::new(),
                            update_tracking: true,
                            explicit_destination: false,
                        })
                })
                .collect::<Vec<_>>()
        }
    } else {
        let mut expanded = Vec::new();
        for spec in specs.iter().filter(|spec| !spec.negative) {
            expanded.extend(expand_refspec(spec, refs, remote)?);
        }
        expanded
    };

    deduplicate_fetch_ref_plans(filter_negative_fetch_ref_plans(plans, &specs))
}

/// `git fetch <remote> <ref>` on a single-branch clone or CLI refspec: when the
/// configured refspec / `--refmap` maps the resolved ref, update that tracking
/// ref. When it does not (e.g. `refs/tags/c1`, anonymous `.`, or `--refmap=""`),
/// still fetch the objects and record `FETCH_HEAD`, without creating an
/// unwanted tracking ref.
async fn single_branch_fetch_plans(
    remote: &str,
    refs: &[DiscRef],
    branch: Option<&str>,
    refmap: Option<&str>,
    prefetch: bool,
) -> Result<Vec<FetchRefPlan>, FetchError> {
    let Some(raw) = branch else {
        return Ok(Vec::new());
    };
    let Some(parsed) = parse_fetch_refspec_for_mode(raw, remote, prefetch)? else {
        return Ok(Vec::new());
    };
    if parsed.negative {
        return Ok(Vec::new());
    }
    // `--refmap=` (empty) clears the implicit refmap for destination-less CLI
    // refspecs (FETCH_HEAD only), but NEVER suppresses an explicit `src:dst`
    // destination supplied on the command line (Git parity, CFP-06).
    let suppress_tracking = refmap == Some("");
    if parsed.destination.is_some() {
        return expand_refspec(&parsed, refs, remote);
    }
    // `--refmap=<spec>` replaces the configured mapping used to derive the
    // tracking destination for a command-line refspec. An empty value means no
    // configured mapping (FETCH_HEAD only). Without `--refmap`, fall back to the
    // configured `remote.<name>.fetch`.
    let configured = match refmap {
        Some(mapping) if !mapping.is_empty() => vec![parse_fetch_refspec(mapping, remote)?],
        Some(_) => Vec::new(),
        None => {
            configured_fetch_refspecs_for_mode(remote, prefetch)
                .await?
                .specs
        }
    }
    .into_iter()
    // A configured negative filters a configured/default fetch, but does not
    // veto an explicitly requested command-line source (Git parity). It is
    // also not a destination mapping.
    .filter(|spec| !spec.negative)
    .collect::<Vec<_>>();
    if configured.is_empty() {
        let mut plans = expand_refspec(&parsed, refs, remote)?;
        if suppress_tracking {
            for plan in &mut plans {
                plan.update_tracking = false;
            }
        }
        return Ok(plans);
    }
    if parsed.source.contains('*') {
        let expanded_sources = expand_refspec(&parsed, refs, remote)?;
        let mut plans = Vec::new();
        for mut source_plan in expanded_sources {
            let mut single_refs = vec![source_plan.reference.clone()];
            if let Some(peeled) = refs
                .iter()
                .find(|entry| entry.name() == format!("{}^{{}}", source_plan.reference.name()))
            {
                single_refs.push(peeled.clone());
            }
            let mut mapped = Vec::new();
            for spec in &configured {
                match expand_refspec(spec, &single_refs, remote) {
                    Ok(mut found) => {
                        for item in &mut found {
                            item.explicit_destination = false;
                        }
                        mapped.extend(found);
                    }
                    Err(FetchError::RemoteBranchNotFound { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            if mapped.is_empty() {
                source_plan.update_tracking = false;
                source_plan.explicit_destination = false;
                plans.push(source_plan);
            } else {
                plans.extend(mapped);
            }
        }
        return Ok(plans);
    }
    let (base, peeled) = resolve_refspec_source(&parsed, refs).map_err(|err| match err {
        FetchError::RemoteBranchNotFound { branch, .. } => FetchError::RemoteBranchNotFound {
            branch,
            remote: remote.to_string(),
        },
        other => other,
    })?;
    let mut requested = vec![base.clone()];
    if let Some(peeled_hash) = &peeled {
        requested.push(libra_protocol::root_internal::new_discovered_reference(
            peeled_hash.clone(),
            format!("{}^{{}}", base.name()),
        ));
    }
    let mut plans = Vec::new();
    for spec in &configured {
        match expand_refspec(spec, &requested, remote) {
            Ok(mut expanded) => {
                for plan in &mut expanded {
                    plan.explicit_destination = false;
                }
                plans.extend(expanded);
            }
            Err(FetchError::RemoteBranchNotFound { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    if plans.is_empty() {
        let mut fallback = build_single_fetch_ref_plan(&parsed, base, peeled, remote)?;
        fallback.update_tracking = false;
        fallback.explicit_destination = false;
        plans.push(fallback);
    }
    Ok(plans)
}

fn deduplicate_fetch_ref_plans(plans: Vec<FetchRefPlan>) -> Result<Vec<FetchRefPlan>, FetchError> {
    let mut deduplicated = Vec::<FetchRefPlan>::new();
    for mut plan in plans {
        if plan.update_tracking
            && let Some(index) = deduplicated.iter().position(|existing| {
                existing.update_tracking && existing.destination == plan.destination
            })
        {
            let existing = &mut deduplicated[index];
            if existing.reference.name() == plan.reference.name() {
                existing.force |= plan.force;
                if plan.explicit_destination {
                    // Explicit duplicate `left:b1 left:b1` collapses to one
                    // ref update and one FETCH_HEAD entry (matching Git).
                    continue;
                }
                // Destination-less duplicate `left left` updates the tracking
                // ref once while preserving both CLI FETCH_HEAD lines in order.
                plan.update_tracking = false;
                deduplicated.push(plan);
                continue;
            }
            return Err(FetchError::InvalidRefspec {
                refspec: plan.destination.clone(),
                reason: "multiple source refs map to the same destination".to_string(),
            });
        }
        deduplicated.push(plan);
    }
    Ok(deduplicated)
}

fn mapped_remote_tracking_branch_names(remote: &str, plans: &[FetchRefPlan]) -> HashSet<String> {
    let prefix = format!("refs/remotes/{remote}/");
    plans
        .iter()
        .filter(|plan| plan.update_tracking)
        .filter_map(|plan| plan.destination.strip_prefix(&prefix).map(str::to_owned))
        .collect()
}

pub(crate) async fn configured_remote_tracking_branch_names(
    remote: &str,
    refs: &[DiscRef],
) -> Result<HashSet<String>, FetchError> {
    let ConfiguredFetchRefspecs {
        specs,
        has_remote_entries,
    } = configured_fetch_refspecs(remote).await?;
    let plans = if !has_remote_entries {
        refs.iter()
            .filter_map(|reference| {
                default_fetch_destination(remote, reference.name())
                    .ok()
                    .map(|destination| FetchRefPlan {
                        reference: reference.clone(),
                        destination,
                        force: true,
                        extra_wants: Vec::new(),
                        update_tracking: true,
                        explicit_destination: false,
                    })
            })
            .collect()
    } else {
        let mut plans = Vec::new();
        for spec in specs.iter().filter(|spec| !spec.negative) {
            match expand_refspec(spec, refs, remote) {
                Ok(expanded) => plans.extend(expanded),
                Err(FetchError::RemoteBranchNotFound { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        deduplicate_fetch_ref_plans(filter_negative_fetch_ref_plans(plans, &specs))?
    };
    let mut names = mapped_remote_tracking_branch_names(remote, &plans);
    if specs.iter().any(|spec| spec.negative) {
        // `remote prune` must preserve excluded destinations even after their
        // source disappears, when expanding the negative against the current
        // advertisement would be too late. Reverse the positive mapping for
        // each existing local tracking ref, just as fetch --prune does.
        let has_positive = specs.iter().any(|spec| !spec.negative);
        let local = Branch::list_branches_result(Some(remote))
            .await
            .map_err(|error| FetchError::UpdateRefs {
                message: format!(
                    "failed to list remote-tracking refs protected by negative refspecs for '{remote}': {error}"
                ),
            })?;
        let prefix = format!("refs/remotes/{remote}/");
        for branch in local {
            let full_ref = if branch.name.starts_with("refs/") {
                branch.name
            } else {
                format!("{prefix}{}", branch.name)
            };
            if let Some(name) = full_ref.strip_prefix(&prefix)
                && (!has_positive || negative_prune_destination_matches(&specs, &full_ref))
            {
                names.insert(name.to_string());
            }
        }
    }
    Ok(names)
}

pub(crate) fn remote_has_branch(refs: &[DiscRef], branch: &str) -> bool {
    let normalized = normalize_branch_ref(branch);
    refs.iter().any(|reference| reference.name() == normalized)
}

pub(crate) fn normalize_remote_url(remote_input: &str, remote_client: &RemoteClient) -> String {
    match remote_client {
        RemoteClient::Http(_) | RemoteClient::Git(_) | RemoteClient::Ssh(_) => {
            remote_input.to_string()
        }
        RemoteClient::Local(client) => client.repo_path().to_string_lossy().to_string(),
        RemoteClient::Bundle(client) => client.path().to_string_lossy().to_string(),
    }
}

/// Fetch from remote repository
/// - `branch` is optional, if `None`, fetch all branches
/// - `single_branch` is bool, if `true`, fetch only the specified branch
/// - `depth` is optional, if `Some(n)`, create a shallow clone with history truncated to n commits
pub async fn fetch_repository(
    remote_config: RemoteConfig,
    branch: Option<String>,
    single_branch: bool,
    depth: Option<usize>,
) {
    if let Err(err) = fetch_repository_safe(
        remote_config,
        branch,
        single_branch,
        depth,
        None,
        &OutputConfig::default(),
    )
    .await
    {
        CliError::from(err).print_stderr();
    }
}

pub async fn fetch_repository_safe(
    remote_config: RemoteConfig,
    branch: Option<String>,
    single_branch: bool,
    depth: Option<usize>,
    tag_cli: Option<TagFetchMode>,
    output: &OutputConfig,
) -> Result<(), FetchError> {
    fetch_repository_with_result(
        remote_config,
        branch,
        single_branch,
        depth,
        false,
        tag_cli,
        false,
        false,
        false,
        false,
        output,
        false,
        None,
        &[],
        false,
        None,
        None,
    )
    .await
    .map(|result| {
        // This surface records no FETCH_HEAD and the fetch's ref updates
        // completed inside — release the pack's `.keep` pin before the
        // result is discarded (leaking it would exempt every prefetch /
        // `remote update` pack from repack forever).
        result.release_pack_pin();
    })
}

#[allow(clippy::too_many_arguments)]
/// Fetch a single object on demand for a promisor (partial) clone.
///
/// Returns `Ok(true)` when the object was fetched and installed locally,
/// `Ok(false)` when this repository is not a promisor clone (no
/// `extensions.partialClone` configured).
pub(crate) async fn lazy_fetch_object(oid: &ObjectHash) -> Result<bool, FetchError> {
    Ok(lazy_fetch_objects(&[*oid]).await? > 0)
}

async fn lazy_fetch_from_remote(
    remote: &RemoteConfig,
    oids: &[ObjectHash],
    promisor_quiet: bool,
) -> Result<usize, FetchError> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let want = oids.iter().map(|oid| oid.to_string()).collect::<Vec<_>>();
    let trace_guard = crate::utils::trace2::start_promisor_fetch(&remote.name, oids.len() as u64);
    let result: Result<usize, FetchError> = async {
        let client = RemoteClient::from_spec_with_remote_and_confirmation(
            &remote.url,
            Some(&remote.name),
            None,
        )
        .await
        .map_err(|err| match err {
            RemoteClientInitError::SshHostKeyPolicy(policy) => FetchError::ConfigRead {
                key: policy.key().to_string(),
                message: policy.to_string(),
            },
            RemoteClientInitError::InvalidSpec(message) => FetchError::LocalState { message },
        })?;
        // Lazy promisor fetches must NEVER inherit `current_active_network_filter()`;
        // every transport branch explicitly passes `filter = None`.
        let mut stream = match &client {
            RemoteClient::Local(inner) => inner.fetch_objects(&[], &want, &[], None, None).await,
            RemoteClient::Git(inner) => {
                inner
                    .fetch_objects_with_expected_shallow_boundaries_and_filter(
                        &[],
                        &want,
                        &[],
                        None,
                        None,
                        None,
                    )
                    .await
            }
            RemoteClient::Bundle(inner) => inner.fetch_objects(&[], &want, &[], None).await,
            RemoteClient::Http(inner) => match inner.discovery_reference(UploadPack).await {
                Ok(discovery) => {
                    inner
                        .fetch_objects_with_capabilities_and_filter(
                            &[],
                            &want,
                            &[],
                            None,
                            &discovery.capabilities,
                            discovery.version,
                            discovery.hash_kind,
                            None,
                        )
                        .await
                }
                Err(error) => Err(IoError::other(format!(
                    "failed to discover HTTPS upload-pack capabilities: {error}"
                ))),
            },
            RemoteClient::Ssh(inner) => {
                inner
                    .fetch_objects_with_expected_shallow_boundaries_and_filter(
                        &[],
                        &want,
                        &[],
                        None,
                        None,
                        None,
                    )
                    .await
            }
        }
        .map_err(|error| FetchError::LocalState {
            message: format!("lazy fetch of {} object(s) failed: {error}", oids.len()),
        })?;
        // The progress meter follows `promisor.quiet` (suppressing lazy promisor
        // transfer output when true) and otherwise falls back to global `--progress`.
        let lazy_progress = if promisor_quiet {
            ProgressMode::None
        } else {
            crate::utils::output::global_progress()
        };
        let lazy_output = OutputConfig {
            progress: lazy_progress,
            ..Default::default()
        };
        let mut data =
            read_fetch_stream_for_kind(&mut stream, &lazy_output, "lazy-fetch", hash_kind).await?;
        let Some(spool_path) = data.take_pack_spool_path() else {
            return Ok(0);
        };
        let (_keep, lock, pack_file, _pin) =
            write_pack_and_index_from_file(&spool_path, data.pack_len, hash_kind, &[]).await?;
        if let Some(path) = pack_file {
            set_hash_kind(hash_kind);
            let received = Arc::new(ReceivedObjects::default());
            build_received_index(&path, hash_kind, false, Some(received.clone()))?;
            drop(lock);
            record_received_objects(&received).await?;
        }
        if matches!(lazy_progress, ProgressMode::Text) {
            eprintln!("Receiving objects: 100%");
        }
        if std::env::var_os("LIBRA_TEST").is_some() {
            eprintln!("libra-test: lazy-fetch want={}", oids.len());
        }
        Ok(oids.len())
    }
    .await;
    trace_guard.finish(if result.is_ok() { 0 } else { 1 });
    result
}

fn check_lazy_fetched_object_present(
    remote_name: &str,
    oid: &ObjectHash,
    check_result: Result<bool, GitError>,
) -> Result<bool, FetchError> {
    check_result.map_err(|source| FetchError::LazyObjectProbe {
        remote: remote_name.to_string(),
        oid: oid.to_string(),
        source,
    })
}

/// Fetch several missing promisor objects in ONE transfer (falling back across
/// additional configured promisor remotes when multiple promisor remotes exist).
///
/// Returns how many objects were installed locally (0 when this repository is not
/// a promisor clone or the remote produced nothing). Under `LIBRA_TEST=1` the
/// seam line `libra-test: lazy-fetch want=<n>` reports the batch size, which is
/// how the sparse/partial merge contract ("one fetch, six objects") is observed.
#[doc(hidden)]
pub async fn lazy_fetch_objects(oids: &[ObjectHash]) -> Result<usize, FetchError> {
    if oids.is_empty() || crate::utils::util::is_lazy_fetch_suppressed() {
        return Ok(0);
    }
    let primary_remote_name = ConfigKv::get_var_case_insensitive("extensions.", "partialclone")
        .await
        .map_err(|error| FetchError::LocalState {
            message: format!("failed to read extensions.partialClone: {error}"),
        })?
        .map(|entry| entry.value);
    let mut candidate_remotes = Vec::new();
    let mut seen_remotes = HashSet::new();
    if let Some(ref primary_name) = primary_remote_name
        && let Some(remote) = ConfigKv::remote_config(primary_name)
            .await
            .map_err(|error| FetchError::LocalState {
                message: format!("failed to read remote.{primary_name}: {error}"),
            })?
    {
        seen_remotes.insert(remote.name.clone());
        candidate_remotes.push(remote);
    }
    let mut all_remotes =
        ConfigKv::all_remote_configs()
            .await
            .map_err(|error| FetchError::LocalState {
                message: format!("failed to list remote configurations: {error}"),
            })?;
    all_remotes.sort_by(|a, b| a.name.cmp(&b.name));
    for remote in all_remotes {
        if seen_remotes.contains(&remote.name) {
            continue;
        }
        let promisor_entry =
            ConfigKv::get_var_case_insensitive(&format!("remote.{}.", remote.name), "promisor")
                .await
                .map_err(|error| FetchError::LocalState {
                    message: format!("failed to read remote.{}.promisor: {error}", remote.name),
                })?;
        let is_promisor = match promisor_entry {
            Some(entry) => {
                crate::internal::config::parse_git_config_bool(&entry.value).unwrap_or(false)
            }
            None => false,
        };
        if is_promisor {
            seen_remotes.insert(remote.name.clone());
            candidate_remotes.push(remote);
        }
    }
    if candidate_remotes.is_empty() {
        return Ok(0);
    }
    let promisor_quiet =
        match crate::internal::config::read_cascaded_config_value_strict_standalone(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "promisor.quiet",
        )
        .await
        {
            Ok(Some(raw)) => {
                crate::internal::config::parse_git_config_bool(&raw).ok_or_else(|| {
                    FetchError::ConfigRead {
                        key: "promisor.quiet".to_string(),
                        message: format!("invalid boolean config value '{raw}'"),
                    }
                })?
            }
            Ok(None) => false,
            Err(error) => {
                return Err(FetchError::ConfigRead {
                    key: "promisor.quiet".to_string(),
                    message: error.to_string(),
                });
            }
        };
    let storage = util::resolve_configured_objects_storage()
        .map_err(|failure| FetchError::StorageConfig { failure })?;
    let mut remaining: Vec<ObjectHash> = oids.to_vec();
    let mut total_fetched = 0usize;
    let mut last_err: Option<FetchError> = None;

    for remote in &candidate_remotes {
        match lazy_fetch_from_remote(remote, &remaining, promisor_quiet).await {
            Ok(0) => {}
            Ok(_) => {
                let mut next_remaining = Vec::new();
                for oid in remaining {
                    if check_lazy_fetched_object_present(
                        &remote.name,
                        &oid,
                        storage.exist_checked(&oid),
                    )? {
                        total_fetched += 1;
                    } else {
                        next_remaining.push(oid);
                    }
                }
                remaining = next_remaining;
                if remaining.is_empty() {
                    return Ok(total_fetched);
                }
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    if !remaining.is_empty() && candidate_remotes.len() > 1 && remaining.len() > 1 {
        let mut still_missing = Vec::new();
        for oid in remaining {
            let mut resolved = false;
            let mut per_oid_err: Option<FetchError> = None;
            for remote in &candidate_remotes {
                match lazy_fetch_from_remote(remote, &[oid], promisor_quiet).await {
                    Ok(_) => {
                        if check_lazy_fetched_object_present(
                            &remote.name,
                            &oid,
                            storage.exist_checked(&oid),
                        )? {
                            total_fetched += 1;
                            resolved = true;
                            break;
                        }
                    }
                    Err(err) => {
                        per_oid_err = Some(err);
                    }
                }
            }
            if !resolved {
                still_missing.push(oid);
                if let Some(err) = per_oid_err {
                    last_err = Some(err);
                }
            }
        }
        remaining = still_missing;
    }

    if remaining.is_empty() {
        return Ok(total_fetched);
    }
    match last_err {
        Some(err) => Err(err),
        None => Ok(total_fetched),
    }
}

// The fetch pipeline mirrors Git's option surface; the arguments are already
// grouped by caller and splitting them into a struct would churn every caller.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_repository_with_result(
    remote_config: RemoteConfig,
    branch: Option<String>,
    single_branch: bool,
    depth: Option<usize>,
    dry_run: bool,
    tag_cli: Option<TagFetchMode>,
    force: bool,
    prune: bool,
    prune_tags: bool,
    notes: bool,
    output: &OutputConfig,
    update_head_ok: bool,
    refmap: Option<&str>,
    negotiation_tip: &[String],
    unshallow: bool,
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
) -> Result<FetchRepositoryResult, FetchError> {
    fetch_repository_with_result_reusing(
        remote_config,
        branch,
        single_branch,
        depth,
        dry_run,
        tag_cli,
        force,
        prune,
        prune_tags,
        notes,
        output,
        update_head_ok,
        refmap,
        negotiation_tip,
        unshallow,
        &[],
        filter,
        bundle_verification,
    )
    .await
}

/// Apply verified bundle heads and retained pack objects from CLN-05/06 to fetch
/// negotiation (CLN-07 / ADR-CLN-07):
/// - Append each verified bundle head OID to `have` (deduplicated).
/// - Remove from `want` any OID already present in `bundle_verification.objects`
///   via O(1) set lookup (never re-walking the object store).
fn apply_bundle_verification_to_negotiation(
    want: &mut Vec<String>,
    have: &mut Vec<String>,
    bundle_verification: &crate::command::bundle::bundle_uri::BundleVerification,
    hash_kind: HashKind,
) {
    let mut have_seen: HashSet<String> = have.iter().cloned().collect();
    for (_, head_oid) in &bundle_verification.heads {
        if have_seen.insert(head_oid.clone()) {
            have.push(head_oid.clone());
        }
    }
    want.retain(|oid_hex| {
        let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, oid_hex) else {
            return true;
        };
        !bundle_verification.objects.contains(&oid)
    });
}

/// Under `TagFetchMode::AutoFollow`, keep annotated tag objects in `want` when
/// their peeled target is already satisfied by a verified bundle (so the remote
/// will not send the tag via `include-tag`), unless the tag object itself is
/// already in the verified bundle's retained object set.
fn append_bundle_autofollow_tag_wants(
    want: &mut Vec<String>,
    discovery_refs: &[DiscRef],
    bundle_verification: &crate::command::bundle::bundle_uri::BundleVerification,
    hash_kind: HashKind,
) {
    let peeled_targets: std::collections::HashMap<&str, &str> = discovery_refs
        .iter()
        .filter_map(|r| {
            r.name()
                .strip_suffix("^{}")
                .filter(|base| base.starts_with("refs/tags/"))
                .map(|base| (base, r.hash()))
        })
        .collect();

    for r in discovery_refs {
        if !r.name().starts_with("refs/tags/") || r.name().ends_with("^{}") {
            continue;
        }
        let Some(peeled_hex) = peeled_targets.get(r.name()) else {
            continue;
        };
        let Ok(peeled_oid) =
            crate::internal::object_format::parse_hex_for_kind(hash_kind, peeled_hex)
        else {
            continue;
        };
        let Ok(tag_oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, r.hash())
        else {
            continue;
        };
        if bundle_verification.objects.contains(&peeled_oid)
            && !bundle_verification.objects.contains(&tag_oid)
        {
            want.push(r.hash().to_string());
        }
    }
    want.sort();
    want.dedup();
}

const MAX_ALTERNATE_CLOSURE_PROBES: usize = 100_000;

/// Check iteratively whether `root` and every object reachable from it (commits,
/// parents, trees, blobs, tags; excluding submodule gitlinks) is already present
/// in `storage` (which includes any registered `objects/info/alternates`).
/// Fails closed (`false`) on missing/corrupt objects or if `budget` is exceeded.
fn is_object_closure_present_in_storage(
    storage: &crate::utils::client_storage::ClientStorage,
    root: ObjectHash,
    known_complete: &mut HashSet<ObjectHash>,
    budget: &mut usize,
) -> bool {
    use git_internal::internal::object::{
        ObjectTrait as _,
        tag::Tag,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    };

    if known_complete.contains(&root) {
        return true;
    }
    let mut stack = vec![root];
    let mut visiting: HashSet<ObjectHash> = HashSet::new();
    while let Some(oid) = stack.pop() {
        if known_complete.contains(&oid) || !visiting.insert(oid) {
            continue;
        }
        if *budget == 0 {
            return false;
        }
        *budget -= 1;

        let Ok(obj_type) = storage.get_object_type(&oid) else {
            return false;
        };
        match obj_type {
            ObjectType::Blob => {}
            ObjectType::Commit => {
                let Ok((raw, ObjectType::Commit)) = storage.get_typed(&oid) else {
                    return false;
                };
                let Ok(commit) = Commit::from_bytes(&raw, oid) else {
                    return false;
                };
                stack.push(commit.tree_id);
                for parent in commit.parent_commit_ids {
                    stack.push(parent);
                }
            }
            ObjectType::Tree => {
                let Ok((raw, ObjectType::Tree)) = storage.get_typed(&oid) else {
                    return false;
                };
                let Ok(tree) = Tree::from_bytes(&raw, oid) else {
                    return false;
                };
                for item in tree.tree_items {
                    if item.mode != TreeItemMode::Commit {
                        stack.push(item.id);
                    }
                }
            }
            ObjectType::Tag => {
                let Ok((raw, ObjectType::Tag)) = storage.get_typed(&oid) else {
                    return false;
                };
                let Ok(tag) = Tag::from_bytes(&raw, oid) else {
                    return false;
                };
                stack.push(tag.object_hash);
            }
            _ => return false,
        }
    }
    known_complete.extend(visiting);
    true
}

/// Apply registered `objects/info/alternates` repositories (e.g. from
/// `clone --reference` / `--reference-if-able`) to fetch negotiation (`CFP-14`):
/// - Advertise ref tips present in each alternate repository as `have` OIDs so
///   the remote only transfers objects absent from the alternates.
/// - Drop from `want` any OID whose full reachable object closure is already
///   available in `storage` (so a full-overlap reference borrows with zero
///   transferred objects while a partial-overlap reference fetches only the
///   missing delta commits).
async fn apply_alternates_to_negotiation(
    want: &mut Vec<String>,
    have: &mut Vec<String>,
    storage: &crate::utils::client_storage::ClientStorage,
    discovery_refs: &[DiscRef],
    tag_mode: TagFetchMode,
    hash_kind: HashKind,
) {
    let Ok(objects_dir) = path::try_objects() else {
        return;
    };
    let alternates = crate::internal::alternates::resolve_chain(&objects_dir);
    if alternates.is_empty() {
        return;
    }

    const MAX_ALTERNATE_HAVE_COMMITS: usize = 1024;
    let mut have_seen: HashSet<String> = have.iter().cloned().collect();
    let mut alt_commit_queue: std::collections::VecDeque<ObjectHash> =
        std::collections::VecDeque::new();
    let mut alt_commit_visited: HashSet<ObjectHash> = HashSet::new();
    for alt_objects in &alternates {
        let Some(alt_gitdir) = alt_objects.parent() else {
            continue;
        };
        let Ok(client) = LocalClient::from_path(alt_gitdir) else {
            continue;
        };
        let Ok(alt_discovery) = client.discovery_reference(UploadPack).await else {
            continue;
        };
        if alt_discovery.hash_kind != hash_kind {
            continue;
        }
        for r in alt_discovery.refs {
            if r.name().ends_with("^{}") {
                continue;
            }
            let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, r.hash())
            else {
                continue;
            };
            if let Ok(obj_type) = storage.get_object_type(&oid) {
                let hex = oid.to_string();
                if have_seen.insert(hex.clone()) {
                    have.push(hex);
                }
                if obj_type == git_internal::internal::object::types::ObjectType::Commit
                    && alt_commit_visited.insert(oid)
                {
                    alt_commit_queue.push_back(oid);
                }
            }
        }
    }
    // Walk ancestors of alternate ref tips (bounded) so even when the
    // alternate repo has diverged ahead of the source repo, shared base
    // commits are still advertised as `have` and borrowed rather than re-sent.
    let mut walked_commits = 0usize;
    while let Some(commit_oid) = alt_commit_queue.pop_front() {
        if walked_commits >= MAX_ALTERNATE_HAVE_COMMITS {
            break;
        }
        walked_commits += 1;
        let Ok(raw) = storage.get(&commit_oid) else {
            continue;
        };
        let Ok(commit) =
            <Commit as git_internal::internal::object::ObjectTrait>::from_bytes(&raw, commit_oid)
        else {
            continue;
        };
        for parent in commit.parent_commit_ids {
            if alt_commit_visited.insert(parent) && storage.get_object_type(&parent).is_ok() {
                let hex = parent.to_string();
                if have_seen.insert(hex.clone()) {
                    have.push(hex);
                }
                alt_commit_queue.push_back(parent);
            }
        }
    }

    let mut known_complete: HashSet<ObjectHash> = HashSet::new();
    let mut budget = MAX_ALTERNATE_CLOSURE_PROBES;
    want.retain(|oid_hex| {
        let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, oid_hex) else {
            return true;
        };
        if is_object_closure_present_in_storage(storage, oid, &mut known_complete, &mut budget) {
            let hex = oid.to_string();
            if have_seen.insert(hex.clone()) {
                have.push(hex);
            }
            false
        } else {
            true
        }
    });

    if tag_mode == TagFetchMode::AutoFollow {
        let peeled_targets: std::collections::HashMap<&str, &str> = discovery_refs
            .iter()
            .filter_map(|r| {
                r.name()
                    .strip_suffix("^{}")
                    .filter(|base| base.starts_with("refs/tags/"))
                    .map(|base| (base, r.hash()))
            })
            .collect();
        for r in discovery_refs {
            if !r.name().starts_with("refs/tags/") || r.name().ends_with("^{}") {
                continue;
            }
            let Some(peeled_hex) = peeled_targets.get(r.name()) else {
                continue;
            };
            let Ok(peeled_oid) =
                crate::internal::object_format::parse_hex_for_kind(hash_kind, peeled_hex)
            else {
                continue;
            };
            let Ok(tag_oid) =
                crate::internal::object_format::parse_hex_for_kind(hash_kind, r.hash())
            else {
                continue;
            };
            if known_complete.contains(&peeled_oid) && storage.get_object_type(&tag_oid).is_err() {
                want.push(r.hash().to_string());
            }
        }
        want.sort();
        want.dedup();
    }
}

#[cfg(debug_assertions)]
fn record_fetch_negotiation_log(have: &[String], want: &[String]) {
    if std::env::var_os("LIBRA_TEST").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let Some(path) = std::env::var_os("LIBRA_TEST_FETCH_NEGOTIATION_LOG") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        for oid in have {
            let _ = writeln!(file, "have {oid}");
        }
        for oid in want {
            let _ = writeln!(file, "want {oid}");
        }
    }
}

#[cfg(not(debug_assertions))]
fn record_fetch_negotiation_log(_have: &[String], _want: &[String]) {}

#[cfg(debug_assertions)]
fn record_fetch_negotiation_transport_call() {
    if std::env::var_os("LIBRA_TEST").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let Some(path) = std::env::var_os("LIBRA_TEST_FETCH_NEGOTIATION_LOG") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = writeln!(file, "fetch_objects");
    }
}

#[cfg(not(debug_assertions))]
fn record_fetch_negotiation_transport_call() {}

/// Invoke the object transport only when `want` is non-empty, logging the final
/// negotiation vectors in debug test builds (ADR-CLN-07).
async fn run_negotiated_transport<T, F, Fut>(
    have: &[String],
    want: &[String],
    empty_value: T,
    transport: F,
) -> Result<T, FetchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, FetchError>>,
{
    record_fetch_negotiation_log(have, want);
    if want.is_empty() {
        return Ok(empty_value);
    }
    record_fetch_negotiation_transport_call();
    transport().await
}

#[derive(Debug, Clone)]
enum FetchPlanMode<'a> {
    Standard {
        branch: Option<String>,
        single_branch: bool,
        refmap: Option<&'a str>,
        empty_config_fetches_head_only: bool,
        prefetch: bool,
    },
    /// Multiple explicit CLI refspecs in one atomic fetch (CFP-25 / `#1000`):
    /// one remote discovery, full up-front validation & expansion, one pack
    /// transfer, one atomic ref transaction, and one ordered `FETCH_HEAD`.
    MultiRefspec {
        refspecs: Vec<String>,
        refmap: Option<&'a str>,
        prefetch: bool,
    },
    /// Pull from an anonymous repository without a refspec (ADR-PL-07 / PL-10):
    /// reuse a single discovery to fetch the remote's advertised `HEAD`
    /// (symbolic or detached) without writing any remote-tracking ref.
    RemoteHeadOnly,
    /// Clone `--revision=<ref-or-oid>` (CFP-08): fetch a single resolved
    /// commit OID (with optional `--depth`) without creating any local or
    /// remote-tracking refs.
    DirectOid { oid: String },
}

/// Fetch a single resolved revision commit OID for `libra clone --revision`.
///
/// Reuses the standard fetch transport (including `--depth`, object filters,
/// and `--bundle-uri`), writes no local or remote-tracking refs, and returns
/// the fetch summary so `clone` can check out the commit as a detached HEAD.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_revision_oid_for_clone(
    remote_config: RemoteConfig,
    oid: String,
    depth: Option<usize>,
    notes: bool,
    output: &OutputConfig,
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
) -> Result<FetchRepositoryResult, FetchError> {
    let (result, _, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        FetchPlanMode::DirectOid { oid },
        depth,
        false,
        Some(TagFetchMode::NoTags),
        false,
        false,
        false,
        notes,
        output,
        false,
        &[],
        false,
        &[],
        filter,
        bundle_verification,
        false,
        false,
        false,
        None,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    Ok(result)
}

/// Fetch one or more explicit refspecs in a single transfer for `libra clone --bare`
/// (`DEFER-CLN-08`: maps remote `refs/heads/*` directly into local `refs/heads/*`
/// without persisting `remote.<name>.fetch` or `refs/remotes/<name>/*`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_refspecs_for_clone(
    remote_config: RemoteConfig,
    refspecs: Vec<String>,
    depth: Option<usize>,
    tag_mode: TagFetchMode,
    notes: bool,
    output: &OutputConfig,
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
) -> Result<FetchRepositoryResult, FetchError> {
    let (result, _, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        FetchPlanMode::MultiRefspec {
            refspecs,
            refmap: None,
            prefetch: false,
        },
        depth,
        false,
        Some(tag_mode),
        false,
        false,
        false,
        notes,
        output,
        true,
        &[],
        false,
        &[],
        filter,
        bundle_verification,
        false,
        false,
        false,
        None,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    Ok(result)
}

/// Fetch the remote's advertised `HEAD` (symbolic or detached) for `libra pull`
/// against an anonymous repository with no refspec (ADR-PL-07 / PL-10).
///
/// Reuses one discovery, updates no remote-tracking references, and returns the
/// fetch summary together with the fetched `HEAD` commit OID. Returns
/// [`FetchError::RemoteBranchNotFound`] (`couldn't find remote ref HEAD`) when
/// the remote advertises no `HEAD`.
pub(crate) async fn fetch_remote_head_for_pull(
    remote_config: RemoteConfig,
    depth: Option<usize>,
    notes: bool,
    output: &OutputConfig,
) -> Result<(FetchRepositoryResult, String), FetchError> {
    let remote_name = remote_config.name.clone();
    let (result, head_oid, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        FetchPlanMode::RemoteHeadOnly,
        depth,
        false,
        None,
        false,
        false,
        false,
        notes,
        output,
        false,
        &[],
        false,
        &[],
        None,
        None,
        false,
        false,
        false,
        None,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    let head_oid = head_oid.ok_or(FetchError::RemoteBranchNotFound {
        branch: HEAD.to_string(),
        remote: remote_name,
    })?;
    Ok((result, head_oid))
}

/// Fetch explicit refspecs for `libra pull` (CFP-24 / MP2-08 /
/// `DEFER-I997-01` / I1265-01): one positive integration target plus optional
/// negative source filters. The pull layer rejects additional positive targets.
///
/// When `suppress_tracking` is true (anonymous repository pulls),
/// destination-less refspecs fetch into `FETCH_HEAD` only (`refmap: Some("")`)
/// without creating or advancing `refs/remotes/*` tracking branches; explicit
/// `src:dst` refspecs continue to write their requested destination.
///
/// Returns `(result, untracked_oid)`: when the refspec resolved to a tag,
/// arbitrary `refs/<other>`, OID, or unmapped ref fetched into `FETCH_HEAD`
/// only (`update_tracking == false`), `untracked_oid` carries its resolved
/// (and for annotated tags, peeled) commit OID so `pull` can integrate it
/// directly without expecting a `refs/remotes/<remote>/<ref>` branch ref.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_refspec_for_pull(
    remote_config: RemoteConfig,
    refspecs: Vec<String>,
    suppress_tracking: bool,
    defer_checked_out_branch: Option<&str>,
    depth: Option<usize>,
    notes: bool,
    output: &OutputConfig,
) -> Result<(FetchRepositoryResult, Option<String>), FetchError> {
    let refmap = suppress_tracking.then_some("");
    let plan_mode = if refspecs.len() == 1 {
        FetchPlanMode::Standard {
            branch: refspecs.first().cloned(),
            single_branch: true,
            refmap,
            empty_config_fetches_head_only: false,
            prefetch: false,
        }
    } else {
        FetchPlanMode::MultiRefspec {
            refspecs,
            refmap,
            prefetch: false,
        }
    };
    let (result, untracked_oid, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        plan_mode,
        depth,
        false,
        None,
        false,
        false,
        false,
        notes,
        output,
        false,
        &[],
        false,
        &[],
        None,
        None,
        false,
        false,
        false,
        defer_checked_out_branch,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    Ok((result, untracked_oid))
}

/// Fetch a configured remote using its configured `remote.<name>.fetch`
/// refspecs for `libra pull <remote>` without an explicit refspec
/// (`DEFER-PL-07`).
pub(crate) async fn fetch_remote_default_for_pull(
    remote_config: RemoteConfig,
    depth: Option<usize>,
    notes: bool,
    output: &OutputConfig,
) -> Result<FetchRepositoryResult, FetchError> {
    let (result, _untracked_oid, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        FetchPlanMode::Standard {
            branch: None,
            single_branch: false,
            refmap: None,
            empty_config_fetches_head_only: false,
            prefetch: false,
        },
        depth,
        false,
        None,
        false,
        false,
        false,
        notes,
        output,
        false,
        &[],
        false,
        &[],
        None,
        None,
        false,
        false,
        false,
        None,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    Ok(result)
}

/// Write `.libra/FETCH_HEAD` for a single fetched remote result (used by
/// `libra pull` so `FETCH_HEAD` stays synchronized with the fetched ref).
pub(crate) fn write_fetch_head_for_single_remote(
    remote: &FetchRepositoryResult,
) -> Result<(), FetchError> {
    let body = format_fetch_head_for_remotes(std::slice::from_ref(remote));
    write_fetch_head_body(&body, false)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_repository_with_result_reusing(
    remote_config: RemoteConfig,
    branch: Option<String>,
    single_branch: bool,
    depth: Option<usize>,
    dry_run: bool,
    tag_cli: Option<TagFetchMode>,
    force: bool,
    prune: bool,
    prune_tags: bool,
    notes: bool,
    output: &OutputConfig,
    update_head_ok: bool,
    refmap: Option<&str>,
    negotiation_tip: &[String],
    unshallow: bool,
    prior_results: &[FetchRepositoryResult],
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
) -> Result<FetchRepositoryResult, FetchError> {
    let (result, rejection_error) = fetch_repository_with_result_reusing_with_rejections(
        remote_config,
        branch,
        single_branch,
        false,
        false,
        depth,
        dry_run,
        tag_cli,
        force,
        prune,
        prune_tags,
        notes,
        output,
        update_head_ok,
        refmap,
        negotiation_tip,
        unshallow,
        prior_results,
        filter,
        bundle_verification,
        false,
        false,
        false,
    )
    .await?;
    if let Some(error) = rejection_error {
        result.release_pack_pin();
        return Err(error);
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_repository_with_result_reusing_with_rejections(
    remote_config: RemoteConfig,
    branch: Option<String>,
    single_branch: bool,
    prefetch: bool,
    empty_config_fetches_head_only: bool,
    depth: Option<usize>,
    dry_run: bool,
    tag_cli: Option<TagFetchMode>,
    force: bool,
    prune: bool,
    prune_tags: bool,
    notes: bool,
    output: &OutputConfig,
    update_head_ok: bool,
    refmap: Option<&str>,
    negotiation_tip: &[String],
    unshallow: bool,
    prior_results: &[FetchRepositoryResult],
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
    atomic: bool,
    porcelain: bool,
    persist_partial_clone: bool,
) -> Result<(FetchRepositoryResult, Option<FetchError>), FetchError> {
    let (result, _, rejection_error) = fetch_repository_with_result_internal(
        remote_config,
        FetchPlanMode::Standard {
            branch,
            single_branch,
            refmap,
            empty_config_fetches_head_only,
            prefetch,
        },
        depth,
        dry_run,
        tag_cli,
        force,
        prune,
        prune_tags,
        notes,
        output,
        update_head_ok,
        negotiation_tip,
        unshallow,
        prior_results,
        filter,
        bundle_verification,
        atomic,
        porcelain,
        persist_partial_clone,
        None,
    )
    .await?;
    Ok((result, rejection_error))
}

struct PartialCloneConfigRollback {
    remote_name: String,
    written_keys: Vec<String>,
    ops: Vec<crate::storage::ConfigBatchOp>,
}

fn build_partial_clone_rollback_guard(
    remote_name: &str,
    write_ops: &[crate::storage::ConfigBatchOp],
    applied: Vec<crate::storage::ConfigBatchAppliedOp>,
) -> Result<PartialCloneConfigRollback, FetchError> {
    if applied.len() != write_ops.len() {
        return Err(FetchError::LocalState {
            message: format!(
                "partial-clone configuration batch returned {} outcomes for {} operations",
                applied.len(),
                write_ops.len()
            ),
        });
    }
    let mut rollback_ops = Vec::new();
    let mut written_keys = Vec::new();
    for (op, outcome) in write_ops.iter().zip(applied) {
        if !outcome.applied {
            continue;
        }
        let (key, value, encrypted) = match op {
            crate::storage::ConfigBatchOp::Set {
                key,
                value,
                encrypted,
            }
            | crate::storage::ConfigBatchOp::SetIfAbsent {
                key,
                value,
                encrypted,
            } => (key, value, *encrypted),
            _ => continue,
        };
        let unchanged = outcome.previous.len() == 1
            && outcome.previous[0].key == *key
            && outcome.previous[0].value == *value
            && outcome.previous[0].encrypted == encrypted;
        if unchanged {
            continue;
        }
        written_keys.push(key.clone());
        rollback_ops.push(crate::storage::ConfigBatchOp::RestoreIfEq {
            expected_key: key.clone(),
            expected_value: value.clone(),
            expected_encrypted: encrypted,
            restore_entries: outcome.previous,
        });
    }
    Ok(PartialCloneConfigRollback {
        remote_name: remote_name.to_string(),
        written_keys,
        ops: rollback_ops,
    })
}

async fn persist_partial_clone_config_atomic(
    remote_name: &str,
    filter_spec: &str,
) -> Result<PartialCloneConfigRollback, FetchError> {
    let write_ops = vec![
        crate::storage::ConfigBatchOp::Set {
            key: "core.repositoryformatversion".to_string(),
            value: "1".to_string(),
            encrypted: false,
        },
        crate::storage::ConfigBatchOp::SetIfAbsent {
            key: "extensions.partialClone".to_string(),
            value: remote_name.to_string(),
            encrypted: false,
        },
        crate::storage::ConfigBatchOp::Set {
            key: format!("remote.{remote_name}.promisor"),
            value: "true".to_string(),
            encrypted: false,
        },
        crate::storage::ConfigBatchOp::Set {
            key: format!("remote.{remote_name}.partialclonefilter"),
            value: filter_spec.to_string(),
            encrypted: false,
        },
    ];

    let applied =
        ConfigKv::apply_batch(&write_ops)
            .await
            .map_err(|error| FetchError::LocalState {
                message: format!(
                    "failed to persist partial-clone configuration atomically: {error}"
                ),
            })?;
    build_partial_clone_rollback_guard(remote_name, &write_ops, applied)
}

fn combine_partial_clone_rollback_result(
    guard: &PartialCloneConfigRollback,
    original: FetchError,
    rollback_result: Result<(), String>,
) -> FetchError {
    match rollback_result {
        Ok(()) => original,
        Err(rollback_error) => FetchError::PartialCloneRollbackFailed {
            remote: guard.remote_name.clone(),
            original: Box::new(original),
            rollback_error,
            written_keys: guard.written_keys.clone(),
        },
    }
}

async fn rollback_or_combine_error(
    guard: Option<&PartialCloneConfigRollback>,
    original: FetchError,
) -> FetchError {
    let Some(guard) = guard else {
        return original;
    };
    if guard.ops.is_empty() {
        return original;
    }
    let rollback_result = ConfigKv::apply_batch(&guard.ops)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string());
    combine_partial_clone_rollback_result(guard, original, rollback_result)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_repository_with_result_internal(
    remote_config: RemoteConfig,
    plan_mode: FetchPlanMode<'_>,
    depth: Option<usize>,
    dry_run: bool,
    tag_cli: Option<TagFetchMode>,
    force: bool,
    prune: bool,
    prune_tags: bool,
    notes: bool,
    output: &OutputConfig,
    update_head_ok: bool,
    negotiation_tip: &[String],
    unshallow: bool,
    prior_results: &[FetchRepositoryResult],
    filter: Option<ObjectFilter>,
    bundle_verification: Option<&crate::command::bundle::bundle_uri::BundleVerification>,
    atomic: bool,
    porcelain: bool,
    persist_partial_clone: bool,
    defer_checked_out_branch: Option<&str>,
) -> Result<(FetchRepositoryResult, Option<String>, Option<FetchError>), FetchError> {
    Box::pin(async move {
    let remote_head_only = matches!(plan_mode, FetchPlanMode::RemoteHeadOnly);
    let direct_oid = match &plan_mode {
        FetchPlanMode::DirectOid { oid } => Some(oid.clone()),
        _ => None,
    };
    let skip_ref_updates = remote_head_only || direct_oid.is_some();
    let (
        branch,
        multi_refspecs,
        single_branch,
        refmap,
        empty_config_fetches_head_only,
        prefetch,
    ) = match plan_mode {
        FetchPlanMode::Standard {
            branch,
            single_branch,
            refmap,
            empty_config_fetches_head_only,
            prefetch,
        } => (
            branch,
            Vec::new(),
            single_branch,
            refmap,
            empty_config_fetches_head_only,
            prefetch,
        ),
        FetchPlanMode::MultiRefspec {
            refspecs,
            refmap,
            prefetch,
        } => (None, refspecs, true, refmap, false, prefetch),
        FetchPlanMode::RemoteHeadOnly | FetchPlanMode::DirectOid { .. } => {
            (None, Vec::new(), true, None, false, false)
        }
    };
    let is_multi_refspec = !multi_refspecs.is_empty();
    let cli_prune_refspecs: Vec<String> = if is_multi_refspec {
        multi_refspecs.clone()
    } else {
        branch.iter().cloned().collect()
    };
    let explicit_refspec = is_multi_refspec || (single_branch && branch.is_some());
    let explicit_destination = branch.as_deref().is_some_and(|spec| {
        let body = spec.strip_prefix('+').unwrap_or(spec);
        body.contains(':')
    });

    if !skip_ref_updates {
        if is_multi_refspec {
            for requested in &multi_refspecs {
                parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)
                    .map(|_| ())?;
            }
        } else if single_branch {
            if let Some(requested) = branch.as_deref() {
                parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)
                    .map(|_| ())?;
            }
        } else if branch.is_none() {
            validate_configured_fetch_refspecs_for_mode(&remote_config.name, prefetch).await?;
        }
    }
    let host_key_confirmation =
        crate::internal::protocol::ssh_client::host_key_confirmation_for_output(output);
    let (remote_client, discovery) = discover_remote_with_name_and_confirmation(
        &remote_config.url,
        Some(&remote_config.name),
        host_key_confirmation,
    )
    .await?;
    // Redact credentials from the URL before storing it in the result to
    // prevent secret leakage in both human and JSON output.
    let normalized_url =
        redact_url_credentials(&normalize_remote_url(&remote_config.url, &remote_client));
    let display_remote = Some(format_display_remote(&remote_config.url));
    let local_kind = git_internal::hash::get_hash_kind();
    if discovery.hash_kind != local_kind {
        return Err(FetchError::ObjectFormatMismatch {
            remote: discovery.hash_kind,
            local: local_kind,
        });
    }
    set_wire_hash_kind(discovery.hash_kind);

    if discovery.refs.is_empty() && direct_oid.is_none() {
        if remote_head_only {
            return Err(FetchError::RemoteBranchNotFound {
                branch: HEAD.to_string(),
                remote: remote_config.name.clone(),
            });
        }
        if is_multi_refspec {
            for requested in &multi_refspecs {
                let Some(parsed) =
                    parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)?
                else {
                    continue;
                };
                if !parsed.negative && !parsed.source.contains('*') {
                    return Err(FetchError::RemoteBranchNotFound {
                        branch: short_remote_ref(&parsed.source).to_string(),
                        remote: remote_config.name.clone(),
                    });
                }
            }
        }
        // A single-branch request names one exact ref; an empty advertisement
        // means that ref is absent, so `pull`/`fetch` must report Git's
        // `couldn't find remote ref` instead of silently succeeding. Wildcard
        // refspecs and refspecs removed by prefetch keep the historical
        // "nothing to do" behavior.
        if single_branch
            && let Some(requested) = branch.as_deref()
            && let Some(parsed) =
                parse_fetch_refspec_for_mode(requested, &remote_config.name, prefetch)?
            && !parsed.negative
            && !parsed.source.contains('*')
        {
            return Err(FetchError::RemoteBranchNotFound {
                branch: short_remote_ref(&parsed.source).to_string(),
                remote: remote_config.name.clone(),
            });
        }
        tracing::debug!("fetch skipped because remote has no refs");
        // Conservatively skip pruning when the remote advertises no refs at all
        // (a transient/broken advertisement) so a single empty response cannot
        // wipe every remote-tracking ref.
        return Ok((
            FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: remote_config.name,
                url: normalized_url,
                display_remote,
                refs_updated: Vec::new(),
                rejected: Vec::new(),
                objects_fetched: 0,
                bytes_received: 0,
                pruned: Vec::new(),
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            },
            None,
            None,
        ));
    }

    let remote_head = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == HEAD)
        .cloned();
    let remote_head_oid = remote_head
        .as_ref()
        .map(|reference| reference.hash().to_string());
    let ref_heads = discovery
        .refs
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect::<Vec<_>>();
    let mut ref_plans = if let Some(oid) = direct_oid.clone() {
        vec![FetchRefPlan {
            reference: libra_protocol::root_internal::new_discovered_reference(oid.clone(), oid),
            destination: format!("refs/remotes/{}/_revision", remote_config.name),
            force: true,
            extra_wants: Vec::new(),
            update_tracking: false,
            explicit_destination: false,
        }]
    } else if remote_head_only {
        let Some(head_ref) = remote_head.clone() else {
            return Err(FetchError::RemoteBranchNotFound {
                branch: HEAD.to_string(),
                remote: remote_config.name.clone(),
            });
        };
        vec![FetchRefPlan {
            reference: head_ref,
            destination: format!("refs/remotes/{}/HEAD", remote_config.name),
            force: true,
            extra_wants: Vec::new(),
            update_tracking: false,
            explicit_destination: false,
        }]
    } else if is_multi_refspec {
        let mut combined_plans = Vec::new();
        let mut negative_specs = Vec::new();
        for spec_raw in &multi_refspecs {
            let Some(parsed) =
                parse_fetch_refspec_for_mode(spec_raw, &remote_config.name, prefetch)?
            else {
                continue;
            };
            if parsed.negative {
                negative_specs.push(parsed);
                continue;
            }
            let mut spec_plans = single_branch_fetch_plans(
                &remote_config.name,
                &discovery.refs,
                Some(spec_raw),
                refmap,
                prefetch,
            )
            .await?;
            let spec_has_explicit_dest =
                spec_raw.strip_prefix('+').unwrap_or(spec_raw).contains(':');
            for plan in &mut spec_plans {
                plan.explicit_destination = spec_has_explicit_dest;
            }
            combined_plans.extend(spec_plans);
        }
        deduplicate_fetch_ref_plans(filter_negative_fetch_ref_plans(
            combined_plans,
            &negative_specs,
        ))?
    } else {
        build_fetch_ref_plans(
            &remote_config.name,
            &discovery.refs,
            branch.as_deref(),
            single_branch,
            refmap,
            empty_config_fetches_head_only,
            prefetch,
        )
        .await?
    };

    // Resolve tag handling for this remote (CLI > `remote.<name>.tagOpt` > auto).
    let tag_mode = resolve_tag_mode(&remote_config.name, tag_cli).await;
    // Every advertised tag ref (excluding peeled `^{}` lines), captured before
    // the want-filter drops them. Used to persist `--tags` / auto-followed tags.
    let discovered_tags: Vec<DiscRef> = discovery
        .refs
        .iter()
        .filter(|r| r.name().starts_with("refs/tags/") && !r.name().ends_with("^{}"))
        .cloned()
        .collect();

    // Only request refs selected by the explicit/configured mapping. `--tags`
    // adds tag objects without changing the branch mapping plan.
    let mut refs = ref_plans
        .iter()
        .map(|plan| plan.reference.clone())
        .collect::<Vec<_>>();
    refs.extend(ref_plans.iter().flat_map(|plan| {
        plan.extra_wants.iter().map(|hash| libra_protocol::root_internal::new_discovered_reference(hash.clone(), String::new()))
    }));
    if tag_mode == TagFetchMode::All {
        refs.extend(
            discovery
                .refs
                .iter()
                .filter(|reference| {
                    reference.name().starts_with("refs/tags/") && !reference.name().ends_with("^{}")
                })
                .cloned(),
        );
    }

    // `--dry-run`: compute the would-be remote-tracking ref updates from the
    // discovered refs and return before downloading any pack or writing
    // anything (no `.pack`/`.idx`, no shallow update, no ref/reflog writes, no
    // FETCH_HEAD).
    if dry_run {
        let (mut refs_updated, preview_rejected) =
            compute_fetch_ref_preview(&remote_config, &ref_plans, force, update_head_ok).await?;
        if !preview_rejected.is_empty() {
            let message = preview_rejected[0].reason.clone();
            return Ok((
                FetchRepositoryResult {
                    pack_keep_sentinel: None,
                    pack_keep_lock: None,
                    remote: remote_config.name,
                    url: normalized_url,
                    display_remote,
                    refs_updated: Vec::new(),
                    rejected: preview_rejected,
                    objects_fetched: 0,
                    bytes_received: 0,
                    pruned: Vec::new(),
                    fetch_head_records: Vec::new(),
                    tracked_ref_mappings: Vec::new(),
                },
                remote_head_oid,
                Some(FetchError::RefUpdateRejected { message }),
            ));
        }
        let mut tag_rejections = Vec::new();
        if tag_mode == TagFetchMode::All {
            for reference in &discovered_tags {
                let Some(tag_name) = reference.name().strip_prefix("refs/tags/") else {
                    continue;
                };
                let existing =
                    tag::find_tag_ref(tag_name)
                        .await
                        .map_err(|error| FetchError::UpdateRefs {
                            message: format!(
                                "failed to inspect existing tag '{}': {error}",
                                reference.name()
                            ),
                        })?;
                match existing.and_then(|tag_ref| tag_ref.target) {
                    None => {
                        refs_updated.push(FetchRefUpdate {
                            remote_ref: reference.name().to_string(),
                            old_oid: None,
                            new_oid: reference.hash().to_string(),
                            forced: false,
                        });
                    }
                    Some(ref old) if old == reference.hash() => {}
                    Some(old) if force => {
                        refs_updated.push(FetchRefUpdate {
                            remote_ref: reference.name().to_string(),
                            old_oid: Some(old),
                            new_oid: reference.hash().to_string(),
                            forced: true,
                        });
                    }
                    Some(old) => {
                        tag_rejections.push(FetchRefRejection {
                            remote_ref: reference.name().to_string(),
                            old_oid: Some(old),
                            new_oid: reference.hash().to_string(),
                            reason: format!("would clobber existing tag '{}'", reference.name()),
                        });
                    }
                }
            }
        }
        if !tag_rejections.is_empty() {
            let tags = tag_rejections
                .iter()
                .map(|r| r.remote_ref.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if !porcelain && !output.is_json() {
                for rej in &tag_rejections {
                    let short = rej
                        .remote_ref
                        .strip_prefix("refs/tags/")
                        .unwrap_or(&rej.remote_ref);
                    eprintln!(
                        " ! [rejected]        {short} -> {short}  (would clobber existing tag)"
                    );
                }
            }
            return Ok((
                FetchRepositoryResult {
                    pack_keep_sentinel: None,
                    pack_keep_lock: None,
                    remote: remote_config.name,
                    url: normalized_url,
                    display_remote,
                    refs_updated: if atomic { Vec::new() } else { refs_updated },
                    rejected: tag_rejections,
                    objects_fetched: 0,
                    bytes_received: 0,
                    pruned: Vec::new(),
                    fetch_head_records: Vec::new(),
                    tracked_ref_mappings: Vec::new(),
                },
                remote_head_oid,
                Some(FetchError::TagConflict { tags }),
            ));
        }
        // `--dry-run --prune`: report the stale refs that would be removed, but
        // write nothing.
        let pruned = if prune {
            prune_after_fetch(
                &remote_config.name,
                &discovery.refs,
                true,
                &cli_prune_refspecs,
                prefetch,
            )
            .await?
        } else {
            Vec::new()
        };
        let fetch_head_records = build_fetch_head_records(
            &ref_plans,
            &discovered_tags,
            tag_mode,
            explicit_refspec,
            explicit_destination,
        );
        let tracked_ref_mappings = ref_plans
            .iter()
            .filter(|plan| plan.update_tracking)
            .map(|plan| (plan.reference.name().to_string(), plan.destination.clone()))
            .collect();
        return Ok((
            FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: remote_config.name,
                url: normalized_url,
                display_remote,
                refs_updated,
                rejected: Vec::new(),
                objects_fetched: 0,
                bytes_received: 0,
                pruned,
                fetch_head_records,
                tracked_ref_mappings,
            },
            remote_head_oid,
            None,
        ));
    }

    let configured_storage = util::resolve_configured_objects_storage()
        .map_err(|failure| FetchError::StorageConfig { failure })?;

    let shallow_boundaries = read_shallow_boundaries_for_kind(discovery.hash_kind)?;
    // `--unshallow` requests the complete history: force a full (unlimited)
    // depth, and refuse when the repository is not actually shallow.
    if unshallow && shallow_boundaries.is_empty() {
        return Err(FetchError::LocalState {
            message: "--unshallow requires a shallow repository; no shallow history is recorded"
                .to_string(),
        });
    }

    let filter = match filter {
        Some(mut parsed_filter) => {
            let server_supports_filter = match &remote_client {
                RemoteClient::Local(client) if !client.uses_custom_upload_pack() => true,
                RemoteClient::Local(_)
                | RemoteClient::Http(_)
                | RemoteClient::Ssh(_)
                | RemoteClient::Git(_) => crate::internal::protocol::server_advertises_filter(
                    &discovery.capabilities,
                    discovery.version,
                ),
                RemoteClient::Bundle(_) => false,
            };
            if server_supports_filter {
                if parsed_filter.has_sparse_oid()
                    && let RemoteClient::Local(client) = &remote_client
                    && !client.uses_custom_upload_pack()
                {
                    let objects_dir = client.object_storage_dir();
                    if !objects_dir.is_dir() {
                        return Err(FetchError::LocalState {
                            message: format!(
                                "unable to access sparse blob in '{}'",
                                parsed_filter.config_value()
                            ),
                        });
                    }
                    let source_storage =
                        crate::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
                            objects_dir,
                        );
                    let source_refs: Vec<(String, String)> = discovery
                        .refs
                        .iter()
                        .map(|r| (r.hash().to_string(), r.name().to_string()))
                        .collect();
                    crate::internal::protocol::local_client::populate_sparse_filter_rules_with_storage(
                        &mut parsed_filter,
                        &source_storage,
                        discovery.hash_kind,
                        &source_refs,
                        None,
                    )
                    .map_err(|err| match err {
                        crate::internal::protocol::local_client::SparseFilterResolveError::MissingOrUnreadable { filter } => {
                            FetchError::LocalState {
                                message: format!("unable to access sparse blob in '{filter}'"),
                            }
                        }
                        crate::internal::protocol::local_client::SparseFilterResolveError::Invalid { filter } => {
                            FetchError::LocalState {
                                message: format!("unable to parse sparse filter data in '{filter}'"),
                            }
                        }
                    })?;
                }
                Some(parsed_filter)
            } else {
                emit_warning(crate::internal::protocol::FILTER_NOT_RECOGNIZED_WARNING);
                None
            }
        }
        None => None,
    };
    let active_filter_spec = filter.as_ref().map(ObjectFilter::config_value);

    if refs.is_empty() {
        let (refs_updated, rejected) = if skip_ref_updates {
            (Vec::new(), Vec::new())
        } else {
            let outcome = update_references(
                &remote_config,
                &ref_plans,
                &ref_heads,
                remote_head,
                branch,
                discovery.capabilities.clone(),
                force,
                update_head_ok,
                prefetch,
                None,
            )
            .await?;
            (outcome.refs_updated, outcome.ref_rejections)
        };
        if !rejected.is_empty() {
            let message = rejected[0].reason.clone();
            return Ok((
                FetchRepositoryResult {
                    pack_keep_sentinel: None,
                    pack_keep_lock: None,
                    remote: remote_config.name,
                    url: normalized_url,
                    display_remote,
                    refs_updated: Vec::new(),
                    rejected,
                    objects_fetched: 0,
                    bytes_received: 0,
                    pruned: Vec::new(),
                    fetch_head_records: Vec::new(),
                    tracked_ref_mappings: Vec::new(),
                },
                remote_head_oid,
                Some(FetchError::RefUpdateRejected { message }),
            ));
        }
        let pruned = if prune {
            prune_after_fetch(
                &remote_config.name,
                &discovery.refs,
                false,
                &cli_prune_refspecs,
                prefetch,
            )
            .await?
        } else {
            Vec::new()
        };
        let fetch_head_records = build_fetch_head_records(
            &ref_plans,
            &[],
            tag_mode,
            explicit_refspec,
            explicit_destination,
        );
        let tracked_ref_mappings = ref_plans
            .iter()
            .filter(|plan| plan.update_tracking)
            .map(|plan| (plan.reference.name().to_string(), plan.destination.clone()))
            .collect();
        return Ok((
            FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: remote_config.name,
                url: normalized_url,
                display_remote,
                refs_updated,
                rejected: Vec::new(),
                objects_fetched: 0,
                bytes_received: 0,
                pruned,
                fetch_head_records,
                tracked_ref_mappings,
            },
            remote_head_oid,
            None,
        ));
    }

    let mut want = refs
        .iter()
        .map(|reference| reference.hash().to_string())
        .collect::<Vec<_>>();
    want.sort();
    want.dedup();
    let have = current_have_safe(discovery.hash_kind).await?;
    let mut have =
        narrow_have_by_negotiation_tips(have, negotiation_tip, discovery.hash_kind).await?;
    if !unshallow && depth.is_none() {
        apply_alternates_to_negotiation(
            &mut want,
            &mut have,
            &configured_storage,
            &discovery.refs,
            tag_mode,
            discovery.hash_kind,
        )
        .await;
    }
    if let Some(bv) = bundle_verification {
        apply_bundle_verification_to_negotiation(&mut want, &mut have, bv, discovery.hash_kind);
        if tag_mode == TagFetchMode::AutoFollow {
            append_bundle_autofollow_tag_wants(&mut want, &discovery.refs, bv, discovery.hash_kind);
        }
    }
    let effective_depth = if unshallow { None } else { depth };
    let shallow = shallow_boundaries.iter().cloned().collect::<Vec<_>>();
    let trace_in_process_negotiation = want.is_empty()
        || matches!(
            &remote_client,
            RemoteClient::Local(client) if !client.uses_custom_upload_pack()
        )
        || matches!(&remote_client, RemoteClient::Bundle(_));
    if trace_in_process_negotiation {
        crate::internal::protocol::packet_trace::trace_negotiation(
            &have,
            &want,
            &shallow,
            effective_depth,
            active_filter_spec.as_deref(),
        );
    }
    let (objects_fetched, bytes_received, keep_lock, pack_pin, pending_shallow_write) =
        crate::internal::protocol::with_active_network_filter(
            active_filter_spec.clone(),
            run_negotiated_transport(
                &have,
                &want,
                (0usize, 0usize, None, PackPinGuard(None), None),
                || async {
            let mut result_stream = remote_client
                .fetch_objects(
                    &have,
                    &want,
                    &shallow,
                    effective_depth,
                    unshallow,
                    &discovery.capabilities,
                    &discovery.shallow_boundaries,
                    discovery.version,
                    discovery.hash_kind,
                    filter,
                )
                .await
                .map_err(|source| FetchError::FetchObjects {
                    remote: normalized_url.clone(),
                    source,
                })?;

            let task = format!("fetch {}", remote_config.name);
            let mut fetch_data = read_fetch_stream_for_kind(
                &mut result_stream,
                output,
                &task,
                discovery.hash_kind,
            )
            .await?;
            if matches!(&remote_client, RemoteClient::Http(_)) {
                // Smart HTTP separates discovery (GET) and upload-pack (POST). A source
                // can become shallower between them, and without `deepen` the POST need
                // not repeat its new boundary. Recheck before persisting the pack or
                // any refs, so the initial advertisement cannot hide a missing parent.
                let latest = remote_client
                    .discovery_reference(UploadPack)
                    .await
                    .map_err(|source| FetchError::Discovery {
                        remote: normalized_url.clone(),
                        source,
                    })?;
                if latest.shallow_boundaries != discovery.shallow_boundaries {
                    return Err(FetchError::ShallowAdvertisementChanged {
                        remote: normalized_url.clone(),
                    });
                }
            }
            let objects_fetched = fetch_data.object_count;
            let bytes_received = fetch_data.pack_len;
            let (keep_lock, install_lock, pack_file, pack_pin) =
                if let Some(spool_path) = fetch_data.take_pack_spool_path() {
                    crate::internal::protocol::packet_trace::write_packfile_trace_from_spool(
                        &spool_path,
                    );
                    write_pack_and_index_from_file(
                        &spool_path,
                        fetch_data.pack_len,
                        discovery.hash_kind,
                        prior_results,
                    )
                    .await?
                } else {
                    (None, None, None, PackPinGuard(None))
                };
            // Pack::decode still consults git-internal's thread-local hash kind.
            set_hash_kind(discovery.hash_kind);
            // W2 §C.4.3: the `.keep` sentinel was created INSIDE
            // `write_pack_and_index`, before the pack's final name became visible.
            // The guard removes only a sentinel this fetch created on any error;
            // success transfers it to the result until FETCH_HEAD is recorded.
            let validate_network_history = matches!(
                &remote_client,
                RemoteClient::Http(_) | RemoteClient::Git(_) | RemoteClient::Ssh(_)
            );
            let received = Arc::new(ReceivedObjects::default());
            let mut commit_edges = pack_file
                .as_deref()
                .map(|path| {
                    build_received_index(
                        path,
                        discovery.hash_kind,
                        validate_network_history,
                        Some(received.clone()),
                    )
                })
                .transpose()?
                .flatten();
            // The pack and index are complete, so local readers can use them after the
            // install lock is released. Keep the separate pin lease through the
            // caller's FETCH_HEAD record, preventing same-pack fetches from sharing a
            // `.keep` sentinel while either caller still needs it.
            drop(install_lock);
            // A shallow source advertises its boundaries during discovery. Without a
            // deepen request Git does not repeat them in the pack response. Only record
            // boundaries whose commits are present after indexing the fetched pack.
            let mut shallow_updates = fetch_data.shallow;
            let storage = &configured_storage;
            if validate_network_history {
                shallow_response_validation::validate_response_shallow_updates(
                    storage,
                    &want,
                    depth,
                    &shallow_boundaries,
                    &shallow_updates,
                    &fetch_data.unshallow,
                    discovery.hash_kind,
                )?;
            }
            let advertised_boundaries = discovery
                .shallow_boundaries
                .iter()
                .map(|boundary| {
                    ObjectHash::from_hex_for_kind(discovery.hash_kind, boundary)
                        .map(|oid| (boundary, oid))
                        .map_err(|source| FetchError::InvalidAdvertisedShallowBoundary {
                            reason: format!("invalid object ID '{boundary}': {source}"),
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let boundary_ids = advertised_boundaries
                .iter()
                .map(|(_, oid)| *oid)
                .collect::<Vec<_>>();
            let boundary_presence =
                storage
                    .exist_checked_many(&boundary_ids)
                    .map_err(|source| FetchError::LocalState {
                        message: format!("failed to probe advertised shallow commits: {source}"),
                    })?;
            let mut present_boundaries = Vec::new();
            for (boundary, oid) in advertised_boundaries {
                let present = boundary_presence.get(&oid).copied().ok_or_else(|| {
                    FetchError::LocalState {
                        message: format!(
                            "missing presence result for advertised shallow commit '{boundary}'"
                        ),
                    }
                })?;
                if !present {
                    continue;
                }
                present_boundaries.push((boundary, oid));
            }
            let present_ids = present_boundaries
                .iter()
                .map(|(_, oid)| *oid)
                .collect::<Vec<_>>();
            let mut loaded_parents = storage
                .commit_parents_many(&present_ids)
                .map_err(map_advertised_shallow_inspection_error)?;
            let commit_parents = present_boundaries
                .into_iter()
                .map(|(boundary, oid)| {
                    let parents =
                        loaded_parents
                            .remove(&oid)
                            .ok_or_else(|| FetchError::LocalState {
                                message: format!(
                                    "missing parent result for advertised shallow commit '{boundary}'"
                                ),
                            })?;
                    Ok((boundary, parents))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let parent_ids = commit_parents
                .iter()
                .flat_map(|(_, parents)| parents.iter().copied())
                .collect::<Vec<_>>();
            let parent_presence =
                storage
                    .exist_checked_many(&parent_ids)
                    .map_err(|source| FetchError::LocalState {
                        message: format!(
                            "failed to probe parents of advertised shallow commits: {source}"
                        ),
                    })?;
            for (boundary, parents) in commit_parents {
                let mut missing_parent = false;
                for parent in &parents {
                    let present = parent_presence.get(parent).copied().ok_or_else(|| {
                        FetchError::LocalState {
                            message: format!(
                                "missing presence result for parent '{parent}' of advertised shallow commit '{boundary}'"
                            ),
                        }
                    })?;
                    missing_parent |= !present;
                }
                if missing_parent {
                    shallow_updates.push(boundary.to_owned());
                }
            }
            let final_boundaries = merged_shallow_boundaries(
                shallow_boundaries,
                &shallow_updates,
                &fetch_data.unshallow,
                discovery.hash_kind,
            )?;
            if validate_network_history {
                validate_fetched_history(
                    storage,
                    &want,
                    commit_edges.as_mut(),
                    &fetch_data.unshallow,
                    &final_boundaries,
                    discovery.hash_kind,
                )?;
            }
            record_received_objects(&received).await?;
            let pending_shallow_write = if unshallow {
                // `--unshallow` drops the client's shallow boundaries while
                // keeping any boundary inherent to a shallow local source.
                if matches!(&remote_client, RemoteClient::Local(_)) {
                    Some(final_boundaries)
                } else {
                    Some(BTreeSet::new())
                }
            } else if !shallow_updates.is_empty() || !fetch_data.unshallow.is_empty() {
                Some(final_boundaries)
            } else {
                None
            };
            Ok((
                objects_fetched,
                bytes_received,
                keep_lock,
                pack_pin,
                pending_shallow_write,
            ))
        },
        ),
    )
    .await?;

    /// Reject a tag source whose peeled chain ends at a non-commit when the
    /// destination is branch-like (`RB/I997-01` AC5): a tag may name a tree/blob,
    /// but a branch ref may not point at one. Returns `Some(peeled_commit_oid)`
    /// for non-tag destinations so branch updates (and deferred checked-out pull
    /// integration) always carry the peeled commit OID.
    async fn ensure_tag_plan_targets_commit(plan: &FetchRefPlan) -> Result<Option<String>, FetchError> {
        if !plan.update_tracking || plan.destination.starts_with("refs/tags/") {
            return Ok(None);
        }
        let Some(mut oid) =
            crate::internal::object_format::parse_repo_oid(plan.reference.hash()).ok()
        else {
            return Err(FetchError::InvalidRefspec {
                refspec: format!("{}:{}", plan.reference.name(), plan.destination),
                reason: "tag source resolved to an unparseable object id".to_string(),
            });
        };
        for _ in 0..32 {
            match tag::load_object_trait(&oid).await {
                Ok(TagObject::Commit(_)) => return Ok(Some(oid.to_string())),
                Ok(TagObject::Tag(tag_object)) => oid = tag_object.object_hash,
                Ok(TagObject::Tree(_) | TagObject::Blob(_)) => {
                    return Err(FetchError::InvalidRefspec {
                        refspec: format!("{}:{}", plan.reference.name(), plan.destination),
                        reason: "annotated tag does not peel to a commit".to_string(),
                    });
                }
                Err(_) => {
                    return Err(FetchError::UpdateRefs {
                        message: format!(
                            "cannot verify peeled target for '{}'",
                            plan.reference.name()
                        ),
                    });
                }
            }
        }
        Err(FetchError::InvalidRefspec {
            refspec: format!("{}:{}", plan.reference.name(), plan.destination),
            reason: "annotated tag chain is too deep or cyclic".to_string(),
        })
    }

    for plan in &mut ref_plans {
        if let Some(peeled_commit) = ensure_tag_plan_targets_commit(plan).await? {
            plan.reference = libra_protocol::root_internal::new_discovered_reference(
                peeled_commit,
                plan.reference.name().to_string(),
            );
        }
    }

    let mut deferred_checked_out_rejections: Vec<FetchRefRejection> = Vec::new();
    if !skip_ref_updates
        && !dry_run
        && !update_head_ok
        && let Some(checked_out_branch) = defer_checked_out_branch
        && !repository_is_bare().await
    {
        let checked_out_ref = format!("refs/heads/{checked_out_branch}");
        let current_head_oid = Head::current_commit().await.map(|oid| oid.to_string());
        for plan in &mut ref_plans {
            if !plan.update_tracking
                || !plan.explicit_destination
                || plan.destination != checked_out_ref
            {
                continue;
            }
            if current_head_oid.as_deref() != Some(plan.reference.hash()) {
                let forced =
                    fetch_update_is_forced(current_head_oid.as_deref(), plan.reference.hash());
                if forced && !force && !plan.force {
                    deferred_checked_out_rejections.push(FetchRefRejection {
                        remote_ref: plan.destination.clone(),
                        old_oid: current_head_oid.clone(),
                        new_oid: plan.reference.hash().to_string(),
                        reason: format!(
                            "non-fast-forward update to '{}' requires '+' in the refspec",
                            plan.destination
                        ),
                    });
                    continue;
                }
            }
            plan.update_tracking = false;
        }
    }

    // Determine tags to persist per the resolved mode BEFORE committing any
    // references so `--atomic` can validate and commit tracking refs, fetched
    // tags, reflogs, and remote HEAD together in ONE backend transaction.
    // `All`: every advertised tag (already in `want`). `AutoFollow`: tags whose
    // object/target is now present locally — annotated tag objects arrive via
    // the `include-tag` capability when their target was fetched; lightweight
    // tags need only their commit. `NoTags`: none.
    let tags_to_persist: Vec<DiscRef> = match tag_mode {
        TagFetchMode::NoTags => Vec::new(),
        TagFetchMode::All => discovered_tags,
        TagFetchMode::AutoFollow => select_autofollow_tags(&configured_storage, discovered_tags)?,
    };
    let fetch_head_records = build_fetch_head_records(
        &ref_plans,
        &tags_to_persist,
        tag_mode,
        explicit_refspec,
        explicit_destination,
    );
    let fail_on_tag_conflict = matches!(tag_mode, TagFetchMode::All);

    let partial_clone_guard = if persist_partial_clone
        && !dry_run
        && let Some(spec) = active_filter_spec.as_deref()
    {
        Some(persist_partial_clone_config_atomic(&remote_config.name, spec).await?)
    } else {
        None
    };

    let mut shallow_mutated = false;
    if let Some(boundaries) = pending_shallow_write.as_ref() {
        if let Err(err) = write_shallow_boundaries(boundaries) {
            return Err(rollback_or_combine_error(partial_clone_guard.as_ref(), err).await);
        }
        shallow_mutated = true;
    }

    let (mut refs_updated, rejected, mut tag_rejections) = if skip_ref_updates {
        // ADR-PL-07 / PL-10 / CFP-08: anonymous remote HEAD fetch and
        // `clone --revision` direct-OID fetch write no tracking refs and must
        // not mutate or remove any existing `refs/remotes/*`.
        (Vec::new(), Vec::new(), Vec::new())
    } else if !deferred_checked_out_rejections.is_empty() {
        (Vec::new(), deferred_checked_out_rejections, Vec::new())
    } else {
        let outcome = match update_references(
            &remote_config,
            &ref_plans,
            &ref_heads,
            remote_head,
            branch.clone().or_else(|| multi_refspecs.first().cloned()),
            discovery.capabilities.clone(),
            force,
            update_head_ok,
            prefetch,
            atomic.then_some(FetchTagPersistence {
                tags: &tags_to_persist,
                force,
                fail_on_conflict: fail_on_tag_conflict,
            }),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                let guard = (!shallow_mutated)
                    .then_some(partial_clone_guard.as_ref())
                    .flatten();
                return Err(rollback_or_combine_error(guard, err).await);
            }
        };
        (
            outcome.refs_updated,
            outcome.ref_rejections,
            outcome.tag_rejections,
        )
    };

    let build_keep_handles = |pack_pin: PackPinGuard, keep_lock: Option<PackKeepHold>| {
        let new_sentinel = pack_pin.into_path();
        match keep_lock {
            Some(PackKeepHold::Fresh { lock, keep_path }) => (
                Some(Arc::new(Mutex::new(Some(PackKeepLease {
                    _lock: lock,
                    keep_path,
                    owned_sentinel: new_sentinel.clone(),
                })))),
                new_sentinel,
            ),
            Some(PackKeepHold::Shared { lease, sentinel }) => (Some(lease), sentinel),
            None => (None, None),
        }
    };

    if !rejected.is_empty() {
        let message = rejected[0].reason.clone();
        let guard = (!shallow_mutated)
            .then_some(partial_clone_guard.as_ref())
            .flatten();
        let combined_error =
            rollback_or_combine_error(guard, FetchError::RefUpdateRejected { message }).await;
        let (pack_keep_lock, keep_sentinel) = build_keep_handles(pack_pin, keep_lock);
        return Ok((
            FetchRepositoryResult {
                pack_keep_sentinel: keep_sentinel,
                pack_keep_lock,
                remote: remote_config.name,
                url: normalized_url,
                display_remote,
                refs_updated: Vec::new(),
                rejected,
                objects_fetched,
                bytes_received,
                pruned: Vec::new(),
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            },
            remote_head_oid,
            Some(combined_error),
        ));
    }

    if skip_ref_updates || !atomic {
        let (tag_updates, separate_tag_rejections) =
            match persist_fetched_tags(&tags_to_persist, force, fail_on_tag_conflict, atomic).await
            {
                Ok(result) => result,
                Err(err) => {
                    let guard = (!shallow_mutated && refs_updated.is_empty())
                        .then_some(partial_clone_guard.as_ref())
                        .flatten();
                    return Err(rollback_or_combine_error(guard, err).await);
                }
            };
        refs_updated.extend(tag_updates);
        tag_rejections = separate_tag_rejections;
    }

    if !tag_rejections.is_empty() {
        let guard = (!shallow_mutated && (atomic || refs_updated.is_empty()))
            .then_some(partial_clone_guard.as_ref())
            .flatten();
        let tags = tag_rejections
            .iter()
            .map(|r| r.remote_ref.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let combined_error =
            rollback_or_combine_error(guard, FetchError::TagConflict { tags }).await;
        if !porcelain && !output.is_json() {
            for rej in &tag_rejections {
                let short = rej
                    .remote_ref
                    .strip_prefix("refs/tags/")
                    .unwrap_or(&rej.remote_ref);
                eprintln!(" ! [rejected]        {short} -> {short}  (would clobber existing tag)");
            }
        }
        let (pack_keep_lock, keep_sentinel) = build_keep_handles(pack_pin, keep_lock);
        return Ok((
            FetchRepositoryResult {
                pack_keep_sentinel: keep_sentinel,
                pack_keep_lock,
                remote: remote_config.name,
                url: normalized_url,
                display_remote,
                refs_updated: if atomic { Vec::new() } else { refs_updated },
                rejected: tag_rejections,
                objects_fetched,
                bytes_received,
                pruned: Vec::new(),
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            },
            remote_head_oid,
            Some(combined_error),
        ));
    }

    // Dependency-graph notes (`refs/notes/deps`, lore.md 3.2). When `--notes` (or
    // the persisted `remote.<name>.fetchNotesDeps` opt-in) is set, pull the
    // source's file-dependency graph over a dedicated side-channel: a Libra deps
    // note is a loose blob + a SQLite row, NOT a commit-reachable object, so it
    // cannot ride the pack. v1 travels notes only from a local Libra source; a
    // network or foreign-Git remote emits an honest deferred warning (D17). This
    // is per-note fault-tolerant and never aborts a fetch whose refs are already
    // updated.
    let notes_enabled = notes || remote_fetch_notes_deps(&remote_config.name).await;
    if notes_enabled {
        for warning in fetch_deps_notes(&remote_client).await {
            eprintln!("warning: {warning}");
        }
    }

    // `--prune`/`-p`: after the fetch has updated tracking refs, delete any
    // `refs/remotes/<name>/*` the remote no longer advertises (transactionally,
    // with an audit reflog entry). Only stale tracking refs for *this* remote
    // are touched. Mirror remotes (`+refs/*:refs/*`) prune mirrored refs
    // instead — see `prune_after_fetch`.
    let pruned = if prune {
        prune_after_fetch(
            &remote_config.name,
            &discovery.refs,
            false,
            &cli_prune_refspecs,
            prefetch,
        )
        .await?
    } else {
        Vec::new()
    };

    // `--prune-tags`/`-P`: delete local tags the remote no longer advertises.
    // Only effective when tracking prune is on (or enabled via
    // `fetch.pruneTags` / `remote.<name>.pruneTags`) and no explicit refspec is
    // given (Git parity).
    let config_prune_tags = fetch_prune_tags_configured(&remote_config.name).await?;
    let effective_prune_tags =
        (prune_tags || config_prune_tags) && prune && branch.is_none() && !is_multi_refspec;
    if effective_prune_tags {
        let pruned_tags = prune_stale_tags(&remote_config.name, &discovery.refs, dry_run).await?;
        if !pruned_tags.is_empty() && !crate::utils::output::structured_output_active() {
            for name in &pruned_tags {
                eprintln!(" - [deleted]         (none)     -> tag '{name}'");
            }
        }
    }

    let resolved_direct_oid = if remote_head_only {
        remote_head_oid
    } else {
        ref_plans
            .iter()
            .find(|plan| !plan.update_tracking)
            .map(|plan| plan.reference.hash().to_string())
    };
    let tracked_ref_mappings = ref_plans
        .iter()
        .filter(|plan| plan.update_tracking)
        .map(|plan| (plan.reference.name().to_string(), plan.destination.clone()))
        .collect();
    let (pack_keep_lock, keep_sentinel) = build_keep_handles(pack_pin, keep_lock);
    Ok((
        FetchRepositoryResult {
            pack_keep_sentinel: keep_sentinel,
            pack_keep_lock,
            remote: remote_config.name,
            url: normalized_url,
            display_remote,
            refs_updated,
            rejected: Vec::new(),
            objects_fetched,
            bytes_received,
            pruned,
            fetch_head_records,
            tracked_ref_mappings,
        },
        resolved_direct_oid,
        None,
    ))
    })
    .await
}

/// Effective `--notes` opt-in for a remote: the CLI flag OR the persisted
/// `remote.<name>.fetchNotesDeps=true` config (written by `clone --deps-of` so
/// later pulls keep the dependency graph fresh). Best-effort — a missing/broken
/// config resolves to `false`, never an error.
async fn remote_fetch_notes_deps(remote_name: &str) -> bool {
    match ConfigKv::get_best_effort(&format!("remote.{remote_name}.fetchNotesDeps")).await {
        Ok(Some(entry)) => matches!(entry.value.trim(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// Import the file-dependency graph (`refs/notes/deps`, lore.md 3.2) from
/// `remote_client` into the current repo. Returns non-fatal warnings (a deferred
/// remote, or a skipped malformed / absent-commit note). NEVER aborts the fetch:
/// the graph is best-effort metadata layered on top of an already-completed pack
/// + ref update.
async fn fetch_deps_notes(remote_client: &RemoteClient) -> Vec<String> {
    match remote_client {
        RemoteClient::Local(client) => {
            let (entries, mut warnings) = match client.export_deps_notes().await {
                Ok(pair) => pair,
                Err(e) => (
                    Vec::new(),
                    vec![format!(
                        "could not read the dependency graph from the source: {e}"
                    )],
                ),
            };
            let outcome = crate::internal::deps::DependencyStore::import_notes(&entries).await;
            if outcome.imported > 0 {
                tracing::debug!(
                    "imported {} dependency note(s) from the remote",
                    outcome.imported
                );
            }
            warnings.extend(outcome.warnings);
            warnings
        }
        _ => vec![
            "dependency-graph (refs/notes/deps) travel over network remotes is not supported \
             yet; the graph was not fetched (see _compatibility.md D17)"
                .to_string(),
        ],
    }
}

/// Owns a spooled pack temporary file (`tmp_pack_*`) and removes it on drop
/// unless explicitly disarmed after atomic promotion to its final pack path.
#[derive(Debug)]
struct PackSpoolGuard {
    path: Option<PathBuf>,
}

impl PackSpoolGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn take_path(&mut self) -> Option<PathBuf> {
        self.path.take()
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    #[cfg(test)]
    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl Drop for PackSpoolGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Lazily created buffered writer for streaming incoming pack bytes to
/// `.libra/objects/pack/tmp_pack_*` (with `Drop` cleanup on error/cancel).
///
/// Field ordering guarantees `writer` closes before `guard` unlinks on drop.
struct PackSpoolWriter {
    writer: Option<BufWriter<fs::File>>,
    guard: Option<PackSpoolGuard>,
}

impl PackSpoolWriter {
    fn new() -> Self {
        Self {
            writer: None,
            guard: None,
        }
    }

    fn ensure_open(&mut self) -> Result<&mut BufWriter<fs::File>, FetchError> {
        if self.writer.is_none() {
            let spool_dir = match path::try_objects() {
                Ok(objects_dir) => {
                    let pack_dir = objects_dir.join("pack");
                    fs::create_dir_all(&pack_dir).map_err(|source| FetchError::PackDirCreate {
                        path: pack_dir.clone(),
                        source,
                    })?;
                    pack_dir
                }
                Err(_) => std::env::temp_dir(),
            };
            let temp = tempfile::Builder::new()
                .prefix("tmp_pack_")
                .tempfile_in(&spool_dir)
                .map_err(|source| FetchError::PackWrite {
                    path: spool_dir.clone(),
                    source,
                })?;
            let (file, path) = temp.keep().map_err(|error| FetchError::PackWrite {
                path: error.file.path().to_path_buf(),
                source: error.error,
            })?;
            self.guard = Some(PackSpoolGuard::new(path));
            self.writer = Some(BufWriter::with_capacity(64 * 1024, file));
        }
        Ok(self.writer.as_mut().expect("spool writer initialized"))
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), FetchError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let writer = self.ensure_open()?;
        writer.write_all(chunk).map_err(|source| {
            let path = self
                .guard
                .as_ref()
                .and_then(|g| g.path.clone())
                .unwrap_or_default();
            FetchError::PackWrite { path, source }
        })
    }

    fn finish(mut self) -> Result<Option<PackSpoolGuard>, FetchError> {
        if let Some(mut writer) = self.writer.take() {
            writer.flush().map_err(|source| {
                let path = self
                    .guard
                    .as_ref()
                    .and_then(|g| g.path.clone())
                    .unwrap_or_default();
                FetchError::PackWrite { path, source }
            })?;
        }
        Ok(self.guard.take())
    }
}

#[derive(Debug, Default)]
struct FetchStreamData {
    pack_spool: Option<PackSpoolGuard>,
    pack_len: usize,
    object_count: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    max_chunk_buffer_bytes: usize,
    shallow: Vec<String>,
    unshallow: Vec<String>,
}

impl FetchStreamData {
    fn take_pack_spool_path(&mut self) -> Option<PathBuf> {
        self.pack_spool
            .take()
            .and_then(|mut guard| guard.take_path())
    }

    #[cfg(test)]
    fn read_spooled_pack_bytes(&self) -> Vec<u8> {
        match self.pack_spool.as_ref().and_then(PackSpoolGuard::path) {
            Some(path) => fs::read(path).expect("read spooled pack bytes"),
            None => Vec::new(),
        }
    }
}

const MAX_RESPONSE_SHALLOW_BOUNDARIES: usize = 4096;
const MAX_RESPONSE_SHALLOW_PACKETS: usize = 8192;

/// Tracks packfile boundaries in O(1) memory so fetch can finish once the pack
/// checksum is present, even if the SSH transport stays open after
/// `git-upload-pack` is done, without retaining the pack bytes in RAM.
struct PackCompletionTracker {
    hash_kind: HashKind,
    object_count: Option<usize>,
    objects_seen: usize,
    offset: usize,
    header_buf: [u8; 12],
    header_len: usize,
    entry_header_buf: Vec<u8>,
    current_inflater: Option<flate2::Decompress>,
    hasher: Option<HashAlgorithm>,
    trailer_buf: [u8; 32],
    trailer_len: usize,
    failed: bool,
    complete: bool,
}

impl Default for PackCompletionTracker {
    fn default() -> Self {
        Self::new(HashKind::default())
    }
}

impl PackCompletionTracker {
    fn new(hash_kind: HashKind) -> Self {
        Self {
            hash_kind,
            object_count: None,
            objects_seen: 0,
            offset: 0,
            header_buf: [0_u8; 12],
            header_len: 0,
            entry_header_buf: Vec::new(),
            current_inflater: None,
            hasher: Some(HashAlgorithm::new_for_kind(hash_kind)),
            trailer_buf: [0_u8; 32],
            trailer_len: 0,
            failed: false,
            complete: false,
        }
    }

    fn observe_chunk(&mut self, mut chunk: &[u8]) -> bool {
        if self.complete {
            return true;
        }
        if self.failed || chunk.is_empty() {
            return false;
        }

        // 1. Parse the 12-byte PACK header incrementally.
        if self.object_count.is_none() {
            let need = 12 - self.header_len;
            let take = chunk.len().min(need);
            self.header_buf[self.header_len..self.header_len + take]
                .copy_from_slice(&chunk[..take]);
            self.header_len += take;
            chunk = &chunk[take..];
            if self.header_len < 12 {
                return false;
            }
            let header = self.header_buf;
            if !self.read_header(&header) {
                self.failed = true;
                return false;
            }
            if let Some(hasher) = self.hasher.as_mut() {
                hasher.update(&header);
            }
        }

        let Some(object_count) = self.object_count else {
            return false;
        };

        // 2. Advance through all `object_count` objects in streaming fashion.
        let mut scratch_out = [0_u8; 8192];
        while self.objects_seen < object_count {
            if self.current_inflater.is_none() {
                if chunk.is_empty() {
                    return false;
                }
                let mut parsed = false;
                while !chunk.is_empty() {
                    let byte = chunk[0];
                    chunk = &chunk[1..];
                    self.entry_header_buf.push(byte);
                    if self.entry_header_buf.len() > 64 {
                        self.failed = true;
                        return false;
                    }
                    if self.entry_header_buf.len() == 1 {
                        let object_type = (byte >> 4) & 0b111;
                        if !matches!(object_type, 1..=4 | 6 | 7) {
                            self.failed = true;
                            return false;
                        }
                    }
                    if let Some(hdr_len) = parse_pack_entry_data_offset(
                        &self.entry_header_buf,
                        0,
                        self.hash_kind.size(),
                    ) {
                        debug_assert_eq!(hdr_len, self.entry_header_buf.len());
                        if let Some(hasher) = self.hasher.as_mut() {
                            hasher.update(&self.entry_header_buf);
                        }
                        self.offset = self.offset.saturating_add(hdr_len);
                        self.entry_header_buf.clear();
                        self.current_inflater = Some(flate2::Decompress::new(true));
                        parsed = true;
                        break;
                    }
                }
                if !parsed {
                    return false;
                }
            }

            let inflater = self
                .current_inflater
                .as_mut()
                .expect("inflater initialized");
            loop {
                let before_in = inflater.total_in();
                let before_out = inflater.total_out();
                let status = match inflater.decompress(
                    chunk,
                    &mut scratch_out,
                    flate2::FlushDecompress::None,
                ) {
                    Ok(status) => status,
                    Err(_) => {
                        self.failed = true;
                        return false;
                    }
                };
                let consumed = (inflater.total_in() - before_in) as usize;
                if consumed > 0 {
                    if let Some(hasher) = self.hasher.as_mut() {
                        hasher.update(&chunk[..consumed]);
                    }
                    self.offset = self.offset.saturating_add(consumed);
                    chunk = &chunk[consumed..];
                }
                if matches!(status, flate2::Status::StreamEnd) {
                    break;
                }
                if consumed == 0 && before_out == inflater.total_out() {
                    return false;
                }
            }

            self.current_inflater = None;
            self.objects_seen += 1;
        }

        // 3. Accumulate trailing checksum bytes and validate exact pack end.
        let hash_len = self.hash_kind.size();
        if !chunk.is_empty() {
            let need = hash_len - self.trailer_len;
            let take = chunk.len().min(need);
            self.trailer_buf[self.trailer_len..self.trailer_len + take]
                .copy_from_slice(&chunk[..take]);
            self.trailer_len += take;
            chunk = &chunk[take..];
            if !chunk.is_empty() {
                self.failed = true;
                return false;
            }
        }

        if self.trailer_len == hash_len {
            let Some(hasher) = self.hasher.take() else {
                self.failed = true;
                return false;
            };
            let expected = hasher.finalize_object_hash();
            let valid =
                ObjectHash::from_bytes_for_kind(self.hash_kind, &self.trailer_buf[..hash_len])
                    .is_ok_and(|actual| actual == expected);
            if valid {
                self.complete = true;
            } else {
                self.failed = true;
            }
        }

        self.complete
    }

    fn read_header(&mut self, pack_data: &[u8]) -> bool {
        if pack_data.len() < 12 || &pack_data[..4] != b"PACK" {
            return false;
        }
        let Some(version) = read_be_u32(pack_data, 4) else {
            return false;
        };
        if version != 2 && version != 3 {
            return false;
        }
        let Some(object_count) = read_be_u32(pack_data, 8) else {
            return false;
        };
        self.object_count = Some(object_count as usize);
        self.offset = 12;
        true
    }
}

fn read_be_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn parse_pack_entry_data_offset(
    pack_data: &[u8],
    mut offset: usize,
    hash_len: usize,
) -> Option<usize> {
    let first = *pack_data.get(offset)?;
    offset += 1;
    let object_type = (first >> 4) & 0b111;
    let mut byte = first;
    while byte & 0x80 != 0 {
        byte = *pack_data.get(offset)?;
        offset += 1;
    }

    match object_type {
        1..=4 => Some(offset),
        6 => {
            byte = *pack_data.get(offset)?;
            offset += 1;
            while byte & 0x80 != 0 {
                byte = *pack_data.get(offset)?;
                offset += 1;
            }
            Some(offset)
        }
        7 => offset
            .checked_add(hash_len)
            .filter(|end| *end <= pack_data.len()),
        _ => None,
    }
}

async fn read_fetch_stream_for_kind(
    result_stream: &mut FetchStream,
    output: &OutputConfig,
    task: &str,
    hash_kind: HashKind,
) -> Result<FetchStreamData, FetchError> {
    let mut reader = StreamReader::new(result_stream);
    let mut data_out = FetchStreamData::default();
    let mut spool_writer = PackSpoolWriter::new();
    let mut pack_completion = PackCompletionTracker::new(hash_kind);
    let mut ready_tail_bytes = None;
    let mut reach_pack = false;
    let mut saw_shallow_response = false;
    let mut shallow_seen = HashSet::new();
    let mut unshallow_seen = HashSet::new();
    let mut distinct_response_boundaries = HashSet::new();
    let mut shallow_packet_count = 0usize;
    let render_progress = matches!(output.progress, ProgressMode::Text);
    let json_progress = matches!(output.progress, ProgressMode::Json);
    let bar = render_progress.then(ProgressBar::new_spinner);
    let progress = json_progress.then(|| ProgressReporter::new(task, None, output));
    let mut remote_progress = RemoteProgressBuffer::default();
    let time = Instant::now();

    loop {
        if pack_completion.complete && ready_tail_bytes.is_none() {
            // A completed pack must not wait for an idle transport. Validate the
            // buffered (or first immediately available) chunk, finishing any
            // frame begun there, without draining an unbounded stream of trailers.
            // At this boundary EOF, Pending and transport errors retain the old
            // complete-pack success behavior; errors within a frame still fail.
            match reader.fill_buf().now_or_never() {
                Some(Ok(bytes)) if !bytes.is_empty() => ready_tail_bytes = Some(bytes.len()),
                _ => break,
            }
        }
        let (len, data) = match read_pkt_line(&mut reader).await {
            Ok(packet) => packet,
            Err(source) if source.kind() == io::ErrorKind::UnexpectedEof && reach_pack => break,
            Err(source) => return Err(FetchError::PacketRead { source }),
        };
        if len == 0 {
            if !reach_pack && saw_shallow_response {
                saw_shallow_response = false;
                continue;
            }
            break;
        }
        if let Some(remaining) = &mut ready_tail_bytes {
            *remaining = remaining.saturating_sub(len);
            if *remaining == 0 {
                break;
            }
            // Trailers were previously ignored after a complete pack. Validate
            // their framing without appending unchecked bytes to that pack.
            continue;
        }
        if !reach_pack {
            if data.starts_with(b"ERR ") {
                return Err(FetchError::RemoteSideband {
                    message: clean_sideband_message(&data),
                });
            }
            if data.starts_with(b"shallow ") {
                shallow_packet_count += 1;
                if shallow_packet_count > MAX_RESPONSE_SHALLOW_PACKETS {
                    return Err(FetchError::InvalidShallowResponse {
                        reason: format!(
                            "more than {MAX_RESPONSE_SHALLOW_PACKETS} shallow response packets"
                        ),
                    });
                }
                let oid = parse_shallow_packet(&data, b"shallow ", hash_kind)?;
                distinct_response_boundaries.insert(oid.clone());
                if distinct_response_boundaries.len() > MAX_RESPONSE_SHALLOW_BOUNDARIES {
                    return Err(FetchError::InvalidShallowResponse {
                        reason: format!(
                            "more than {MAX_RESPONSE_SHALLOW_BOUNDARIES} distinct shallow or unshallow boundaries"
                        ),
                    });
                }
                if shallow_seen.insert(oid.clone()) {
                    data_out.shallow.push(oid);
                }
                saw_shallow_response = true;
                continue;
            }
            if data.starts_with(b"unshallow ") {
                shallow_packet_count += 1;
                if shallow_packet_count > MAX_RESPONSE_SHALLOW_PACKETS {
                    return Err(FetchError::InvalidShallowResponse {
                        reason: format!(
                            "more than {MAX_RESPONSE_SHALLOW_PACKETS} shallow response packets"
                        ),
                    });
                }
                let oid = parse_shallow_packet(&data, b"unshallow ", hash_kind)?;
                distinct_response_boundaries.insert(oid.clone());
                if distinct_response_boundaries.len() > MAX_RESPONSE_SHALLOW_BOUNDARIES {
                    return Err(FetchError::InvalidShallowResponse {
                        reason: format!(
                            "more than {MAX_RESPONSE_SHALLOW_BOUNDARIES} distinct shallow or unshallow boundaries"
                        ),
                    });
                }
                if unshallow_seen.insert(oid.clone()) {
                    data_out.unshallow.push(oid);
                }
                saw_shallow_response = true;
                continue;
            }
            if data.starts_with(b"PACK") {
                reach_pack = true;
                data_out.max_chunk_buffer_bytes = data_out.max_chunk_buffer_bytes.max(data.len());
                spool_writer.write_chunk(&data)?;
                data_out.pack_len += data.len();
                if let Some(progress) = &progress {
                    progress.tick(data_out.pack_len as u64);
                }
                let _ = pack_completion.observe_chunk(&data);
                continue;
            }
        }
        if data.len() >= 5 && data[0] == 1 && &data[1..5] == b"PACK" {
            reach_pack = true;
        }

        if reach_pack {
            if let Some((&code, payload)) = data.split_first() {
                match code {
                    1 => {
                        let bytes_per_sec = data_out.pack_len as f64 / time.elapsed().as_secs_f64();
                        let total = util::auto_unit_bytes(data_out.pack_len as u64);
                        let bps = util::auto_unit_bytes(bytes_per_sec as u64);
                        if let Some(bar) = &bar {
                            bar.set_message(format!("Receiving objects: {total:.2} | {bps:.2}/s"));
                            bar.tick();
                        }
                        data_out.max_chunk_buffer_bytes =
                            data_out.max_chunk_buffer_bytes.max(payload.len());
                        spool_writer.write_chunk(payload)?;
                        data_out.pack_len += payload.len();
                        if let Some(progress) = &progress {
                            progress.tick(data_out.pack_len as u64);
                        }
                        let _ = pack_completion.observe_chunk(payload);
                    }
                    2 => handle_remote_progress(
                        payload,
                        render_progress,
                        bar.as_ref(),
                        &mut remote_progress,
                    ),
                    3 => {
                        flush_remote_progress(render_progress, bar.as_ref(), &mut remote_progress);
                        if let Some(bar) = &bar {
                            bar.finish_and_clear();
                        }
                        return Err(FetchError::RemoteSideband {
                            message: clean_sideband_message(payload),
                        });
                    }
                    _ => {
                        tracing::debug!("ignoring unknown side-band code {code}");
                    }
                }
            }
        } else if data != b"NAK\n"
            && !data.starts_with(b"ACK ")
            && !data.starts_with(b"shallow ")
            && !data.starts_with(b"unshallow ")
            && let Some((&code, payload)) = data.split_first()
        {
            match code {
                2 => handle_remote_progress(
                    payload,
                    render_progress,
                    bar.as_ref(),
                    &mut remote_progress,
                ),
                3 => {
                    flush_remote_progress(render_progress, bar.as_ref(), &mut remote_progress);
                    if let Some(bar) = &bar {
                        bar.finish_and_clear();
                    }
                    return Err(FetchError::RemoteSideband {
                        message: clean_sideband_message(payload),
                    });
                }
                _ => {
                    tracing::debug!(
                        "ignoring pre-pack frame: {:?}",
                        String::from_utf8_lossy(&data)
                    );
                }
            }
        }
    }
    flush_remote_progress(render_progress, bar.as_ref(), &mut remote_progress);
    if let Some(bar) = &bar {
        bar.finish_and_clear();
    }
    if let Some(progress) = &progress {
        progress.finish();
    }

    // The pack started but the stream ended before it was complete (a truncated
    // or half-delivered pack). Fail loudly with a clear protocol error rather
    // than handing a partial pack downstream — references are never updated on
    // this path, and `spool_writer`'s drop guard removes the partial temp file.
    if reach_pack && !pack_completion.complete {
        tracing::warn!(
            "incomplete pack received: {} bytes before the stream ended; \
             discarding — references were not updated",
            data_out.pack_len
        );
        return Err(FetchError::IncompletePack {
            received: data_out.pack_len,
        });
    }

    data_out.pack_spool = spool_writer.finish()?;
    data_out.object_count = pack_completion.object_count.unwrap_or(0);
    Ok(data_out)
}

#[cfg(test)]
async fn read_fetch_stream(
    result_stream: &mut FetchStream,
    output: &OutputConfig,
    task: &str,
) -> Result<FetchStreamData, FetchError> {
    read_fetch_stream_for_kind(
        result_stream,
        output,
        task,
        git_internal::hash::get_hash_kind(),
    )
    .await
}

/// Strip a leading `ERR ` / `FATAL ` marker from a side-band channel-3 message so
/// the surfaced fetch error reads as the remote's own text rather than repeating
/// the wire marker (`remote reported an error: ERR access denied` → `… access
/// denied`).
fn clean_sideband_message(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload);
    let trimmed = text.trim();
    for marker in ["ERR ", "FATAL ", "ERR: ", "FATAL: "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return rest.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn parse_shallow_packet(
    data: &[u8],
    prefix: &[u8],
    hash_kind: HashKind,
) -> Result<String, FetchError> {
    let raw = data
        .strip_prefix(prefix)
        .ok_or_else(|| FetchError::InvalidShallowResponse {
            reason: "missing shallow packet prefix".to_string(),
        })?;
    let oid = std::str::from_utf8(raw).map(str::trim).map_err(|source| {
        FetchError::InvalidShallowResponse {
            reason: format!("object ID is not UTF-8: {source}"),
        }
    })?;
    ObjectHash::from_hex_for_kind(hash_kind, oid)
        .map(|hash| hash.to_string())
        .map_err(|source| FetchError::InvalidShallowResponse {
            reason: format!("invalid object ID '{oid}': {source}"),
        })
}

/// Line-buffers raw sideband progress bytes so the indicatif spinner and the
/// remote's `\r`-overwriting progress text do not stomp on each other.
///
/// Git's smart protocol delivers human-readable progress on side-band 2 in
/// arbitrarily small chunks that may split mid-word. The remote uses `\r` for
/// in-place updates (e.g. `Counting objects:  5%\rCounting objects: 10%\r…`)
/// and `\n` to commit a line (e.g. `Counting objects: 100% (38/38), done.\n`).
/// Forwarding raw bytes straight to `eprint!` while the local spinner is also
/// being redrawn produces interleaved fragments separated by spinner ticks.
#[derive(Default)]
struct RemoteProgressBuffer {
    buf: String,
}

impl RemoteProgressBuffer {
    /// Append `payload` and dispatch any complete lines.
    ///
    /// - `\n`-terminated (and `\r\n`-terminated) lines are emitted to
    ///   `on_permanent` so the caller can promote them to a log line above
    ///   the bar.
    /// - `\r`-terminated lines are emitted to `on_transient`, which typically
    ///   maps to `bar.set_message` so the latest progress replaces the prior.
    /// - Any trailing partial content stays in the buffer for the next call.
    fn push<P, T>(&mut self, payload: &[u8], mut on_permanent: P, mut on_transient: T)
    where
        P: FnMut(&str),
        T: FnMut(&str),
    {
        if payload.is_empty() {
            return;
        }
        self.buf.push_str(&String::from_utf8_lossy(payload));
        while let Some(pos) = self.buf.find(['\r', '\n']) {
            // ASCII terminators are always at char boundaries, so split_off is safe.
            let terminator = self.buf.as_bytes()[pos];
            let line: String = self.buf.drain(..pos).collect();
            self.buf.drain(..1);

            // Treat CRLF as a single newline so we don't emit an extra empty transient.
            let is_permanent =
                terminator == b'\n' || (terminator == b'\r' && self.buf.starts_with('\n'));
            if terminator == b'\r' && self.buf.starts_with('\n') {
                self.buf.drain(..1);
            }
            if is_permanent {
                on_permanent(&line);
            } else {
                on_transient(&line);
            }
        }
    }

    /// Emit any unterminated trailing bytes as a permanent line.
    ///
    /// Called once the sideband stream has ended so we never silently drop
    /// the last fragment when the remote closed without a final newline.
    fn flush_remaining<P>(&mut self, mut on_permanent: P)
    where
        P: FnMut(&str),
    {
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            on_permanent(&line);
        }
    }
}

fn handle_remote_progress(
    payload: &[u8],
    render_progress: bool,
    bar: Option<&ProgressBar>,
    buffer: &mut RemoteProgressBuffer,
) {
    if !render_progress {
        return;
    }
    buffer.push(
        payload,
        |line| emit_permanent_progress_line(line, bar),
        |line| emit_transient_progress_line(line, bar),
    );
}

fn flush_remote_progress(
    render_progress: bool,
    bar: Option<&ProgressBar>,
    buffer: &mut RemoteProgressBuffer,
) {
    if !render_progress {
        return;
    }
    buffer.flush_remaining(|line| emit_permanent_progress_line(line, bar));
}

fn emit_permanent_progress_line(line: &str, bar: Option<&ProgressBar>) {
    if let Some(bar) = bar {
        // `println` clears the bar, prints the line, then redraws the bar
        // below — the canonical way to interleave logs with an indicatif spinner.
        bar.println(line);
    } else {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
    }
}

fn emit_transient_progress_line(line: &str, bar: Option<&ProgressBar>) {
    if let Some(bar) = bar {
        bar.set_message(line.to_owned());
        bar.tick();
    } else {
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\r{line}");
        let _ = stderr.flush();
    }
}

fn pack_object_count(pack_data: &[u8]) -> usize {
    if pack_data.len() < 12 || &pack_data[..4] != b"PACK" {
        return 0;
    }
    let mut count = [0u8; 4];
    count.copy_from_slice(&pack_data[8..12]);
    u32::from_be_bytes(count) as usize
}

/// Owns only a `.keep` file created by this fetch. A pre-existing sentinel
/// belongs to another fetch or a crashed operation and must be preserved.
struct PackPinGuard(Option<PathBuf>);

impl PackPinGuard {
    fn into_path(mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for PackPinGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// An early caller error may discard the result before FETCH_HEAD is written.
/// In that case the pin remains as a safe recovery marker; only explicit
/// `release_pack_pin` removes a sentinel after the roots are durable.
#[derive(Debug)]
struct PackKeepLease {
    _lock: PackInstallLock,
    keep_path: PathBuf,
    owned_sentinel: Option<PathBuf>,
}

enum PackKeepHold {
    Fresh {
        lock: PackInstallLock,
        keep_path: PathBuf,
    },
    Shared {
        lease: Arc<Mutex<Option<PackKeepLease>>>,
        sentinel: Option<PathBuf>,
    },
}

use crate::utils::pack_install_lock::PackInstallLock;
#[cfg(all(test, unix))]
use crate::utils::pack_install_lock::try_lock_pack_install;

async fn acquire_fetch_pack_install_lock(
    path: &Path,
    timeout: Duration,
) -> Result<PackInstallLock, FetchError> {
    PackInstallLock::acquire(path, timeout)
        .await
        .map_err(|source| {
            if source.kind() == io::ErrorKind::TimedOut {
                FetchError::LocalState {
                    message: format!(
                        "timed out waiting for another fetch to install pack '{}'; retry after it finishes",
                        path.display()
                    ),
                }
            } else {
                FetchError::LocalState {
                    message: format!(
                        "failed to lock pack installation '{}': {source}",
                        path.display()
                    ),
                }
            }
        })
}

fn files_are_identical(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left_file = fs::File::open(left)?;
    let mut right_file = fs::File::open(right)?;
    let length = left_file.metadata()?.len();
    if length != right_file.metadata()?.len() {
        return Ok(false);
    }
    let mut left_buffer = [0_u8; 64 * 1024];
    let mut right_buffer = [0_u8; 64 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let size = remaining.min(left_buffer.len() as u64) as usize;
        left_file.read_exact(&mut left_buffer[..size])?;
        right_file.read_exact(&mut right_buffer[..size])?;
        if left_buffer[..size] != right_buffer[..size] {
            return Ok(false);
        }
        remaining -= size as u64;
    }
    Ok(true)
}

fn existing_sha1_index_is_v2(path: &Path) -> Result<bool, FetchError> {
    let mut file = fs::File::open(path).map_err(|source| FetchError::LocalState {
        message: format!(
            "failed to inspect existing pack index '{}': {source}",
            path.display()
        ),
    })?;
    let file_len =
        file.metadata()
            .map(|meta| meta.len())
            .map_err(|source| FetchError::LocalState {
                message: format!(
                    "failed to inspect existing pack index '{}': {source}",
                    path.display()
                ),
            })?;
    let mut header = [0_u8; 8];
    file.read_exact(&mut header)
        .map_err(|source| FetchError::LocalState {
            message: format!(
                "failed to read existing pack index '{}': {source}",
                path.display()
            ),
        })?;
    if header[..4] == [0xff, b't', b'O', b'c'] {
        if header[4..] != 2_u32.to_be_bytes() {
            return Err(FetchError::LocalState {
                message: format!(
                    "existing pack index '{}' uses an unsupported version; repair the object store before retrying",
                    path.display()
                ),
            });
        }
        return Ok(true);
    }
    // No v2 magic: it must be a well-formed legacy v1 index (256*4 fanout,
    // `n` 24-byte `offset+sha1` entries, then the 40-byte trailer). Anything
    // else is a damaged index; fail closed with `LocalState` so the caller
    // reports a repairable object store instead of taking the v1 build path,
    // where git-internal's `Pack::decode` dependency scan would read this same
    // damaged file as a v1 index and abort with a misleading `InvalidPackFile`
    // ("pack index v1 fanout table is not monotonic").
    const FANOUT_BYTES: u64 = 256 * 4;
    const V1_ENTRY_BYTES: u64 = 4 + 20;
    const TRAILER_BYTES: u64 = 20 + 20;
    if file_len >= FANOUT_BYTES + TRAILER_BYTES {
        // `fanout[255]` (the object count) sits at the end of the fanout table.
        file.seek(SeekFrom::Start(FANOUT_BYTES - 4))
            .map_err(|source| FetchError::LocalState {
                message: format!(
                    "failed to inspect existing pack index '{}': {source}",
                    path.display()
                ),
            })?;
        let mut count = [0_u8; 4];
        file.read_exact(&mut count)
            .map_err(|source| FetchError::LocalState {
                message: format!(
                    "failed to read existing pack index '{}': {source}",
                    path.display()
                ),
            })?;
        let object_count = u32::from_be_bytes(count) as u64;
        if file_len == FANOUT_BYTES + object_count * V1_ENTRY_BYTES + TRAILER_BYTES {
            return Ok(false);
        }
    }
    Err(FetchError::LocalState {
        message: format!(
            "existing pack index '{}' is corrupt or unreadable; repair the object store before retrying",
            path.display()
        ),
    })
}

/// A pack installed by [`install_fetched_pack`]. Dropping it releases the
/// `.keep` pin, so hold it until the caller has recorded the ref that roots
/// the new objects.
pub(crate) struct InstalledPack {
    _keep: Option<PackKeepHold>,
    _pin: PackPinGuard,
    pub(crate) objects: usize,
}

/// Verify, write and index one complete pack received outside the generic
/// fetch flow (the Mega2 traces archive fetch). No ref is written here.
pub(crate) async fn install_fetched_pack(
    pack_data: &[u8],
    hash_kind: HashKind,
) -> Result<InstalledPack, FetchError> {
    let objects = pack_object_count(pack_data);
    let (keep, install_lock, pack_file, pin) =
        write_pack_and_index(pack_data, hash_kind, &[]).await?;
    set_hash_kind(hash_kind);
    if let Some(pack_file) = pack_file.as_deref() {
        index_received_pack(pack_file, hash_kind, true)?;
    }
    drop(install_lock);
    Ok(InstalledPack {
        _keep: keep,
        _pin: pin,
        objects,
    })
}

/// Best-effort directory `fsync` so newly published pack/index directory
/// entries survive a crash, propagating real I/O errors while ignoring
/// platforms/filesystems that reject directory syncing.
fn fsync_dir(dir: &Path) -> io::Result<()> {
    match fs::File::open(dir) {
        Ok(handle) => match handle.sync_all() {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::Unsupported
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        },
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Stream-hash `spool_path` in 64 KiB chunks and verify its trailing `hash_len`
/// checksum without loading the entire pack into memory.
fn verify_spooled_pack_checksum(
    spool_path: &Path,
    pack_len: usize,
    hash_kind: HashKind,
) -> Result<ObjectHash, FetchError> {
    let hash_len = hash_kind.size();
    let payload_len = pack_len
        .checked_sub(hash_len)
        .ok_or(FetchError::ChecksumMismatch)?;

    let file = fs::File::open(spool_path).map_err(|source| FetchError::PackWrite {
        path: spool_path.to_path_buf(),
        source,
    })?;
    let actual_len = file
        .metadata()
        .map_err(|source| FetchError::PackWrite {
            path: spool_path.to_path_buf(),
            source,
        })?
        .len();
    if actual_len != pack_len as u64 {
        return Err(FetchError::ChecksumMismatch);
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    let mut buf = [0_u8; 64 * 1024];
    let mut remaining = payload_len;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        reader
            .read_exact(&mut buf[..to_read])
            .map_err(|source| FetchError::PackWrite {
                path: spool_path.to_path_buf(),
                source,
            })?;
        hasher.update(&buf[..to_read]);
        remaining -= to_read;
    }

    let mut trailer = [0_u8; 32];
    reader
        .read_exact(&mut trailer[..hash_len])
        .map_err(|source| FetchError::PackWrite {
            path: spool_path.to_path_buf(),
            source,
        })?;
    let computed = hasher.finalize_object_hash();
    let checksum = ObjectHash::from_bytes_for_kind(hash_kind, &trailer[..hash_len])
        .map_err(|_| FetchError::ChecksumMismatch)?;
    if computed != checksum {
        return Err(FetchError::ChecksumMismatch);
    }
    Ok(checksum)
}

/// Stream-copy `src` into a new temp file in `pack_dir`, apply permissions,
/// `fsync`, and atomically publish at `dst` (fallback when `rename` hits
/// `EXDEV` across filesystems).
fn promote_pack_across_devices(
    src: &Path,
    dst: &Path,
    pack_dir: &Path,
    #[cfg_attr(not(unix), allow(unused_variables))] install_lock_path: &Path,
) -> Result<(), FetchError> {
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        fs::File::open(src).map_err(|source| FetchError::PackWrite {
            path: src.to_path_buf(),
            source,
        })?,
    );
    let mut temporary_pack =
        tempfile::NamedTempFile::new_in(pack_dir).map_err(|source| FetchError::PackWrite {
            path: dst.to_path_buf(),
            source,
        })?;
    io::copy(&mut reader, &mut temporary_pack).map_err(|source| FetchError::PackWrite {
        path: dst.to_path_buf(),
        source,
    })?;
    temporary_pack
        .flush()
        .map_err(|source| FetchError::PackWrite {
            path: dst.to_path_buf(),
            source,
        })?;
    #[cfg(unix)]
    {
        let permissions = fs::metadata(install_lock_path)
            .map_err(|source| FetchError::PackWrite {
                path: dst.to_path_buf(),
                source,
            })?
            .permissions();
        fs::set_permissions(temporary_pack.path(), permissions).map_err(|source| {
            FetchError::PackWrite {
                path: dst.to_path_buf(),
                source,
            }
        })?;
    }
    temporary_pack
        .as_file_mut()
        .sync_all()
        .map_err(|source| FetchError::PackWrite {
            path: dst.to_path_buf(),
            source,
        })?;
    match temporary_pack.persist_noclobber(dst) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(FetchError::PackWrite {
            path: dst.to_path_buf(),
            source: error.error,
        }),
    }
}

fn sync_spooled_pack(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new().write(true).open(path)?.sync_all()
}

/// Verify a spooled temporary pack file in streaming fashion, acquire the pack
/// locks in order (`PackKeepHold` → `PackInstallLock` → `PackPinGuard`), handle
/// existing `pack-{checksum}.pack` collisions (idempotent reuse or fail-closed
/// on corruption), and atomically promote `spool_path` to `pack-{checksum}.pack`.
///
/// Always cleans up `spool_path` via a `Drop` guard on empty packs, errors,
/// cancellation, or idempotent reuse of an existing identical pack.
async fn write_pack_and_index_from_file(
    spool_path: &Path,
    pack_len: usize,
    hash_kind: HashKind,
    prior_results: &[FetchRepositoryResult],
) -> Result<
    (
        Option<PackKeepHold>,
        Option<PackInstallLock>,
        Option<String>,
        PackPinGuard,
    ),
    FetchError,
> {
    let mut spool_guard = PackSpoolGuard::new(spool_path.to_path_buf());
    let hash_len = hash_kind.size();
    if pack_len < hash_len {
        tracing::debug!("No pack data returned from remote");
        return Ok((None, None, None, PackPinGuard(None)));
    }

    let checksum = verify_spooled_pack_checksum(spool_path, pack_len, hash_kind)?;

    if pack_len <= 12 + hash_len {
        tracing::debug!("Empty pack file");
        return Ok((None, None, None, PackPinGuard(None)));
    }

    let pack_dir = path::try_objects()
        .map_err(|source| FetchError::ObjectsDirNotFound { source })?
        .join("pack");
    fs::create_dir_all(&pack_dir).map_err(|source| FetchError::PackDirCreate {
        path: pack_dir.clone(),
        source,
    })?;

    let checksum = checksum.to_string();
    let pack_file = pack_dir.join(format!("pack-{checksum}.pack"));
    // The keep lease always precedes the install lock. Only fetch takes the
    // keep lease; pack writers and local readers coordinate on install.lock.
    let keep_file = pack_dir.join(format!("pack-{checksum}.keep"));
    let keep_lock_path = pack_dir.join(format!("pack-{checksum}.keep.lock"));
    // `fetch --all` holds earlier results until FETCH_HEAD is durable. Reuse
    // their lease for the same checksum to avoid waiting on our own lock.
    let shared_lease = prior_results.iter().find_map(|prior| {
        let lease = prior.pack_keep_lock.as_ref()?;
        let held = match lease.lock() {
            Ok(held) => held,
            Err(poisoned) => poisoned.into_inner(),
        };
        held.as_ref()
            .filter(|held| held.keep_path == keep_file)
            .map(|_| (Arc::clone(lease), prior.pack_keep_sentinel.clone()))
    });
    let keep_lock = if let Some((lease, sentinel)) = shared_lease {
        PackKeepHold::Shared { lease, sentinel }
    } else {
        PackKeepHold::Fresh {
            lock: acquire_fetch_pack_install_lock(&keep_lock_path, Duration::from_secs(300))
                .await?,
            keep_path: keep_file.clone(),
        }
    };
    let install_lock_path = pack_dir.join(format!("pack-{checksum}.install.lock"));
    let install_lock =
        acquire_fetch_pack_install_lock(&install_lock_path, Duration::from_secs(30)).await?;
    let index_file = pack_file.with_extension("idx");
    if index_file.exists() && !pack_file.exists() {
        return Err(FetchError::LocalState {
            message: format!(
                "pack index '{}' exists without its pack; repair the object store before retrying",
                index_file.display()
            ),
        });
    }
    // W2 §C.4.3: pin the pack BEFORE it becomes visible at its final name —
    // the `.keep` sentinel must exist for every instant a repack could list
    // this pack, so the pack-written→refs-recorded window has no gap at
    // either end (the caller releases the pin only after FETCH_HEAD lands).
    let pin = if matches!(&keep_lock, PackKeepHold::Shared { .. }) {
        if !keep_file.is_file() {
            return Err(FetchError::LocalState {
                message: format!(
                    "shared pack pin '{}' disappeared during fetch; repair the object store and retry",
                    keep_file.display()
                ),
            });
        }
        PackPinGuard(None)
    } else {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&keep_file)
        {
            Ok(mut file) => {
                let pin = PackPinGuard(Some(keep_file.clone()));
                file.write_all(b"libra fetch in progress\n")
                    .map_err(|source| FetchError::PackWrite {
                        path: keep_file.clone(),
                        source,
                    })?;
                pin
            }
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => PackPinGuard(None),
            Err(source) => {
                return Err(FetchError::PackWrite {
                    path: keep_file,
                    source,
                });
            }
        }
    };
    let pack_exists = match fs::metadata(&pack_file) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => {
            return Err(FetchError::LocalState {
                message: format!(
                    "pack path '{}' is not a regular file; repair the object store before retrying",
                    pack_file.display()
                ),
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(FetchError::PackWrite {
                path: pack_file,
                source,
            });
        }
    };
    if pack_exists {
        let identical = files_are_identical(spool_path, &pack_file).map_err(|source| {
            FetchError::LocalState {
                message: format!(
                    "failed to compare existing pack '{}': {source}",
                    pack_file.display()
                ),
            }
        })?;
        if !identical {
            return Err(FetchError::LocalState {
                message: format!(
                    "existing pack '{}' differs from the received pack; repair the object store before retrying",
                    pack_file.display()
                ),
            });
        }
        // Idempotent reuse: drop `spool_guard` to remove the redundant temp file.
    } else {
        // Publish only a complete, synced pack with the repository's umask/shared
        // permissions. A failed promotion leaves `spool_guard` to unlink the
        // private temporary file, never exposing a partial final pack.
        #[cfg(unix)]
        {
            // tempfile defaults to 0600. The lock was created with the same
            // 0666-and-umask policy as the old direct pack write.
            let permissions = fs::metadata(&install_lock_path)
                .map_err(|source| FetchError::PackWrite {
                    path: pack_file.clone(),
                    source,
                })?
                .permissions();
            fs::set_permissions(spool_path, permissions).map_err(|source| {
                FetchError::PackWrite {
                    path: pack_file.clone(),
                    source,
                }
            })?;
        }
        // Sync after the permission change so a crash cannot publish a pack
        // whose durable mode is still tempfile's private 0600. Windows rejects
        // FlushFileBuffers on a read-only handle with ACCESS_DENIED, so open
        // the spool with write access before syncing.
        sync_spooled_pack(spool_path).map_err(|source| FetchError::PackWrite {
            path: pack_file.clone(),
            source,
        })?;
        match fs::rename(spool_path, &pack_file) {
            Ok(()) => {
                spool_guard.disarm();
            }
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                promote_pack_across_devices(spool_path, &pack_file, &pack_dir, &install_lock_path)?;
                // `spool_guard` drops and deletes the cross-device source spool file.
            }
            Err(source) => {
                return Err(FetchError::PackWrite {
                    path: pack_file,
                    source,
                });
            }
        }
        fsync_dir(&pack_dir).map_err(|source| FetchError::PackWrite {
            path: pack_dir.clone(),
            source,
        })?;
    }
    Ok((
        Some(keep_lock),
        Some(install_lock),
        Some(pack_file.to_string_lossy().into_owned()),
        pin,
    ))
}

async fn write_pack_and_index(
    pack_data: &[u8],
    hash_kind: HashKind,
    prior_results: &[FetchRepositoryResult],
) -> Result<
    (
        Option<PackKeepHold>,
        Option<PackInstallLock>,
        Option<String>,
        PackPinGuard,
    ),
    FetchError,
> {
    let hash_len = hash_kind.size();
    if pack_data.len() < hash_len {
        tracing::debug!("No pack data returned from remote");
        return Ok((None, None, None, PackPinGuard(None)));
    }
    let pack_dir = path::try_objects()
        .map_err(|source| FetchError::ObjectsDirNotFound { source })?
        .join("pack");
    fs::create_dir_all(&pack_dir).map_err(|source| FetchError::PackDirCreate {
        path: pack_dir.clone(),
        source,
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix("tmp_pack_")
        .tempfile_in(&pack_dir)
        .map_err(|source| FetchError::PackWrite {
            path: pack_dir.clone(),
            source,
        })?;
    temp.write_all(pack_data)
        .map_err(|source| FetchError::PackWrite {
            path: temp.path().to_path_buf(),
            source,
        })?;
    temp.flush().map_err(|source| FetchError::PackWrite {
        path: temp.path().to_path_buf(),
        source,
    })?;
    let (_, spool_path) = temp.keep().map_err(|error| FetchError::PackWrite {
        path: error.file.path().to_path_buf(),
        source: error.error,
    })?;
    write_pack_and_index_from_file(&spool_path, pack_data.len(), hash_kind, prior_results).await
}

async fn record_received_objects(received: &ReceivedObjects) -> Result<(), FetchError> {
    let rows = received
        .take_rows()
        .map_err(|error| FetchError::LocalState {
            message: format!("read received object metadata: {error}"),
        })?;
    if rows.is_empty() {
        return Ok(());
    }
    fn index_error(error: impl std::fmt::Display) -> FetchError {
        FetchError::LocalState {
            message: format!("index received objects for cloud backup: {error}"),
        }
    }
    match crate::storage::runtime::detect_current_repo_backend().map_err(index_error)? {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(index_error)?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(index_error)?;
            let Some(repo_id_entry) =
                crate::internal::config::ConfigKv::get_with_store(&*cfg_store, "libra.repoid")
                    .await
                    .map_err(index_error)?
            else {
                return Ok(());
            };
            let now = chrono::Utc::now().timestamp();
            let records: Vec<crate::storage::git_store::ObjectIndexRecord> = rows
                .iter()
                .map(
                    |(o_id, o_type, o_size)| crate::storage::git_store::ObjectIndexRecord {
                        repo_id: repo_id_entry.value.clone(),
                        o_id: o_id.clone(),
                        o_type: o_type.clone(),
                        o_size: *o_size,
                        created_at: now,
                        is_synced: false,
                    },
                )
                .collect();
            git_store
                .upsert_object_index_batch(&records)
                .await
                .map_err(index_error)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(index_error)?;
            crate::utils::client_storage::upsert_agent_object_index_rows_with_conn(&txn, &rows)
                .await
                .map_err(index_error)?;
            txn.commit().await.map_err(index_error)
        }
    }
}

fn index_received_pack(
    pack_file: &str,
    hash_kind: HashKind,
    collect_commit_edges: bool,
) -> Result<Option<crate::command::index_pack_support::PackCommitEdges>, FetchError> {
    build_received_index(pack_file, hash_kind, collect_commit_edges, None)
}

fn build_received_index(
    pack_file: &str,
    hash_kind: HashKind,
    collect_commit_edges: bool,
    received: Option<Arc<ReceivedObjects>>,
) -> Result<Option<crate::command::index_pack_support::PackCommitEdges>, FetchError> {
    let index_file = PathBuf::from(pack_file).with_extension("idx");
    // A SHA-1 pack may already have a valid v2 index created by Git or by
    // `libra index-pack --index-version 2`. Build the same format before the
    // byte comparison, since v1 and v2 represent the same pack differently.
    let use_v2_index = crate::internal::object_format::pack_index_is_v2(hash_kind)
        || (index_file.exists() && existing_sha1_index_is_v2(&index_file)?);
    let index_dir = index_file.parent().ok_or_else(|| FetchError::LocalState {
        message: format!(
            "pack index '{}' has no parent directory",
            index_file.display()
        ),
    })?;
    // Index builders create/truncate their output. Always build into a private
    // path so an earlier referenced index survives decoder or write failures.
    let temporary_index =
        tempfile::NamedTempFile::new_in(index_dir).map_err(|source| FetchError::PackWrite {
            path: index_file.clone(),
            source,
        })?;
    let temporary_path = temporary_index.path().to_string_lossy().into_owned();
    let edges = if use_v2_index {
        index_pack_v2::build_index_v2_inner(
            pack_file,
            &temporary_path,
            collect_commit_edges,
            received,
        )
    } else {
        index_pack_v1::build_index_v1_inner(
            pack_file,
            &temporary_path,
            collect_commit_edges,
            received,
        )
    }
    .map_err(|source| FetchError::IndexPack {
        path: pack_file.to_string(),
        source,
    })?;
    #[cfg(unix)]
    {
        // tempfile uses 0600, while the pack was created with the repository's
        // effective umask/shared permissions. Keep both files equally readable.
        let permissions = fs::metadata(pack_file)
            .map_err(|source| FetchError::PackWrite {
                path: PathBuf::from(pack_file),
                source,
            })?
            .permissions();
        fs::set_permissions(temporary_index.path(), permissions).map_err(|source| {
            FetchError::PackWrite {
                path: index_file.clone(),
                source,
            }
        })?;
    }
    // Index builders close their own write handle. Sync both their data and
    // the adjusted shared-repository mode before exposing the final name.
    temporary_index
        .as_file()
        .sync_all()
        .map_err(|source| FetchError::PackWrite {
            path: index_file.clone(),
            source,
        })?;
    match temporary_index.persist_noclobber(&index_file) {
        Ok(_) => {
            fsync_dir(index_dir).map_err(|source| FetchError::PackWrite {
                path: index_dir.to_path_buf(),
                source,
            })?;
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            let identical =
                files_are_identical(error.file.path(), &index_file).map_err(|source| {
                    FetchError::LocalState {
                        message: format!(
                            "failed to compare existing pack index '{}': {source}",
                            index_file.display()
                        ),
                    }
                })?;
            if !identical {
                return Err(FetchError::LocalState {
                    message: format!(
                        "existing pack index '{}' differs from the received pack; repair the object store before retrying",
                        index_file.display()
                    ),
                });
            }
        }
        Err(error) => {
            return Err(FetchError::PackWrite {
                path: index_file,
                source: error.error,
            });
        }
    }
    Ok(edges)
}

fn shallow_file_path() -> Result<PathBuf, FetchError> {
    util::try_get_storage_path(None)
        .map(|storage| storage.join("shallow"))
        .map_err(|source| FetchError::LocalState {
            message: format!("failed to locate repository storage for shallow metadata: {source}"),
        })
}

/// The repository's shallow boundary commits, or an empty set when the clone
/// is complete. `pub(crate)` because GC must treat the same OIDs as traversal
/// boundaries (§C.4.3 `Boundary`) — a second parser would be free to disagree
/// with this one about what counts as a boundary, which is precisely the
/// disagreement that turns a shallow clone's GC into a corruption report.
pub(crate) fn read_shallow_boundaries() -> Result<BTreeSet<String>, FetchError> {
    crate::internal::shallow::boundary_oids().map_err(shallow_read_error)
}

fn read_shallow_boundaries_for_kind(hash_kind: HashKind) -> Result<BTreeSet<String>, FetchError> {
    let path = shallow_file_path()?;
    crate::internal::shallow::ShallowSet::load_at_for_kind(&path, hash_kind)
        .map(|boundaries| boundaries.oids_hex())
        .map_err(shallow_read_error)
}

/// [`read_shallow_boundaries`] against an EXPLICIT shallow file (§C.4.2) —
/// the GC collection binds every file-backed source to one pinned storage
/// root rather than re-resolving ambiently per source.
pub(crate) fn read_shallow_boundaries_at(
    path: &std::path::Path,
) -> Result<BTreeSet<String>, FetchError> {
    crate::internal::shallow::boundary_oids_at(path).map_err(shallow_read_error)
}

fn shallow_read_error(error: crate::internal::shallow::ShallowError) -> FetchError {
    FetchError::LocalState {
        message: error.to_string(),
    }
}

fn write_shallow_boundaries(boundaries: &BTreeSet<String>) -> Result<(), FetchError> {
    let path = shallow_file_path()?;
    if boundaries.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(FetchError::LocalState {
                    message: format!(
                        "failed to remove shallow metadata '{}': {source}",
                        path.display()
                    ),
                });
            }
        }
        return Ok(());
    }

    let mut content = String::new();
    for oid in boundaries {
        content.push_str(oid);
        content.push('\n');
    }
    fs::write(&path, content).map_err(|source| FetchError::LocalState {
        message: format!(
            "failed to write shallow metadata '{}': {source}",
            path.display()
        ),
    })
}

fn merged_shallow_boundaries(
    mut boundaries: BTreeSet<String>,
    shallow: &[String],
    unshallow: &[String],
    hash_kind: HashKind,
) -> Result<BTreeSet<String>, FetchError> {
    for oid in shallow {
        ObjectHash::from_hex_for_kind(hash_kind, oid).map_err(|source| {
            FetchError::InvalidShallowResponse {
                reason: format!("invalid shallow boundary '{oid}': {source}"),
            }
        })?;
        boundaries.insert(oid.clone());
    }
    for oid in unshallow {
        ObjectHash::from_hex_for_kind(hash_kind, oid).map_err(|source| {
            FetchError::InvalidShallowResponse {
                reason: format!("invalid unshallow boundary '{oid}': {source}"),
            }
        })?;
        boundaries.remove(oid);
    }
    Ok(boundaries)
}

fn map_advertised_shallow_inspection_error(source: GitError) -> FetchError {
    match source {
        GitError::InvalidObjectInfo(reason) => {
            FetchError::InvalidAdvertisedShallowBoundary { reason }
        }
        source => FetchError::LocalState {
            message: format!("failed to inspect advertised shallow commits: {source}"),
        },
    }
}

/// Check the commit edges decoded from this network pack against the shallow
/// metadata that would be published with its refs. Existing repository objects
/// are trusted; newly decoded commits and explicitly unshallowed old commits
/// must not introduce a missing parent outside a final shallow boundary.
fn validate_fetched_history(
    storage: &crate::utils::client_storage::ClientStorage,
    wanted: &[String],
    mut commit_edges: Option<&mut crate::command::index_pack_support::PackCommitEdges>,
    unshallow: &[String],
    final_boundaries: &BTreeSet<String>,
    hash_kind: HashKind,
) -> Result<(), FetchError> {
    let parse_remote_oid = |oid: &str| {
        ObjectHash::from_hex_for_kind(hash_kind, oid).map_err(|source| {
            FetchError::IncompleteFetchedHistory {
                message: format!("invalid object id '{oid}': {source}"),
            }
        })
    };
    let wanted_ids = wanted
        .iter()
        .map(|oid| parse_remote_oid(oid))
        .collect::<Result<Vec<_>, _>>()?;
    let wanted_presence =
        storage
            .exist_checked_many(&wanted_ids)
            .map_err(|source| FetchError::LocalState {
                message: format!("failed to probe fetched ref targets: {source}"),
            })?;
    for oid in &wanted_ids {
        match wanted_presence.get(oid) {
            Some(true) => {}
            Some(false) => {
                return Err(FetchError::IncompleteFetchedHistory {
                    message: format!("requested object '{oid}' is missing after pack indexing"),
                });
            }
            None => {
                return Err(FetchError::LocalState {
                    message: format!("missing presence result for requested object '{oid}'"),
                });
            }
        }
    }

    let boundary_ids = final_boundaries
        .iter()
        .map(|oid| parse_remote_oid(oid))
        .collect::<Result<HashSet<_>, _>>()?;
    let unshallowed_ids = unshallow
        .iter()
        .map(|oid| parse_remote_oid(oid))
        .collect::<Result<Vec<_>, _>>()?;
    let unshallowed_parents = storage
        .commit_parents_many(&unshallowed_ids)
        .map_err(|source| FetchError::LocalState {
            message: format!("failed to inspect unshallowed commits: {source}"),
        })?;
    let unshallowed_edges = unshallowed_parents
        .into_iter()
        .flat_map(|(child, parents)| parents.into_iter().map(move |parent| (child, parent)))
        .collect::<Vec<_>>();
    validate_commit_parent_edges(
        storage,
        &boundary_ids,
        commit_edges.as_deref(),
        &unshallowed_edges,
    )?;

    if let Some(spool) = commit_edges.as_mut() {
        loop {
            let chunk = spool
                .next_chunk()
                .map_err(|source| FetchError::LocalState {
                    message: format!("failed to read fetched commit edges: {source}"),
                })?;
            if chunk.is_empty() {
                break;
            }
            validate_commit_parent_edges(storage, &boundary_ids, Some(spool), &chunk)?;
        }
    }
    Ok(())
}

fn validate_commit_parent_edges(
    storage: &crate::utils::client_storage::ClientStorage,
    boundaries: &HashSet<ObjectHash>,
    pack_commits: Option<&crate::command::index_pack_support::PackCommitEdges>,
    edges: &[(ObjectHash, ObjectHash)],
) -> Result<(), FetchError> {
    let relevant_edges = edges
        .iter()
        .filter(|(child, parent)| {
            !boundaries.contains(child)
                && !pack_commits.is_some_and(|commits| commits.contains_commit(parent))
        })
        .collect::<Vec<_>>();
    let parents = relevant_edges
        .iter()
        .map(|(_, parent)| *parent)
        .collect::<Vec<_>>();
    let presence =
        storage
            .exist_checked_many(&parents)
            .map_err(|source| FetchError::LocalState {
                message: format!("failed to probe fetched commit parents: {source}"),
            })?;
    for (child, parent) in relevant_edges {
        match presence.get(parent) {
            Some(true) => {}
            Some(false) => {
                return Err(FetchError::IncompleteFetchedHistory {
                    message: format!(
                        "commit '{child}' has missing parent '{parent}' without a shallow boundary"
                    ),
                });
            }
            None => {
                return Err(FetchError::LocalState {
                    message: format!("missing presence result for fetched parent '{parent}'"),
                });
            }
        }
    }
    Ok(())
}

/// Read-only counterpart of [`update_references`] for `--dry-run`: report the
/// remote-tracking ref updates (and any rejections) the discovered refs would
/// produce, without any database writes.
async fn compute_fetch_ref_preview(
    remote_config: &RemoteConfig,
    plans: &[FetchRefPlan],
    force_override: bool,
    update_head_ok: bool,
) -> Result<(Vec<FetchRefUpdate>, Vec<FetchRefRejection>), FetchError> {
    let mut updates = Vec::new();
    let mut rejected = Vec::new();
    let checked_out_branches = if repository_is_bare().await {
        HashSet::new()
    } else {
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|source| FetchError::LocalState {
                        message: format!(
                            "failed to open redb git store for checked-out branches: {source}"
                        ),
                    })?;
                let heads = store.list_all_local_heads().await.map_err(|source| {
                    FetchError::LocalState {
                        message: format!("failed to list HEADs for fetch preview: {source}"),
                    }
                })?;
                heads
                    .into_iter()
                    .filter_map(|record| match record.target {
                        crate::storage::git_store::RefTarget::Symbolic(name)
                            if !name.is_empty() =>
                        {
                            Some(name)
                        }
                        _ => None,
                    })
                    .collect()
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => {
                let db = crate::internal::sequencer::request_db_checked()
                    .await
                    .map_err(|message| FetchError::LocalState { message })?;
                checked_out_local_branches_with_conn(&db).await?
            }
        }
    };
    let configured_remotes: HashSet<String> = ConfigKv::all_remote_configs()
        .await
        .map(|remotes| remotes.into_iter().map(|remote| remote.name).collect())
        .unwrap_or_default();
    for plan in plans {
        if !plan.update_tracking {
            continue;
        }
        let (storage_name, remote_scope) =
            fetch_destination_storage(&plan.destination, &remote_config.name, &configured_remotes)?;
        let tag_destination = plan.destination.starts_with("refs/tags/");
        let generic_destination =
            is_generic_fetch_destination(&storage_name, remote_scope.as_deref(), &plan.destination);
        let old_oid = if let Some(tag_name) = plan.destination.strip_prefix("refs/tags/") {
            tag::find_tag_ref(tag_name)
                .await
                .map_err(|error| FetchError::UpdateRefs {
                    message: format!(
                        "failed to inspect fetch destination '{}': {error}",
                        plan.destination
                    ),
                })?
                .and_then(|tag_ref| tag_ref.target)
        } else if generic_destination {
            match Branch::find_generic_ref_result(&storage_name)
                .await
                .map_err(|error| FetchError::UpdateRefs {
                    message: format!(
                        "failed to inspect fetch destination '{}': {error}",
                        plan.destination
                    ),
                })? {
                Some(oid) => Some(oid.to_string()),
                None => Branch::find_branch_result(&storage_name, None)
                    .await
                    .map_err(|error| FetchError::UpdateRefs {
                        message: format!(
                            "failed to inspect fetch destination '{}': {error}",
                            plan.destination
                        ),
                    })?
                    .map(|branch| branch.commit.to_string()),
            }
        } else {
            Branch::find_branch_result(&storage_name, remote_scope.as_deref())
                .await
                .map_err(|error| FetchError::UpdateRefs {
                    message: format!(
                        "failed to inspect fetch destination '{}': {error}",
                        plan.destination
                    ),
                })?
                .map(|branch| branch.commit.to_string())
        };

        if !tag_destination
            && let Err(FetchError::RefUpdateRejected { message }) = reject_checked_out_destination(
                plan,
                remote_scope.as_deref(),
                &checked_out_branches,
                update_head_ok,
            )
        {
            rejected.push(FetchRefRejection {
                remote_ref: plan.destination.clone(),
                old_oid,
                new_oid: plan.reference.hash().to_string(),
                reason: message,
            });
            continue;
        }
        if old_oid.as_deref() == Some(plan.reference.hash()) {
            continue;
        }
        let forced = if tag_destination {
            old_oid.is_some()
        } else {
            fetch_update_force_status(old_oid.as_deref(), plan.reference.hash()).unwrap_or(false)
        };
        if forced && !force_override && !plan.force {
            let message = if tag_destination {
                format!(
                    "would clobber existing tag '{}' (requires '+' in the refspec or --force)",
                    plan.destination
                )
            } else {
                format!(
                    "non-fast-forward update to '{}' requires '+' in the refspec or --force",
                    plan.destination
                )
            };
            rejected.push(FetchRefRejection {
                remote_ref: plan.destination.clone(),
                old_oid,
                new_oid: plan.reference.hash().to_string(),
                reason: message,
            });
            continue;
        }
        updates.push(FetchRefUpdate {
            remote_ref: plan.destination.clone(),
            old_oid,
            new_oid: plan.reference.hash().to_string(),
            forced,
        });
    }
    Ok((updates, rejected))
}

async fn checked_out_local_branches_with_conn<C: ConnectionTrait>(
    db: &C,
) -> Result<HashSet<String>, FetchError> {
    ref_model::Entity::find()
        .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Head))
        .filter(ref_model::Column::Remote.is_null())
        .all(db)
        .await
        .map_err(|error| FetchError::UpdateRefs {
            message: format!(
                "failed to inspect branches checked out by repository worktrees: {error}"
            ),
        })
        .map(|heads| {
            heads
                .into_iter()
                .filter_map(|head| head.name)
                .collect::<HashSet<_>>()
        })
}

async fn repository_is_bare() -> bool {
    ConfigKv::get("core.bare")
        .await
        .ok()
        .flatten()
        .and_then(|entry| crate::internal::config::parse_git_bool(&entry.value))
        .unwrap_or(false)
}

fn reject_checked_out_destination(
    plan: &FetchRefPlan,
    remote_scope: Option<&str>,
    checked_out_branches: &HashSet<String>,
    update_head_ok: bool,
) -> Result<(), FetchError> {
    if update_head_ok {
        return Ok(());
    }
    if remote_scope.is_none()
        && let Some(local_branch) = plan.destination.strip_prefix("refs/heads/")
        && checked_out_branches.contains(local_branch)
    {
        return Err(FetchError::RefUpdateRejected {
            message: format!(
                "refusing to fetch into checked-out branch '{}'",
                plan.destination
            ),
        });
    }
    Ok(())
}

fn is_generic_fetch_destination(
    storage_name: &str,
    remote_scope: Option<&str>,
    destination: &str,
) -> bool {
    remote_scope.is_none()
        && !destination.starts_with("refs/heads/")
        && !destination.starts_with("refs/tags/")
        && storage_name.starts_with("refs/")
}

fn fetch_destination_storage(
    destination: &str,
    fetched_remote: &str,
    configured_remotes: &HashSet<String>,
) -> Result<(String, Option<String>), FetchError> {
    if let Some(branch) = destination.strip_prefix("refs/heads/") {
        return Ok((branch.to_string(), None));
    }
    if let Some(rest) = destination.strip_prefix("refs/remotes/") {
        // Only a CONFIGURED remote gets the remote-scoped storage row; an
        // unconfigured first segment (e.g. `refs/remotes/extra_dir/...`) is
        // stored like any other `refs/*` name so `show-ref` still lists it.
        let candidate = rest
            .strip_prefix(fetched_remote)
            .filter(|suffix| suffix.starts_with('/'))
            .map(|_| fetched_remote.to_string())
            .or_else(|| rest.split_once('/').map(|(remote, _)| remote.to_string()));
        if let Some(remote) = candidate
            && (remote == fetched_remote || configured_remotes.contains(&remote))
        {
            return Ok((destination.to_string(), Some(remote)));
        }
    }
    if destination.starts_with("refs/") && destination != "HEAD" && !destination.ends_with("/HEAD")
    {
        return Ok((destination.to_string(), None));
    }
    Err(FetchError::InvalidRefspec {
        refspec: destination.to_string(),
        reason: "destination must be under refs/heads/*, refs/remotes/<remote>/*, or another refs/* name".to_string()})
}

fn fetch_head_path() -> Result<PathBuf, FetchError> {
    // Part C W1 (§C.4.2): `FETCH_HEAD` is per-worktree in Git — it records the
    // refs THIS worktree just fetched, and `pull` reads it back. Storing it in
    // common storage let a fetch in one worktree overwrite another's record. It
    // now lives in this worktree's own local gitdir (identical path for the main
    // worktree, where local and common storage coincide), so a linked worktree's
    // fetch no longer touches the main worktree's `FETCH_HEAD`.
    // Resolved from the INVOCATION's workdir (§C.4.2), not the process cwd: a
    // `set_current_dir` between the fetch and this write would otherwise pair
    // one worktree's refs with another worktree's `FETCH_HEAD`.
    util::request_worktree_gitdir()
        .map(|gitdir| gitdir.join("FETCH_HEAD"))
        .map_err(|source| FetchError::LocalState {
            message: format!("failed to locate this worktree's gitdir for FETCH_HEAD: {source}"),
        })
}

/// Build `FETCH_HEAD` records from the resolved ref plans and persisted tags.
///
/// Only refs selected by an explicit command-line refspec (or an anonymous
/// no-refspec `HEAD` fetch) are marked `merge_candidate = true` (ADR-I976-01);
/// configured refspecs, `--all` expansions, and explicit `--tags` stay
/// `merge_candidate = false`. Auto-followed tags (`TagFetchMode::AutoFollow`)
/// update `refs/tags/*` without being appended to `FETCH_HEAD` (matching Git).
fn build_fetch_head_records(
    ref_plans: &[FetchRefPlan],
    tags_to_persist: &[DiscRef],
    tag_mode: TagFetchMode,
    explicit_refspec: bool,
    explicit_destination: bool,
) -> Vec<FetchHeadRecord> {
    let mut records = ref_plans
        .iter()
        .map(|plan| FetchHeadRecord {
            oid: plan.reference.hash().to_string(),
            source_ref: plan.reference.name().to_string(),
            merge_candidate: explicit_refspec
                || (plan.reference.name() == HEAD && !plan.update_tracking),
            wrote_local_ref: plan.update_tracking
                && (!explicit_refspec || explicit_destination || plan.explicit_destination),
        })
        .collect::<Vec<_>>();
    if tag_mode == TagFetchMode::All {
        let existing_sources: HashSet<String> = records
            .iter()
            .map(|record| record.source_ref.clone())
            .collect();
        records.extend(
            tags_to_persist
                .iter()
                .filter(|tag| !existing_sources.contains(tag.name()))
                .map(|tag| FetchHeadRecord {
                    oid: tag.hash().to_string(),
                    source_ref: tag.name().to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                }),
        );
    }
    records
}

/// Render the `FETCH_HEAD` body: one `<oid>\t<marker>\t<desc>` line per
/// fetched ref (ADR-I976-01, ADR-I976-02).
///
/// Records with `merge_candidate == true` (command-line refspecs) render an
/// empty second field (`<oid>\t\t<desc>`, Git's `FETCH_HEAD_MERGE`); records
/// with `merge_candidate == false` (configured refspecs, `--all`, and `--tags`)
/// render `not-for-merge` in the second field.
fn format_fetch_head(result: &FetchOutput) -> String {
    format_fetch_head_for_remotes(&result.remotes)
}

fn format_fetch_head_for_remotes(remotes: &[FetchRepositoryResult]) -> String {
    let mut lines = Vec::new();
    for remote in remotes {
        let display_remote = remote.display_remote();
        for record in &remote.fetch_head_records {
            let marker = if record.merge_candidate {
                ""
            } else {
                "not-for-merge"
            };
            if let Some(tag_name) = record.source_ref.strip_prefix("refs/tags/") {
                lines.push(format!(
                    "{}\t{marker}\ttag '{}' of {display_remote}",
                    record.oid, tag_name
                ));
                continue;
            }
            if record.source_ref == HEAD {
                lines.push(format!("{}\t{marker}\t{display_remote}", record.oid));
                continue;
            }
            if let Some(branch) = record
                .source_ref
                .strip_prefix("refs/heads/")
                .or_else(|| record.source_ref.strip_prefix("refs/mr/"))
            {
                lines.push(format!(
                    "{}\t{marker}\tbranch '{}' of {display_remote}",
                    record.oid, branch
                ));
                continue;
            }
            lines.push(format!(
                "{}\t{marker}\t'{}' of {display_remote}",
                record.oid, record.source_ref
            ));
        }
    }
    lines.join("\n")
}

/// Write (or, with `append`, accumulate into) `.libra/FETCH_HEAD` via an atomic
/// temp-file + rename, owner-only on Unix.
fn write_fetch_head(result: &FetchOutput, append: bool) -> Result<(), FetchError> {
    let body = format_fetch_head(result);
    write_fetch_head_body(&body, append)
}

fn write_fetch_head_body(body: &str, append: bool) -> Result<(), FetchError> {
    let path = fetch_head_path()?;

    let mut content = String::new();
    if append && let Ok(existing) = fs::read_to_string(&path) {
        content.push_str(&existing);
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
    }
    if !body.is_empty() {
        content.push_str(body);
        content.push('\n');
    }

    let tmp = path.with_extension("tmp");
    fs::write(&tmp, &content).map_err(|source| FetchError::LocalState {
        message: format!(
            "failed to write FETCH_HEAD temp '{}': {source}",
            tmp.display()
        ),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|source| {
            FetchError::LocalState {
                message: format!("failed to set permissions on FETCH_HEAD: {source}"),
            }
        })?;
    }
    fs::rename(&tmp, &path).map_err(|source| FetchError::LocalState {
        message: format!(
            "failed to finalize FETCH_HEAD '{}': {source}",
            path.display()
        ),
    })
}

/// Resolve the short branch name a remote's HEAD points at. Prefers the
/// server's `symref=HEAD:refs/heads/<branch>` capability (exact, advertised by
/// `git-upload-pack`); otherwise matches HEAD's advertised OID against a branch
/// tip; otherwise falls back to `main`, then `master`, then the first branch.
/// Shared by `fetch` (to cache the remote HEAD) and `remote show` /
/// `remote set-head --auto`.
fn is_transient_busy_storage_message(message: &str) -> bool {
    message.contains("database is locked")
        || message.contains("database schema is locked")
        || message.contains("database table is locked")
        || message.contains("write lock remained busy")
}

async fn retry_transient_busy_config_read<T, E, F, Fut>(label: &str, mut op: F) -> CliResult<T>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    const BUSY_BUDGET: Duration = Duration::from_secs(5);
    const BACKOFF_STEP: Duration = Duration::from_millis(50);
    const BACKOFF_CAP: Duration = Duration::from_millis(500);

    let deadline = Instant::now() + BUSY_BUDGET;
    let mut attempt: u32 = 0;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let message = error.to_string();
                let now = Instant::now();
                if !is_transient_busy_storage_message(&message) || now >= deadline {
                    return Err(
                        CliError::fatal(format!("failed to read {label}: {message}"))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                    );
                }
                attempt = attempt.saturating_add(1);
                let pause = BACKOFF_STEP
                    .saturating_mul(attempt)
                    .min(BACKOFF_CAP)
                    .min(deadline.saturating_duration_since(now));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

async fn resolve_current_branch_remote() -> CliResult<Option<String>> {
    match retry_transient_busy_config_read("HEAD state", Head::current_result).await? {
        Head::Branch(name) => {
            retry_transient_busy_config_read("branch remote configuration", || {
                ConfigKv::get_remote(&name)
            })
            .await
        }
        Head::Detached(_) => Ok(None),
    }
}

/// The remote a branch without an upstream falls back to (Git's
/// `remotes_remote_for_branch`): the only configured remote, or `origin` when
/// several remotes exist. Two or more remotes without `origin` have no default.
async fn default_fetch_remote() -> CliResult<Option<String>> {
    let remotes =
        retry_transient_busy_config_read("remote configuration", ConfigKv::all_remote_configs)
            .await?;
    Ok(match remotes.as_slice() {
        [] => None,
        [only] => Some(only.name.clone()),
        many => many
            .iter()
            .find(|remote| remote.name == "origin")
            .map(|remote| remote.name.clone()),
    })
}

pub(crate) fn resolve_remote_default_branch(
    capabilities: &[String],
    ref_heads: &[DiscRef],
    remote_head: Option<&DiscRef>,
) -> Option<String> {
    // 1. `symref=HEAD:refs/heads/<branch>` capability.
    for cap in capabilities {
        if let Some(rest) = cap.strip_prefix("symref=HEAD:")
            && let Some(branch) = rest.strip_prefix("refs/heads/")
            && !branch.is_empty()
        {
            return Some(branch.to_string());
        }
    }
    // 2. Match HEAD's advertised OID against a branch tip.
    if let Some(remote_head) = remote_head
        && let Some(branch) = ref_heads
            .iter()
            .find(|r| r.hash() == remote_head.hash())
            .and_then(|r| r.name().strip_prefix("refs/heads/"))
    {
        return Some(branch.to_string());
    }
    // 3. Heuristic fallback: main, then master, then the first branch.
    if ref_heads.is_empty() {
        return None;
    }
    ref_heads
        .iter()
        .find(|r| r.name() == "refs/heads/main")
        .or_else(|| ref_heads.iter().find(|r| r.name() == "refs/heads/master"))
        .or(ref_heads.first())
        .and_then(|r| r.name().strip_prefix("refs/heads/"))
        .map(str::to_owned)
}

/// Match a refspec destination pattern (containing at most one `*`) against a
/// fully-qualified local reference name.
fn refspec_pattern_matches(pattern: &str, reference_name: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            reference_name.len() >= prefix.len() + suffix.len()
                && reference_name.starts_with(prefix)
                && reference_name.ends_with(suffix)
        }
        None => pattern == reference_name,
    }
}

#[derive(Debug, Clone)]
enum PruneTargetStorage {
    RemoteBranch { remote: String },
    LocalCustom { stored_name: String },
    GenericRef { full_ref: String },
    Tag { full_ref: String },
}

#[derive(Debug, Clone)]
struct StalePruneCandidate {
    entry: FetchPruneEntry,
    storage: PruneTargetStorage,
}

fn format_pruned_branch_display(full_ref: &str) -> String {
    full_ref
        .strip_prefix("refs/remotes/")
        .or_else(|| full_ref.strip_prefix("refs/heads/"))
        .or_else(|| full_ref.strip_prefix("refs/tags/"))
        .unwrap_or(full_ref)
        .to_string()
}

fn is_exclusively_configured_remote_pattern(
    pattern: &str,
    configured_remotes: &HashSet<String>,
) -> bool {
    let Some(rest) = pattern.strip_prefix("refs/remotes/") else {
        return false;
    };
    configured_remotes.iter().any(|remote| {
        rest.strip_prefix(remote.as_str())
            .is_some_and(|tail| tail.starts_with('/'))
    })
}

fn collect_live_prune_destinations(
    active_specs: &[FetchRefspec],
    advertised: &[DiscRef],
) -> HashSet<String> {
    let mut live = HashSet::new();
    for spec in active_specs.iter().filter(|spec| !spec.negative) {
        let Some(spec_destination) = spec.destination.as_deref() else {
            continue;
        };
        if let Some((source_prefix, source_suffix)) = spec.source.split_once('*') {
            let Some((dst_prefix, dst_suffix)) = spec_destination.split_once('*') else {
                continue;
            };
            for reference in advertised {
                if reference.name().ends_with("^{}") || reference.name() == HEAD {
                    continue;
                }
                if let Some(middle) = reference
                    .name()
                    .strip_prefix(source_prefix)
                    .and_then(|value| value.strip_suffix(source_suffix))
                {
                    let destination = format!("{dst_prefix}{middle}{dst_suffix}");
                    if refspec_ref_is_valid(&destination) {
                        live.insert(destination);
                    }
                }
            }
        } else if resolve_refspec_source(spec, advertised).is_ok() {
            live.insert(spec_destination.to_string());
        }
    }
    live
}

/// Return whether a local destination is protected by a source-side negative
/// refspec. Reverse the positive mapping for the candidate destination, then
/// match the negative against that advertised-source-shaped name. This also
/// protects a stale destination after its source disappears from the remote.
fn negative_prune_destination_matches(specs: &[FetchRefspec], destination: &str) -> bool {
    specs
        .iter()
        .filter(|spec| !spec.negative)
        .filter_map(|spec| {
            let spec_destination = spec.destination.as_deref()?;
            if let (Some((source_prefix, source_suffix)), Some((dst_prefix, dst_suffix))) = (
                spec.source.split_once('*'),
                spec_destination.split_once('*'),
            ) {
                let middle = destination
                    .strip_prefix(dst_prefix)
                    .and_then(|value| value.strip_suffix(dst_suffix))?;
                return Some(format!("{source_prefix}{middle}{source_suffix}"));
            }
            (spec_destination == destination).then(|| spec.source.clone())
        })
        .any(|source| {
            specs
                .iter()
                .filter(|spec| spec.negative)
                .any(|negative| refspec_pattern_matches(&negative.source, &source))
        })
}

async fn prune_stale_refs_for_specs(
    remote_name: &str,
    active_specs: &[FetchRefspec],
    advertised: &[DiscRef],
    dry_run: bool,
) -> Result<Vec<FetchPruneEntry>, FetchError> {
    let wildcard_dests: Vec<&str> = active_specs
        .iter()
        .filter_map(|spec| {
            let dest = spec.destination.as_deref()?;
            (spec.source.contains('*') && dest.contains('*')).then_some(dest)
        })
        .collect();
    if wildcard_dests.is_empty() {
        return Ok(Vec::new());
    }

    let live_destinations = collect_live_prune_destinations(active_specs, advertised);

    let mut configured_remotes: HashSet<String> = ConfigKv::all_remote_configs()
        .await
        .map_err(|error| FetchError::UpdateRefs {
            message: format!("failed to read remote configuration for prune: {error}"),
        })?
        .into_iter()
        .map(|remote| remote.name)
        .collect();
    configured_remotes.insert(remote_name.to_string());

    let mut remote_scopes: Vec<String> = configured_remotes
        .iter()
        .filter(|remote| {
            let prefix = format!("refs/remotes/{remote}/");
            wildcard_dests
                .iter()
                .any(|dest| dest.starts_with(&prefix) || dest.starts_with("refs/remotes/*"))
        })
        .cloned()
        .collect();
    remote_scopes.sort();

    let prunes_tags = wildcard_dests
        .iter()
        .any(|dest| dest.starts_with("refs/tags/"));
    let needs_custom_scope = wildcard_dests.iter().any(|dest| {
        !is_exclusively_configured_remote_pattern(dest, &configured_remotes)
            && !dest.starts_with("refs/tags/")
    });
    let prunes_local_heads = wildcard_dests
        .iter()
        .any(|dest| dest.starts_with("refs/heads/"));

    let mut candidates: Vec<StalePruneCandidate> = Vec::new();
    let mut seen_refs: HashSet<String> = HashSet::new();

    for remote in remote_scopes {
        let local = Branch::list_branches_result(Some(&remote))
            .await
            .map_err(|error| FetchError::UpdateRefs {
                message: format!(
                    "failed to list remote-tracking refs for prune of '{remote}': {error}"
                ),
            })?;
        for branch in local {
            let full_ref = if branch.name.starts_with("refs/") {
                branch.name.clone()
            } else {
                format!("refs/remotes/{remote}/{}", branch.name)
            };
            if full_ref == HEAD || full_ref.ends_with("/HEAD") {
                continue;
            }
            if wildcard_dests
                .iter()
                .any(|dest| refspec_pattern_matches(dest, &full_ref))
                && !live_destinations.contains(&full_ref)
                && seen_refs.insert(full_ref.clone())
            {
                let display = format_pruned_branch_display(&full_ref);
                candidates.push(StalePruneCandidate {
                    entry: FetchPruneEntry {
                        remote_ref: full_ref,
                        branch: display,
                        old_oid: Some(branch.commit.to_string()),
                    },
                    storage: PruneTargetStorage::RemoteBranch {
                        remote: remote.clone(),
                    },
                });
            }
        }
    }

    if needs_custom_scope {
        let generic_refs =
            Branch::list_generic_refs_result()
                .await
                .map_err(|error| FetchError::UpdateRefs {
                    message: format!("failed to list custom-namespace refs for prune: {error}"),
                })?;
        for (full_ref, commit) in generic_refs {
            if full_ref == HEAD || full_ref.ends_with("/HEAD") {
                continue;
            }
            if wildcard_dests
                .iter()
                .any(|dest| refspec_pattern_matches(dest, &full_ref))
                && !live_destinations.contains(&full_ref)
                && seen_refs.insert(full_ref.clone())
            {
                let display = format_pruned_branch_display(&full_ref);
                candidates.push(StalePruneCandidate {
                    entry: FetchPruneEntry {
                        remote_ref: full_ref.clone(),
                        branch: display,
                        old_oid: Some(commit.to_string()),
                    },
                    storage: PruneTargetStorage::GenericRef { full_ref },
                });
            }
        }
        let checked_out_branch = if prunes_local_heads && !repository_is_bare().await {
            match Head::current_result().await {
                Ok(Head::Branch(name)) => Some(name),
                _ => None,
            }
        } else {
            None
        };
        let local =
            Branch::list_branches_result(None)
                .await
                .map_err(|error| FetchError::UpdateRefs {
                    message: format!("failed to list local branches for prune: {error}"),
                })?;
        for branch in local {
            if branch.name.starts_with("refs/") {
                let full_ref = branch.name.clone();
                if full_ref == HEAD || full_ref.ends_with("/HEAD") {
                    continue;
                }
                if wildcard_dests
                    .iter()
                    .any(|dest| refspec_pattern_matches(dest, &full_ref))
                    && !live_destinations.contains(&full_ref)
                    && seen_refs.insert(full_ref.clone())
                {
                    let display = format_pruned_branch_display(&full_ref);
                    candidates.push(StalePruneCandidate {
                        entry: FetchPruneEntry {
                            remote_ref: full_ref,
                            branch: display,
                            old_oid: Some(branch.commit.to_string()),
                        },
                        storage: PruneTargetStorage::LocalCustom {
                            stored_name: branch.name,
                        },
                    });
                }
                continue;
            }
            if !prunes_local_heads {
                continue;
            }
            if crate::internal::branch::is_locked_branch(&branch.name)
                || checked_out_branch.as_deref() == Some(branch.name.as_str())
            {
                continue;
            }
            let full_ref = format!("refs/heads/{}", branch.name);
            if wildcard_dests
                .iter()
                .any(|dest| refspec_pattern_matches(dest, &full_ref))
                && !live_destinations.contains(&full_ref)
                && seen_refs.insert(full_ref.clone())
            {
                let display = format_pruned_branch_display(&full_ref);
                candidates.push(StalePruneCandidate {
                    entry: FetchPruneEntry {
                        remote_ref: full_ref,
                        branch: display,
                        old_oid: Some(branch.commit.to_string()),
                    },
                    storage: PruneTargetStorage::LocalCustom {
                        stored_name: branch.name,
                    },
                });
            }
        }
    }

    if prunes_tags {
        let raw_tags = crate::command::show_ref::list_raw_tag_refs_for_show_ref()
            .await
            .map_err(|error| FetchError::UpdateRefs {
                message: format!("failed to list tags for prune: {error}"),
            })?;
        for (full_ref, oid) in raw_tags {
            if wildcard_dests
                .iter()
                .any(|dest| refspec_pattern_matches(dest, &full_ref))
                && !live_destinations.contains(&full_ref)
                && seen_refs.insert(full_ref.clone())
            {
                let display = format_pruned_branch_display(&full_ref);
                candidates.push(StalePruneCandidate {
                    entry: FetchPruneEntry {
                        remote_ref: full_ref.clone(),
                        branch: display,
                        old_oid: Some(oid.to_string()),
                    },
                    storage: PruneTargetStorage::Tag { full_ref },
                });
            }
        }
    }

    candidates.retain(|candidate| {
        !negative_prune_destination_matches(active_specs, &candidate.entry.remote_ref)
    });
    candidates.sort_by(|a, b| a.entry.remote_ref.cmp(&b.entry.remote_ref));
    let pruned: Vec<FetchPruneEntry> = candidates
        .iter()
        .map(|candidate| candidate.entry.clone())
        .collect();

    if dry_run || candidates.is_empty() {
        return Ok(pruned);
    }

    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        FetchError::LocalState {
            message: format!("failed to detect repository backend: {error}"),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefBatchCasOutcome, RefCasBatchOp, RefKey};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let mut batch_ops = Vec::with_capacity(candidates.len());
            let mut op_refs = Vec::with_capacity(candidates.len());
            let mut generic_delete_commands = Vec::new();
            for candidate in &candidates {
                let entry = &candidate.entry;
                let (key, existing) = match &candidate.storage {
                    PruneTargetStorage::GenericRef { full_ref } => {
                        generic_delete_commands.push(
                            crate::storage::git_store::UpdateRefBatchCommand {
                                target: crate::storage::git_store::UpdateRefBatchTarget::Generic {
                                    name: full_ref.clone(),
                                },
                                op: crate::storage::git_store::UpdateRefBatchOp::Delete {
                                    expected: None,
                                },
                                no_deref: true,
                            },
                        );
                        continue;
                    }
                    PruneTargetStorage::RemoteBranch { remote } => {
                        let (short, full) = crate::internal::branch::remote_branch_name_variants(
                            &entry.remote_ref,
                            remote,
                        )
                        .map_err(|source| FetchError::UpdateRefs {
                            message: format!(
                                "failed to inspect stale remote-tracking ref '{}': {source}",
                                entry.remote_ref
                            ),
                        })?;
                        let short_key = RefKey::RemoteBranch {
                            remote: remote.clone(),
                            name: short,
                        };
                        let full_key = RefKey::RemoteBranch {
                            remote: remote.clone(),
                            name: full.clone(),
                        };
                        let short_existing = git_store.get_ref(&short_key).await.map_err(
                            |source| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect stale remote-tracking ref '{}': {source}",
                                    entry.remote_ref
                                ),
                            },
                        )?;
                        let full_existing = git_store.get_ref(&full_key).await.map_err(
                            |source| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect stale remote-tracking ref '{}': {source}",
                                    entry.remote_ref
                                ),
                            },
                        )?;
                        match (short_existing, full_existing) {
                            (Some(_), Some(_)) => {
                                return Err(FetchError::UpdateRefs {
                                    message: format!(
                                        "corrupt reference store: duplicate short and full remote branch entries for '{full}'"
                                    ),
                                });
                            }
                            (Some(val), None) => (short_key, Some(val)),
                            (None, Some(val)) => (full_key, Some(val)),
                            (None, None) => continue,
                        }
                    }
                    PruneTargetStorage::LocalCustom { stored_name } => {
                        let key = RefKey::LocalBranch {
                            name: stored_name.clone(),
                        };
                        let existing = git_store.get_ref(&key).await.map_err(|source| {
                            FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect stale ref '{}': {source}",
                                    entry.remote_ref
                                ),
                            }
                        })?;
                        if existing.is_none() {
                            continue;
                        }
                        (key, existing)
                    }
                    PruneTargetStorage::Tag { full_ref } => {
                        let key = RefKey::Tag {
                            name: full_ref.clone(),
                        };
                        let existing = git_store.get_ref(&key).await.map_err(|source| {
                            FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect stale tag '{}': {source}",
                                    entry.remote_ref
                                ),
                            }
                        })?;
                        if existing.is_none() {
                            continue;
                        }
                        (key, existing)
                    }
                };
                let context = ReflogContext {
                    old_oid: entry.old_oid.clone().unwrap_or_else(|| zero.clone()),
                    new_oid: zero.clone(),
                    action: ReflogAction::Fetch,
                };
                let reflog_write =
                    Reflog::build_reflog_write_with_store(&*cfg_store, &context, &entry.remote_ref)
                        .await
                        .map_err(|source| FetchError::UpdateRefs {
                            message: format!(
                                "failed to build prune reflog for '{}': {source}",
                                entry.remote_ref
                            ),
                        })?;
                batch_ops.push(RefCasBatchOp {
                    key,
                    expected: existing,
                    new_target: None,
                    reflogs: vec![reflog_write],
                });
                op_refs.push(entry.remote_ref.clone());
            }
            if !batch_ops.is_empty() {
                match git_store
                    .update_refs_cas_batch_atomic(&batch_ops)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!("failed to prune stale refs atomically: {source}"),
                    })? {
                    RefBatchCasOutcome::Applied => {}
                    RefBatchCasOutcome::CasConflict { index, .. } => {
                        let ref_name = op_refs
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or("stale ref");
                        return Err(FetchError::UpdateRefs {
                            message: format!("concurrent modification while pruning '{ref_name}'"),
                        });
                    }
                }
            }
            if !generic_delete_commands.is_empty() {
                let now_ts = chrono::Utc::now().timestamp();
                let batch_req = crate::storage::git_store::UpdateRefBatchRequest {
                    worktree_id: crate::utils::util::current_worktree_id(),
                    hash_kind: git_internal::hash::get_hash_kind(),
                    reflog_meta: crate::storage::git_store::UpdateRefLogMeta {
                        committer_name: None,
                        committer_email: None,
                        timestamp: now_ts,
                        action: "fetch".to_string(),
                        message: "fetch: prune".to_string(),
                    },
                    commands: generic_delete_commands,
                    notes_sync: Vec::new(),
                };
                match git_store
                    .apply_update_ref_batch_atomic(&batch_req)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!("failed to prune stale generic refs atomically: {source}"),
                    })? {
                    crate::storage::git_store::UpdateRefBatchOutcome::Applied(_) => {}
                    crate::storage::git_store::UpdateRefBatchOutcome::Rejected {
                        rejection,
                        ..
                    } => {
                        return Err(FetchError::UpdateRefs {
                            message: format!("failed to prune stale generic refs: {rejection:?}"),
                        });
                    }
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::sequencer::request_db_checked()
                .await
                .map_err(|message| FetchError::LocalState { message })?;
            let to_delete = candidates;
            // Reads the refs it is about to move/delete before writing them, so the
            // write lock is taken up front (`db::begin_write_transaction`).
            crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    for candidate in &to_delete {
                        let entry = &candidate.entry;
                        // Record a non-lossy audit entry before deleting the ref. The
                        // reflog table is keyed by ref name (no FK to the reference
                        // row), so the entry survives the ref's deletion and the prune
                        // audit chain is not lost.
                        let context = ReflogContext {
                            old_oid: entry.old_oid.clone().unwrap_or_else(|| zero.clone()),
                            new_oid: zero.clone(),
                            action: ReflogAction::Fetch,
                        };
                        Reflog::insert_single_entry(txn, &context, &entry.remote_ref)
                            .await
                            .map_err(|source| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to record prune reflog for '{}': {source}",
                                    entry.remote_ref
                                ),
                            })?;
                        match &candidate.storage {
                            PruneTargetStorage::RemoteBranch { remote } => {
                                Branch::delete_branch_result_with_conn(
                                    txn,
                                    &entry.remote_ref,
                                    Some(remote),
                                )
                                .await
                                .map_err(|source| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to prune stale remote-tracking ref '{}': {source}",
                                        entry.remote_ref
                                    ),
                                })?;
                            }
                            PruneTargetStorage::LocalCustom { stored_name } => {
                                Branch::delete_branch_result_with_conn(txn, stored_name, None)
                                    .await
                                    .map_err(|source| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to prune stale ref '{}': {source}",
                                            entry.remote_ref
                                        ),
                                    })?;
                            }
                            PruneTargetStorage::GenericRef { full_ref } => {
                                use sea_orm::{ConnectionTrait as _, Statement};
                                let stmt = Statement::from_sql_and_values(
                                    txn.get_database_backend(),
                                    "DELETE FROM generic_reference WHERE name = ?",
                                    [full_ref.clone().into()],
                                );
                                match txn.execute_raw(stmt).await {
                                    Ok(_) => {}
                                    Err(err)
                                        if err
                                            .to_string()
                                            .contains("no such table: generic_reference") => {}
                                    Err(source) => {
                                        return Err(FetchError::UpdateRefs {
                                            message: format!(
                                                "failed to prune stale generic ref '{}': {source}",
                                                entry.remote_ref
                                            ),
                                        });
                                    }
                                }
                            }
                            PruneTargetStorage::Tag { full_ref } => {
                                let short = full_ref.strip_prefix("refs/tags/").unwrap_or(full_ref);
                                tag::delete_tag_ref_with_conn(txn, short).await.map_err(
                                    |source| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to prune stale tag '{}': {source}",
                                            entry.remote_ref
                                        ),
                                    },
                                )?;
                            }
                        }
                    }
                    Ok::<_, FetchError>(())
                })
            })
            .await
            .map_err(|source| FetchError::UpdateRefs {
                message: match source {
                    TransactionError::Connection(error) => error.to_string(),
                    TransactionError::Transaction(error) => error.to_string(),
                },
            })?;
        }
    }

    Ok(pruned)
}

fn collect_live_mirror_refs(advertised: &[DiscRef]) -> HashSet<String> {
    advertised
        .iter()
        .filter(|reference| {
            reference.name().starts_with("refs/") && !reference.name().ends_with("^{}")
        })
        .map(|reference| reference.name().to_string())
        .collect()
}

async fn prune_after_fetch(
    remote_name: &str,
    advertised: &[DiscRef],
    dry_run: bool,
    cli_refspecs: &[String],
    prefetch: bool,
) -> Result<Vec<FetchPruneEntry>, FetchError> {
    if !cli_refspecs.is_empty() {
        let mut specs = Vec::new();
        for raw in cli_refspecs {
            let Some(parsed) = parse_fetch_refspec_for_mode(raw, remote_name, prefetch)? else {
                continue;
            };
            if parsed.negative {
                specs.push(parsed);
                continue;
            }
            let body = raw.strip_prefix('+').unwrap_or(raw);
            if !body.contains(':') {
                // A destination-less CLI refspec (e.g. `fetch --prune origin main`)
                // never prunes any local refs (Git parity).
                continue;
            }
            specs.push(parsed);
        }
        if !specs.iter().any(|spec| !spec.negative) {
            // Destination-less and negative-only CLI refspecs define no live
            // positive prune set; preserve every existing destination.
            return Ok(Vec::new());
        }
        if specs.iter().any(|spec| {
            spec.destination
                .as_deref()
                .is_some_and(|dest| is_mirror_wildcard_refspec(&spec.source, dest))
        }) {
            let live = collect_live_mirror_refs(advertised);
            return prune_stale_mirror_refs(&live, &specs, dry_run).await;
        }
        return prune_stale_refs_for_specs(remote_name, &specs, advertised, dry_run).await;
    }

    let specs = configured_fetch_refspecs_for_mode(remote_name, prefetch)
        .await?
        .specs;
    if !specs.iter().any(|spec| !spec.negative) {
        // An absent or negative-only configured mapping has no positive live
        // set. In particular, never interpret a negative-only fetch as pruning
        // every existing tracking ref.
        return Ok(Vec::new());
    }
    if specs.iter().any(|spec| {
        spec.destination
            .as_deref()
            .is_some_and(|dest| is_mirror_wildcard_refspec(&spec.source, dest))
    }) {
        let live = collect_live_mirror_refs(advertised);
        prune_stale_mirror_refs(&live, &specs, dry_run).await
    } else {
        prune_stale_refs_for_specs(remote_name, &specs, advertised, dry_run).await
    }
}

async fn prune_stale_mirror_refs(
    live: &HashSet<String>,
    active_specs: &[FetchRefspec],
    dry_run: bool,
) -> Result<Vec<FetchPruneEntry>, FetchError> {
    let local =
        Branch::list_branches_result(None)
            .await
            .map_err(|error| FetchError::UpdateRefs {
                message: format!("failed to list mirrored refs for prune: {error}"),
            })?;
    let generic_refs =
        Branch::list_generic_refs_result()
            .await
            .map_err(|error| FetchError::UpdateRefs {
                message: format!("failed to list mirrored generic refs for prune: {error}"),
            })?;
    let mut seen_refs = HashSet::new();
    let mut to_delete: Vec<(FetchPruneEntry, bool)> = Vec::new();
    for branch in local {
        // Skip locked short names (`main`, AI capture refs). Fully-qualified
        // `refs/...` names are still eligible so a mirror can drop extras.
        if crate::internal::branch::is_locked_branch(&branch.name)
            && !branch.name.starts_with("refs/")
        {
            continue;
        }
        let dest = if branch.name.starts_with("refs/") {
            branch.name.clone()
        } else {
            format!("refs/heads/{}", branch.name)
        };
        if !live.contains(&dest)
            && !negative_prune_destination_matches(active_specs, &dest)
            && seen_refs.insert(dest.clone())
        {
            to_delete.push((
                FetchPruneEntry {
                    remote_ref: dest,
                    branch: branch.name,
                    old_oid: Some(branch.commit.to_string()),
                },
                false,
            ));
        }
    }
    for (full_ref, commit) in generic_refs {
        if !live.contains(&full_ref)
            && !negative_prune_destination_matches(active_specs, &full_ref)
            && seen_refs.insert(full_ref.clone())
        {
            to_delete.push((
                FetchPruneEntry {
                    remote_ref: full_ref.clone(),
                    branch: full_ref,
                    old_oid: Some(commit.to_string()),
                },
                true,
            ));
        }
    }
    let pruned: Vec<FetchPruneEntry> = to_delete.iter().map(|(e, _)| e.clone()).collect();
    if dry_run {
        return Ok(pruned);
    }

    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        FetchError::LocalState {
            message: format!("failed to detect repository backend: {error}"),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefCasOutcome, RefKey};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let mut generic_delete_commands = Vec::new();
            for (entry, is_generic) in &to_delete {
                if *is_generic {
                    generic_delete_commands.push(
                        crate::storage::git_store::UpdateRefBatchCommand {
                            target: crate::storage::git_store::UpdateRefBatchTarget::Generic {
                                name: entry.remote_ref.clone(),
                            },
                            op: crate::storage::git_store::UpdateRefBatchOp::Delete {
                                expected: None,
                            },
                            no_deref: true,
                        },
                    );
                    continue;
                }
                let key = RefKey::LocalBranch {
                    name: entry.branch.clone(),
                };
                let existing =
                    git_store
                        .get_ref(&key)
                        .await
                        .map_err(|source| FetchError::UpdateRefs {
                            message: format!(
                                "failed to inspect mirrored ref '{}': {source}",
                                entry.remote_ref
                            ),
                        })?;
                if existing.is_none() {
                    continue;
                }
                let context = ReflogContext {
                    old_oid: entry.old_oid.clone().unwrap_or_else(|| zero.clone()),
                    new_oid: zero.clone(),
                    action: ReflogAction::Fetch,
                };
                let reflog_write =
                    Reflog::build_reflog_write_with_store(&*cfg_store, &context, &entry.remote_ref)
                        .await
                        .map_err(|source| FetchError::UpdateRefs {
                            message: format!(
                                "failed to build prune reflog for '{}': {source}",
                                entry.remote_ref
                            ),
                        })?;
                match git_store
                    .update_ref_cas(&key, existing.as_ref(), None, &[reflog_write])
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!(
                            "failed to prune mirrored ref '{}': {source}",
                            entry.remote_ref
                        ),
                    })? {
                    RefCasOutcome::Applied { .. } => {}
                    RefCasOutcome::CasConflict { .. } => {
                        return Err(FetchError::UpdateRefs {
                            message: format!(
                                "concurrent modification while pruning mirrored ref '{}'",
                                entry.remote_ref
                            ),
                        });
                    }
                }
            }
            if !generic_delete_commands.is_empty() {
                let now_ts = chrono::Utc::now().timestamp();
                let batch_req = crate::storage::git_store::UpdateRefBatchRequest {
                    worktree_id: crate::utils::util::current_worktree_id(),
                    hash_kind: git_internal::hash::get_hash_kind(),
                    reflog_meta: crate::storage::git_store::UpdateRefLogMeta {
                        committer_name: None,
                        committer_email: None,
                        timestamp: now_ts,
                        action: "fetch".to_string(),
                        message: "fetch: prune".to_string(),
                    },
                    commands: generic_delete_commands,
                    notes_sync: Vec::new(),
                };
                match git_store
                    .apply_update_ref_batch_atomic(&batch_req)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!(
                            "failed to prune mirrored generic refs atomically: {source}"
                        ),
                    })? {
                    crate::storage::git_store::UpdateRefBatchOutcome::Applied(_) => {}
                    crate::storage::git_store::UpdateRefBatchOutcome::Rejected {
                        rejection,
                        ..
                    } => {
                        return Err(FetchError::UpdateRefs {
                            message: format!(
                                "failed to prune mirrored generic refs: {rejection:?}"
                            ),
                        });
                    }
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::sequencer::request_db_checked()
                .await
                .map_err(|message| FetchError::LocalState { message })?;
            crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    for (entry, is_generic) in &to_delete {
                        let context = ReflogContext {
                            old_oid: entry.old_oid.clone().unwrap_or_else(|| zero.clone()),
                            new_oid: zero.clone(),
                            action: ReflogAction::Fetch,
                        };
                        Reflog::insert_single_entry(txn, &context, &entry.remote_ref)
                            .await
                            .map_err(|source| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to record prune reflog for '{}': {source}",
                                    entry.remote_ref
                                ),
                            })?;
                        if *is_generic {
                            use sea_orm::{ConnectionTrait as _, Statement};
                            let stmt = Statement::from_sql_and_values(
                                txn.get_database_backend(),
                                "DELETE FROM generic_reference WHERE name = ?",
                                [entry.remote_ref.clone().into()],
                            );
                            match txn.execute_raw(stmt).await {
                                Ok(_) => {}
                                Err(err)
                                    if err
                                        .to_string()
                                        .contains("no such table: generic_reference") => {}
                                Err(source) => {
                                    return Err(FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to prune mirrored generic ref '{}': {source}",
                                            entry.remote_ref
                                        ),
                                    });
                                }
                            }
                        } else {
                            Branch::delete_branch_result_with_conn(txn, &entry.branch, None)
                                .await
                                .map_err(|source| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to prune mirrored ref '{}': {source}",
                                        entry.remote_ref
                                    ),
                                })?;
                        }
                    }
                    Ok::<_, FetchError>(())
                })
            })
            .await
            .map_err(|source| FetchError::UpdateRefs {
                message: match source {
                    TransactionError::Connection(error) => error.to_string(),
                    TransactionError::Transaction(error) => error.to_string(),
                },
            })?;
        }
    }
    Ok(pruned)
}

struct FetchTagPersistence<'a> {
    tags: &'a [DiscRef],
    force: bool,
    fail_on_conflict: bool,
}

struct OwnedFetchTagPersistence {
    tags: Vec<DiscRef>,
    force: bool,
    fail_on_conflict: bool,
}

struct FetchRefCommitOutcome {
    refs_updated: Vec<FetchRefUpdate>,
    ref_rejections: Vec<FetchRefRejection>,
    tag_rejections: Vec<FetchRefRejection>,
}

async fn upsert_sqlite_tag_row(
    txn: &sea_orm::DatabaseTransaction,
    tag_name: &str,
    new_oid: &str,
    err_context: &str,
) -> Result<(), FetchError> {
    let existing = ref_model::Entity::find()
        .filter(ref_model::Column::Name.eq(Some(tag_name.to_string())))
        .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Tag))
        .one(txn)
        .await
        .map_err(|source| FetchError::UpdateRefs {
            message: format!("{err_context}: {source}"),
        })?;
    match existing {
        Some(row) => {
            let mut active: ref_model::ActiveModel = row.into();
            active.commit = Set(Some(new_oid.to_string()));
            active
                .update(txn)
                .await
                .map_err(|source| FetchError::UpdateRefs {
                    message: format!("{err_context}: {source}"),
                })?;
        }
        None => {
            let new_row = ref_model::ActiveModel {
                name: Set(Some(tag_name.to_string())),
                kind: Set(ref_model::ConfigKind::Tag),
                commit: Set(Some(new_oid.to_string())),
                ..Default::default()
            };
            new_row
                .insert(txn)
                .await
                .map_err(|source| FetchError::UpdateRefs {
                    message: format!("{err_context}: {source}"),
                })?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
async fn maybe_inject_redb_fetch_cas_race(
    git_store: &dyn crate::storage::GitStore,
    batch_ops: &[crate::storage::git_store::RefCasBatchOp],
    op_destinations: &[String],
) -> Result<(), FetchError> {
    use crate::storage::git_store::{RefKey, RefTarget};

    if std::env::var_os("LIBRA_TEST").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return Ok(());
    }
    let Some(target_ref) = std::env::var("LIBRA_TEST_FETCH_CAS_CONFLICT_REF")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let Some(race_value) = std::env::var("LIBRA_TEST_FETCH_CAS_CONFLICT_OID")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    if let Some(op) = batch_ops
        .iter()
        .zip(op_destinations.iter())
        .find_map(|(op, dest)| (dest == &target_ref).then_some(op))
    {
        let race_target = match op.key {
            RefKey::RemoteHead { .. } | RefKey::LocalHead { .. } => RefTarget::Symbolic(race_value),
            _ => RefTarget::Direct(race_value),
        };
        git_store
            .update_ref_cas(&op.key, op.expected.as_ref(), Some(&race_target), &[])
            .await
            .map_err(|source| FetchError::UpdateRefs {
                message: format!(
                    "failed to inject redb fetch CAS race for '{target_ref}': {source}"
                ),
            })?;
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
async fn maybe_inject_redb_fetch_cas_race(
    _git_store: &dyn crate::storage::GitStore,
    _batch_ops: &[crate::storage::git_store::RefCasBatchOp],
    _op_destinations: &[String],
) -> Result<(), FetchError> {
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn update_references(
    remote_config: &RemoteConfig,
    plans: &[FetchRefPlan],
    ref_heads: &[DiscRef],
    remote_head: Option<DiscRef>,
    branch: Option<String>,
    capabilities: Vec<String>,
    force_override: bool,
    update_head_ok: bool,
    prefetch: bool,
    atomic_tags: Option<FetchTagPersistence<'_>>,
) -> Result<FetchRefCommitOutcome, FetchError> {
    let bare_repo = repository_is_bare().await;
    let configured_remotes: HashSet<String> = ConfigKv::all_remote_configs()
        .await
        .map(|remotes| remotes.into_iter().map(|remote| remote.name).collect())
        .unwrap_or_default();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        FetchError::LocalState {
            message: format!("failed to detect repository backend: {error}"),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefBatchCasOutcome, RefCasBatchOp, RefKey, RefTarget};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;
            let mut updates = Vec::new();
            let mut ref_rejections = Vec::new();
            let mut tag_rejections = Vec::new();
            let mut deferred_tag_warnings: Vec<String> = Vec::new();
            let mut checked_out_branches = HashSet::new();
            if !bare_repo {
                for rec in git_store.list_all_local_heads().await.map_err(|error| {
                    FetchError::UpdateRefs {
                        message: format!("failed to list checked-out heads: {error}"),
                    }
                })? {
                    if let RefTarget::Symbolic(branch_name) = rec.target {
                        checked_out_branches.insert(branch_name);
                    }
                }
            }

            struct PreparedRedbRefUpdate {
                key: RefKey,
                destination: String,
                existing: Option<RefTarget>,
                new_target: RefTarget,
                reflog_write: crate::storage::ReflogWrite,
                forced: bool,
                old_oid: Option<String>,
                new_oid: String,
            }

            struct PreparedRedbTagWrite {
                key: RefKey,
                remote_ref: String,
                existing: Option<RefTarget>,
                old_oid: Option<String>,
                new_oid: String,
                forced: bool,
            }

            // Phase 1A: Validate every planned ref update before mutating any ref
            // so a rejected destination (e.g., checked-out branch or non-FF) leaves
            // every other ref untouched, matching the SQLite transaction contract.
            struct PreparedRedbGenericUpdate {
                full_ref: String,
                old_oid: Option<String>,
                new_oid: String,
                forced: bool,
            }
            let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
            let mut prepared = Vec::new();
            let mut prepared_generic: Vec<PreparedRedbGenericUpdate> = Vec::new();
            let mut staged_targets: std::collections::HashMap<RefKey, Option<RefTarget>> =
                std::collections::HashMap::new();
            let mut staged_generic_oids: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for plan in plans {
                if !plan.update_tracking {
                    continue;
                }
                let (storage_name, remote_scope) = fetch_destination_storage(
                    &plan.destination,
                    &remote_config.name,
                    &configured_remotes,
                )?;
                let tag_destination = plan.destination.starts_with("refs/tags/");
                if is_generic_fetch_destination(
                    &storage_name,
                    remote_scope.as_deref(),
                    &plan.destination,
                ) {
                    let old_oid = if let Some(staged) = staged_generic_oids.get(&storage_name) {
                        Some(staged.clone())
                    } else {
                        git_store
                            .get_generic_ref(&storage_name)
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            })?
                    };
                    if old_oid.as_deref() == Some(plan.reference.hash()) {
                        continue;
                    }
                    let forced = fetch_update_is_forced(old_oid.as_deref(), plan.reference.hash());
                    if forced && !force_override && !plan.force {
                        ref_rejections.push(FetchRefRejection {
                            remote_ref: plan.destination.clone(),
                            old_oid,
                            new_oid: plan.reference.hash().to_string(),
                            reason: format!(
                                "non-fast-forward update to '{}' requires '+' in the refspec or --force",
                                plan.destination
                            ),
                        });
                        continue;
                    }
                    staged_generic_oids
                        .insert(storage_name.clone(), plan.reference.hash().to_string());
                    prepared_generic.push(PreparedRedbGenericUpdate {
                        full_ref: storage_name,
                        old_oid,
                        new_oid: plan.reference.hash().to_string(),
                        forced,
                    });
                    continue;
                }
                let (key, existing) = if tag_destination {
                    let key = RefKey::Tag {
                        name: storage_name.clone(),
                    };
                    let existing = if let Some(staged) = staged_targets.get(&key) {
                        staged.clone()
                    } else {
                        git_store
                            .get_ref(&key)
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            })?
                    };
                    (key, existing)
                } else if let Some(remote) = remote_scope.as_deref() {
                    let (short, full) =
                        crate::internal::branch::remote_branch_name_variants(&storage_name, remote)
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            })?;
                    let short_key = RefKey::RemoteBranch {
                        remote: remote.to_string(),
                        name: short,
                    };
                    let short_val = if let Some(staged) = staged_targets.get(&short_key) {
                        staged.clone()
                    } else {
                        git_store.get_ref(&short_key).await.map_err(|error| {
                            FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            }
                        })?
                    };
                    let full_key = RefKey::RemoteBranch {
                        remote: remote.to_string(),
                        name: full,
                    };
                    let full_val = if let Some(staged) = staged_targets.get(&full_key) {
                        staged.clone()
                    } else {
                        git_store.get_ref(&full_key).await.map_err(|error| {
                            FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            }
                        })?
                    };
                    match (short_val, full_val) {
                        (Some(_), Some(_)) => {
                            return Err(FetchError::UpdateRefs {
                                message: format!(
                                    "corrupt reference store: duplicate short and full remote branch rows for '{}'",
                                    plan.destination
                                ),
                            });
                        }
                        (Some(val), None) => (short_key, Some(val)),
                        (None, Some(val)) => (full_key, Some(val)),
                        (None, None) => (short_key, None),
                    }
                } else {
                    let key = RefKey::LocalBranch {
                        name: storage_name.clone(),
                    };
                    let existing = if let Some(staged) = staged_targets.get(&key) {
                        staged.clone()
                    } else {
                        git_store
                            .get_ref(&key)
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            })?
                    };
                    (key, existing)
                };
                let old_oid = existing.as_ref().map(|t| match t {
                    RefTarget::Direct(o) | RefTarget::Symbolic(o) => o.clone(),
                });
                if !tag_destination
                    && let Err(FetchError::RefUpdateRejected { message }) =
                        reject_checked_out_destination(
                            plan,
                            remote_scope.as_deref(),
                            &checked_out_branches,
                            update_head_ok,
                        )
                {
                    ref_rejections.push(FetchRefRejection {
                        remote_ref: plan.destination.clone(),
                        old_oid,
                        new_oid: plan.reference.hash().to_string(),
                        reason: message,
                    });
                    continue;
                }
                if old_oid.as_deref() == Some(plan.reference.hash()) {
                    continue;
                }
                let forced = if tag_destination {
                    old_oid.is_some()
                } else {
                    fetch_update_is_forced(old_oid.as_deref(), plan.reference.hash())
                };
                if forced && !force_override && !plan.force {
                    let message = if tag_destination {
                        format!(
                            "would clobber existing tag '{}' (requires '+' in the refspec or --force)",
                            plan.destination
                        )
                    } else {
                        format!(
                            "non-fast-forward update to '{}' requires '+' in the refspec or --force",
                            plan.destination
                        )
                    };
                    ref_rejections.push(FetchRefRejection {
                        remote_ref: plan.destination.clone(),
                        old_oid,
                        new_oid: plan.reference.hash().to_string(),
                        reason: message,
                    });
                    continue;
                }
                let context = ReflogContext {
                    old_oid: old_oid.clone().unwrap_or_else(|| zero.clone()),
                    new_oid: plan.reference.hash().to_string(),
                    action: ReflogAction::Fetch,
                };
                let reflog_write =
                    Reflog::build_reflog_write_with_store(&*cfg_store, &context, &plan.destination)
                        .await
                        .map_err(|source| FetchError::UpdateRefs {
                            message: format!(
                                "failed to build fetch reflog for '{}': {source}",
                                plan.destination
                            ),
                        })?;
                let new_target = RefTarget::Direct(plan.reference.hash().to_string());
                staged_targets.insert(key.clone(), Some(new_target.clone()));
                prepared.push(PreparedRedbRefUpdate {
                    key,
                    destination: plan.destination.clone(),
                    existing,
                    new_target,
                    reflog_write,
                    forced,
                    old_oid,
                    new_oid: plan.reference.hash().to_string(),
                });
            }

            if !ref_rejections.is_empty() {
                return Ok(FetchRefCommitOutcome {
                    refs_updated: Vec::new(),
                    ref_rejections,
                    tag_rejections: Vec::new(),
                });
            }

            // Phase 1B: Under `--atomic`, validate every fetched tag BEFORE
            // writing any tracking ref, tag, reflog, or remote HEAD.
            let mut prepared_tags = Vec::new();
            if let Some(tag_req) = atomic_tags {
                for tag in tag_req.tags {
                    if tag.name().ends_with("^{}") || !tag.name().starts_with("refs/tags/") {
                        continue;
                    }
                    let key = RefKey::Tag {
                        name: tag.name().to_string(),
                    };
                    let existing = if let Some(staged) = staged_targets.get(&key) {
                        staged.clone()
                    } else {
                        git_store
                            .get_ref(&key)
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect existing tag '{}': {error}",
                                    tag.name()
                                ),
                            })?
                    };
                    let existing_oid = existing.as_ref().map(|t| match t {
                        RefTarget::Direct(o) | RefTarget::Symbolic(o) => o.clone(),
                    });
                    match existing_oid {
                        Some(ref oid) if oid == tag.hash() => {}
                        Some(old) if tag_req.force => {
                            let new_target = RefTarget::Direct(tag.hash().to_string());
                            staged_targets.insert(key.clone(), Some(new_target));
                            prepared_tags.push(PreparedRedbTagWrite {
                                key,
                                remote_ref: tag.name().to_string(),
                                existing,
                                old_oid: Some(old),
                                new_oid: tag.hash().to_string(),
                                forced: true,
                            });
                        }
                        Some(old) if tag_req.fail_on_conflict => {
                            tag_rejections.push(FetchRefRejection {
                                remote_ref: tag.name().to_string(),
                                old_oid: Some(old),
                                new_oid: tag.hash().to_string(),
                                reason: format!("would clobber existing tag '{}'", tag.name()),
                            });
                        }
                        Some(_) => {
                            deferred_tag_warnings.push(tag.name().to_string());
                        }
                        None => {
                            let new_target = RefTarget::Direct(tag.hash().to_string());
                            staged_targets.insert(key.clone(), Some(new_target));
                            prepared_tags.push(PreparedRedbTagWrite {
                                key,
                                remote_ref: tag.name().to_string(),
                                existing: None,
                                old_oid: None,
                                new_oid: tag.hash().to_string(),
                                forced: false,
                            });
                        }
                    }
                }
            }

            if !tag_rejections.is_empty() {
                return Ok(FetchRefCommitOutcome {
                    refs_updated: Vec::new(),
                    ref_rejections: Vec::new(),
                    tag_rejections,
                });
            }

            // Phase 1C: Resolve remote HEAD update/delete so it commits in the
            // exact same Redb write transaction as tracking refs, reflogs, and tags.
            let remote_default_branch =
                resolve_remote_default_branch(&capabilities, ref_heads, remote_head.as_ref());
            let tracking_prefix = format!("refs/remotes/{}/", remote_config.name);
            let mapped_branch = remote_default_branch.as_ref().and_then(|branch_name| {
                let source_ref = format!("refs/heads/{branch_name}");
                plans.iter().find_map(|plan| {
                    (plan.update_tracking && plan.reference.name() == source_ref)
                        .then(|| plan.destination.strip_prefix(&tracking_prefix))
                        .flatten()
                })
            });
            let remote_head_ref_name = format!("refs/remotes/{}/HEAD", remote_config.name);
            let remote_head_op = if prefetch {
                None
            } else if let Some(mapped_branch) = mapped_branch {
                let key = RefKey::RemoteHead {
                    remote: remote_config.name.clone(),
                };
                let existing =
                    git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| FetchError::UpdateRefs {
                            message: format!("failed to inspect {remote_head_ref_name}: {error}"),
                        })?;
                let desired = RefTarget::Symbolic(mapped_branch.to_string());
                if existing.as_ref() != Some(&desired) {
                    Some((
                        RefCasBatchOp {
                            key,
                            expected: existing,
                            new_target: Some(desired),
                            reflogs: Vec::new(),
                        },
                        remote_head_ref_name.clone(),
                        format!("updating {remote_head_ref_name}"),
                    ))
                } else {
                    None
                }
            } else if branch.is_none() && plans.iter().any(|plan| plan.update_tracking) {
                let key = RefKey::RemoteHead {
                    remote: remote_config.name.clone(),
                };
                let existing =
                    git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| FetchError::UpdateRefs {
                            message: format!("failed to inspect {remote_head_ref_name}: {error}"),
                        })?;
                existing.map(|cur| {
                    (
                        RefCasBatchOp {
                            key,
                            expected: Some(cur),
                            new_target: None,
                            reflogs: Vec::new(),
                        },
                        remote_head_ref_name.clone(),
                        format!("removing stale {remote_head_ref_name}"),
                    )
                })
            } else {
                None
            };

            // Phase 2: Commit ALL validated ref updates, reflogs, fetched tags,
            // and remote HEAD in ONE atomic Redb write transaction so any CAS
            // conflict or write failure leaves zero refs, tags, reflogs, or
            // remote HEAD changes persisted.
            let total_ops =
                prepared.len() + prepared_tags.len() + usize::from(remote_head_op.is_some());
            let mut batch_ops = Vec::with_capacity(total_ops);
            let mut op_destinations = Vec::with_capacity(total_ops);
            let mut conflict_descriptions = Vec::with_capacity(total_ops);
            for item in &prepared {
                batch_ops.push(RefCasBatchOp {
                    key: item.key.clone(),
                    expected: item.existing.clone(),
                    new_target: Some(item.new_target.clone()),
                    reflogs: vec![item.reflog_write.clone()],
                });
                op_destinations.push(item.destination.clone());
                conflict_descriptions.push(format!(
                    "persisting fetch destination '{}'",
                    item.destination
                ));
            }
            for item in &prepared_tags {
                batch_ops.push(RefCasBatchOp {
                    key: item.key.clone(),
                    expected: item.existing.clone(),
                    new_target: Some(RefTarget::Direct(item.new_oid.clone())),
                    reflogs: Vec::new(),
                });
                op_destinations.push(item.remote_ref.clone());
                conflict_descriptions.push(if item.forced {
                    format!("force-updating tag '{}'", item.remote_ref)
                } else {
                    format!("persisting tag '{}'", item.remote_ref)
                });
            }
            if let Some((op, dest, desc)) = remote_head_op {
                batch_ops.push(op);
                op_destinations.push(dest);
                conflict_descriptions.push(desc);
            }

            maybe_inject_redb_fetch_cas_race(&*git_store, &batch_ops, &op_destinations).await?;

            if !batch_ops.is_empty() {
                match git_store
                    .update_refs_cas_batch_atomic(&batch_ops)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!("failed to persist fetch references atomically: {source}"),
                    })? {
                    RefBatchCasOutcome::Applied => {}
                    RefBatchCasOutcome::CasConflict { index, .. } => {
                        let action = conflict_descriptions
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or("persisting fetch references");
                        return Err(FetchError::UpdateRefs {
                            message: format!("concurrent modification while {action}"),
                        });
                    }
                }
            }

            if !prepared_generic.is_empty() {
                let mut generic_cmds = Vec::with_capacity(prepared_generic.len());
                let mut initial_expected: std::collections::HashMap<&str, Option<&str>> =
                    std::collections::HashMap::new();
                for item in &prepared_generic {
                    initial_expected
                        .entry(item.full_ref.as_str())
                        .or_insert(item.old_oid.as_deref());
                }
                let mut final_generic: Vec<&PreparedRedbGenericUpdate> = Vec::new();
                let mut seen_generic: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for item in prepared_generic.iter().rev() {
                    if seen_generic.insert(item.full_ref.as_str()) {
                        final_generic.push(item);
                    }
                }
                final_generic.reverse();
                for item in final_generic {
                    let expected = match initial_expected
                        .get(item.full_ref.as_str())
                        .copied()
                        .flatten()
                    {
                        Some(old) => {
                            crate::storage::git_store::UpdateRefExpected::Exact(old.to_string())
                        }
                        None => crate::storage::git_store::UpdateRefExpected::MustNotExist,
                    };
                    generic_cmds.push(crate::storage::git_store::UpdateRefBatchCommand {
                        target: crate::storage::git_store::UpdateRefBatchTarget::Generic {
                            name: item.full_ref.clone(),
                        },
                        op: crate::storage::git_store::UpdateRefBatchOp::Update {
                            new_oid: item.new_oid.clone(),
                            expected: Some(expected),
                        },
                        no_deref: true,
                    });
                }
                let now_ts = chrono::Utc::now().timestamp();
                let batch_req = crate::storage::git_store::UpdateRefBatchRequest {
                    worktree_id: crate::utils::util::current_worktree_id(),
                    hash_kind: git_internal::hash::get_hash_kind(),
                    reflog_meta: crate::storage::git_store::UpdateRefLogMeta {
                        committer_name: None,
                        committer_email: None,
                        timestamp: now_ts,
                        action: "fetch".to_string(),
                        message: "fetch".to_string(),
                    },
                    commands: generic_cmds,
                    notes_sync: Vec::new(),
                };
                match git_store
                    .apply_update_ref_batch_atomic(&batch_req)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!(
                            "failed to persist generic fetch references atomically: {source}"
                        ),
                    })? {
                    crate::storage::git_store::UpdateRefBatchOutcome::Applied(_) => {}
                    crate::storage::git_store::UpdateRefBatchOutcome::Rejected {
                        rejection,
                        ..
                    } => {
                        return Err(FetchError::UpdateRefs {
                            message: format!(
                                "concurrent modification while persisting generic fetch references: {rejection:?}"
                            ),
                        });
                    }
                }
            }

            for tag_ref in deferred_tag_warnings {
                tracing::warn!(
                    "tag '{}' already exists with a different target; keeping the local tag (use --force to overwrite)",
                    tag_ref
                );
            }
            for item in prepared {
                updates.push(FetchRefUpdate {
                    remote_ref: item.destination,
                    forced: item.forced,
                    old_oid: item.old_oid,
                    new_oid: item.new_oid,
                });
            }
            for item in prepared_generic {
                updates.push(FetchRefUpdate {
                    remote_ref: item.full_ref,
                    forced: item.forced,
                    old_oid: item.old_oid,
                    new_oid: item.new_oid,
                });
            }
            for item in prepared_tags {
                updates.push(FetchRefUpdate {
                    remote_ref: item.remote_ref,
                    forced: item.forced,
                    old_oid: item.old_oid,
                    new_oid: item.new_oid,
                });
            }
            if remote_default_branch.is_none() && branch.is_none() && remote_head.is_some() {
                tracing::debug!("remote HEAD does not point to a branch ref");
            }
            Ok(FetchRefCommitOutcome {
                refs_updated: updates,
                ref_rejections: Vec::new(),
                tag_rejections: Vec::new(),
            })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::sequencer::request_db_checked()
                .await
                .map_err(|message| FetchError::LocalState { message })?;
            let remote_config = remote_config.clone();
            let plans = plans.to_vec();
            let ref_heads = ref_heads.to_vec();
            let atomic_tags_owned = atomic_tags.map(|req| OwnedFetchTagPersistence {
                tags: req.tags.to_vec(),
                force: req.force,
                fail_on_conflict: req.fail_on_conflict,
            });
            crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    enum PreparedSqliteRefUpdate {
                        Tag {
                            storage_name: String,
                            destination: String,
                            old_oid: Option<String>,
                            new_oid: String,
                            forced: bool,
                        },
                        Branch {
                            storage_name: String,
                            remote_scope: Option<String>,
                            destination: String,
                            old_oid: Option<String>,
                            new_oid: String,
                            forced: bool,
                        },
                        Generic {
                            full_ref: String,
                            old_oid: Option<String>,
                            new_oid: String,
                            forced: bool,
                        },
                    }

                    struct PreparedSqliteTagWrite {
                        remote_ref: String,
                        old_oid: Option<String>,
                        new_oid: String,
                        forced: bool,
                    }

                    let mut updates = Vec::new();
                    let mut ref_rejections = Vec::new();
                    let mut tag_rejections = Vec::new();
                    let mut deferred_tag_warnings: Vec<String> = Vec::new();
                    let mut prepared = Vec::new();
                    let mut prepared_tags = Vec::new();
                    let mut staged_tag_oids: std::collections::HashMap<String, String> =
                        std::collections::HashMap::new();
                    let mut staged_generic_oids: std::collections::HashMap<String, String> =
                        std::collections::HashMap::new();
                    let mut staged_branch_oids: std::collections::HashMap<
                        (String, Option<String>),
                        String,
                    > = std::collections::HashMap::new();
                    let checked_out_branches = if bare_repo {
                        HashSet::new()
                    } else {
                        checked_out_local_branches_with_conn(txn).await?
                    };

                    // Phase 1A: Validate every planned ref update before mutating
                    // any row so all rejections are collected and no partial
                    // updates leak when any ref is rejected.
                    for plan in &plans {
                        if !plan.update_tracking {
                            continue;
                        }
                        let (storage_name, remote_scope) = fetch_destination_storage(
                            &plan.destination,
                            &remote_config.name,
                            &configured_remotes,
                        )?;
                        let tag_destination = plan.destination.starts_with("refs/tags/");
                        if tag_destination {
                            use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
                            let old_oid = if let Some(staged) = staged_tag_oids.get(&storage_name) {
                                Some(staged.clone())
                            } else {
                                ref_model::Entity::find()
                                    .filter(ref_model::Column::Name.eq(Some(storage_name.clone())))
                                    .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Tag))
                                    .one(txn)
                                    .await
                                    .map_err(|error| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to inspect fetch destination '{}': {error}",
                                            plan.destination
                                        ),
                                    })?
                                    .and_then(|row| row.commit)
                            };
                            if old_oid.as_deref() == Some(plan.reference.hash()) {
                                continue;
                            }
                            let forced = old_oid.is_some();
                            if forced && !force_override && !plan.force {
                                ref_rejections.push(FetchRefRejection {
                                    remote_ref: plan.destination.clone(),
                                    old_oid,
                                    new_oid: plan.reference.hash().to_string(),
                                    reason: format!(
                                        "would clobber existing tag '{}' (requires '+' in the refspec or --force)",
                                        plan.destination
                                    ),
                                });
                                continue;
                            }
                            staged_tag_oids
                                .insert(storage_name.clone(), plan.reference.hash().to_string());
                            prepared.push(PreparedSqliteRefUpdate::Tag {
                                storage_name,
                                destination: plan.destination.clone(),
                                old_oid,
                                new_oid: plan.reference.hash().to_string(),
                                forced,
                            });
                            continue;
                        }

                        if is_generic_fetch_destination(
                            &storage_name,
                            remote_scope.as_deref(),
                            &plan.destination,
                        ) {
                            let old_oid =
                                if let Some(staged) = staged_generic_oids.get(&storage_name) {
                                    Some(staged.clone())
                                } else {
                                    Branch::find_generic_ref_result_with_conn(txn, &storage_name)
                                        .await
                                        .map_err(|error| FetchError::UpdateRefs {
                                            message: format!(
                                                "failed to inspect fetch destination '{}': {error}",
                                                plan.destination
                                            ),
                                        })?
                                        .map(|oid| oid.to_string())
                                };
                            if old_oid.as_deref() == Some(plan.reference.hash()) {
                                continue;
                            }
                            let forced =
                                fetch_update_is_forced(old_oid.as_deref(), plan.reference.hash());
                            if forced && !force_override && !plan.force {
                                ref_rejections.push(FetchRefRejection {
                                    remote_ref: plan.destination.clone(),
                                    old_oid,
                                    new_oid: plan.reference.hash().to_string(),
                                    reason: format!(
                                        "non-fast-forward update to '{}' requires '+' in the refspec or --force",
                                        plan.destination
                                    ),
                                });
                                continue;
                            }
                            staged_generic_oids
                                .insert(storage_name.clone(), plan.reference.hash().to_string());
                            prepared.push(PreparedSqliteRefUpdate::Generic {
                                full_ref: storage_name,
                                old_oid,
                                new_oid: plan.reference.hash().to_string(),
                                forced,
                            });
                            continue;
                        }

                        let branch_stage_key = (storage_name.clone(), remote_scope.clone());
                        let old_oid = if let Some(staged) = staged_branch_oids.get(&branch_stage_key)
                        {
                            Some(staged.clone())
                        } else {
                            Branch::find_branch_result_with_conn(
                                txn,
                                &storage_name,
                                remote_scope.as_deref(),
                            )
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to inspect fetch destination '{}': {error}",
                                    plan.destination
                                ),
                            })?
                            .map(|branch| branch.commit.to_string())
                        };

                        if let Err(FetchError::RefUpdateRejected { message }) =
                            reject_checked_out_destination(
                                plan,
                                remote_scope.as_deref(),
                                &checked_out_branches,
                                update_head_ok,
                            )
                        {
                            ref_rejections.push(FetchRefRejection {
                                remote_ref: plan.destination.clone(),
                                old_oid,
                                new_oid: plan.reference.hash().to_string(),
                                reason: message,
                            });
                            continue;
                        }
                        if old_oid.as_deref() == Some(plan.reference.hash()) {
                            continue;
                        }

                        let forced =
                            fetch_update_is_forced(old_oid.as_deref(), plan.reference.hash());
                        if forced && !force_override && !plan.force {
                            ref_rejections.push(FetchRefRejection {
                                remote_ref: plan.destination.clone(),
                                old_oid,
                                new_oid: plan.reference.hash().to_string(),
                                reason: format!(
                                    "non-fast-forward update to '{}' requires '+' in the refspec or --force",
                                    plan.destination
                                ),
                            });
                            continue;
                        }

                        staged_branch_oids
                            .insert(branch_stage_key, plan.reference.hash().to_string());
                        prepared.push(PreparedSqliteRefUpdate::Branch {
                            storage_name,
                            remote_scope,
                            destination: plan.destination.clone(),
                            old_oid,
                            new_oid: plan.reference.hash().to_string(),
                            forced,
                        });
                    }

                    if !ref_rejections.is_empty() {
                        return Ok::<_, FetchError>(FetchRefCommitOutcome {
                            refs_updated: Vec::new(),
                            ref_rejections,
                            tag_rejections: Vec::new(),
                        });
                    }

                    // Phase 1B: Under `--atomic`, validate every fetched tag BEFORE
                    // mutating any tracking ref, reflog, tag, or remote HEAD row.
                    if let Some(tag_req) = atomic_tags_owned {
                        for tag in &tag_req.tags {
                            if tag.name().ends_with("^{}") || !tag.name().starts_with("refs/tags/") {
                                continue;
                            }
                            let existing_tag = if let Some(staged) = staged_tag_oids.get(tag.name())
                            {
                                Some(Some(staged.clone()))
                            } else {
                                ref_model::Entity::find()
                                    .filter(ref_model::Column::Name.eq(tag.name().to_string()))
                                    .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Tag))
                                    .one(txn)
                                    .await
                                    .map_err(|error| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to inspect existing tag '{}': {error}",
                                            tag.name()
                                        ),
                                    })?
                                    .map(|row| row.commit)
                            };
                            match existing_tag {
                                Some(Some(ref oid)) if oid == tag.hash() => {}
                                Some(old_oid) if tag_req.force => {
                                    staged_tag_oids.insert(tag.name().to_string(), tag.hash().to_string());
                                    prepared_tags.push(PreparedSqliteTagWrite {
                                        remote_ref: tag.name().to_string(),
                                        old_oid,
                                        new_oid: tag.hash().to_string(),
                                        forced: true,
                                    });
                                }
                                Some(old_oid) if tag_req.fail_on_conflict => {
                                    tag_rejections.push(FetchRefRejection {
                                        remote_ref: tag.name().to_string(),
                                        old_oid,
                                        new_oid: tag.hash().to_string(),
                                        reason: format!("would clobber existing tag '{}'", tag.name()),
                                    });
                                }
                                Some(_) => {
                                    deferred_tag_warnings.push(tag.name().to_string());
                                }
                                None => {
                                    staged_tag_oids.insert(tag.name().to_string(), tag.hash().to_string());
                                    prepared_tags.push(PreparedSqliteTagWrite {
                                        remote_ref: tag.name().to_string(),
                                        old_oid: None,
                                        new_oid: tag.hash().to_string(),
                                        forced: false,
                                    });
                                }
                            }
                        }
                    }

                    if !tag_rejections.is_empty() {
                        return Ok::<_, FetchError>(FetchRefCommitOutcome {
                            refs_updated: Vec::new(),
                            ref_rejections: Vec::new(),
                            tag_rejections,
                        });
                    }

                    // Phase 2A: Persist every validated ref update + reflog inside `txn`.
                    let zero =
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
                    for item in prepared {
                        match item {
                            PreparedSqliteRefUpdate::Tag {
                                storage_name,
                                destination,
                                old_oid,
                                new_oid,
                                forced,
                            } => {
                                let err_context =
                                    format!("failed to persist fetch destination '{destination}'");
                                upsert_sqlite_tag_row(txn, &storage_name, &new_oid, &err_context)
                                    .await?;
                                let context = ReflogContext {
                                    old_oid: old_oid.clone().unwrap_or_else(|| zero.clone()),
                                    new_oid: new_oid.clone(),
                                    action: ReflogAction::Fetch,
                                };
                                Reflog::insert_single_entry(txn, &context, &destination)
                                    .await
                                    .map_err(|source| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to record reflog for fetch destination '{}': {source}",
                                            destination
                                        ),
                                    })?;
                                updates.push(FetchRefUpdate {
                                    remote_ref: destination,
                                    forced,
                                    old_oid,
                                    new_oid,
                                });
                            }
                            PreparedSqliteRefUpdate::Branch {
                                storage_name,
                                remote_scope,
                                destination,
                                old_oid,
                                new_oid,
                                forced,
                            } => {
                                Branch::update_branch_with_conn(
                                    txn,
                                    &storage_name,
                                    &new_oid,
                                    remote_scope.as_deref(),
                                )
                                .await
                                .map_err(|source| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to persist fetch destination '{}': {source}",
                                        destination
                                    ),
                                })?;
                                let context = ReflogContext {
                                    old_oid: old_oid.clone().unwrap_or_else(|| zero.clone()),
                                    new_oid: new_oid.clone(),
                                    action: ReflogAction::Fetch,
                                };
                                Reflog::insert_single_entry(txn, &context, &destination)
                                    .await
                                    .map_err(|source| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to record reflog for fetch destination '{}': {source}",
                                            destination
                                        ),
                                    })?;
                                updates.push(FetchRefUpdate {
                                    remote_ref: destination,
                                    forced,
                                    old_oid,
                                    new_oid,
                                });
                            }
                            PreparedSqliteRefUpdate::Generic {
                                full_ref,
                                old_oid,
                                new_oid,
                                forced,
                            } => {
                                use sea_orm::{ConnectionTrait as _, Statement};
                                let backend = txn.get_database_backend();
                                txn.execute_raw(Statement::from_string(
                                    backend,
                                    "CREATE TABLE IF NOT EXISTS generic_reference \
                                     (name TEXT PRIMARY KEY, target_oid TEXT NOT NULL)",
                                ))
                                .await
                                .map_err(|source| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to ensure generic_reference table for '{}': {source}",
                                        full_ref
                                    ),
                                })?;
                                txn.execute_raw(Statement::from_sql_and_values(
                                    backend,
                                    "INSERT INTO generic_reference (name, target_oid) VALUES (?, ?) \
                                     ON CONFLICT(name) DO UPDATE SET target_oid = excluded.target_oid",
                                    [full_ref.clone().into(), new_oid.clone().into()],
                                ))
                                .await
                                .map_err(|source| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to persist generic fetch destination '{}': {source}",
                                        full_ref
                                    ),
                                })?;
                                let context = ReflogContext {
                                    old_oid: old_oid.clone().unwrap_or_else(|| zero.clone()),
                                    new_oid: new_oid.clone(),
                                    action: ReflogAction::Fetch,
                                };
                                Reflog::insert_single_entry(txn, &context, &full_ref)
                                    .await
                                    .map_err(|source| FetchError::UpdateRefs {
                                        message: format!(
                                            "failed to record reflog for fetch destination '{}': {source}",
                                            full_ref
                                        ),
                                    })?;
                                updates.push(FetchRefUpdate {
                                    remote_ref: full_ref,
                                    forced,
                                    old_oid,
                                    new_oid,
                                });
                            }
                        }
                    }

                    // Phase 2B: Under `--atomic`, persist every validated fetched tag
                    // inside the exact same SQLite write transaction (no tag reflog).
                    for item in prepared_tags {
                        let err_context = if item.forced {
                            format!("failed to force-update tag '{}'", item.remote_ref)
                        } else {
                            format!("failed to persist tag '{}'", item.remote_ref)
                        };
                        upsert_sqlite_tag_row(txn, &item.remote_ref, &item.new_oid, &err_context)
                            .await?;
                        updates.push(FetchRefUpdate {
                            remote_ref: item.remote_ref,
                            old_oid: item.old_oid,
                            new_oid: item.new_oid,
                            forced: item.forced,
                        });
                    }

                    // Phase 2C: Update the cached remote HEAD to the branch it points at,
                    // resolved via the shared helper (symref capability, else OID match,
                    // else main/master/first), inside the same transaction. The symbolic
                    // target must be the mapped local tracking destination, not blindly
                    // the remote source branch: an explicit/configured refspec may rename
                    // it or omit it entirely.
                    let remote_default_branch = resolve_remote_default_branch(
                        &capabilities,
                        &ref_heads,
                        remote_head.as_ref(),
                    );
                    let tracking_prefix = format!("refs/remotes/{}/", remote_config.name);
                    let mapped_branch = remote_default_branch.as_ref().and_then(|branch_name| {
                        let source_ref = format!("refs/heads/{branch_name}");
                        plans.iter().find_map(|plan| {
                            (plan.update_tracking && plan.reference.name() == source_ref)
                                .then(|| plan.destination.strip_prefix(&tracking_prefix))
                                .flatten()
                        })
                    });
                    // Prefetch destinations cannot map the ordinary remote HEAD;
                    // leave any existing symbolic ref untouched.
                    if !prefetch && let Some(mapped_branch) = mapped_branch {
                        Head::update_result_with_conn(
                            txn,
                            Head::Branch(mapped_branch.to_string()),
                            Some(&remote_config.name),
                        )
                        .await
                        .map_err(|error| FetchError::UpdateRefs {
                            message: format!(
                                "failed to update refs/remotes/{}/HEAD: {error}",
                                remote_config.name
                            ),
                        })?;
                    } else if !prefetch
                        && branch.is_none()
                        && plans.iter().any(|plan| plan.update_tracking)
                    {
                        ref_model::Entity::delete_many()
                            .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Head))
                            .filter(ref_model::Column::Remote.eq(&remote_config.name))
                            .exec(txn)
                            .await
                            .map_err(|error| FetchError::UpdateRefs {
                                message: format!(
                                    "failed to remove stale refs/remotes/{}/HEAD: {error}",
                                    remote_config.name
                                ),
                            })?;
                    }
                    if remote_default_branch.is_none() && branch.is_none() && remote_head.is_some()
                    {
                        tracing::debug!("remote HEAD does not point to a branch ref");
                    }

                    for tag_ref in deferred_tag_warnings {
                        tracing::warn!(
                            "tag '{}' already exists with a different target; keeping the local tag (use --force to overwrite)",
                            tag_ref
                        );
                    }

                    Ok::<_, FetchError>(FetchRefCommitOutcome {
                        refs_updated: updates,
                        ref_rejections: Vec::new(),
                        tag_rejections: Vec::new(),
                    })
                })
            })
            .await
            .map_err(|source| match source {
                TransactionError::Connection(error) => FetchError::UpdateRefs {
                    message: error.to_string(),
                },
                TransactionError::Transaction(error) => error,
            })
        }
    }
}

/// Whether `new_oid` updating `old_oid` is a forced (non-fast-forward) change.
/// A new ref is not forced; missing/corrupt ancestry fails closed as forced on
/// the real update path.
fn fetch_update_is_forced(old_oid: Option<&str>, new_oid: &str) -> bool {
    fetch_update_force_status(old_oid, new_oid).unwrap_or(true)
}

/// Return whether an update is non-fast-forward when all commits needed for
/// the ancestry walk are locally available. `None` means the answer is not yet
/// knowable, which is expected during `--dry-run` before the remote tip has
/// been downloaded.
fn fetch_update_force_status(old_oid: Option<&str>, new_oid: &str) -> Option<bool> {
    let Some(old_str) = old_oid else {
        return Some(false);
    };
    let (Ok(old), Ok(new)) = (
        crate::internal::object_format::parse_repo_oid(old_str),
        crate::internal::object_format::parse_repo_oid(new_oid),
    ) else {
        return None;
    };
    if old == new {
        return Some(false);
    }
    commit_is_ancestor_if_known(&old, &new).map(|is_ancestor| !is_ancestor)
}

fn commit_is_ancestor_if_known(ancestor: &ObjectHash, descendant: &ObjectHash) -> Option<bool> {
    if ancestor == descendant {
        return Some(true);
    }
    let mut queue = std::collections::VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back(*descendant);
    visited.insert(*descendant);
    while let Some(id) = queue.pop_front() {
        let commit = load_object::<Commit>(&id).ok()?;
        for parent in &commit.parent_commit_ids {
            if parent == ancestor {
                return Some(true);
            }
            if visited.insert(*parent) {
                queue.push_back(*parent);
            }
        }
    }
    Some(false)
}

/// Resolve the effective prune mode for `remote_name`: an explicit CLI choice
/// (`--prune`/`-p` / `--no-prune`) wins; otherwise the Git-compatible
/// `remote.<name>.prune` then `fetch.prune` defaults, read through the strict
/// local -> global -> system cascade (case-insensitive keys, encrypted
/// local/global values decrypted, legacy rows honored, unreadable/unsupported
/// system scope skipped); otherwise `false` — Git's shipped default.
///
/// Fail-closed contract (P1-05): an invalid value is a usage error and an
/// unreadable local/global scope is an IO error, both raised BEFORE the fetch
/// touches the network, so a bad config can never yield a fetch whose prune
/// semantics silently diverge from what the user configured.
async fn resolve_prune_mode(remote_name: &str, prune_cli: Option<bool>) -> Result<bool, CliError> {
    if let Some(explicit) = prune_cli {
        return Ok(explicit);
    }
    Ok(configured_fetch_prune(remote_name).await?.unwrap_or(false))
}

/// Resolve the effective `--prune-tags` mode for a remote: the CLI flag wins;
/// otherwise fall back to `remote.<name>.pruneTags`, then `fetch.pruneTags`
/// (Git precedence). It is only ever consulted when tracking prune is also on.
async fn fetch_prune_tags_configured(remote_name: &str) -> Result<bool, FetchError> {
    for (prefix, variable) in [
        (format!("remote.{remote_name}."), "pruneTags".to_string()),
        ("fetch.".to_string(), "pruneTags".to_string()),
    ] {
        let entries = ConfigKv::get_var_all_case_insensitive(&prefix, &variable)
            .await
            .map_err(|e| FetchError::ConfigRead {
                key: format!("{prefix}{variable}"),
                message: e.to_string(),
            })?;
        if let Some(entry) = entries.into_iter().next() {
            let v = entry.value.to_ascii_lowercase();
            match v.as_str() {
                "true" | "yes" | "on" | "1" => return Ok(true),
                "false" | "no" | "off" | "0" => return Ok(false),
                other => {
                    return Err(FetchError::ConfigRead {
                        key: format!("{prefix}{variable}"),
                        message: format!("expected bool, got '{other}'"),
                    });
                }
            }
        }
    }
    Ok(false)
}

/// Prune local tags that the remote no longer advertises. Only invoked when
/// tracking prune is on AND `--prune-tags` (or `fetch.pruneTags` /
/// `remote.<name>.pruneTags`) is effective AND no explicit refspec is given
/// (matching Git). Returns the pruned tag names for reporting.
async fn prune_stale_tags(
    _remote_name: &str,
    discovery_refs: &[DiscRef],
    dry_run: bool,
) -> Result<Vec<String>, FetchError> {
    let advertised: HashSet<String> = discovery_refs
        .iter()
        .filter(|r| r.name().starts_with("refs/tags/") && !r.name().ends_with("^{}"))
        .map(|r| {
            r.name()
                .strip_prefix("refs/tags/")
                .unwrap_or(r.name())
                .to_string()
        })
        .collect();
    let local = tag::list().await.map_err(|e| FetchError::UpdateRefs {
        message: format!("failed to list tags for --prune-tags: {e}"),
    })?;
    let stale = local
        .into_iter()
        .filter(|t| !advertised.contains(&t.name))
        .map(|t| t.name)
        .collect::<Vec<_>>();
    if dry_run {
        return Ok(stale);
    }
    for name in &stale {
        tag::delete(name)
            .await
            .map_err(|e| FetchError::UpdateRefs {
                message: format!("failed to prune tag '{name}': {e}"),
            })?;
    }
    Ok(stale)
}

/// Read the first configured value among `remote.<name>.prune` and
/// `fetch.prune` (that per-remote-first order matches Git). Returns `Ok(None)`
/// when neither key is set anywhere in the cascade.
async fn configured_fetch_prune(remote_name: &str) -> Result<Option<bool>, CliError> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    for key in [
        format!("remote.{remote_name}.prune"),
        "fetch.prune".to_string(),
    ] {
        let value = read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, &key)
            .await
            .map_err(|error| {
                CliError::fatal(format!("failed to read config '{key}': {error:#}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let Some(value) = value else {
            continue;
        };
        return match parse_git_config_bool(&value) {
            Some(enabled) => Ok(Some(enabled)),
            None => Err(CliError::command_usage(format!(
                "bad config value '{value}' for '{key}' (expected a Git boolean)"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(format!(
                "fix the offending value with 'libra config {key} <true|false>'"
            ))),
        };
    }
    Ok(None)
}

/// `fetch.all`: a strict Git boolean that turns a bare `libra fetch` into
/// `--all` (Git's `builtin/fetch.c:2541`).
async fn configured_fetch_all() -> CliResult<bool> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    let value = read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "fetch.all")
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read config 'fetch.all': {error:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let Some(value) = value else {
        return Ok(false);
    };
    parse_git_config_bool(&value).ok_or_else(|| {
        CliError::command_usage(format!(
            "bad config value '{value}' for 'fetch.all' (expected a Git boolean)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// `remote.<name>.skipFetchAll`: strict Git boolean controlling whether
/// `libra fetch --all` (and `fetch.all=true`) skips `remote_name` (BR-24 / #866).
/// Explicit `libra fetch <remote>` still fetches the remote.
async fn configured_remote_skip_fetch_all(remote_name: &str) -> CliResult<bool> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    let key = format!("remote.{remote_name}.skipFetchAll");
    let value = read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, &key)
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read config '{key}': {error:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let Some(value) = value else {
        return Ok(false);
    };
    parse_git_config_bool(&value).ok_or_else(|| {
        CliError::command_usage(format!(
            "bad config value '{value}' for '{key}' (expected a Git boolean)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint(format!(
            "fix the offending value with 'libra config {key} <true|false>'"
        ))
    })
}

/// Resolve the effective [`TagFetchMode`] for `remote_name`: an explicit CLI
/// choice (`tag_cli`) wins; otherwise `remote.<name>.tagOpt` (`--tags` /
/// `--no-tags`); otherwise Git's default auto-follow.
async fn resolve_tag_mode(remote_name: &str, tag_cli: Option<TagFetchMode>) -> TagFetchMode {
    if let Some(mode) = tag_cli {
        return mode;
    }
    // Git resolves `remote.<name>.tagOpt` case-insensitively, so `tagopt`,
    // `tagOpt` and `TAGOPT` all name the same variable.
    match ConfigKv::get_var_case_insensitive(&format!("remote.{remote_name}."), "tagopt").await {
        Ok(Some(entry)) => match entry.value.trim() {
            "--tags" => TagFetchMode::All,
            "--no-tags" => TagFetchMode::NoTags,
            _ => TagFetchMode::AutoFollow,
        },
        _ => TagFetchMode::AutoFollow,
    }
}

/// Keep AutoFollow tags whose objects are present.
///
/// An unparseable hash is dropped. `Ok(false)` drops the tag. A storage read
/// failure, or a batch result that omits a parsed hash, is [`FetchError::TagObjectProbe`].
/// This runs after reference updates, like [`persist_fetched_tags`]; retrying
/// the fetch is idempotent.
fn select_autofollow_tags(
    storage: &crate::utils::client_storage::ClientStorage,
    tags: Vec<DiscRef>,
) -> Result<Vec<DiscRef>, FetchError> {
    let mut parsed = Vec::new();
    for tag in tags {
        if let Ok(oid) = crate::internal::object_format::parse_repo_oid(tag.hash()) {
            parsed.push((tag, oid));
        }
    }
    if parsed.is_empty() {
        return Ok(Vec::new());
    }
    let ids = parsed
        .iter()
        .map(|(_, oid)| *oid)
        .collect::<Vec<git_internal::hash::ObjectHash>>();
    let presence =
        storage
            .exist_checked_many(&ids)
            .map_err(|error| FetchError::TagObjectProbe {
                message: error.to_string(),
            })?;
    let mut kept = Vec::new();
    for (tag, oid) in parsed {
        match presence.get(&oid).copied() {
            Some(true) => kept.push(tag),
            Some(false) => {}
            None => {
                return Err(FetchError::TagObjectProbe {
                    message: format!("presence result did not include object {oid}"),
                });
            }
        }
    }
    Ok(kept)
}

/// Persist fetched tags into the shared `refs/tags/*` namespace (kind=Tag,
/// remote=None), matching Git. Policy: create when absent; skip when already at
/// the same target; on a conflicting local tag, clobber when `force`, else keep
/// the local tag with a warning (or record a [`FetchRefRejection`] when
/// `fail_on_conflict`). Under `atomic`, any conflict skips all tag writes.
/// Tags carry no reflog. Returns `(updates, rejected)`.
async fn persist_fetched_tags(
    tags: &[DiscRef],
    force: bool,
    fail_on_conflict: bool,
    atomic: bool,
) -> Result<(Vec<FetchRefUpdate>, Vec<FetchRefRejection>), FetchError> {
    if tags.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let tags = tags.to_vec();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        FetchError::LocalState {
            message: format!("failed to detect repository backend: {error}"),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefBatchCasOutcome, RefCasBatchOp, RefKey, RefTarget};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| FetchError::LocalState {
                    message: error.to_string(),
                })?;

            struct PreparedRedbTagWrite {
                key: RefKey,
                remote_ref: String,
                existing: Option<RefTarget>,
                old_oid: Option<String>,
                new_oid: String,
                forced: bool,
            }

            let mut prepared = Vec::new();
            let mut rejected: Vec<FetchRefRejection> = Vec::new();
            let mut deferred_warnings: Vec<String> = Vec::new();
            let mut staged_targets: std::collections::HashMap<RefKey, Option<RefTarget>> =
                std::collections::HashMap::new();
            for tag in &tags {
                if tag.name().ends_with("^{}") || !tag.name().starts_with("refs/tags/") {
                    continue;
                }
                let key = RefKey::Tag {
                    name: tag.name().to_string(),
                };
                let existing = if let Some(staged) = staged_targets.get(&key) {
                    staged.clone()
                } else {
                    git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| FetchError::UpdateRefs {
                            message: format!(
                                "failed to inspect existing tag '{}': {error}",
                                tag.name()
                            ),
                        })?
                };
                let existing_oid = existing.as_ref().map(|t| match t {
                    RefTarget::Direct(o) | RefTarget::Symbolic(o) => o.clone(),
                });
                match existing_oid {
                    Some(ref oid) if oid == tag.hash() => {}
                    Some(old) if force => {
                        let new_target = RefTarget::Direct(tag.hash().to_string());
                        staged_targets.insert(key.clone(), Some(new_target));
                        prepared.push(PreparedRedbTagWrite {
                            key,
                            remote_ref: tag.name().to_string(),
                            existing,
                            old_oid: Some(old),
                            new_oid: tag.hash().to_string(),
                            forced: true,
                        });
                    }
                    Some(old) if fail_on_conflict => {
                        rejected.push(FetchRefRejection {
                            remote_ref: tag.name().to_string(),
                            old_oid: Some(old),
                            new_oid: tag.hash().to_string(),
                            reason: format!("would clobber existing tag '{}'", tag.name()),
                        });
                    }
                    Some(_) => {
                        deferred_warnings.push(tag.name().to_string());
                    }
                    None => {
                        let new_target = RefTarget::Direct(tag.hash().to_string());
                        staged_targets.insert(key.clone(), Some(new_target));
                        prepared.push(PreparedRedbTagWrite {
                            key,
                            remote_ref: tag.name().to_string(),
                            existing: None,
                            old_oid: None,
                            new_oid: tag.hash().to_string(),
                            forced: false,
                        });
                    }
                }
            }
            if atomic && !rejected.is_empty() {
                return Ok((Vec::new(), rejected));
            }
            if !prepared.is_empty() {
                let batch_ops: Vec<RefCasBatchOp> = prepared
                    .iter()
                    .map(|item| RefCasBatchOp {
                        key: item.key.clone(),
                        expected: item.existing.clone(),
                        new_target: Some(RefTarget::Direct(item.new_oid.clone())),
                        reflogs: Vec::new(),
                    })
                    .collect();
                match git_store
                    .update_refs_cas_batch_atomic(&batch_ops)
                    .await
                    .map_err(|source| FetchError::UpdateRefs {
                        message: format!("failed to persist tags atomically: {source}"),
                    })? {
                    RefBatchCasOutcome::Applied => {}
                    RefBatchCasOutcome::CasConflict { index, .. } => {
                        let message = prepared
                            .get(index)
                            .map(|item| {
                                if item.forced {
                                    format!(
                                        "concurrent modification while force-updating tag '{}'",
                                        item.remote_ref
                                    )
                                } else {
                                    format!(
                                        "concurrent modification while persisting tag '{}'",
                                        item.remote_ref
                                    )
                                }
                            })
                            .unwrap_or_else(|| {
                                "concurrent modification while persisting tags".to_string()
                            });
                        return Err(FetchError::UpdateRefs { message });
                    }
                }
            }
            for tag_ref in deferred_warnings {
                tracing::warn!(
                    "tag '{}' already exists with a different target; keeping the local tag (use --force to overwrite)",
                    tag_ref
                );
            }
            let updates = prepared
                .into_iter()
                .map(|item| FetchRefUpdate {
                    remote_ref: item.remote_ref,
                    old_oid: item.old_oid,
                    new_oid: item.new_oid,
                    forced: item.forced,
                })
                .collect();
            Ok((updates, rejected))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::sequencer::request_db_checked()
                .await
                .map_err(|message| FetchError::LocalState { message })?;
            crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    struct PreparedSqliteTagWrite {
                        remote_ref: String,
                        old_oid: Option<String>,
                        new_oid: String,
                        forced: bool,
                    }

                    let mut prepared = Vec::new();
                    let mut rejected: Vec<FetchRefRejection> = Vec::new();
                    let mut deferred_warnings: Vec<String> = Vec::new();
                    let mut staged_tag_oids: std::collections::HashMap<String, String> =
                        std::collections::HashMap::new();
                    for tag in &tags {
                        if tag.name().ends_with("^{}") || !tag.name().starts_with("refs/tags/") {
                            continue;
                        }
                        let existing = if let Some(staged) = staged_tag_oids.get(tag.name()) {
                            Some(Some(staged.clone()))
                        } else {
                            ref_model::Entity::find()
                                .filter(ref_model::Column::Name.eq(tag.name().to_string()))
                                .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Tag))
                                .one(txn)
                                .await
                                .map_err(|error| FetchError::UpdateRefs {
                                    message: format!(
                                        "failed to inspect existing tag '{}': {error}",
                                        tag.name()
                                    ),
                                })?
                                .map(|row| row.commit)
                        };
                        match existing {
                            Some(Some(ref oid)) if oid == tag.hash() => {
                                // Already up to date — nothing to report.
                            }
                            Some(old) if force => {
                                staged_tag_oids.insert(tag.name().to_string(), tag.hash().to_string());
                                prepared.push(PreparedSqliteTagWrite {
                                    remote_ref: tag.name().to_string(),
                                    old_oid: old,
                                    new_oid: tag.hash().to_string(),
                                    forced: true,
                                });
                            }
                            Some(old) if fail_on_conflict => {
                                // Keep the local tag but remember the rejection: the
                                // fetch reports it and fails as a whole once the other
                                // tags of this batch have landed (Git parity). An
                                // auto-follow fetch (no `--tags`) never fails here.
                                rejected.push(FetchRefRejection {
                                    remote_ref: tag.name().to_string(),
                                    old_oid: old,
                                    new_oid: tag.hash().to_string(),
                                    reason: format!("would clobber existing tag '{}'", tag.name()),
                                });
                            }
                            Some(_) => {
                                deferred_warnings.push(tag.name().to_string());
                            }
                            None => {
                                staged_tag_oids.insert(tag.name().to_string(), tag.hash().to_string());
                                prepared.push(PreparedSqliteTagWrite {
                                    remote_ref: tag.name().to_string(),
                                    old_oid: None,
                                    new_oid: tag.hash().to_string(),
                                    forced: false,
                                });
                            }
                        }
                    }
                    if atomic && !rejected.is_empty() {
                        return Ok::<_, FetchError>((Vec::new(), rejected));
                    }
                    let mut updates = Vec::new();
                    for item in prepared {
                        let err_context = if item.forced {
                            format!("failed to force-update tag '{}'", item.remote_ref)
                        } else {
                            format!("failed to persist tag '{}'", item.remote_ref)
                        };
                        upsert_sqlite_tag_row(txn, &item.remote_ref, &item.new_oid, &err_context)
                            .await?;
                        updates.push(FetchRefUpdate {
                            remote_ref: item.remote_ref,
                            old_oid: item.old_oid,
                            new_oid: item.new_oid,
                            forced: item.forced,
                        });
                    }
                    for tag_ref in deferred_warnings {
                        tracing::warn!(
                            "tag '{}' already exists with a different target; keeping the local tag (use --force to overwrite)",
                            tag_ref
                        );
                    }
                    Ok::<_, FetchError>((updates, rejected))
                })
            })
            .await
            .map_err(|source| FetchError::UpdateRefs {
                message: match source {
                    TransactionError::Connection(error) => error.to_string(),
                    TransactionError::Transaction(error) => error.to_string(),
                },
            })
        }
    }
}

/// Soft cap on the number of commits we walk back from each branch tip when
/// constructing the `have` list. Each `have` line is small, but we still want
/// to keep the request bounded for repos with deep history. Tips themselves
/// always go into `have` regardless of this limit so that the server can
/// recognise every local/remote-tracking branch as a potential common ancestor.
const HAVE_HISTORY_LIMIT: usize = 256;

/// Maximum chain length when peeling a (possibly tag-of-tag) annotated tag to
/// its target while building the `have` set. Bounds runaway/cyclic tag chains.
const MAX_TAG_PEEL_DEPTH: usize = 32;

/// Restrict a computed `have` set to commits reachable from the given
/// `--negotiation-tip` commits/refs (Git parity). Resolves each tip to a
/// commit, walks its ancestors (bounded by `HAVE_HISTORY_LIMIT`), and returns
/// only the `have` entries that are in that reachable set. A missing/unusable
/// tip is an error; an empty tip set returns `have` unchanged.
async fn narrow_have_by_negotiation_tips(
    have: Vec<String>,
    tips: &[String],
    hash_kind: HashKind,
) -> Result<Vec<String>, FetchError> {
    if tips.is_empty() {
        return Ok(have);
    }
    let mut reachable: HashSet<String> = HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    for tip in tips {
        for oid in resolve_negotiation_tip(tip, hash_kind).await? {
            if reachable.insert(oid.to_string()) {
                queue.push_back(oid);
            }
        }
    }
    while let Some(oid) = queue.pop_front() {
        if queue.len() > HAVE_HISTORY_LIMIT * 4 {
            break;
        }
        let commit: Commit = load_object(&oid).map_err(|source| FetchError::LocalState {
            message: format!(
                "failed to load commit '{oid}' while narrowing --negotiation-tip: {source}"
            ),
        })?;
        for parent in &commit.parent_commit_ids {
            if reachable.insert(parent.to_string()) {
                queue.push_back(*parent);
            }
        }
    }
    Ok(have.into_iter().filter(|h| reachable.contains(h)).collect())
}

/// Resolve a `--negotiation-tip` argument to a commit object id. Accepts a raw
/// object id, a full/abbreviated ref, or a branch name. Errors when the tip
/// cannot be resolved to a local commit.
async fn resolve_negotiation_tip(
    tip: &str,
    _hash_kind: HashKind,
) -> Result<Vec<ObjectHash>, FetchError> {
    // A glob matches local branch names (short or `refs/heads/` form), like
    // Git's `ref_rev_parse_rules` wildcard expansion.
    if tip.contains('*') {
        let branches =
            Branch::list_branches_result(None)
                .await
                .map_err(|error| FetchError::LocalState {
                    message: format!(
                        "failed to list local branches for --negotiation-tip: {error}"
                    ),
                })?;
        let matches: Vec<ObjectHash> = branches
            .into_iter()
            .filter(|branch| {
                refspec_pattern_matches(tip, &branch.name)
                    || refspec_pattern_matches(tip, &format!("refs/heads/{}", branch.name))
            })
            .map(|branch| branch.commit)
            .collect();
        if matches.is_empty() {
            return Err(FetchError::LocalState {
                message: format!("--negotiation-tip '{tip}' does not resolve to a local commit"),
            });
        }
        return Ok(matches);
    }
    // Full or abbreviated OID, ref, or branch/tag short name.
    let oid = crate::utils::util::resolve_object_spec_typed(tip)
        .await
        .map_err(|error| FetchError::LocalState {
            message: format!(
                "--negotiation-tip '{tip}' does not resolve to a local commit: {error}"
            ),
        })?;
    let (peeled, kind) = crate::utils::util::peel_to_non_tag_typed(oid, tip).map_err(|error| {
        FetchError::LocalState {
            message: format!(
                "--negotiation-tip '{tip}' does not resolve to a local commit: {error}"
            ),
        }
    })?;
    if kind != git_internal::internal::object::types::ObjectType::Commit {
        return Err(FetchError::LocalState {
            message: format!("--negotiation-tip '{tip}' does not resolve to a local commit"),
        });
    }
    Ok(vec![peeled])
}

async fn current_have_safe(hash_kind: HashKind) -> Result<Vec<String>, FetchError> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct QueueItem {
        priority: usize,
        commit: ObjectHash,
    }

    let mut c_pending = std::collections::BinaryHeap::new();
    let mut inserted = HashSet::new();
    let check_and_insert =
        |commit: &Commit,
         inserted: &mut HashSet<String>,
         c_pending: &mut std::collections::BinaryHeap<QueueItem>| {
            if inserted.contains(&commit.id.to_string()) {
                return;
            }
            inserted.insert(commit.id.to_string());
            c_pending.push(QueueItem {
                priority: commit.committer.timestamp,
                commit: commit.id,
            });
        };

    let mut remotes = ConfigKv::all_remote_configs()
        .await
        .map_err(|source| FetchError::LocalState {
            message: format!("failed to read remote configuration: {source}"),
        })?
        .iter()
        .map(|remote| Some(remote.name.to_owned()))
        .collect::<Vec<_>>();
    remotes.push(None);

    let mut have = Vec::new();
    let mut have_set: HashSet<String> = HashSet::new();
    let shallow_boundaries = read_shallow_boundaries_for_kind(hash_kind)?;

    // Phase 1: every local + remote-tracking branch tip becomes a `have`,
    // unconditionally. These are the commits the server is most likely to
    // recognise as a common ancestor; dropping any of them forces the server
    // to re-send the pack regions reachable from those tips on every fetch
    // (the bug that made `libra pull` re-download the same pack repeatedly
    // on repos with more active branches than the previous traversal limit).
    for remote in &remotes {
        let branches = Branch::list_branches_result(remote.as_deref())
            .await
            .map_err(|source| FetchError::LocalState {
                message: format!("failed to list local branches: {source}"),
            })?;
        for branch in branches {
            let commit: Commit =
                load_object(&branch.commit).map_err(|source| FetchError::LocalState {
                    message: format!(
                        "failed to load local commit '{}': {}",
                        branch.commit, source
                    ),
                })?;
            check_and_insert(&commit, &mut inserted, &mut c_pending);
            let oid = branch.commit.to_string();
            if have_set.insert(oid.clone()) {
                have.push(oid);
            }
        }
    }

    // Phase 1b: local tags are `have` candidates too. Every tag ref tip (the
    // annotated tag object, or the commit/target for a lightweight tag) is
    // added, and annotated tags are peeled — best effort — so their target
    // commit seeds the parent walk. Without this, a `--tags` fetch re-downloads
    // the tag objects and their history on every run (the bug that previously
    // forced tag fetching to be backed out). This is unconditional: the client
    // genuinely has these objects, so advertising them is always correct.
    let tag_commits: Vec<String> = match crate::storage::runtime::detect_current_repo_backend() {
        Ok(crate::storage::StorageBackendKind::Redb) => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|source| FetchError::LocalState {
                    message: format!("failed to open redb git store for have-set tags: {source}"),
                })?;
            store
                .list_refs(None)
                .await
                .map_err(|source| FetchError::LocalState {
                    message: format!("failed to list local tags for have-set: {source}"),
                })?
                .into_iter()
                .filter_map(|record| match (record.key, record.target) {
                    (
                        crate::storage::git_store::RefKey::Tag { .. },
                        crate::storage::git_store::RefTarget::Direct(oid),
                    ) => Some(oid),
                    _ => None,
                })
                .collect()
        }
        Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => {
            let db = crate::internal::sequencer::request_db_checked()
                .await
                .map_err(|message| FetchError::LocalState { message })?;
            ref_model::Entity::find()
                .filter(ref_model::Column::Kind.eq(ref_model::ConfigKind::Tag))
                .all(&db)
                .await
                .map_err(|source| FetchError::LocalState {
                    message: format!("failed to list local tags for have-set: {source}"),
                })?
                .into_iter()
                .filter_map(|row| row.commit)
                .collect()
        }
    };
    for ref_oid in tag_commits {
        if have_set.insert(ref_oid.clone()) {
            have.push(ref_oid.clone());
        }
        // Peel annotated tags best-effort: a missing object simply means this
        // tag contributes only its own oid. The bounded loop guards cycles.
        let Ok(mut current) = ObjectHash::from_hex_for_kind(hash_kind, &ref_oid) else {
            continue;
        };
        for _ in 0..MAX_TAG_PEEL_DEPTH {
            match tag::load_object_trait(&current).await {
                Ok(TagObject::Tag(inner)) => {
                    let target_oid = inner.object_hash.to_string();
                    if have_set.insert(target_oid.clone()) {
                        have.push(target_oid);
                    }
                    current = inner.object_hash;
                }
                Ok(TagObject::Commit(commit)) => {
                    check_and_insert(&commit, &mut inserted, &mut c_pending);
                    break;
                }
                // Tree/Blob targets, or a missing object: nothing more to seed.
                _ => break,
            }
        }
    }

    // Phase 2: walk parents in newest-first order to provide additional
    // common-ancestor candidates for divergent histories, bounded by
    // `HAVE_HISTORY_LIMIT` so very deep repos don't produce an unbounded
    // request body.
    while have.len() < HAVE_HISTORY_LIMIT && !c_pending.is_empty() {
        let Some(item) = c_pending.pop() else {
            break;
        };
        let oid = item.commit.to_string();
        if have_set.insert(oid.clone()) {
            have.push(oid);
        }
        if shallow_boundaries.contains(&item.commit.to_string()) {
            continue;
        }

        let commit: Commit =
            load_object(&item.commit).map_err(|source| FetchError::LocalState {
                message: format!("failed to load local commit '{}': {}", item.commit, source),
            })?;
        for parent in commit.parent_commit_ids {
            let parent_commit: Commit =
                load_object(&parent).map_err(|source| FetchError::LocalState {
                    message: format!("failed to load parent commit '{}': {}", parent, source),
                })?;
            check_and_insert(&parent_commit, &mut inserted, &mut c_pending);
        }
    }

    Ok(have)
}

/// Read 4 bytes hex number
async fn read_hex_4(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    // Only EOF before the first byte is a normal frame boundary.
    reader.read_exact(&mut buf[..1]).await?;
    reader.read_exact(&mut buf[1..]).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(io::ErrorKind::InvalidData, PktLineError::TruncatedHeader)
        } else {
            error
        }
    })?;
    decode_pkt_line_header(&buf).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// async version of `read_pkt_line`
/// - return (raw length, data)
async fn read_pkt_line(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<(usize, Vec<u8>)> {
    let len = read_hex_4(reader).await?;
    let payload_len = pkt_frame_payload_len(len)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if len == 0 {
        return Ok((0, Vec::new()));
    }
    let mut data = vec![0u8; payload_len];
    reader.read_exact(&mut data).await.map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            io::Error::new(io::ErrorKind::InvalidData, PktLineError::TruncatedPayload)
        } else {
            error
        }
    })?;
    Ok((len as usize, data))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn autofollow_storage_read_error_is_not_a_missing_tag() {
        use std::sync::Arc;

        use git_internal::{
            errors::GitError, hash::ObjectHash, internal::object::types::ObjectType,
        };

        use crate::utils::{
            client_storage::ClientStorage, error::StableErrorCode, storage::Storage,
        };

        struct Probe {
            present: ObjectHash,
            failed: ObjectHash,
        }

        #[async_trait::async_trait]
        impl Storage for Probe {
            async fn get(&self, hash: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
                Err(GitError::ObjectNotFound(hash.to_string()))
            }

            async fn put(
                &self,
                _hash: &ObjectHash,
                _data: &[u8],
                _obj_type: ObjectType,
            ) -> Result<String, GitError> {
                unreachable!("autofollow probe test does not store")
            }

            async fn exist(&self, _hash: &ObjectHash) -> bool {
                false
            }

            async fn search(&self, _prefix: &str) -> Vec<ObjectHash> {
                Vec::new()
            }

            async fn exist_checked(&self, hash: &ObjectHash) -> Result<bool, GitError> {
                if *hash == self.failed {
                    Err(GitError::IOError(std::io::Error::other(
                        "simulated probe outage",
                    )))
                } else {
                    Ok(*hash == self.present)
                }
            }
        }

        struct EmptyPresence;

        #[async_trait::async_trait]
        impl Storage for EmptyPresence {
            async fn get(&self, hash: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
                Err(GitError::ObjectNotFound(hash.to_string()))
            }

            async fn put(
                &self,
                _hash: &ObjectHash,
                _data: &[u8],
                _obj_type: ObjectType,
            ) -> Result<String, GitError> {
                unreachable!("autofollow probe test does not store")
            }

            async fn exist(&self, _hash: &ObjectHash) -> bool {
                false
            }

            async fn search(&self, _prefix: &str) -> Vec<ObjectHash> {
                Vec::new()
            }

            async fn exist_checked_batch(
                &self,
                _hashes: &[ObjectHash],
            ) -> Result<std::collections::HashMap<ObjectHash, bool>, GitError> {
                Ok(std::collections::HashMap::new())
            }
        }

        fn tag(hash: &str, name: &str) -> super::DiscRef {
            libra_protocol::root_internal::new_discovered_reference(
                hash.to_string(),
                name.to_string(),
            )
        }

        let present = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]);
        let absent = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]);
        let failed = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]);
        let storage = ClientStorage::from_test_storage(
            Arc::new(Probe { present, failed }),
            std::path::PathBuf::new(),
        );

        let unparsed =
            super::select_autofollow_tags(&storage, vec![tag("not-a-hash", "refs/tags/bad")])
                .expect("an unparseable tag hash is dropped");
        assert!(unparsed.is_empty());

        let selected = super::select_autofollow_tags(
            &storage,
            vec![
                tag(&present.to_string(), "refs/tags/kept"),
                tag(&absent.to_string(), "refs/tags/gone"),
            ],
        )
        .expect("absence still drops the tag");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name(), "refs/tags/kept");

        let error =
            super::select_autofollow_tags(&storage, vec![tag(&failed.to_string(), "refs/tags/v1")])
                .expect_err("a storage read failure must not drop the tag");
        let rendered = error.to_string();
        assert!(rendered.contains("simulated probe outage"), "{rendered}");
        assert!(
            rendered.contains("failed to read object storage"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("missing") && !rendered.contains("absent"),
            "{rendered}"
        );
        let cli = crate::utils::error::CliError::from(error);
        assert_eq!(cli.stable_code(), StableErrorCode::IoReadFailed);

        let empty =
            ClientStorage::from_test_storage(Arc::new(EmptyPresence), std::path::PathBuf::new());
        let omitted =
            super::select_autofollow_tags(&empty, vec![tag(&present.to_string(), "refs/tags/v1")])
                .expect_err("a missing presence key is not a dropped tag");
        let omitted_text = omitted.to_string();
        assert!(
            omitted_text.contains("did not include object"),
            "{omitted_text}"
        );
        assert_eq!(
            crate::utils::error::CliError::from(omitted).stable_code(),
            StableErrorCode::IoReadFailed
        );
    }

    fn pkt13_bad_headers() -> Vec<(&'static [u8; 4], crate::git_protocol::PktLineError)> {
        use crate::git_protocol::PktLineError;
        vec![
            (b"+004", PktLineError::InvalidHexHeader),
            (b"-004", PktLineError::InvalidHexHeader),
            (b" 004", PktLineError::InvalidHexHeader),
            (b"000\n", PktLineError::InvalidHexHeader),
            (b"0x04", PktLineError::InvalidHexHeader),
            (b"SECR", PktLineError::InvalidHexHeader),
            (b"\xc3\xa900", PktLineError::InvalidHexHeader),
            (b"\xff000", PktLineError::InvalidHeaderEncoding),
        ]
    }

    #[tokio::test]
    async fn pkt_line_header_fetch_hex4_marker() {
        use crate::git_protocol::PktLineError;
        for (header, expected) in pkt13_bad_headers() {
            let mut input = header.as_slice();
            let error = super::read_hex_4(&mut input).await.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<PktLineError>()),
                Some(&expected)
            );
            assert_eq!(error.to_string(), expected.to_string());
            assert!(input.is_empty());
        }
        for (header, value) in [(b"0000", 0), (b"0004", 4), (b"00aF", 175), (b"FFFF", 65535)] {
            assert_eq!(
                super::read_hex_4(&mut header.as_slice()).await.unwrap(),
                value
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_header_three_transports_bad_header_net_002() {
        use crate::internal::protocol_root_tests::{git_client as git, ssh_client as ssh};
        // Real asynchronous reader loops, followed by the public PacketRead CLI
        // conversion. Actual command discovery is covered by the TCP E2E gate.
        for (header, expected) in pkt13_bad_headers() {
            for source in [
                super::read_pkt_line(&mut header.as_slice())
                    .await
                    .unwrap_err(),
                git::read_frame_fixture(header).await.unwrap_err(),
                ssh::read_frame_fixture(header).await.unwrap_err(),
            ] {
                git::assert_typed_frame_error(source, expected);
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_header_non_marker_regression() {
        use crate::utils::error::{CliError, StableErrorCode};
        let mut empty: FetchStream = stream::empty().boxed();
        let error = read_fetch_stream(&mut empty, &OutputConfig::default(), "pkt13 empty stream")
            .await
            .expect_err("empty transport must fail before a complete pack");
        assert!(
            matches!(&error, FetchError::PacketRead { source } if source.kind() == std::io::ErrorKind::UnexpectedEof)
        );
        let cli = CliError::from(error);
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(cli.stable_code().exit_code().as_i32(), 128);
        assert_eq!(
            cli.hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            ["check network connectivity and retry"]
        );
        for detail in [
            "connection refused",
            "operation timed out",
            "wrapper: pkt-line protocol error: invalid",
            " pkt-line protocol error: invalid",
        ] {
            let source = std::io::Error::other(detail);
            assert!(!super::is_pkt_line_io_error(&source));
            let cli = CliError::from(FetchError::PacketRead { source });
            assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(
                cli.hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                ["check network connectivity and retry"]
            );
        }
        // Preserve clean EOF after a completed pack rather than broadening the
        // empty-stream failure to already completed transfers.
        let pack = empty_pack_bytes();
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, &pack);
        let mut complete: FetchStream = stream::iter([Ok(response.freeze())]).boxed();
        let result = read_fetch_stream(
            &mut complete,
            &OutputConfig::default(),
            "pkt13 completed stream",
        )
        .await
        .unwrap();
        assert_eq!(result.read_spooled_pack_bytes(), pack);
    }

    #[test]
    fn pkt_line_header_marker_at_string_start_regression() {
        use crate::{
            git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
            utils::error::{CliError, StableErrorCode},
        };
        for (prefix, accepted) in [
            ("", true),
            ("wrapper: ", false),
            (" ", false),
            ("\n", false),
        ] {
            let detail = format!("{prefix}{PKT_LINE_PROTOCOL_ERROR_PREFIX}operation timed out");
            let io = std::io::Error::other(detail.clone());
            assert_eq!(super::is_pkt_line_io_error(&io), accepted);
            assert_eq!(crate::git_protocol::is_pkt_line_io_error(&io), accepted);
            let cli = CliError::from(FetchError::Discovery {
                remote: "origin".to_string(),
                source: git_internal::errors::GitError::NetworkError(detail),
            });
            assert_eq!(
                cli.stable_code(),
                if accepted {
                    StableErrorCode::NetworkProtocol
                } else {
                    StableErrorCode::NetworkUnavailable
                }
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_header_shared_helper_single_source() {
        use crate::{
            git_protocol::{decode_pkt_line_header, read_pkt_line},
            internal::protocol_root_tests::{git_client as git, ssh_client as ssh},
        };
        for (header, expected) in pkt13_bad_headers() {
            assert_eq!(decode_pkt_line_header(header), Err(expected));
            let mut bytes = Bytes::copy_from_slice(header);
            let before = bytes.clone();
            assert_eq!(read_pkt_line(&mut bytes), Err(expected));
            assert_eq!(bytes, before, "sync rejection must not consume input");
        }
        for header in [b"0000", b"0004", b"0005", b"000A", b"00af", b"FFFF"] {
            let length = decode_pkt_line_header(header).unwrap();
            let payload = vec![b'x'; crate::git_protocol::pkt_frame_payload_len(length).unwrap()];
            let mut wire = header.to_vec();
            wire.extend_from_slice(&payload);
            let mut sync = Bytes::copy_from_slice(&wire);
            let (actual_length, actual_payload) = read_pkt_line(&mut sync).unwrap();
            assert_eq!(
                (actual_length, actual_payload.as_ref()),
                (length as usize, payload.as_slice())
            );
            assert!(sync.is_empty());
            assert_eq!(
                super::read_pkt_line(&mut wire.as_slice()).await.unwrap(),
                (length as usize, payload)
            );
            if length != 0 {
                wire.extend_from_slice(b"0000");
            }
            assert_eq!(git::read_frame_fixture(&wire).await.unwrap().as_ref(), wire);
            assert_eq!(ssh::read_frame_fixture(&wire).await.unwrap().as_ref(), wire);
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_zero_echo_sentinel() {
        use crate::utils::error::{CliError, StableErrorCode};
        // The remote bytes enter the real streaming fetch reader. No manually
        // constructed protocol error is used as proof of reader sanitization.
        for header in [b"SECR", b"+004", b"\xff000"] {
            let mut wire = header.to_vec();
            wire.extend_from_slice(b"PKT13_REMOTE_SECRET_8af32\x1b[31m\rspoof");
            let mut source: FetchStream = stream::iter([Ok(Bytes::from(wire))]).boxed();
            let error = read_fetch_stream(&mut source, &OutputConfig::default(), "pkt13 sentinel")
                .await
                .err()
                .unwrap();
            assert!(
                matches!(&error, FetchError::PacketRead { source } if source.kind() == std::io::ErrorKind::InvalidData)
            );
            let cli = CliError::from(error);
            assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(cli.stable_code().exit_code().as_i32(), 128);
            assert!(cli.hints().is_empty());
            for rendered in [
                cli.render(),
                cli.render_report(),
                cli.render_json().to_string(),
            ] {
                for forbidden in ["SECR", "+004", "PKT13_REMOTE_SECRET", "spoof", "�"] {
                    assert!(!rendered.contains(forbidden), "{rendered}");
                }
            }
        }
    }

    use std::{
        fs,
        time::{Duration, SystemTime},
    };

    use bytes::{Bytes, BytesMut};
    use futures_util::{StreamExt, stream};
    use git_internal::hash::ObjectHash;

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn resolve_fetch_timeout_env_millis_wins() {
        // A unique env var name so no concurrent real fetch reads it. The env
        // branch returns before any config read, keeping this deterministic.
        let var = "LIBRA_TEST_FETCH_TIMEOUT_ENV_WINS";
        // SAFETY: single-threaded set/read/remove within this test; the var name
        // is unique to this test so no other thread observes it.
        unsafe { std::env::set_var(var, "2500") };
        let resolved =
            super::resolve_fetch_timeout(None, "connectTimeout", var, Duration::from_secs(30))
                .await;
        unsafe { std::env::remove_var(var) };
        assert_eq!(resolved, Duration::from_millis(2500));
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    async fn resolve_fetch_timeout_ignores_unparseable_env() {
        let var = "LIBRA_TEST_FETCH_TIMEOUT_GARBAGE";
        // SAFETY: as above.
        unsafe { std::env::set_var(var, "not-a-number") };
        // Garbage env is ignored; with a config key nothing sets it falls to the
        // default (the unique key keeps this independent of the repo's config).
        let resolved = super::resolve_fetch_timeout(
            None,
            "connectTimeoutTestUnset",
            var,
            Duration::from_secs(9),
        )
        .await;
        unsafe { std::env::remove_var(var) };
        assert_eq!(resolved, Duration::from_secs(9));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn resolve_fetch_timeout_ignores_zero_env() {
        use crate::{
            internal::config::ConfigKv,
            utils::test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
        };

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let var = "LIBRA_TEST_FETCH_TIMEOUT_ZERO";
        let _env = ScopedEnvVar::set(var, "0");
        // No yield or extra workers: every config write must return its pooled
        // connection while the immediately following asynchronous read awaits it.
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(
                super::resolve_fetch_timeout(
                    None,
                    "connectTimeoutTestZeroEnv",
                    var,
                    Duration::from_secs(11)
                )
                .await,
                Duration::from_secs(11)
            );
            ConfigKv::set("fetch.connectTimeoutTestZeroEnv", "7", false)
                .await
                .unwrap();
            assert_eq!(
                super::resolve_fetch_timeout(
                    Some("origin"),
                    "connectTimeoutTestZeroEnv",
                    var,
                    Duration::from_secs(11)
                )
                .await,
                Duration::from_secs(7)
            );
            ConfigKv::set("fetch.origin.connectTimeoutTestZeroEnv", "3", false)
                .await
                .unwrap();
            assert_eq!(
                super::resolve_fetch_timeout(
                    Some("origin"),
                    "connectTimeoutTestZeroEnv",
                    var,
                    Duration::from_secs(11)
                )
                .await,
                Duration::from_secs(3)
            );
            for invalid in ["0", "invalid", "-1"] {
                ConfigKv::set("fetch.origin.connectTimeoutTestZeroEnv", invalid, false)
                    .await
                    .unwrap();
                assert_eq!(
                    super::resolve_fetch_timeout(
                        Some("origin"),
                        "connectTimeoutTestZeroEnv",
                        var,
                        Duration::from_secs(11)
                    )
                    .await,
                    Duration::from_secs(7)
                );
            }
            let _env = ScopedEnvVar::set(var, "250");
            assert_eq!(
                super::resolve_fetch_timeout(
                    Some("origin"),
                    "connectTimeoutTestZeroEnv",
                    var,
                    Duration::from_secs(11)
                )
                .await,
                Duration::from_millis(250)
            );
        })
        .await
        .expect("config precedence must resolve without blocking the runtime worker");
    }
    use tempfile::tempdir;

    use super::{
        FetchError, PackCompletionTracker, RemoteProgressBuffer, RemoteSpecErrorKind,
        SSH_KEY_TEMP_FILE_MAX_AGE, apply_no_progress, cleanup_expired_vault_ssh_temp_files_in,
        ensure_vault_ssh_tmp_dir, parse_pack_entry_data_offset, read_be_u32, read_fetch_stream,
        redact_url_credentials,
    };
    use crate::{
        internal::protocol::FetchStream,
        utils::{
            output::{OutputConfig, ProgressMode, ProgressPreference},
            test::ScopedEnvVar,
        },
    };

    #[test]
    fn pkt_line_fetch_marker_maps_to_lbr_net_002() {
        use git_internal::errors::GitError;

        use crate::{
            git_protocol::{PKT_LINE_PROTOCOL_ERROR_PREFIX, ServiceType::UploadPack},
            internal::protocol::parse_discovered_references,
            utils::error::{CliError, StableErrorCode},
        };

        for response in [
            b"".as_slice(),
            b"0",
            b"00",
            b"000",
            b"\xff000",
            b"zzzz",
            b"+004",
            b"0001",
            b"0002",
            b"0003",
            b"0008abc",
        ] {
            let source = parse_discovered_references(Bytes::copy_from_slice(response), UploadPack)
                .expect_err("malformed discovery must fail");
            assert!(
                matches!(&source, GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX))
            );
            let error = CliError::from(FetchError::Discovery {
                remote: "https://example.invalid/repo".to_string(),
                source,
            });
            assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
            assert_eq!(error.stable_code().exit_code().as_i32(), 128);
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                [
                    "check that the remote serves Git data and that a proxy has not altered the response"
                ]
            );
        }
        let source = GitError::NetworkError(format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}timeout"));
        let error = CliError::from(FetchError::Discovery {
            remote: "origin".to_string(),
            source,
        });
        assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
    }

    #[test]
    fn pkt_line_fetch_non_marker_stays_net_001() {
        use git_internal::errors::GitError;

        use crate::{
            git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
            utils::error::{CliError, StableErrorCode},
        };

        for detail in [
            "connection refused".to_string(),
            "operation timed out".to_string(),
            "Unsupported object format capability".to_string(),
            format!("wrapper: {PKT_LINE_PROTOCOL_ERROR_PREFIX}malformed"),
            format!(" {PKT_LINE_PROTOCOL_ERROR_PREFIX}malformed"),
            "PKT-LINE protocol error: malformed".to_string(),
        ] {
            let error = CliError::from(FetchError::Discovery {
                remote: "origin".to_string(),
                source: GitError::NetworkError(detail),
            });
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.stable_code().as_str(), "LBR-NET-001");
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                ["check network connectivity and retry"]
            );
        }
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::TimedOut,
        ] {
            let error = CliError::from(FetchError::Discovery {
                remote: "origin".to_string(),
                source: GitError::IOError(std::io::Error::new(kind, "transport failure")),
            });
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
        }
        let error = CliError::from(FetchError::Discovery {
            remote: "origin".to_string(),
            source: GitError::UnAuthorized("permission denied".to_string()),
        });
        assert_eq!(error.stable_code(), StableErrorCode::AuthPermissionDenied);
    }

    #[test]
    fn pkt_line_fetch_zero_echo_sentinel() {
        use crate::{
            git_protocol::ServiceType::UploadPack,
            internal::protocol::parse_discovered_references,
            utils::error::{CliError, StableErrorCode},
        };

        let sentinel = "REMOTE_FETCH_SECRET_7b1c";
        for header in [b"zzzz".as_slice(), b"\xff000", b"0001", b"ffff"] {
            let mut response = header.to_vec();
            response.extend_from_slice(sentinel.as_bytes());
            let source = parse_discovered_references(Bytes::from(response), UploadPack)
                .expect_err("invalid header or truncated payload must fail");
            assert!(!source.to_string().contains(sentinel));
            let error = CliError::from(FetchError::Discovery {
                remote: "https://example.invalid/repo".to_string(),
                source,
            });
            assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
            for rendered in [
                error.to_string(),
                error.render_for_stderr(),
                error.render_json(),
            ] {
                assert!(!rendered.contains(sentinel));
                assert!(!rendered.contains('�'));
            }
        }
    }

    /// Cross-module fallback anchor; fetch discovery itself sets an explicit code.
    #[test]
    fn pkt_line_fetch_classifier_fallback_anchored() {
        use crate::{
            git_protocol::{PktFrameError, PktLineError},
            utils::error::{CliError, StableErrorCode},
        };

        for source in [
            PktLineError::TruncatedHeader,
            PktLineError::InvalidHeaderEncoding,
            PktLineError::InvalidHexHeader,
            PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            PktLineError::InvalidFrameLength(PktFrameError::LengthAboveMaximum),
            PktLineError::TruncatedPayload,
        ] {
            let error = CliError::fatal(source.to_string());
            assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
        }
    }

    /// `--no-progress` forces progress reporting off while leaving progress on
    /// when the flag is absent (and short-circuits when it is already off).
    #[test]
    fn apply_no_progress_forces_progress_mode_off() {
        let text = OutputConfig {
            progress: ProgressMode::Text,
            ..OutputConfig::default()
        };
        let suppressed = apply_no_progress(&text, true).expect("Text + no_progress changes output");
        assert!(matches!(suppressed.progress, ProgressMode::None));
        assert!(matches!(
            suppressed.progress_preference,
            ProgressPreference::None
        ));

        // Without --no-progress the original config is kept (None returned).
        assert!(apply_no_progress(&text, false).is_none());

        // Already-off progress needs no change.
        let off = OutputConfig {
            progress: ProgressMode::None,
            ..OutputConfig::default()
        };
        assert!(apply_no_progress(&off, true).is_none());
    }

    #[test]
    fn resolve_remote_default_branch_prefers_symref_then_oid_then_heuristic() {
        use super::resolve_remote_default_branch;
        let dr = |oid: &str, name: &str| {
            libra_protocol::root_internal::new_discovered_reference(
                oid.to_string(),
                name.to_string(),
            )
        };
        let heads = vec![
            dr("aaa", "refs/heads/master"),
            dr("bbb", "refs/heads/dev"),
            dr("ccc", "refs/heads/main"),
        ];
        // 1. `symref=HEAD:` capability wins, even over a conflicting HEAD OID.
        let caps = vec![
            "side-band-64k".to_string(),
            "symref=HEAD:refs/heads/dev".to_string(),
        ];
        let head_main = dr("ccc", "HEAD");
        assert_eq!(
            resolve_remote_default_branch(&caps, &heads, Some(&head_main)).as_deref(),
            Some("dev")
        );
        // 2. No symref -> match HEAD's advertised OID against a branch tip.
        let head_master = dr("aaa", "HEAD");
        assert_eq!(
            resolve_remote_default_branch(&[], &heads, Some(&head_master)).as_deref(),
            Some("master")
        );
        // 3. No symref and HEAD OID matches nothing -> `main` heuristic.
        let head_unknown = dr("zzz", "HEAD");
        assert_eq!(
            resolve_remote_default_branch(&[], &heads, Some(&head_unknown)).as_deref(),
            Some("main")
        );
        // 4. No branches at all -> None.
        assert_eq!(resolve_remote_default_branch(&[], &[], None), None);
    }

    #[test]
    fn mirror_wildcard_refspec_expands_all_non_tag_refs() {
        let dr = |oid: &str, name: &str| {
            libra_protocol::root_internal::new_discovered_reference(
                oid.to_string(),
                name.to_string(),
            )
        };
        let spec =
            super::parse_fetch_refspec("+refs/*:refs/*", "origin").expect("mirror refspec parses");
        assert!(super::is_mirror_wildcard_refspec(
            &spec.source,
            spec.destination.as_deref().unwrap_or("")
        ));
        let advertised = vec![
            dr("aaa", "refs/heads/main"),
            dr("bbb", "refs/mr/1"),
            dr("ccc", "refs/notes/commits"),
            dr("ddd", "refs/tags/v1"),
            dr("eee", "HEAD"),
        ];
        let dests: Vec<String> = super::expand_refspec(&spec, &advertised, "origin")
            .expect("mirror refspec expands")
            .into_iter()
            .map(|plan| plan.destination)
            .collect();
        assert!(dests.iter().any(|dest| dest == "refs/heads/main"));
        assert!(dests.iter().any(|dest| dest == "refs/mr/1"));
        assert!(dests.iter().any(|dest| dest == "refs/notes/commits"));
        assert!(!dests.iter().any(|dest| dest.starts_with("refs/tags/")));
        assert!(!dests.iter().any(|dest| dest == "HEAD"));
    }

    #[test]
    fn format_fetch_porcelain_layout_is_space_separated() {
        use super::{FetchOutput, FetchRefUpdate, FetchRepositoryResult, format_fetch_porcelain};

        let output = FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: "https://example.com/x.git".to_string(),
                display_remote: None,
                objects_fetched: 2,
                bytes_received: 64,
                refs_updated: vec![
                    FetchRefUpdate {
                        remote_ref: "refs/remotes/origin/main".to_string(),
                        old_oid: Some("a".repeat(40)),
                        new_oid: "b".repeat(40),
                        forced: false,
                    },
                    FetchRefUpdate {
                        remote_ref: "refs/remotes/origin/dev".to_string(),
                        old_oid: None,
                        new_oid: "c".repeat(40),
                        forced: false,
                    },
                ],
                rejected: Vec::new(),
                pruned: Vec::new(),
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            }],
        };

        let rendered = format_fetch_porcelain(&output);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 2);
        // Updated ref: the single-char flag is a space, so the line begins with
        // two spaces (`<flag> <old> <new> <ref>`). Dropping empty fields yields
        // the three data columns.
        let cols: Vec<&str> = lines[0].split(' ').filter(|c| !c.is_empty()).collect();
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0], "a".repeat(40));
        assert_eq!(cols[1], "b".repeat(40));
        assert_eq!(cols[2], "refs/remotes/origin/main");
        assert!(lines[0].starts_with("  "), "fast-forward flag is a space");
        // New ref: `*` flag with an all-zero old oid sized to the hash kind.
        assert!(lines[1].starts_with("* "));
        assert!(lines[1].contains(&"0".repeat(40)));
        assert!(lines[1].ends_with("refs/remotes/origin/dev"));
    }

    #[test]
    fn format_fetch_porcelain_emits_rejection_lines() {
        use super::{
            FetchOutput, FetchRefRejection, FetchRefUpdate, FetchRepositoryResult,
            format_fetch_porcelain,
        };

        // SHA-1 updates + rejections (with explicit old_oid and absent old_oid).
        let output = FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: "https://example.com/x.git".to_string(),
                display_remote: None,
                objects_fetched: 1,
                bytes_received: 32,
                refs_updated: vec![FetchRefUpdate {
                    remote_ref: "refs/remotes/origin/good".to_string(),
                    old_oid: Some("1".repeat(40)),
                    new_oid: "2".repeat(40),
                    forced: false,
                }],
                rejected: vec![
                    FetchRefRejection {
                        remote_ref: "refs/remotes/origin/bad".to_string(),
                        old_oid: Some("a".repeat(40)),
                        new_oid: "b".repeat(40),
                        reason: "non-fast-forward".to_string(),
                    },
                    FetchRefRejection {
                        remote_ref: "refs/heads/unborn".to_string(),
                        old_oid: None,
                        new_oid: "c".repeat(64),
                        reason: "checked-out branch".to_string(),
                    },
                ],
                pruned: Vec::new(),
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            }],
        };

        let rendered = format_fetch_porcelain(&output);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 3, "rendered={rendered:?}");
        assert_eq!(
            lines[0],
            format!(
                "  {} {} refs/remotes/origin/good",
                "1".repeat(40),
                "2".repeat(40)
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "! {} {} refs/remotes/origin/bad",
                "a".repeat(40),
                "b".repeat(40)
            )
        );
        // SHA-256 absent old_oid uses 64 zeros matching new_oid length.
        assert_eq!(
            lines[2],
            format!("! {} {} refs/heads/unborn", "0".repeat(64), "c".repeat(64))
        );
    }

    #[test]
    fn format_display_remote_and_fetch_head_plan_lines() {
        use super::{FetchHeadRecord, format_display_remote, format_fetch_head_plan_line};

        assert_eq!(format_display_remote("."), ".");
        assert_eq!(format_display_remote("./.libra"), ".");
        assert_eq!(format_display_remote("../repo2"), "../repo2");
        assert_eq!(format_display_remote("../repo2/.libra"), "../repo2");
        assert_eq!(format_display_remote("/tmp/s/.libra/"), "/tmp/s");
        assert_eq!(
            format_display_remote("https://user:secret@example.com/x.git"),
            "https://example.com/x.git"
        );

        let head_rec = FetchHeadRecord {
            oid: "a".repeat(40),
            source_ref: "HEAD".to_string(),
            merge_candidate: true,
            wrote_local_ref: false,
        };
        assert_eq!(
            format_fetch_head_plan_line(&head_rec),
            " * branch            HEAD       -> FETCH_HEAD"
        );
        let branch_rec = FetchHeadRecord {
            oid: "b".repeat(40),
            source_ref: "refs/heads/main".to_string(),
            merge_candidate: true,
            wrote_local_ref: false,
        };
        assert_eq!(
            format_fetch_head_plan_line(&branch_rec),
            " * branch            main       -> FETCH_HEAD"
        );
        let tag_rec = FetchHeadRecord {
            oid: "c".repeat(40),
            source_ref: "refs/tags/v1.0".to_string(),
            merge_candidate: true,
            wrote_local_ref: false,
        };
        assert_eq!(
            format_fetch_head_plan_line(&tag_rec),
            " * tag               v1.0       -> FETCH_HEAD"
        );
    }

    fn sample_fetch_output_for_head(
        url: &str,
        records: Vec<super::FetchHeadRecord>,
    ) -> super::FetchOutput {
        super::FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![super::FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: url.to_string(),
                display_remote: None,
                objects_fetched: 1,
                bytes_received: 32,
                refs_updated: Vec::new(),
                rejected: Vec::new(),
                pruned: Vec::new(),
                fetch_head_records: records,
                tracked_ref_mappings: Vec::new(),
            }],
        }
    }

    #[test]
    fn fetch_head_record_carries_merge_candidate() {
        use super::FetchHeadRecord;

        let candidate = FetchHeadRecord {
            oid: "a".repeat(40),
            source_ref: "refs/heads/left".to_string(),
            merge_candidate: true,
            wrote_local_ref: false,
        };
        let non_candidate = FetchHeadRecord {
            oid: "b".repeat(40),
            source_ref: "refs/heads/main".to_string(),
            merge_candidate: false,
            wrote_local_ref: true,
        };
        assert!(candidate.merge_candidate);
        assert!(!non_candidate.merge_candidate);
    }

    #[test]
    fn format_fetch_head_writes_mergeable_line_for_explicit_refspec() {
        use super::{FetchHeadRecord, format_fetch_head};

        let oid = "a".repeat(40);
        let output = sample_fetch_output_for_head(
            ".",
            vec![FetchHeadRecord {
                oid: oid.clone(),
                source_ref: "refs/heads/left".to_string(),
                merge_candidate: true,
                wrote_local_ref: false,
            }],
        );
        let body = format_fetch_head(&output);
        assert_eq!(body, format!("{oid}\t\tbranch 'left' of ."));
        assert!(!body.contains("not-for-merge"));
    }

    #[test]
    fn mergeable_line_has_empty_second_field() {
        use super::{FetchHeadRecord, format_fetch_head};

        let oid = "b".repeat(40);
        let output = sample_fetch_output_for_head(
            "https://example.com/x.git",
            vec![FetchHeadRecord {
                oid: oid.clone(),
                source_ref: "refs/heads/feature".to_string(),
                merge_candidate: true,
                wrote_local_ref: false,
            }],
        );
        let body = format_fetch_head(&output);
        assert_eq!(
            body,
            format!("{oid}\t\tbranch 'feature' of https://example.com/x.git")
        );
    }

    #[test]
    fn format_fetch_head_marks_config_refs_not_for_merge() {
        use super::{
            FetchHeadRecord, FetchOutput, FetchRefUpdate, FetchRepositoryResult, format_fetch_head,
        };

        let output = FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: "https://example.com/x.git".to_string(),
                display_remote: None,
                objects_fetched: 1,
                bytes_received: 32,
                refs_updated: vec![FetchRefUpdate {
                    remote_ref: "refs/remotes/origin/main".to_string(),
                    old_oid: None,
                    new_oid: "d".repeat(40),
                    forced: false,
                }],
                rejected: Vec::new(),
                pruned: Vec::new(),
                fetch_head_records: vec![FetchHeadRecord {
                    oid: "d".repeat(40),
                    source_ref: "refs/heads/main".to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                }],
                tracked_ref_mappings: Vec::new(),
            }],
        };

        let body = format_fetch_head(&output);
        assert_eq!(
            body,
            format!(
                "{}\tnot-for-merge\tbranch 'main' of https://example.com/x.git",
                "d".repeat(40)
            )
        );
    }

    #[test]
    fn all_refspecs_are_not_merge_candidates() {
        use super::{FetchRefPlan, TagFetchMode, build_fetch_head_records, format_fetch_head};

        let plans = vec![
            FetchRefPlan {
                reference: libra_protocol::root_internal::new_discovered_reference(
                    "1".repeat(40),
                    "refs/heads/main".to_string(),
                ),
                destination: "refs/remotes/origin/main".to_string(),
                force: true,
                extra_wants: Vec::new(),
                update_tracking: true,
                explicit_destination: false,
            },
            FetchRefPlan {
                reference: libra_protocol::root_internal::new_discovered_reference(
                    "2".repeat(40),
                    "refs/heads/dev".to_string(),
                ),
                destination: "refs/remotes/origin/dev".to_string(),
                force: true,
                extra_wants: Vec::new(),
                update_tracking: true,
                explicit_destination: false,
            },
        ];
        let records = build_fetch_head_records(&plans, &[], TagFetchMode::AutoFollow, false, false);
        assert!(records.iter().all(|record| !record.merge_candidate));
        let body = format_fetch_head(&sample_fetch_output_for_head(".", records));
        assert_eq!(body.lines().count(), 2);
        for line in body.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 3);
            assert_eq!(fields[1], "not-for-merge");
        }
    }

    #[test]
    fn followed_tags_are_excluded_and_explicit_tags_are_not_merge_candidates() {
        use super::{FetchRefPlan, TagFetchMode, build_fetch_head_records, format_fetch_head};

        let plans = vec![FetchRefPlan {
            reference: libra_protocol::root_internal::new_discovered_reference(
                "1".repeat(40),
                "refs/heads/left".to_string(),
            ),
            destination: "refs/remotes/origin/left".to_string(),
            force: true,
            extra_wants: Vec::new(),
            update_tracking: false,
            explicit_destination: false,
        }];
        let tags = vec![libra_protocol::root_internal::new_discovered_reference(
            "3".repeat(40),
            "refs/tags/v1.0".to_string(),
        )];

        // AutoFollow excludes tags from FETCH_HEAD (matching Git / #976).
        let autofollow =
            build_fetch_head_records(&plans, &tags, TagFetchMode::AutoFollow, true, false);
        assert_eq!(autofollow.len(), 1);
        assert!(autofollow[0].merge_candidate);
        let body = format_fetch_head(&sample_fetch_output_for_head(".", autofollow));
        assert_eq!(body, format!("{}\t\tbranch 'left' of .", "1".repeat(40)));

        // Explicit `--tags` (`TagFetchMode::All`) records tags as not-for-merge.
        let explicit_tags = build_fetch_head_records(&plans, &tags, TagFetchMode::All, true, false);
        assert_eq!(explicit_tags.len(), 2);
        assert!(explicit_tags[0].merge_candidate);
        assert!(!explicit_tags[1].merge_candidate);
        let body = format_fetch_head(&sample_fetch_output_for_head(".", explicit_tags));
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines[1],
            format!("{}\tnot-for-merge\ttag 'v1.0' of .", "3".repeat(40))
        );
    }

    #[test]
    fn mixed_input_has_exactly_one_mergeable_line() {
        use super::{FetchHeadRecord, format_fetch_head};

        let output = sample_fetch_output_for_head(
            ".",
            vec![
                FetchHeadRecord {
                    oid: "1".repeat(40),
                    source_ref: "refs/heads/main".to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                },
                FetchHeadRecord {
                    oid: "2".repeat(40),
                    source_ref: "refs/heads/left".to_string(),
                    merge_candidate: true,
                    wrote_local_ref: false,
                },
                FetchHeadRecord {
                    oid: "3".repeat(40),
                    source_ref: "refs/tags/v1.0".to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                },
            ],
        );
        let body = format_fetch_head(&output);
        let mergeable_count = body
            .lines()
            .filter(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                fields.len() == 3 && fields[1].is_empty()
            })
            .count();
        assert_eq!(
            mergeable_count, 1,
            "expected exactly 1 mergeable line: {body}"
        );
    }

    #[test]
    fn format_fetch_head_preserves_record_order() {
        use super::{FetchHeadRecord, format_fetch_head};

        let output = sample_fetch_output_for_head(
            ".",
            vec![
                FetchHeadRecord {
                    oid: "1".repeat(40),
                    source_ref: "refs/heads/first".to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                },
                FetchHeadRecord {
                    oid: "2".repeat(40),
                    source_ref: "refs/heads/second".to_string(),
                    merge_candidate: true,
                    wrote_local_ref: false,
                },
                FetchHeadRecord {
                    oid: "3".repeat(40),
                    source_ref: "refs/tags/third".to_string(),
                    merge_candidate: false,
                    wrote_local_ref: true,
                },
            ],
        );
        let body = format_fetch_head(&output);
        let oids: Vec<&str> = body
            .lines()
            .map(|line| line.split('\t').next().unwrap_or_default())
            .collect();
        assert_eq!(oids, vec!["1".repeat(40), "2".repeat(40), "3".repeat(40)]);
    }

    #[test]
    fn not_for_merge_line_has_two_tabs() {
        use super::{FetchHeadRecord, format_fetch_head};

        let output = sample_fetch_output_for_head(
            ".",
            vec![FetchHeadRecord {
                oid: "c".repeat(40),
                source_ref: "refs/heads/main".to_string(),
                merge_candidate: false,
                wrote_local_ref: true,
            }],
        );
        let body = format_fetch_head(&output);
        assert_eq!(body.matches('\t').count(), 2, "body={body:?}");
        let fields: Vec<&str> = body.split('\t').collect();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[1], "not-for-merge");
    }

    #[test]
    fn mergeable_line_second_field_empty() {
        use super::{FetchHeadRecord, format_fetch_head};

        let output = sample_fetch_output_for_head(
            ".",
            vec![FetchHeadRecord {
                oid: "e".repeat(40),
                source_ref: "refs/heads/left".to_string(),
                merge_candidate: true,
                wrote_local_ref: false,
            }],
        );
        let body = format_fetch_head(&output);
        assert_eq!(body.matches('\t').count(), 2, "body={body:?}");
        let fields: Vec<&str> = body.split('\t').collect();
        assert_eq!(fields.len(), 3);
        assert!(
            fields[1].is_empty(),
            "second field must be empty: {fields:?}"
        );
    }

    /// `--prune` renders a `- <old> <zero> <ref>` porcelain line, structurally
    /// isomorphic with the update lines, and pruned refs never leak into the
    /// FETCH_HEAD body (which only records fetched refs).
    #[test]
    fn fetch_prune_porcelain_and_fetch_head_layout() {
        use super::{
            FetchOutput, FetchPruneEntry, FetchRepositoryResult, format_fetch_head,
            format_fetch_porcelain,
        };

        let output = FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: "https://example.com/x.git".to_string(),
                display_remote: None,
                objects_fetched: 0,
                bytes_received: 0,
                refs_updated: Vec::new(),
                rejected: Vec::new(),
                pruned: vec![FetchPruneEntry {
                    remote_ref: "refs/remotes/origin/gone".to_string(),
                    branch: "origin/gone".to_string(),
                    old_oid: Some("e".repeat(40)),
                }],
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            }],
        };

        let porcelain = format_fetch_porcelain(&output);
        let cols: Vec<&str> = porcelain.split(' ').filter(|c| !c.is_empty()).collect();
        assert!(porcelain.starts_with("- "), "pruned flag is `-`");
        assert_eq!(cols.len(), 4, "<flag> <old> <new> <ref>");
        assert_eq!(cols[0], "-");
        assert_eq!(cols[1], "e".repeat(40));
        assert_eq!(
            cols[2],
            "0".repeat(40),
            "deleted ref has an all-zero new-oid"
        );
        assert_eq!(cols[3], "refs/remotes/origin/gone");

        // Pruned refs are never fetched, so they must not appear in FETCH_HEAD.
        let body = format_fetch_head(&output);
        assert!(
            !body.contains("gone"),
            "pruned ref leaked into FETCH_HEAD: {body:?}"
        );
    }

    /// The porcelain prune row uses a hash-kind-correct zero id even when the
    /// pruned ref's old object id is unavailable: a SHA-256 repo emits 64 zeros,
    /// not a hardcoded 40. `#[serial]` because it mutates the process-global
    /// hash kind.
    #[test]
    #[serial_test::serial]
    fn fetch_prune_porcelain_zero_oid_is_hash_kind_aware() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};

        use super::{FetchOutput, FetchPruneEntry, FetchRepositoryResult, format_fetch_porcelain};

        let _guard = set_hash_kind_for_test(HashKind::Sha256);
        let output = FetchOutput {
            all: false,
            requested_remote: Some("origin".to_string()),
            refspec: None,
            remotes: vec![FetchRepositoryResult {
                pack_keep_sentinel: None,
                pack_keep_lock: None,
                remote: "origin".to_string(),
                url: "https://example.com/x.git".to_string(),
                display_remote: None,
                objects_fetched: 0,
                bytes_received: 0,
                refs_updated: Vec::new(),
                rejected: Vec::new(),
                pruned: vec![FetchPruneEntry {
                    remote_ref: "refs/remotes/origin/gone".to_string(),
                    branch: "origin/gone".to_string(),
                    old_oid: None,
                }],
                fetch_head_records: Vec::new(),
                tracked_ref_mappings: Vec::new(),
            }],
        };
        let porcelain = format_fetch_porcelain(&output);
        let cols: Vec<&str> = porcelain.split(' ').filter(|c| !c.is_empty()).collect();
        assert_eq!(cols.len(), 4, "<flag> <old> <new> <ref>");
        assert_eq!(cols[0], "-");
        assert_eq!(cols[1], "0".repeat(64), "SHA-256 old-oid zero is 64 hex");
        assert_eq!(cols[2], "0".repeat(64), "SHA-256 new-oid zero is 64 hex");
        assert_eq!(cols[3], "refs/remotes/origin/gone");
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`FetchError`]. These strings are used as the
    /// `CliError` message via `From<FetchError> for CliError` and
    /// surface in both human and `--json` envelopes for `fetch`, `clone`,
    /// and `pull`.
    ///
    /// Source-chained variants (Discovery, FetchObjects, PacketRead,
    /// ObjectsDirNotFound, PackDirCreate, PackWrite, IndexPack) wrap
    /// upstream io::Error / GitError types and are intentionally
    /// skipped — their `{source}` slot is owned by the wrapped type.
    #[test]
    fn fetch_error_display_pins_static_message_variants() {
        use crate::utils::error::{CliError, StableErrorCode};

        // InvalidRemoteSpec echoes the `reason` field verbatim.
        assert_eq!(
            FetchError::InvalidRemoteSpec {
                spec: "/missing/repo".to_string(),
                kind: RemoteSpecErrorKind::MissingLocalRepo,
                reason: "local path does not exist".to_string()
            }
            .to_string(),
            "local path does not exist",
        );
        assert_eq!(
            FetchError::ObjectFormatMismatch {
                remote: git_internal::hash::HashKind::Sha1,
                local: git_internal::hash::HashKind::Sha256
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'sha256'",
        );
        assert_eq!(
            FetchError::ObjectFormatMismatch {
                remote: git_internal::hash::HashKind::Sha1,
                local: git_internal::hash::HashKind::Blake3
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'blake3'",
        );
        assert_eq!(
            FetchError::RemoteBranchNotFound {
                branch: "feature".to_string(),
                remote: "origin".to_string()
            }
            .to_string(),
            "couldn't find remote ref feature",
        );
        assert_eq!(
            FetchError::InvalidRefspec {
                refspec: "refs/heads/main:HEAD".to_string(),
                reason: "unsupported destination".to_string()
            }
            .to_string(),
            "invalid fetch refspec 'refs/heads/main:HEAD': unsupported destination",
        );
        assert_eq!(
            FetchError::ConfigRead {
                key: "remote.origin.fetch".to_string(),
                message: "database is locked".to_string()
            }
            .to_string(),
            "failed to read fetch configuration 'remote.origin.fetch': database is locked",
        );
        let changed = FetchError::ShallowAdvertisementChanged {
            remote: "https://example.test/repo.git".to_string(),
        };
        assert_eq!(
            changed.to_string(),
            "shallow boundaries advertised by 'https://example.test/repo.git' changed during HTTP fetch; retry the fetch",
        );
        assert_eq!(
            CliError::from(changed).stable_code(),
            StableErrorCode::NetworkProtocol,
        );
        let invalid_response = FetchError::InvalidShallowResponse {
            reason: "invalid object ID 'xyz'".to_string(),
        };
        assert_eq!(
            invalid_response.to_string(),
            "remote sent invalid shallow response: invalid object ID 'xyz'",
        );
        assert_eq!(
            CliError::from(invalid_response).stable_code(),
            StableErrorCode::NetworkProtocol,
        );
        let invalid_boundary = FetchError::InvalidAdvertisedShallowBoundary {
            reason: "commit exceeds size limit".to_string(),
        };
        assert_eq!(
            invalid_boundary.to_string(),
            "remote advertised an invalid shallow commit: commit exceeds size limit",
        );
        let cli = CliError::from(invalid_boundary);
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert!(cli.hints()[0].as_str().contains("deepen"));
        let incomplete = FetchError::IncompleteFetchedHistory {
            message: "commit abc has missing parent def".to_string(),
        };
        assert_eq!(
            incomplete.to_string(),
            "remote returned incomplete commit history: commit abc has missing parent def",
        );
        assert_eq!(
            CliError::from(incomplete).stable_code(),
            StableErrorCode::NetworkProtocol,
        );
        assert_eq!(
            FetchError::InvalidPktHeader {
                header: "zzzz".to_string()
            }
            .to_string(),
            "invalid packet line header 'zzzz'",
        );
        assert_eq!(
            FetchError::RemoteSideband {
                message: "access denied".to_string()
            }
            .to_string(),
            "remote reported an error: access denied",
        );
        assert_eq!(
            FetchError::ChecksumMismatch.to_string(),
            "pack checksum mismatch",
        );
        assert_eq!(
            FetchError::UpdateRefs {
                message: "ref database is read-only".to_string()
            }
            .to_string(),
            "failed to update references after fetch: ref database is read-only",
        );
        assert_eq!(
            FetchError::RefUpdateRejected {
                message: "destination is checked out".to_string()
            }
            .to_string(),
            "fetch destination update rejected: destination is checked out",
        );
        assert_eq!(
            FetchError::LocalState {
                message: "missing object directory".to_string()
            }
            .to_string(),
            "failed to inspect local repository state: missing object directory",
        );
    }

    #[test]
    fn missing_shallow_capability_maps_to_network_protocol() {
        use crate::{
            internal::protocol::{ChangedShallowAdvertisement, MissingShallowCapability},
            utils::error::{CliError, StableErrorCode},
        };

        let error = FetchError::FetchObjects {
            remote: "https://example.test/repo.git".to_string(),
            source: std::io::Error::other(MissingShallowCapability),
        };
        let cli = CliError::from(error);
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
        assert!(cli.hints()[0].as_str().contains("shallow support"));

        let changed = FetchError::FetchObjects {
            remote: "git://example.test/repo.git".to_string(),
            source: std::io::Error::other(ChangedShallowAdvertisement),
        };
        let cli = CliError::from(changed);
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
        assert!(
            cli.hints()[0]
                .as_str()
                .contains("remote repository stops changing")
        );
    }

    #[test]
    fn invalid_advertised_boundary_classification_preserves_storage_errors() {
        use git_internal::errors::GitError;

        assert!(matches!(
            super::map_advertised_shallow_inspection_error(GitError::InvalidObjectInfo(
                "commit exceeds size limit".to_string()
            )),
            FetchError::InvalidAdvertisedShallowBoundary { .. }
        ));
        assert!(matches!(
            super::map_advertised_shallow_inspection_error(GitError::IOError(
                std::io::Error::other("disk unavailable")
            )),
            FetchError::LocalState { .. }
        ));
    }

    fn append_pkt_line(buf: &mut BytesMut, payload: &[u8]) {
        let len = payload.len() + 4;
        buf.extend_from_slice(format!("{len:04x}").as_bytes());
        buf.extend_from_slice(payload);
    }

    fn empty_pack_bytes() -> Vec<u8> {
        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2_u32.to_be_bytes());
        pack.extend_from_slice(&0_u32.to_be_bytes());
        let checksum = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &pack);
        pack.extend_from_slice(checksum.as_ref());
        pack
    }

    #[cfg(unix)]
    #[test]
    fn pack_install_lock_creates_file_and_reuses_read_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temporary pack directory");
        let path = dir.path().join("pack-test.install.lock");
        let first = super::try_lock_pack_install(&path)
            .expect("create and lock a new pack install file")
            .expect("new lock is free");
        assert!(path.is_file());
        assert!(
            super::try_lock_pack_install(&path)
                .expect("probe a contended pack install lock")
                .is_none(),
            "a second installer must wait while this checksum is being installed"
        );
        drop(first);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
            .expect("make existing lock read-only");
        let second = super::try_lock_pack_install(&path)
            .expect("flock an existing read-only lock file")
            .expect("existing lock is free");
        drop(second);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pack_keep_lease_survives_result_clone_until_release() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("temporary pack directory");
        let lock_path = dir.path().join("pack-test.keep.lock");
        let keep_path = dir.path().join("pack-test.keep");
        std::fs::write(&keep_path, b"first fetch").expect("first keep sentinel");
        let lock = super::PackInstallLock::acquire(&lock_path, std::time::Duration::from_secs(1))
            .await
            .expect("first pin lease");
        let result = super::FetchRepositoryResult {
            remote: "origin".to_string(),
            url: "test://origin".to_string(),
            display_remote: None,
            pack_keep_sentinel: Some(keep_path.clone()),
            pack_keep_lock: Some(Arc::new(Mutex::new(Some(super::PackKeepLease {
                _lock: lock,
                keep_path: keep_path.clone(),
                owned_sentinel: Some(keep_path.clone()),
            })))),
            refs_updated: Vec::new(),
            rejected: Vec::new(),
            objects_fetched: 1,
            bytes_received: 1,
            pruned: Vec::new(),
            fetch_head_records: Vec::new(),
            tracked_ref_mappings: Vec::new(),
        };
        let cloned = result.clone();
        assert!(
            super::try_lock_pack_install(&lock_path)
                .expect("probe a held pin lease")
                .is_none(),
            "another fetch must wait until the first caller records FETCH_HEAD"
        );

        result.release_pack_pin();
        assert!(!keep_path.exists(), "the owned sentinel was released");
        let second = super::try_lock_pack_install(&lock_path)
            .expect("second pin lease")
            .expect("pin lease is free after release");
        std::fs::write(&keep_path, b"second fetch").expect("second keep sentinel");
        cloned.release_pack_pin();
        assert_eq!(
            std::fs::read(&keep_path).expect("second sentinel remains"),
            b"second fetch",
            "a cloned result must not delete another fetch's sentinel"
        );
        drop(second);

        let unattended_lock =
            super::PackInstallLock::acquire(&lock_path, std::time::Duration::from_secs(1))
                .await
                .expect("lease for fetch whose caller exits early");
        let unattended = super::FetchRepositoryResult {
            pack_keep_sentinel: Some(keep_path.clone()),
            pack_keep_lock: Some(Arc::new(Mutex::new(Some(super::PackKeepLease {
                _lock: unattended_lock,
                keep_path: keep_path.clone(),
                owned_sentinel: Some(keep_path.clone()),
            })))),
            ..result.clone()
        };
        let unattended_clone = unattended.clone();
        drop(unattended);
        assert!(keep_path.exists(), "a live clone still owns its pin");
        drop(unattended_clone);
        assert!(
            keep_path.exists(),
            "an early caller error keeps the pin until recovery records roots"
        );
        assert!(
            super::try_lock_pack_install(&lock_path)
                .expect("probe released fallback lease")
                .is_some()
        );
        std::fs::remove_file(&keep_path).expect("clean up retained pin in test repository");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn fetched_blake3_shallow_file_uses_discovery_kind_across_threads() {
        use git_internal::hash::{HashKind, set_hash_kind};

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempfile::tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let oid = "c".repeat(64);
        std::fs::write(
            super::shallow_file_path().expect("repository shallow file path"),
            format!("{oid}\n"),
        )
        .expect("write BLAKE3 shallow boundary");

        let boundaries = tokio::task::spawn_blocking(|| {
            // A fetch may resume on a different Tokio thread after discovery.
            // The request's explicit kind must win over that thread's state.
            set_hash_kind(HashKind::Sha1);
            super::read_shallow_boundaries_for_kind(HashKind::Blake3)
        })
        .await
        .expect("shallow reader task")
        .expect("parse shallow boundary with discovery kind");
        assert_eq!(boundaries, std::collections::BTreeSet::from([oid]));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn failed_pack_index_keeps_public_pack_until_explicit_repair() {
        use std::path::PathBuf;

        use git_internal::hash::{HashKind, ObjectHash, set_hash_kind};

        use crate::utils::{
            test::{ChangeDirGuard, setup_with_new_libra_in},
            util,
        };

        let repo = tempfile::tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        set_hash_kind(HashKind::Sha1);

        let mut invalid_pack = b"PACK".to_vec();
        invalid_pack.extend_from_slice(&99_u32.to_be_bytes());
        invalid_pack.extend_from_slice(&1_u32.to_be_bytes());
        invalid_pack.extend_from_slice(&[0_u8; 16]);
        let checksum = ObjectHash::new_for_kind(HashKind::Sha1, &invalid_pack);
        invalid_pack.extend_from_slice(checksum.as_ref());
        let (keep_lock, install_lock, pack_file, pin) =
            super::write_pack_and_index(&invalid_pack, HashKind::Sha1, &[])
                .await
                .expect("checksum-valid invalid pack reaches indexing");
        let pack_file = pack_file.expect("nonempty pack is installed for indexing");
        let pack_path = PathBuf::from(&pack_file);
        let index_path = pack_path.with_extension("idx");
        let keep_path = pack_path.with_extension("keep");
        let error = super::index_received_pack(&pack_file, HashKind::Sha1, true)
            .err()
            .expect("invalid pack version must fail indexing");
        assert!(matches!(error, FetchError::IndexPack { .. }));
        drop(pin);
        drop(install_lock);
        drop(keep_lock);
        assert!(
            pack_path.exists(),
            "a public pack must not be unlinked while another reader may hold it"
        );
        assert!(
            !index_path.exists(),
            "failed index removes its temporary output"
        );
        assert!(
            !keep_path.exists(),
            "failed index releases its keep sentinel"
        );

        let missing = ObjectHash::new_for_kind(HashKind::Sha1, b"missing after failed pack");
        let error = util::objects_storage()
            .expect("storage")
            .exist_checked_many(&[missing])
            .expect_err("orphan pack must fail closed until repaired");
        assert!(
            error.to_string().contains("index"),
            "storage failure should explain the missing index: {error}"
        );
        std::fs::remove_file(&pack_path).expect("repair orphan pack in test repository");
        let presence = util::objects_storage()
            .expect("storage")
            .exist_checked_many(&[missing])
            .expect("storage probe works after explicit orphan repair");
        assert_eq!(presence.get(&missing), Some(&false));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn existing_pack_index_is_never_overwritten_by_fetch() {
        use std::{
            io::Write,
            path::PathBuf,
            sync::{Arc, Mutex},
        };

        use flate2::{Compression, write::ZlibEncoder};
        use git_internal::hash::{HashKind, ObjectHash, set_hash_kind};

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempfile::tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        set_hash_kind(HashKind::Sha1);

        let mut compressed = ZlibEncoder::new(Vec::new(), Compression::default());
        compressed.write_all(b"abc").expect("compress test blob");
        let compressed = compressed.finish().expect("finish test blob");
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&2_u32.to_be_bytes());
        pack.extend_from_slice(&1_u32.to_be_bytes());
        pack.push(0x33); // blob, three bytes
        pack.extend_from_slice(&compressed);
        let checksum = ObjectHash::new_for_kind(git_internal::hash::HashKind::Sha1, &pack);
        pack.extend_from_slice(checksum.as_ref());

        let (first_keep_lock, first_install_lock, pack_file, first_pin) =
            super::write_pack_and_index(&pack, HashKind::Sha1, &[])
                .await
                .expect("first pack install");
        let pack_file = pack_file.expect("nonempty pack");
        super::index_received_pack(&pack_file, HashKind::Sha1, true).expect("first pack index");
        drop(first_install_lock);
        // A second fetch of the same pack waits asynchronously for the pin
        // lease, while the indexed pack stays readable to local storage.
        let competing_pack = pack.clone();
        let competing = tokio::spawn(async move {
            super::write_pack_and_index(&competing_pack, HashKind::Sha1, &[]).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !competing.is_finished(),
            "the first fetch still owns its pin"
        );
        let pack_path = PathBuf::from(&pack_file);
        assert!(pack_path.with_extension("keep").exists());
        let blob_oid = ObjectHash::new_for_kind(HashKind::Sha1, b"blob 3\0abc");
        assert_eq!(
            crate::utils::util::objects_storage()
                .expect("storage")
                .exist_checked_many(&[blob_oid])
                .expect("indexed pack is readable while keep lease is held")
                .get(&blob_oid),
            Some(&true)
        );
        drop(first_pin);
        drop(first_keep_lock);
        let (competing_keep_lock, competing_install_lock, competing_file, competing_pin) =
            tokio::time::timeout(std::time::Duration::from_secs(2), competing)
                .await
                .expect("same-pack fetch wakes after pin release")
                .expect("same-pack fetch task")
                .expect("same-pack fetch install");
        assert_eq!(competing_file.as_deref(), Some(pack_file.as_str()));
        assert!(
            pack_path.with_extension("keep").exists(),
            "second fetch creates its own sentinel after acquiring the lease"
        );
        drop(competing_pin);
        drop(competing_install_lock);
        drop(competing_keep_lock);

        // `fetch --all` keeps earlier results until one FETCH_HEAD write. Its
        // later remote must share the same-checksum lease, rather than wait on
        // a lock held by this invocation itself.
        let keep_path = pack_path.with_extension("keep");
        let keep_lock_path = pack_path.with_extension("keep.lock");
        std::fs::write(&keep_path, b"first remote").expect("first remote pin");
        let scoped_lock =
            super::PackInstallLock::acquire(&keep_lock_path, std::time::Duration::from_secs(1))
                .await
                .expect("first remote lease");
        let scoped_lease = Arc::new(Mutex::new(Some(super::PackKeepLease {
            _lock: scoped_lock,
            keep_path: keep_path.clone(),
            owned_sentinel: Some(keep_path.clone()),
        })));
        let prior = super::FetchRepositoryResult {
            remote: "first".to_string(),
            url: "test://first".to_string(),
            display_remote: None,
            pack_keep_sentinel: Some(keep_path.clone()),
            pack_keep_lock: Some(scoped_lease.clone()),
            refs_updated: Vec::new(),
            rejected: Vec::new(),
            objects_fetched: 1,
            bytes_received: pack.len(),
            pruned: Vec::new(),
            fetch_head_records: Vec::new(),
            tracked_ref_mappings: Vec::new(),
        };
        let (shared_hold, shared_install_lock, _, shared_pin) =
            super::write_pack_and_index(&pack, HashKind::Sha1, std::slice::from_ref(&prior))
                .await
                .expect("second remote reuses first remote's pin lease");
        let Some(super::PackKeepHold::Shared { lease, .. }) = shared_hold else {
            panic!("same-checksum remote must share the existing lease");
        };
        assert!(Arc::ptr_eq(&lease, &scoped_lease));
        assert!(shared_pin.0.is_none(), "second remote owns no new pin");
        drop(shared_install_lock);
        drop(shared_pin);
        drop(lease);
        assert!(keep_path.exists(), "pin stays until FETCH_HEAD is durable");
        prior.release_pack_pin();
        assert!(!keep_path.exists(), "one release clears the shared pin");

        let index_path = pack_path.with_extension("idx");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let pack_mode = std::fs::metadata(&pack_path)
                .expect("pack metadata")
                .permissions()
                .mode()
                & 0o777;
            let index_mode = std::fs::metadata(&index_path)
                .expect("index metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(index_mode, pack_mode, "pack and index share read policy");
        }
        let v2_path = repo.path().join("same-pack-v2.idx");
        super::index_pack_v2::build_index_v2(&pack_file, &v2_path.to_string_lossy())
            .expect("build a valid v2 index for the same SHA-1 pack");
        let v2_index = std::fs::read(&v2_path).expect("read v2 index");
        std::fs::rename(&v2_path, &index_path).expect("install existing v2 index");

        let (v2_keep_lock, v2_install_lock, v2_pack, v2_pin) =
            super::write_pack_and_index(&pack, HashKind::Sha1, &[])
                .await
                .expect("same pack with v2 index");
        super::index_received_pack(
            v2_pack.as_deref().expect("nonempty pack"),
            HashKind::Sha1,
            true,
        )
        .expect("existing valid v2 index is compatible with the fetched pack");
        drop(v2_pin);
        drop(v2_install_lock);
        drop(v2_keep_lock);
        assert_eq!(
            std::fs::read(&index_path).expect("existing v2 index"),
            v2_index
        );

        let mut corrupt_index = std::fs::read(&index_path).expect("read first index");
        corrupt_index[0] ^= 0x01;
        std::fs::write(&index_path, &corrupt_index).expect("make existing index divergent");

        let (second_keep_lock, second_install_lock, second_pack, second_pin) =
            super::write_pack_and_index(&pack, HashKind::Sha1, &[])
                .await
                .expect("same checksum pack");
        let error = super::index_received_pack(
            second_pack.as_deref().expect("nonempty pack"),
            HashKind::Sha1,
            true,
        )
        .err()
        .expect("divergent existing index must stop fetch");
        assert!(matches!(error, FetchError::LocalState { .. }));
        drop(second_pin);
        drop(second_install_lock);
        drop(second_keep_lock);
        assert!(
            pack_path.exists(),
            "preexisting pack remains owned by its writer"
        );
        assert_eq!(
            std::fs::read(&index_path).expect("existing index"),
            corrupt_index
        );
    }

    #[tokio::test]
    async fn shallow_response_bounds_and_deduplicates_packets() {
        use git_internal::hash::HashKind;

        use crate::utils::error::{CliError, StableErrorCode};

        let oid = "a".repeat(40);
        let mut duplicate = BytesMut::new();
        for _ in 0..=super::MAX_RESPONSE_SHALLOW_PACKETS {
            append_pkt_line(&mut duplicate, format!("shallow {oid}\n").as_bytes());
        }
        let mut stream: FetchStream = stream::iter([Ok(duplicate.freeze())]).boxed();
        let error = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("duplicate shallow packets must have a finite bound");
        assert!(matches!(error, FetchError::InvalidShallowResponse { .. }));
        assert_eq!(
            CliError::from(error).stable_code(),
            StableErrorCode::NetworkProtocol
        );

        let mut distinct = BytesMut::new();
        for n in 0..=super::MAX_RESPONSE_SHALLOW_BOUNDARIES {
            let kind = if n % 2 == 0 { "shallow" } else { "unshallow" };
            append_pkt_line(&mut distinct, format!("{kind} {n:040x}\n").as_bytes());
        }
        let mut stream: FetchStream = stream::iter([Ok(distinct.freeze())]).boxed();
        let error = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("combined shallow and unshallow IDs must be bounded");
        assert!(error.to_string().contains("4096 distinct"));
        assert_eq!(
            CliError::from(error).stable_code(),
            StableErrorCode::NetworkProtocol
        );

        let mut response = BytesMut::new();
        for _ in 0..2 {
            append_pkt_line(&mut response, format!("shallow {oid}\n").as_bytes());
            append_pkt_line(&mut response, format!("unshallow {oid}\n").as_bytes());
        }
        append_pkt_line(&mut response, b"");
        append_pkt_line(&mut response, b"NAK\n");
        let mut pack = vec![1];
        pack.extend_from_slice(&empty_pack_bytes());
        append_pkt_line(&mut response, &pack);
        let mut stream: FetchStream = stream::iter([Ok(response.freeze())]).boxed();
        let result = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect("repeated valid boundaries are accepted once per class");
        assert_eq!(result.shallow.as_slice(), std::slice::from_ref(&oid));
        assert_eq!(result.unshallow, [oid]);
    }

    #[tokio::test]
    async fn shallow_response_rejects_wrong_kind_and_accepts_blake3() {
        use git_internal::hash::HashKind;

        use crate::utils::error::{CliError, StableErrorCode};

        let oid = "b".repeat(64);
        let mut invalid = BytesMut::new();
        append_pkt_line(&mut invalid, format!("shallow {oid}\n").as_bytes());
        let mut stream: FetchStream = stream::iter([Ok(invalid.freeze())]).boxed();
        let error = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("SHA-1 response must reject a 64-digit boundary");
        assert!(matches!(error, FetchError::InvalidShallowResponse { .. }));
        assert_eq!(
            CliError::from(error).stable_code(),
            StableErrorCode::NetworkProtocol
        );

        let mut response = BytesMut::new();
        append_pkt_line(&mut response, format!("shallow {oid}\n").as_bytes());
        append_pkt_line(&mut response, b"");
        append_pkt_line(&mut response, b"NAK\n");
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&2_u32.to_be_bytes());
        pack.extend_from_slice(&0_u32.to_be_bytes());
        let checksum = ObjectHash::new_for_kind(HashKind::Blake3, &pack);
        pack.extend_from_slice(checksum.as_ref());
        let mut sideband = vec![1];
        sideband.extend_from_slice(&pack);
        append_pkt_line(&mut response, &sideband);
        let mut stream: FetchStream = stream::iter([Ok(response.freeze())]).boxed();
        let result = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Blake3,
        )
        .await
        .expect("BLAKE3 response must retain the explicit hash kind");
        assert_eq!(result.shallow.as_slice(), std::slice::from_ref(&oid));
        let merged = super::merged_shallow_boundaries(
            std::collections::BTreeSet::new(),
            &result.shallow,
            &[],
            HashKind::Blake3,
        )
        .expect("BLAKE3 boundary must parse for its explicit kind");
        assert_eq!(merged.into_iter().collect::<Vec<_>>(), [oid]);
    }

    #[tokio::test]
    async fn pre_pack_err_is_not_ignored() {
        use git_internal::hash::HashKind;

        use crate::utils::error::{CliError, StableErrorCode};

        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"ERR upload-pack: not our ref\n");
        let mut stream: FetchStream = stream::iter([Ok(response.freeze())]).boxed();
        let error = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("remote rejection before pack must fail");
        assert!(
            matches!(&error, FetchError::RemoteSideband { message } if message == "upload-pack: not our ref")
        );
        assert_eq!(
            CliError::from(error).stable_code(),
            StableErrorCode::NetworkProtocol
        );
    }

    fn assert_async_pkt_protocol_error(source: std::io::Error) {
        use crate::{
            git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
            utils::error::{CliError, StableErrorCode},
        };

        assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            source
                .to_string()
                .starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX)
        );
        let error = CliError::from(FetchError::PacketRead { source });
        assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
        assert_eq!(error.stable_code().exit_code().as_i32(), 128);
        assert!(
            error.hints().is_empty(),
            "pkt-line errors have no additional CLI hint"
        );
        for text in [
            error.to_string(),
            error.render_for_stderr(),
            error.render_json(),
        ] {
            assert!(!text.contains("SECRET"));
            assert!(!text.contains("SECR"));
            assert!(!text.contains('�'));
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_rejects_len_below_four() {
        use crate::git_protocol::PktFrameError;

        for frame in [b"0001".as_slice(), b"0002", b"0003"] {
            let source = super::read_pkt_line(&mut &frame[..]).await.unwrap_err();
            assert_eq!(
                source
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<PktFrameError>()),
                Some(&PktFrameError::LengthBelowHeader),
            );
            assert_async_pkt_protocol_error(source);
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_flush_regression() {
        let mut input = b"00000004".as_slice();
        assert_eq!(super::read_pkt_line(&mut input).await.unwrap(), (0, vec![]));
        assert_eq!(input, b"0004");
        assert_eq!(super::read_pkt_line(&mut input).await.unwrap(), (4, vec![]));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_len4_regression() {
        let mut input = b"00040005x".as_slice();
        assert_eq!(super::read_pkt_line(&mut input).await.unwrap(), (4, vec![]));
        assert_eq!(input, b"0005x");
        assert_eq!(
            super::read_pkt_line(&mut input).await.unwrap(),
            (5, b"x".to_vec())
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_upper_bound_regression() {
        let payload = vec![0xa5; 65_531];
        let mut frame = b"ffff".to_vec();
        frame.extend_from_slice(&payload);
        let mut input = frame.as_slice();
        assert_eq!(
            super::read_pkt_line(&mut input).await.unwrap(),
            (65_535, payload)
        );
        assert!(input.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_helper_single_source() {
        use crate::git_protocol::{PktFrameError, pkt_frame_payload_len};

        // Compare the reader's wire contract with the shared public validator,
        // including empty frames and the allocation bounds on either side.
        for len in [0, 1, 2, 3, 4, 5, 16, 255, 65_535] {
            let expected = pkt_frame_payload_len(len);
            let mut frame = format!("{len:04x}").into_bytes();
            if let Ok(payload_len) = expected {
                frame.extend(vec![0x61; payload_len]);
            }
            let actual = super::read_pkt_line(&mut frame.as_slice()).await;
            match expected {
                Ok(payload_len) => {
                    let (raw_len, data) = actual.unwrap();
                    assert_eq!(raw_len, len as usize);
                    assert_eq!(data, vec![0x61; payload_len]);
                }
                Err(expected) => {
                    let source = actual.unwrap_err();
                    assert_eq!(
                        source
                            .get_ref()
                            .and_then(|error| error.downcast_ref::<PktFrameError>()),
                        Some(&expected),
                    );
                    assert_async_pkt_protocol_error(source);
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_fetch_async_reach_pack_truncated_eof() {
        use std::{
            io,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        use crate::git_protocol::PktLineError;

        let output = OutputConfig::default();
        let pack = empty_pack_bytes();
        let malformed = [
            (b"S".as_slice(), PktLineError::TruncatedHeader),
            (b"SE".as_slice(), PktLineError::TruncatedHeader),
            (b"SEC".as_slice(), PktLineError::TruncatedHeader),
            (b"0040SECRET\xff".as_slice(), PktLineError::TruncatedPayload),
            (b"SECR".as_slice(), PktLineError::InvalidHexHeader),
            (
                b"\xff\xff\xff\xff".as_slice(),
                PktLineError::InvalidHeaderEncoding,
            ),
        ];
        for sideband in [false, true] {
            let mut response = BytesMut::new();
            let mut payload = if sideband { vec![1] } else { vec![] };
            payload.extend_from_slice(&pack);
            append_pkt_line(&mut response, &payload);
            for (tail, expected) in malformed {
                for split_chunks in 0..3 {
                    let chunks = if split_chunks == 2 {
                        std::iter::once(response.clone().freeze())
                            .chain(tail.iter().map(|byte| Bytes::copy_from_slice(&[*byte])))
                            .collect()
                    } else if split_chunks == 1 {
                        vec![response.clone().freeze(), Bytes::copy_from_slice(tail)]
                    } else {
                        let mut combined = response.clone();
                        // Also exercise multiple valid trailers before truncation.
                        append_pkt_line(&mut combined, b"\x02progress\n");
                        append_pkt_line(&mut combined, b"\x01ignored trailer");
                        combined.extend_from_slice(tail);
                        vec![combined.freeze()]
                    };
                    let mut stream: FetchStream = stream::iter(chunks.into_iter().map(Ok)).boxed();
                    let error = read_fetch_stream(&mut stream, &output, "fetch origin")
                        .await
                        .expect_err("an observed truncated frame must fail after a complete pack");
                    let FetchError::PacketRead { source } = error else {
                        panic!("expected packet read failure")
                    };
                    assert_eq!(
                        source
                            .get_ref()
                            .and_then(|error| error.downcast_ref::<PktLineError>()),
                        Some(&expected)
                    );
                    assert_async_pkt_protocol_error(source);
                }
            }

            // A reached pack with a missing checksum must not turn a partial
            // pkt-line into either boundary EOF or the later IncompletePack error.
            let mut incomplete_payload = if sideband { vec![1] } else { vec![] };
            incomplete_payload.extend_from_slice(&pack[..pack.len() - 5]);
            for (tail, expected) in malformed {
                let mut incomplete_response = BytesMut::new();
                append_pkt_line(&mut incomplete_response, &incomplete_payload);
                incomplete_response.extend_from_slice(tail);
                let mut stream: FetchStream =
                    stream::iter([Ok(incomplete_response.freeze())]).boxed();
                let error = read_fetch_stream(&mut stream, &output, "fetch origin")
                    .await
                    .expect_err("truncated framing must take precedence over incomplete pack");
                let FetchError::PacketRead { source } = error else {
                    panic!("expected packet read failure")
                };
                assert_eq!(
                    source
                        .get_ref()
                        .and_then(|error| error.downcast_ref::<PktLineError>()),
                    Some(&expected)
                );
                assert_async_pkt_protocol_error(source);
            }

            // A valid frame begun in the observed chunk may finish in later
            // chunks. Cover both split headers and split payloads, then an idle
            // connection: completion must preserve the original checked pack.
            let frame = Bytes::from_static(b"000b\x02hello\n");
            for split in [1, 2, 3, 4, 6, frame.len() - 1] {
                let mut remainder = BytesMut::from(&frame[split..]);
                // A later chunk can contain bytes beyond the completed frame.
                // They lie outside the observed chunk and its final frame.
                remainder.extend_from_slice(b"SECR");
                let mut stream: FetchStream = stream::iter([
                    Ok(response.clone().freeze()),
                    Ok(frame.slice(..split)),
                    Ok(remainder.freeze()),
                ])
                .chain(stream::pending())
                .boxed();
                let data = tokio::time::timeout(
                    Duration::from_millis(250),
                    read_fetch_stream(&mut stream, &output, "fetch origin"),
                )
                .await
                .expect("finish a fragmented valid trailer without waiting for EOF")
                .unwrap();
                assert_eq!(data.read_spooled_pack_bytes(), pack);
            }

            let mut valid_tail = BytesMut::new();
            append_pkt_line(&mut valid_tail, b"\x02progress\n");
            append_pkt_line(&mut valid_tail, b"\x01ignored trailer");
            append_pkt_line(&mut valid_tail, b"");
            let mut stream: FetchStream =
                stream::iter([Ok(response.clone().freeze()), Ok(valid_tail.freeze())])
                    .chain(stream::pending())
                    .boxed();
            let data = tokio::time::timeout(
                Duration::from_millis(250),
                read_fetch_stream(&mut stream, &output, "fetch origin"),
            )
            .await
            .expect("valid ready trailers must not wait for EOF")
            .unwrap();
            assert_eq!(
                data.read_spooled_pack_bytes(),
                pack,
                "trailers must not corrupt the completed pack"
            );

            let mut flushed = response.clone();
            flushed.extend_from_slice(b"0000SECR");
            let mut stream: FetchStream = stream::iter([Ok(flushed.freeze())])
                .chain(stream::pending())
                .boxed();
            let data = tokio::time::timeout(
                Duration::from_millis(250),
                read_fetch_stream(&mut stream, &output, "fetch origin"),
            )
            .await
            .expect("flush must finish without reading subsequent bytes")
            .unwrap();
            assert_eq!(data.read_spooled_pack_bytes(), pack);

            // A peer can keep producing ready valid packets forever. Validate the
            // observed chunk only, rather than delaying completion indefinitely.
            let polls = Arc::new(AtomicUsize::new(0));
            let tail_polls = polls.clone();
            let tail = stream::repeat_with(move || {
                let polled = tail_polls.fetch_add(1, Ordering::Relaxed);
                assert!(
                    polled < 3,
                    "completed fetch must not drain an unbounded tail"
                );
                Ok(Bytes::from_static(b"0004"))
            });
            let mut stream: FetchStream = stream::iter([Ok(response.clone().freeze())])
                .chain(tail)
                .boxed();
            let data = read_fetch_stream(&mut stream, &output, "fetch origin")
                .await
                .unwrap();
            assert_eq!(data.read_spooled_pack_bytes(), pack);
            assert_eq!(polls.load(Ordering::Relaxed), 1);

            let mut stream: FetchStream = stream::iter([
                Ok(response.clone().freeze()),
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "transport reset",
                )),
            ])
            .boxed();
            let data = read_fetch_stream(&mut stream, &output, "fetch origin")
                .await
                .unwrap();
            assert_eq!(
                data.read_spooled_pack_bytes(),
                pack,
                "preserve a reset after a complete pack at a frame boundary"
            );

            for kind in [io::ErrorKind::ConnectionReset, io::ErrorKind::TimedOut] {
                let mut stream: FetchStream = stream::iter([
                    Ok(response.clone().freeze()),
                    Ok(Bytes::from_static(b"0")),
                    Err(io::Error::new(kind, "transport failure")),
                ])
                .boxed();
                let error = read_fetch_stream(&mut stream, &output, "fetch origin")
                    .await
                    .err()
                    .unwrap();
                assert!(
                    matches!(&error, FetchError::PacketRead { source } if source.kind() == kind)
                );
                if kind == io::ErrorKind::TimedOut {
                    let cli = crate::utils::error::CliError::from(error);
                    assert_eq!(
                        cli.stable_code(),
                        crate::utils::error::StableErrorCode::NetworkUnavailable
                    );
                    assert_eq!(
                        cli.hints()
                            .iter()
                            .map(|hint| hint.as_str())
                            .collect::<Vec<_>>(),
                        ["check network connectivity and retry"]
                    );
                }
            }
        }

        // Partial reads before any pack have the same typed carrier. A clean
        // boundary EOF remains distinguishable from either truncation reason.
        for (frame, expected) in malformed {
            let source = super::read_pkt_line(&mut &frame[..]).await.unwrap_err();
            assert_eq!(
                source
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<PktLineError>()),
                Some(&expected)
            );
            assert_async_pkt_protocol_error(source);
        }
        let source = super::read_pkt_line(&mut b"".as_slice()).await.unwrap_err();
        assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
        for partial in [b"".as_slice(), b"0", b"0008a"] {
            let mut source = stream::iter([
                Ok(Bytes::copy_from_slice(partial)),
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "transport reset",
                )),
            ]);
            let mut reader = tokio_util::io::StreamReader::new(&mut source);
            let error = super::read_pkt_line(&mut reader).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn read_fetch_stream_accepts_eof_after_complete_pack_without_flush() {
        let pack = empty_pack_bytes();
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"NAK\n");

        let mut sideband = Vec::with_capacity(pack.len() + 1);
        sideband.push(1);
        sideband.extend_from_slice(&pack);
        append_pkt_line(&mut response, &sideband);

        let mut stream: FetchStream =
            stream::iter(vec![Ok::<Bytes, std::io::Error>(response.freeze())]).boxed();
        let output = OutputConfig::default();

        let data = read_fetch_stream(&mut stream, &output, "fetch origin")
            .await
            .expect("EOF after a complete pack should finish the fetch stream");

        assert_eq!(data.read_spooled_pack_bytes(), pack);
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn read_fetch_stream_rejects_a_truncated_pack() {
        // A valid pack with its trailing checksum chopped off: the stream reaches
        // the pack but it never completes, so it must surface as an explicit
        // `IncompletePack` error rather than being handed downstream as success.
        let mut pack = empty_pack_bytes();
        pack.truncate(pack.len() - 5);
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"NAK\n");
        let mut sideband = vec![1u8];
        sideband.extend_from_slice(&pack);
        append_pkt_line(&mut response, &sideband);

        let mut stream: FetchStream =
            stream::iter(vec![Ok::<Bytes, std::io::Error>(response.freeze())]).boxed();
        let output = OutputConfig::default();

        let error = read_fetch_stream(&mut stream, &output, "fetch origin")
            .await
            .expect_err("an incomplete pack must fail at a clean frame boundary");
        assert!(
            matches!(&error, FetchError::IncompletePack { received } if *received == pack.len())
        );
        let cli = crate::utils::error::CliError::from(error);
        assert_eq!(
            cli.stable_code(),
            crate::utils::error::StableErrorCode::NetworkProtocol
        );
        assert_eq!(
            cli.hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            ["the connection dropped mid-transfer — retry the fetch"]
        );
    }

    #[test]
    fn clean_sideband_message_strips_err_and_fatal_markers() {
        assert_eq!(
            super::clean_sideband_message(b"ERR access denied"),
            "access denied"
        );
        assert_eq!(
            super::clean_sideband_message(b"FATAL: repository not found"),
            "repository not found"
        );
        // A message without a marker is passed through (trimmed) unchanged.
        assert_eq!(
            super::clean_sideband_message(b"  upload-pack: not our ref  "),
            "upload-pack: not our ref"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn read_fetch_stream_finishes_complete_pack_when_transport_stays_open() {
        let pack = empty_pack_bytes();
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"NAK\n");

        let mut sideband = Vec::with_capacity(pack.len() + 1);
        sideband.push(1);
        sideband.extend_from_slice(&pack);
        append_pkt_line(&mut response, &sideband);

        let mut stream: FetchStream =
            stream::iter(vec![Ok::<Bytes, std::io::Error>(response.freeze())])
                .chain(stream::pending())
                .boxed();
        let output = OutputConfig::default();

        let data = tokio::time::timeout(
            Duration::from_millis(250),
            read_fetch_stream(&mut stream, &output, "fetch origin"),
        )
        .await
        .expect("complete pack should not wait for transport EOF or flush")
        .expect("complete pack should finish the fetch stream");

        assert_eq!(data.read_spooled_pack_bytes(), pack);
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn read_fetch_stream_finishes_non_empty_pack_when_transport_stays_open() {
        let pack = include_bytes!("../../tests/data/packs/small-sha1.pack").to_vec();
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"NAK\n");

        let mut sideband = Vec::with_capacity(pack.len() + 1);
        sideband.push(1);
        sideband.extend_from_slice(&pack);
        append_pkt_line(&mut response, &sideband);

        let mut stream: FetchStream =
            stream::iter(vec![Ok::<Bytes, std::io::Error>(response.freeze())])
                .chain(stream::pending())
                .boxed();
        let output = OutputConfig::default();

        let data = tokio::time::timeout(
            Duration::from_millis(250),
            read_fetch_stream(&mut stream, &output, "fetch origin"),
        )
        .await
        .expect("complete non-empty pack should not wait for transport EOF or flush")
        .expect("complete non-empty pack should finish the fetch stream");

        assert_eq!(data.read_spooled_pack_bytes(), pack);
    }

    /// Drive `RemoteProgressBuffer` with `payload` and return
    /// `(permanent_lines, transient_lines)` in dispatch order.
    fn collect_buffered_progress(
        buffer: &mut RemoteProgressBuffer,
        payload: &[u8],
    ) -> (Vec<String>, Vec<String>) {
        let mut perm = Vec::new();
        let mut trans = Vec::new();
        buffer.push(
            payload,
            |line| perm.push(line.to_string()),
            |line| trans.push(line.to_string()),
        );
        (perm, trans)
    }

    /// `\n`-terminated chunks are promoted to permanent log lines so the
    /// remote's `Counting objects: 100% (38/38), done.` survives above the bar.
    #[test]
    fn remote_progress_buffer_promotes_newline_terminated_lines() {
        let mut buffer = RemoteProgressBuffer::default();
        let (perm, trans) =
            collect_buffered_progress(&mut buffer, b"Counting objects: 100% (38/38), done.\n");

        assert_eq!(perm, vec!["Counting objects: 100% (38/38), done."]);
        assert!(trans.is_empty());
    }

    /// `\r`-terminated chunks update the bar message in place so successive
    /// `Counting objects:  5%\rCounting objects: 10%\r…` updates replace each
    /// other instead of stacking as separate lines.
    #[test]
    fn remote_progress_buffer_routes_carriage_returns_to_transient() {
        let mut buffer = RemoteProgressBuffer::default();
        let (perm, trans) = collect_buffered_progress(
            &mut buffer,
            b"Counting objects:  5%\rCounting objects: 10%\r",
        );

        assert!(perm.is_empty());
        assert_eq!(
            trans,
            vec!["Counting objects:  5%", "Counting objects: 10%"]
        );
    }

    /// Side-band chunks may split mid-word; partial bytes must survive until
    /// the next push delivers the terminator.
    #[test]
    fn remote_progress_buffer_holds_partial_bytes_across_pushes() {
        let mut buffer = RemoteProgressBuffer::default();
        let (perm1, trans1) = collect_buffered_progress(&mut buffer, b"Counting");
        assert!(perm1.is_empty());
        assert!(trans1.is_empty());

        let (perm2, trans2) = collect_buffered_progress(&mut buffer, b" objects: 100%, done.\n");
        assert_eq!(perm2, vec!["Counting objects: 100%, done."]);
        assert!(trans2.is_empty());
    }

    /// CRLF must collapse to a single permanent line so we don't emit a
    /// spurious empty transient followed by an empty permanent.
    #[test]
    fn remote_progress_buffer_treats_crlf_as_single_newline() {
        let mut buffer = RemoteProgressBuffer::default();
        let (perm, trans) = collect_buffered_progress(&mut buffer, b"Compressing done.\r\n");

        assert_eq!(perm, vec!["Compressing done."]);
        assert!(trans.is_empty());
    }

    /// At end of stream any unterminated tail must be flushed so a remote
    /// that closes mid-line still surfaces the partial message.
    #[test]
    fn remote_progress_buffer_flush_remaining_emits_trailing_partial() {
        let mut buffer = RemoteProgressBuffer::default();
        collect_buffered_progress(&mut buffer, b"Resolving deltas: 99%");
        let mut tail = Vec::new();
        buffer.flush_remaining(|line| tail.push(line.to_string()));

        assert_eq!(tail, vec!["Resolving deltas: 99%"]);
    }

    /// Empty payloads (e.g. a bare side-band code with no body) must not push
    /// anything through the line splitter.
    #[test]
    fn remote_progress_buffer_ignores_empty_payload() {
        let mut buffer = RemoteProgressBuffer::default();
        let (perm, trans) = collect_buffered_progress(&mut buffer, b"");
        assert!(perm.is_empty());
        assert!(trans.is_empty());
    }

    #[test]
    fn redact_url_credentials_strips_file_url_userinfo() {
        let redacted = redact_url_credentials("file://user:secret@example.com/repo.git");

        assert_eq!(redacted, "file://example.com/repo.git");
    }

    #[test]
    fn test_cleanup_expired_vault_ssh_temp_files_removes_old_tmp_files() {
        let temp_home = tempdir().expect("failed to create temp home");
        let tmp_dir = temp_home.path().join(".libra").join("tmp");
        fs::create_dir_all(&tmp_dir).expect("failed to create SSH temp dir");

        let expired = tmp_dir.join("ssh-key-old.tmp");
        fs::write(&expired, "secret").expect("failed to write expired temp file");

        let removed = cleanup_expired_vault_ssh_temp_files_in(
            &tmp_dir,
            SystemTime::now() + SSH_KEY_TEMP_FILE_MAX_AGE + Duration::from_secs(1),
        )
        .expect("cleanup should succeed");

        assert_eq!(removed, 1);
        assert!(!expired.exists(), "expired temp file should be removed");
    }

    #[test]
    fn test_cleanup_expired_vault_ssh_temp_files_keeps_fresh_and_non_tmp_files() {
        let temp_home = tempdir().expect("failed to create temp home");
        let tmp_dir = temp_home.path().join(".libra").join("tmp");
        fs::create_dir_all(&tmp_dir).expect("failed to create SSH temp dir");

        let fresh = tmp_dir.join("ssh-key-fresh.tmp");
        let keep = tmp_dir.join("note.txt");
        fs::write(&fresh, "secret").expect("failed to write fresh temp file");
        fs::write(&keep, "keep").expect("failed to write non-temp file");

        let removed = cleanup_expired_vault_ssh_temp_files_in(&tmp_dir, SystemTime::now())
            .expect("cleanup should succeed");

        assert_eq!(removed, 0);
        assert!(fresh.exists(), "fresh temp file should remain");
        assert!(keep.exists(), "non-temp file should remain");
    }

    // Bridge default and env groups (env alone misses default). The later
    // bare attribute wraps the named one, taking the legacy lock first.
    #[test]
    #[serial_test::serial(env)]
    #[serial_test::serial]
    fn test_ensure_vault_ssh_tmp_dir_uses_home_directory() {
        assert!(serial_test::is_locked_serially(None));
        assert!(serial_test::is_locked_serially(Some("env")));
        let temp_home = tempdir().expect("failed to create temp home");
        let _home = ScopedEnvVar::set("HOME", temp_home.path());
        let _userprofile = ScopedEnvVar::set("USERPROFILE", temp_home.path());

        let tmp_dir = ensure_vault_ssh_tmp_dir().expect("tmp dir should be created");

        assert_eq!(tmp_dir, temp_home.path().join(".libra").join("tmp"));
        assert!(tmp_dir.exists(), "tmp dir should exist");
    }

    #[test]
    fn test_update_refs_branch_lookup_error_is_preserved_in_message() {
        let error = FetchError::UpdateRefs {
            message: format!(
                "failed to inspect existing remote-tracking ref 'refs/remotes/origin/main': {}",
                crate::internal::branch::BranchStoreError::Corrupt {
                    name: "refs/remotes/origin/main".to_string(),
                    detail: "invalid object id".to_string()
                }
            ),
        };

        assert!(
            error
                .to_string()
                .contains("stored branch reference 'refs/remotes/origin/main' is corrupt"),
            "unexpected fetch error: {error}"
        );
    }

    /// `read_be_u32` returns `None` for any range that would overflow
    /// the input slice; it must not panic. Pins the `offset + 4 > len`
    /// short-circuit added with `PackCompletionTracker` in v0.17.1060.
    #[test]
    fn read_be_u32_decodes_big_endian_and_short_circuits_on_overflow() {
        // Happy path: 4 BE bytes at offset 0.
        assert_eq!(read_be_u32(&[0x00, 0x00, 0x00, 0x05], 0), Some(5));
        assert_eq!(read_be_u32(&[0xDE, 0xAD, 0xBE, 0xEF], 0), Some(0xDEAD_BEEF));
        // Happy path: 4 BE bytes at a non-zero offset.
        assert_eq!(read_be_u32(&[0xAA, 0x00, 0x00, 0x00, 0x07], 1), Some(7));
        // Short input: only 3 bytes available at offset 0.
        assert_eq!(read_be_u32(&[0x00, 0x00, 0x00], 0), None);
        // Offset past end.
        assert_eq!(read_be_u32(&[0x00, 0x00, 0x00, 0x00], 4), None);
        // Empty input.
        assert_eq!(read_be_u32(&[], 0), None);
    }

    /// `PackCompletionTracker::read_header` accepts well-formed PACK v2
    /// and v3 headers and rejects everything else without panicking.
    /// The state mutations (`object_count`, `offset`) are part of the
    /// public contract that `observe` relies on, so pin them here.
    #[test]
    fn pack_completion_tracker_read_header_validates_magic_version_and_state() {
        // Reject: empty input.
        let mut tracker = PackCompletionTracker::default();
        assert!(!tracker.read_header(&[]));
        assert_eq!(tracker.object_count, None);

        // Reject: less than 12 bytes (header is exactly 12).
        let mut tracker = PackCompletionTracker::default();
        let short = [b'P', b'A', b'C', b'K', 0, 0, 0, 2, 0, 0, 0];
        assert!(!tracker.read_header(&short));
        assert_eq!(tracker.object_count, None);

        // Reject: wrong magic bytes.
        let mut tracker = PackCompletionTracker::default();
        let mut bad_magic = b"PACX".to_vec();
        bad_magic.extend_from_slice(&2_u32.to_be_bytes());
        bad_magic.extend_from_slice(&0_u32.to_be_bytes());
        assert!(!tracker.read_header(&bad_magic));

        // Reject: unsupported version (1 — packs predate widespread use).
        let mut tracker = PackCompletionTracker::default();
        let mut bad_version = b"PACK".to_vec();
        bad_version.extend_from_slice(&1_u32.to_be_bytes());
        bad_version.extend_from_slice(&0_u32.to_be_bytes());
        assert!(!tracker.read_header(&bad_version));

        // Reject: unsupported version (4).
        let mut tracker = PackCompletionTracker::default();
        let mut bad_version = b"PACK".to_vec();
        bad_version.extend_from_slice(&4_u32.to_be_bytes());
        bad_version.extend_from_slice(&0_u32.to_be_bytes());
        assert!(!tracker.read_header(&bad_version));

        // Accept: PACK v2 with 0 objects; `offset` advances to 12.
        let mut tracker = PackCompletionTracker::default();
        let mut empty_v2 = b"PACK".to_vec();
        empty_v2.extend_from_slice(&2_u32.to_be_bytes());
        empty_v2.extend_from_slice(&0_u32.to_be_bytes());
        assert!(tracker.read_header(&empty_v2));
        assert_eq!(tracker.object_count, Some(0));
        assert_eq!(tracker.offset, 12);

        // Accept: PACK v3 with 7 objects.
        let mut tracker = PackCompletionTracker::default();
        let mut seven_v3 = b"PACK".to_vec();
        seven_v3.extend_from_slice(&3_u32.to_be_bytes());
        seven_v3.extend_from_slice(&7_u32.to_be_bytes());
        assert!(tracker.read_header(&seven_v3));
        assert_eq!(tracker.object_count, Some(7));
        assert_eq!(tracker.offset, 12);
    }

    /// `parse_pack_entry_data_offset` returns `None` when the entry
    /// header runs past the end of the slice and `Some(offset)`
    /// pointing past the variable-length size header for the
    /// happy-path object types (1..=4 = commit/tree/blob/tag).
    #[test]
    fn parse_pack_entry_data_offset_returns_data_start_for_simple_object() {
        // Single byte header: type=3 (blob = 0b011), size <= 15, no
        // continuation bit. First byte: 0b0_011_0000 = 0x30 (size 0).
        // `data_offset` should equal `offset + 1`.
        let entry = [0x30_u8, 0x78, 0x9C]; // 0x78 0x9C = zlib stream begin
        assert_eq!(parse_pack_entry_data_offset(&entry, 0, 20), Some(1));

        // Two-byte size header: first byte has continuation bit set
        // (0b1_011_0000 = 0xB0), second byte is the last size chunk
        // (0b0_0000001 = 0x01). data_offset = 2.
        let entry = [0xB0_u8, 0x01, 0x78, 0x9C];
        assert_eq!(parse_pack_entry_data_offset(&entry, 0, 20), Some(2));

        // Reject: header truncated mid-continuation.
        let entry = [0xB0_u8]; // says "continue" but nothing follows
        assert_eq!(parse_pack_entry_data_offset(&entry, 0, 20), None);

        // Reject: unknown object type (5 is reserved, not 1..=4 / 6 / 7).
        let entry = [0x50_u8]; // 0b0_101_0000 = type 5
        assert_eq!(parse_pack_entry_data_offset(&entry, 0, 20), None);
    }

    #[test]
    fn missing_bundle_path_is_an_invalid_local_repository() {
        use super::{RemoteSpecErrorKind, classify_remote_spec_error, local_or_bundle_client};

        let missing = std::env::temp_dir().join("libra-missing-b4.bundle");
        let error = match local_or_bundle_client(missing.clone(), missing.to_str().unwrap()) {
            Ok(_) => panic!("missing bundle must not open"),
            Err(error) => error,
        };
        assert!(
            error.contains("bundle file does not exist"),
            "unexpected spec error: {error}"
        );
        let (kind, reason) = classify_remote_spec_error(missing.to_str().unwrap(), &error);
        assert_eq!(kind, RemoteSpecErrorKind::MissingLocalRepo);
        assert!(
            reason.contains("does not exist"),
            "U2 must report repository does not exist: {reason}"
        );
    }

    fn build_valid_sha1_pack(blob_payload: &[u8]) -> (Vec<u8>, ObjectHash) {
        use std::io::Write as _;

        use flate2::{Compression, write::ZlibEncoder};

        let mut compressed = ZlibEncoder::new(Vec::new(), Compression::default());
        compressed.write_all(blob_payload).expect("compress blob");
        let compressed = compressed.finish().expect("finish zlib");

        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&2_u32.to_be_bytes());
        pack.extend_from_slice(&1_u32.to_be_bytes());

        // Encode blob header (type 3 = 0b011) + variable-length size.
        let mut size = blob_payload.len();
        let mut first = (3_u8 << 4) | ((size & 0x0f) as u8);
        size >>= 4;
        if size > 0 {
            first |= 0x80;
        }
        pack.push(first);
        while size > 0 {
            let mut next = (size & 0x7f) as u8;
            size >>= 7;
            if size > 0 {
                next |= 0x80;
            }
            pack.push(next);
        }
        pack.extend_from_slice(&compressed);
        let checksum = ObjectHash::new_for_kind(git_internal::hash::HashKind::Sha1, &pack);
        pack.extend_from_slice(checksum.as_ref());
        (pack, checksum)
    }

    fn list_tmp_pack_files(pack_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(pack_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("tmp_pack_"))
            })
            .collect()
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn read_fetch_stream_spools_to_pack_dir_with_bounded_buffer_and_cleans_up() {
        use git_internal::hash::{HashKind, set_hash_kind};

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        set_hash_kind(HashKind::Sha1);

        // Build an incompressible-ish ~140 KiB blob so the resulting pack spans
        // multiple sideband chunks (> 64 KiB total).
        let mut payload = Vec::with_capacity(140 * 1024);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..(140 * 1024 / 8) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            payload.extend_from_slice(&state.to_le_bytes());
        }
        let (pack, _) = build_valid_sha1_pack(&payload);
        assert!(
            pack.len() > 100 * 1024,
            "test pack should span multiple 32 KiB sideband chunks (got {} B)",
            pack.len()
        );

        let chunk_size = 32 * 1024;
        let mut response = BytesMut::new();
        append_pkt_line(&mut response, b"NAK\n");
        for chunk in pack.chunks(chunk_size) {
            let mut frame = Vec::with_capacity(1 + chunk.len());
            frame.push(1);
            frame.extend_from_slice(chunk);
            append_pkt_line(&mut response, &frame);
        }
        response.extend_from_slice(b"0000");

        let mut stream: FetchStream = stream::iter([Ok(response.freeze())]).boxed();
        let data = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect("multi-chunk pack stream should succeed");

        let pack_dir = repo.path().join(".libra").join("objects").join("pack");
        assert_eq!(data.pack_len, pack.len());
        assert_eq!(data.object_count, 1);
        assert!(
            data.max_chunk_buffer_bytes <= 65_536,
            "receiver chunk buffer ({}) must stay within 64 KiB sideband ceiling (M-MEM R2)",
            data.max_chunk_buffer_bytes
        );
        let spool_path = data
            .pack_spool
            .as_ref()
            .and_then(super::PackSpoolGuard::path)
            .expect("spool file path")
            .to_path_buf();
        assert!(
            spool_path.starts_with(&pack_dir),
            "spool file '{}' must live inside objects/pack",
            spool_path.display()
        );
        assert!(spool_path.exists());
        assert_eq!(data.read_spooled_pack_bytes(), pack);

        // Dropping FetchStreamData deletes the unpromoted spool file.
        drop(data);
        assert!(
            !spool_path.exists(),
            "dropping FetchStreamData must clean up tmp_pack_*"
        );
        assert!(list_tmp_pack_files(&pack_dir).is_empty());

        // Truncated pack must fail with IncompletePack and leave no tmp_pack_* behind.
        let mut truncated = BytesMut::new();
        append_pkt_line(&mut truncated, b"NAK\n");
        for chunk in pack[..pack.len() - 10].chunks(chunk_size) {
            let mut partial = Vec::with_capacity(1 + chunk.len());
            partial.push(1);
            partial.extend_from_slice(chunk);
            append_pkt_line(&mut truncated, &partial);
        }
        let mut stream: FetchStream = stream::iter([Ok(truncated.freeze())]).boxed();
        let err = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("truncated pack must fail");
        assert!(matches!(err, FetchError::IncompletePack { .. }));
        assert!(
            list_tmp_pack_files(&pack_dir).is_empty(),
            "incomplete pack error must not leak tmp_pack_* files"
        );

        // Sideband channel-3 remote error mid-pack must also clean up tmp_pack_*.
        let mut remote_err = BytesMut::new();
        append_pkt_line(&mut remote_err, b"NAK\n");
        let mut first_half = vec![1_u8];
        first_half.extend_from_slice(&pack[..32]);
        append_pkt_line(&mut remote_err, &first_half);
        append_pkt_line(&mut remote_err, b"\x03ERR upload-pack aborted\n");
        let mut stream: FetchStream = stream::iter([Ok(remote_err.freeze())]).boxed();
        let err = super::read_fetch_stream_for_kind(
            &mut stream,
            &OutputConfig::default(),
            "fetch origin",
            HashKind::Sha1,
        )
        .await
        .expect_err("sideband-3 error must fail");
        assert!(matches!(err, FetchError::RemoteSideband { .. }));
        assert!(
            list_tmp_pack_files(&pack_dir).is_empty(),
            "sideband-3 error must not leak tmp_pack_* files"
        );
    }

    #[test]
    fn sync_spooled_pack_opens_with_write_access() {
        let temp = tempdir().expect("temporary directory");
        let spool = temp.path().join("tmp_pack_sync");
        std::fs::write(&spool, b"pack").expect("write spool");
        super::sync_spooled_pack(&spool).expect("sync spooled pack");
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn write_pack_and_index_from_file_verifies_checksum_empty_pack_and_cleans_up() {
        use git_internal::hash::{HashKind, set_hash_kind};

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        set_hash_kind(HashKind::Sha1);

        let pack_dir = repo.path().join(".libra").join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir).expect("create pack dir");

        // 1. Corrupt checksum -> ChecksumMismatch and spool file deleted.
        let (mut bad_pack, _) = build_valid_sha1_pack(b"checksum-check");
        *bad_pack.last_mut().unwrap() ^= 0xff;
        let bad_spool = pack_dir.join("tmp_pack_bad_checksum");
        std::fs::write(&bad_spool, &bad_pack).expect("write bad spool");
        let err =
            super::write_pack_and_index_from_file(&bad_spool, bad_pack.len(), HashKind::Sha1, &[])
                .await
                .err()
                .expect("corrupt trailing checksum must be rejected");
        assert!(matches!(err, FetchError::ChecksumMismatch));
        assert!(
            !bad_spool.exists(),
            "spool file must be removed after ChecksumMismatch"
        );

        // 2. Declared pack_len mismatch -> ChecksumMismatch and spool file deleted.
        let (valid_pack, _) = build_valid_sha1_pack(b"len-mismatch");
        let len_spool = pack_dir.join("tmp_pack_len_mismatch");
        std::fs::write(&len_spool, &valid_pack).expect("write len mismatch spool");
        let err = super::write_pack_and_index_from_file(
            &len_spool,
            valid_pack.len() + 1,
            HashKind::Sha1,
            &[],
        )
        .await
        .err()
        .expect("mismatched pack_len must fail");
        assert!(matches!(err, FetchError::ChecksumMismatch));
        assert!(
            !len_spool.exists(),
            "spool file must be removed after length mismatch"
        );

        // 3. Empty pack (pack_len == 12 + hash_len) -> Ok(None) and spool file deleted.
        let empty_pack = empty_pack_bytes();
        assert_eq!(empty_pack.len(), 12 + HashKind::Sha1.size());
        let empty_spool = pack_dir.join("tmp_pack_empty");
        std::fs::write(&empty_spool, &empty_pack).expect("write empty pack spool");
        let (keep, lock, pack_file, pin) = super::write_pack_and_index_from_file(
            &empty_spool,
            empty_pack.len(),
            HashKind::Sha1,
            &[],
        )
        .await
        .expect("empty pack should succeed as no-op");
        assert!(keep.is_none());
        assert!(lock.is_none());
        assert!(pack_file.is_none());
        assert!(pin.0.is_none());
        assert!(
            !empty_spool.exists(),
            "empty pack spool file must be cleaned up"
        );

        // 4. Too-short pack (< hash_len) -> Ok(None) and spool file deleted.
        let short_spool = pack_dir.join("tmp_pack_short");
        std::fs::write(&short_spool, b"short").expect("write short spool");
        let (keep, lock, pack_file, pin) =
            super::write_pack_and_index_from_file(&short_spool, 5, HashKind::Sha1, &[])
                .await
                .expect("short pack returns None");
        assert!(keep.is_none() && lock.is_none() && pack_file.is_none() && pin.0.is_none());
        assert!(
            !short_spool.exists(),
            "short pack spool file must be cleaned up"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn write_pack_and_index_from_file_atomic_promotion_lock_order_and_collisions() {
        use std::path::PathBuf;

        use git_internal::hash::{HashKind, set_hash_kind};

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempdir().expect("temporary Libra repository");
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        set_hash_kind(HashKind::Sha1);

        let pack_dir = repo.path().join(".libra").join("objects").join("pack");
        std::fs::create_dir_all(&pack_dir).expect("create pack dir");

        let (pack, checksum) = build_valid_sha1_pack(b"atomic-promotion-and-collision");
        let expected_pack_path = pack_dir.join(format!("pack-{checksum}.pack"));

        // 1. Atomic promotion from tmp_pack_* -> pack-{checksum}.pack + index build.
        let spool1 = pack_dir.join("tmp_pack_first");
        std::fs::write(&spool1, &pack).expect("write first spool");
        let (keep1, install1, pack_file1, pin1) =
            super::write_pack_and_index_from_file(&spool1, pack.len(), HashKind::Sha1, &[])
                .await
                .expect("atomic promotion should succeed");
        let pack_file1 = pack_file1.expect("promoted pack path");
        assert_eq!(PathBuf::from(&pack_file1), expected_pack_path);
        assert!(
            !spool1.exists(),
            "promoted spool path must no longer exist at tmp_pack_*"
        );
        assert!(expected_pack_path.is_file());
        assert_eq!(std::fs::read(&expected_pack_path).unwrap(), pack);
        assert!(
            expected_pack_path.with_extension("keep").is_file(),
            "PackPinGuard must create .keep sentinel"
        );
        super::index_received_pack(&pack_file1, HashKind::Sha1, false)
            .expect("stream-scan index build must succeed");
        assert!(expected_pack_path.with_extension("idx").is_file());

        // 2. Lock ordering: releasing install_lock while holding keep_lock must
        // still serialize a competing writer on PackKeepHold first.
        drop(install1);
        let spool2 = pack_dir.join("tmp_pack_competing");
        std::fs::write(&spool2, &pack).expect("write competing spool");
        let spool2_clone = spool2.clone();
        let pack_len = pack.len();
        let competing = tokio::spawn(async move {
            super::write_pack_and_index_from_file(&spool2_clone, pack_len, HashKind::Sha1, &[])
                .await
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !competing.is_finished(),
            "second installer must wait on PackKeepHold before PackInstallLock"
        );
        drop(pin1);
        drop(keep1);

        // 3. Idempotent collision: competing writer finishes, reuses existing
        // identical pack, and cleans up its redundant tmp_pack_* spool file.
        let (keep2, install2, pack_file2, pin2) =
            tokio::time::timeout(Duration::from_secs(5), competing)
                .await
                .expect("competing writer wakes once PackKeepHold drops")
                .expect("competing join")
                .expect("idempotent collision succeeds");
        assert_eq!(pack_file2.as_deref(), Some(pack_file1.as_str()));
        assert!(
            !spool2.exists(),
            "idempotent reuse must clean up redundant tmp_pack_* spool file"
        );
        drop(pin2);
        drop(install2);
        drop(keep2);

        // 4. Corrupt existing pack collision: reject without overwriting and clean up spool.
        let corrupt_bytes = b"corrupt-existing-pack-bytes";
        std::fs::write(&expected_pack_path, corrupt_bytes).expect("corrupt existing pack");
        let spool3 = pack_dir.join("tmp_pack_corrupt_collision");
        std::fs::write(&spool3, &pack).expect("write third spool");
        let err = super::write_pack_and_index_from_file(&spool3, pack.len(), HashKind::Sha1, &[])
            .await
            .err()
            .expect("corrupt existing pack collision must fail closed");
        assert!(
            matches!(&err, FetchError::LocalState { message } if message.contains("differs")),
            "expected LocalState collision error, got: {err:?}"
        );
        assert_eq!(
            std::fs::read(&expected_pack_path).unwrap(),
            corrupt_bytes,
            "corrupt existing pack must not be overwritten"
        );
        assert!(
            !spool3.exists(),
            "failed collision must still clean up tmp_pack_* spool file"
        );
    }

    #[test]
    fn cln07_bundle_tips_prune_wants() {
        use git_internal::hash::HashKind;

        use crate::command::bundle::bundle_uri::BundleVerification;

        let x_hex = "1111111111111111111111111111111111111111";
        let y_hex = "2222222222222222222222222222222222222222";
        let x_oid = ObjectHash::from_hex_for_kind(HashKind::Sha1, x_hex).unwrap();
        let bv = BundleVerification {
            heads: vec![("refs/heads/topic".to_string(), x_hex.to_string())],
            objects: std::collections::HashSet::from([x_oid]),
        };

        let mut want = vec![x_hex.to_string(), y_hex.to_string()];
        let mut have = Vec::new();
        super::apply_bundle_verification_to_negotiation(&mut want, &mut have, &bv, HashKind::Sha1);
        assert_eq!(want, vec![y_hex.to_string()]);
    }

    #[test]
    fn cln07_bundle_tips_extend_haves() {
        use git_internal::hash::HashKind;

        use crate::command::bundle::bundle_uri::BundleVerification;

        let x_hex = "1111111111111111111111111111111111111111";
        let y_hex = "2222222222222222222222222222222222222222";
        let x_oid = ObjectHash::from_hex_for_kind(HashKind::Sha1, x_hex).unwrap();
        let bv = BundleVerification {
            heads: vec![("refs/heads/topic".to_string(), x_hex.to_string())],
            objects: std::collections::HashSet::from([x_oid]),
        };

        let mut want = vec![x_hex.to_string(), y_hex.to_string()];
        let mut have = Vec::new();
        super::apply_bundle_verification_to_negotiation(&mut want, &mut have, &bv, HashKind::Sha1);
        assert!(
            have.contains(&x_hex.to_string()),
            "verified bundle head must be appended to have: {have:?}"
        );
    }

    #[test]
    fn cln07_pruning_does_not_rewalk() {
        use std::{
            cell::Cell,
            collections::{HashMap, HashSet},
        };

        use git_internal::{
            hash::HashKind,
            internal::object::{
                ObjectTrait, blob::Blob, commit::Commit, signature::Signature, tree::Tree,
                types::ObjectType,
            },
        };

        use crate::command::bundle::bundle_uri::{
            BundleObjectLookup, BundleVerification, verify_pack_objects_complete,
        };

        struct CountingStore {
            objects: HashMap<ObjectHash, (ObjectType, Vec<u8>)>,
            reads: Cell<usize>,
        }
        impl BundleObjectLookup for CountingStore {
            fn get_typed(&self, oid: &ObjectHash) -> Option<(ObjectType, Vec<u8>)> {
                self.reads.set(self.reads.get() + 1);
                self.objects.get(oid).cloned()
            }
            fn get_type(&self, oid: &ObjectHash) -> Option<ObjectType> {
                self.reads.set(self.reads.get() + 1);
                self.objects.get(oid).map(|(ty, _)| *ty)
            }
        }

        let blob = Blob::from_content_bytes(b"hello\n".to_vec());
        let tree =
            Tree::from_tree_items(vec![git_internal::internal::object::tree::TreeItem::new(
                git_internal::internal::object::tree::TreeItemMode::Blob,
                blob.id,
                "a.txt".to_string(),
            )])
            .unwrap();
        let author = Signature::new(
            git_internal::internal::object::signature::SignatureType::Author,
            "T".to_string(),
            "t@e".to_string(),
        );
        let committer = Signature::new(
            git_internal::internal::object::signature::SignatureType::Committer,
            "T".to_string(),
            "t@e".to_string(),
        );
        let commit = Commit::new(author, committer, tree.id, vec![], "msg");
        let commit_oid = commit.id;
        let other_hex = "3333333333333333333333333333333333333333";

        let mut map = HashMap::new();
        map.insert(blob.id, (ObjectType::Blob, blob.to_data().unwrap()));
        map.insert(tree.id, (ObjectType::Tree, tree.to_data().unwrap()));
        map.insert(commit.id, (ObjectType::Commit, commit.to_data().unwrap()));

        let store = CountingStore {
            objects: map,
            reads: Cell::new(0),
        };
        let pack_oid_slice = [blob.id, tree.id, commit_oid];
        assert!(verify_pack_objects_complete(
            &pack_oid_slice,
            &store,
            pack_oid_slice.len()
        ));
        let pack_oids = HashSet::from(pack_oid_slice);
        assert!(
            store.reads.get() > 0,
            "verification phase must read the counting store"
        );

        let bv = BundleVerification {
            heads: vec![("refs/heads/main".to_string(), commit_oid.to_string())],
            objects: pack_oids,
        };
        let reads_before_prune = store.reads.get();
        let mut want = vec![commit_oid.to_string(), other_hex.to_string()];
        let mut have = Vec::new();
        super::apply_bundle_verification_to_negotiation(&mut want, &mut have, &bv, HashKind::Sha1);
        let reads_during_prune = store.reads.get() - reads_before_prune;
        assert_eq!(
            reads_during_prune, 0,
            "want pruning must use BundleVerification set lookup without re-walking object storage"
        );
        assert_eq!(want, vec![other_hex.to_string()]);
    }

    #[tokio::test]
    async fn cln07_empty_want_returns_fetch_head_records() {
        use std::{
            collections::HashSet,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };

        use git_internal::hash::HashKind;

        use crate::command::bundle::bundle_uri::BundleVerification;

        let commit_hex = "4444444444444444444444444444444444444444";
        let commit_oid = ObjectHash::from_hex_for_kind(HashKind::Sha1, commit_hex).unwrap();
        let ref_plans = vec![super::FetchRefPlan {
            reference: libra_protocol::root_internal::new_discovered_reference(
                commit_hex.to_string(),
                "refs/heads/topic".to_string(),
            ),
            destination: "refs/remotes/origin/topic".to_string(),
            force: true,
            extra_wants: Vec::new(),
            update_tracking: true,
            explicit_destination: false,
        }];
        let tags_to_persist = vec![libra_protocol::root_internal::new_discovered_reference(
            commit_hex.to_string(),
            "refs/tags/B".to_string(),
        )];

        // Case 1: without bundle verification, transport runs and tail builds FETCH_HEAD records.
        let mut want_with_transport = vec![commit_hex.to_string()];
        let have_with_transport = Vec::new();
        let transport_called_1 = Arc::new(AtomicBool::new(false));
        let flag1 = Arc::clone(&transport_called_1);
        super::run_negotiated_transport(
            &have_with_transport,
            &want_with_transport,
            (),
            || async move {
                flag1.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("transport path succeeds");
        assert!(transport_called_1.load(Ordering::SeqCst));
        let records_with_transport = super::build_fetch_head_records(
            &ref_plans,
            &tags_to_persist,
            super::TagFetchMode::AutoFollow,
            true,
            false,
        );

        // Case 2: with complete BundleVerification, want becomes empty, transport is skipped,
        // and the shared post-fetch tail produces the exact same non-empty FETCH_HEAD records.
        let bv = BundleVerification {
            heads: vec![("refs/heads/topic".to_string(), commit_hex.to_string())],
            objects: HashSet::from([commit_oid]),
        };
        let mut have_empty_want = Vec::new();
        super::apply_bundle_verification_to_negotiation(
            &mut want_with_transport,
            &mut have_empty_want,
            &bv,
            HashKind::Sha1,
        );
        assert!(want_with_transport.is_empty());

        let transport_called_2 = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::clone(&transport_called_2);
        super::run_negotiated_transport(
            &have_empty_want,
            &want_with_transport,
            (),
            || async move {
                flag2.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("empty-want path succeeds");
        assert!(
            !transport_called_2.load(Ordering::SeqCst),
            "empty want must skip transport invocation"
        );
        let records_empty_want = super::build_fetch_head_records(
            &ref_plans,
            &tags_to_persist,
            super::TagFetchMode::AutoFollow,
            true,
            false,
        );

        assert!(!records_empty_want.is_empty());
        assert_eq!(records_empty_want, records_with_transport);
    }

    #[tokio::test]
    async fn ssh_host_key_policy_read_error_returns_error() {
        use crate::internal::config::{LocalIdentityTarget, ProtocolPolicyConfigSources};

        let dir = tempfile::tempdir().expect("tempdir");
        let missing_global = dir.path().join("missing-global.db");
        let missing_system = dir.path().join("missing-system.db");

        // 1. Missing config files across all scopes return Ok(None), NOT an error.
        let unset = super::load_ssh_host_key_checking_mode_from_sources(
            None,
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect("missing config files must resolve to None");
        assert_eq!(unset, None);

        // 2. Corrupt/unreadable local, global, and system DBs each return a typed ReadFailed error
        //    naming ssh.strictHostKeyChecking, the failing scope, and an actionable hint, without
        //    leaking the raw private path.
        let corrupt_local = dir.path().join("secret-local-dir/local.db");
        std::fs::create_dir_all(corrupt_local.parent().expect("parent")).expect("mkdir");
        std::fs::write(&corrupt_local, b"not-a-sqlite-or-redb-database").expect("corrupt local");
        let err = super::load_ssh_host_key_checking_mode_from_sources(
            None,
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&corrupt_local),
                global: Some(&missing_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect_err("corrupt local DB must fail closed");
        assert_eq!(
            err,
            super::SshHostKeyPolicyError::ReadFailed {
                scope: super::SshPolicyScope::Local
            }
        );
        let msg = err.to_string();
        assert!(msg.contains("ssh.strictHostKeyChecking"), "{msg}");
        assert!(msg.contains("local repository config"), "{msg}");
        assert!(!err.hint().is_empty(), "{msg}");
        assert!(
            !msg.contains("secret-local-dir"),
            "must not leak raw private filesystem path: {msg}"
        );

        let corrupt_global = dir.path().join("secret-global-dir/global.db");
        std::fs::create_dir_all(corrupt_global.parent().expect("parent")).expect("mkdir");
        std::fs::write(&corrupt_global, b"not-a-sqlite-or-redb-database").expect("corrupt global");
        let err = super::load_ssh_host_key_checking_mode_from_sources(
            None,
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&corrupt_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect_err("corrupt global DB must fail closed");
        assert_eq!(
            err,
            super::SshHostKeyPolicyError::ReadFailed {
                scope: super::SshPolicyScope::Global
            }
        );
        assert!(err.to_string().contains("global config"));
        assert!(!err.to_string().contains("secret-global-dir"));

        let corrupt_system = dir.path().join("secret-system-dir/system.db");
        std::fs::create_dir_all(corrupt_system.parent().expect("parent")).expect("mkdir");
        std::fs::write(&corrupt_system, b"not-a-sqlite-or-redb-database").expect("corrupt system");
        let err = super::load_ssh_host_key_checking_mode_from_sources(
            None,
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing_global),
                system: Some(&corrupt_system),
            },
        )
        .await
        .expect_err("corrupt system DB must fail closed");
        assert_eq!(
            err,
            super::SshHostKeyPolicyError::ReadFailed {
                scope: super::SshPolicyScope::System
            }
        );
        assert!(err.to_string().contains("system config"));
        assert!(!err.to_string().contains("secret-system-dir"));

        // 3. Explicit non-empty env var takes precedence over broken lower scopes, and invalid env
        //    value returns InvalidValue without echoing the raw value.
        let ok_env = super::load_ssh_host_key_checking_mode_from_sources(
            Some("YES"),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::ExplicitDb(&corrupt_local),
                global: Some(&corrupt_global),
                system: Some(&corrupt_system),
            },
        )
        .await
        .expect("explicit valid env must shadow broken lower scopes");
        assert_eq!(ok_env.as_deref(), Some("yes"));

        let bad_env = super::load_ssh_host_key_checking_mode_from_sources(
            Some("secret-invalid-token"),
            ProtocolPolicyConfigSources {
                local: LocalIdentityTarget::None,
                global: Some(&missing_global),
                system: Some(&missing_system),
            },
        )
        .await
        .expect_err("invalid env value must fail closed");
        assert_eq!(
            bad_env,
            super::SshHostKeyPolicyError::InvalidValue {
                scope: super::SshPolicyScope::Env
            }
        );
        let bad_msg = bad_env.to_string();
        assert!(bad_msg.contains("ssh.strictHostKeyChecking"), "{bad_msg}");
        assert!(
            bad_msg.contains("LIBRA_SSH_STRICT_HOST_KEY_CHECKING"),
            "{bad_msg}"
        );
        assert!(
            !bad_msg.contains("secret-invalid-token"),
            "must not echo raw config value: {bad_msg}"
        );

        // 4. Invalid values stored in local, global, and system DBs each fail closed with their
        //    exact scope.
        #[cfg(feature = "storage-sqlite")]
        {
            use crate::internal::{config::ConfigKv, db};

            for (scope, filename) in [
                (super::SshPolicyScope::Local, "invalid-local.db"),
                (super::SshPolicyScope::Global, "invalid-global.db"),
                (super::SshPolicyScope::System, "invalid-system.db"),
            ] {
                let db_path = dir.path().join(filename);
                let conn = db::create_database(db_path.to_str().expect("utf8 db path"))
                    .await
                    .expect("create sqlite db");
                ConfigKv::set_with_conn(
                    &conn,
                    super::SSH_STRICT_HOST_KEY_CHECKING_KEY,
                    "bogus-secret-val",
                    false,
                )
                .await
                .expect("seed invalid policy");
                drop(conn);

                let sources = match scope {
                    super::SshPolicyScope::Local => ProtocolPolicyConfigSources {
                        local: LocalIdentityTarget::ExplicitDb(&db_path),
                        global: Some(&missing_global),
                        system: Some(&missing_system),
                    },
                    super::SshPolicyScope::Global => ProtocolPolicyConfigSources {
                        local: LocalIdentityTarget::None,
                        global: Some(&db_path),
                        system: Some(&missing_system),
                    },
                    super::SshPolicyScope::System => ProtocolPolicyConfigSources {
                        local: LocalIdentityTarget::None,
                        global: Some(&missing_global),
                        system: Some(&db_path),
                    },
                    _ => unreachable!(),
                };
                let err = super::load_ssh_host_key_checking_mode_from_sources(None, sources)
                    .await
                    .expect_err("invalid policy value must fail closed");
                assert_eq!(err, super::SshHostKeyPolicyError::InvalidValue { scope });
                let rendered = err.to_string();
                assert!(rendered.contains("ssh.strictHostKeyChecking"), "{rendered}");
                assert!(rendered.contains(scope.label()), "{rendered}");
                assert!(!rendered.contains("bogus-secret-val"), "{rendered}");
            }
        }
    }

    #[test]
    fn ssh_policy_config_error_mapping_fetch() {
        use crate::utils::error::{CliError, StableErrorCode};

        let read_policy = super::SshHostKeyPolicyError::ReadFailed {
            scope: super::SshPolicyScope::Global,
        };
        let cli_read: CliError = FetchError::ConfigRead {
            key: read_policy.key().to_string(),
            message: read_policy.to_string(),
        }
        .into();
        assert_eq!(cli_read.stable_code(), StableErrorCode::IoReadFailed);
        assert_ne!(cli_read.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_read.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_read.message().contains("global config"));
        assert!(!cli_read.hints().is_empty());
        let json_read: serde_json::Value =
            serde_json::from_str(&cli_read.render_json()).expect("valid json");
        assert_eq!(json_read["error_code"], "LBR-IO-001");

        let invalid_policy = super::SshHostKeyPolicyError::InvalidValue {
            scope: super::SshPolicyScope::Local,
        };
        let cli_invalid: CliError = FetchError::ConfigRead {
            key: invalid_policy.key().to_string(),
            message: invalid_policy.to_string(),
        }
        .into();
        assert_eq!(
            cli_invalid.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_ne!(cli_invalid.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_invalid.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_invalid.message().contains("local repository config"));
        assert!(!cli_invalid.hints().is_empty());
        let json_invalid: serde_json::Value =
            serde_json::from_str(&cli_invalid.render_json()).expect("valid json");
        assert_eq!(json_invalid["error_code"], "LBR-CLI-002");

        // Ordinary URL error classification must remain unchanged.
        let url_err: CliError = FetchError::InvalidRemoteSpec {
            spec: "ftp://example.invalid/repo".to_string(),
            kind: RemoteSpecErrorKind::UnsupportedScheme,
            reason: "unsupported remote scheme 'ftp'".to_string(),
        }
        .into();
        assert_eq!(url_err.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    #[test]
    fn fetch_display_remote_and_json_url_redact_query_and_fragment_credentials() {
        let raw_url = "https://alice:pw-secret@example.com/org/repo.git?access_token=q-tok-123&ref=main#refresh_token=f-tok-456&state=ok";
        let expected = "https://example.com/org/repo.git?access_token=<REDACTED>&ref=main#refresh_token=<REDACTED>&state=ok";

        let display = super::format_display_remote(raw_url);
        assert_eq!(display, expected);

        let normalized = super::redact_url_credentials(raw_url);
        assert_eq!(normalized, expected);

        let result = super::FetchRepositoryResult {
            remote: "origin".to_string(),
            url: normalized,
            display_remote: Some(display),
            pack_keep_sentinel: None,
            pack_keep_lock: None,
            refs_updated: Vec::new(),
            rejected: Vec::new(),
            objects_fetched: 0,
            bytes_received: 0,
            pruned: Vec::new(),
            fetch_head_records: vec![super::FetchHeadRecord {
                oid: "1".repeat(40),
                source_ref: "refs/heads/main".to_string(),
                merge_candidate: true,
                wrote_local_ref: false,
            }],
            tracked_ref_mappings: Vec::new(),
        };
        let json = serde_json::to_string(&result).expect("serialize FetchRepositoryResult");
        for secret in ["pw-secret", "q-tok-123", "f-tok-456"] {
            assert!(!json.contains(secret), "JSON leaked {secret}: {json}");
        }
        assert!(
            json.contains(expected),
            "expected redacted URL in JSON: {json}"
        );
    }

    #[tokio::test]
    async fn resolve_configured_upload_pack_propagates_config_errors_and_handles_defaults() {
        // Explicit CLI override wins without consulting config.
        let cli = super::resolve_configured_upload_pack(
            Some("origin"),
            Some(" /opt/cli-upload-pack "),
            true,
            |_key| async { Err("must not be called".to_string()) },
        )
        .await
        .expect("CLI override must succeed");
        assert_eq!(cli.as_deref(), Some("/opt/cli-upload-pack"));

        // Missing config key falls back cleanly to default (`None`).
        let absent =
            super::resolve_configured_upload_pack(Some("origin"), None, true, |key| async move {
                assert_eq!(key, "remote.origin.uploadpack");
                Ok(None)
            })
            .await
            .expect("absent config must succeed");
        assert_eq!(absent, None);

        // Blank/whitespace config value falls back cleanly to default (`None`).
        let blank =
            super::resolve_configured_upload_pack(Some("origin"), None, true, |_key| async {
                Ok(Some("   \t  ".to_string()))
            })
            .await
            .expect("blank config must succeed");
        assert_eq!(blank, None);

        // Non-empty configured value is returned.
        let configured =
            super::resolve_configured_upload_pack(Some("upstream"), None, true, |key| async move {
                assert_eq!(key, "remote.upstream.uploadpack");
                Ok(Some(" /usr/local/bin/git-upload-pack ".to_string()))
            })
            .await
            .expect("configured uploadpack must succeed");
        assert_eq!(
            configured.as_deref(),
            Some("/usr/local/bin/git-upload-pack")
        );

        // Storage/config read error MUST propagate as `FetchError::ConfigRead` instead of being swallowed.
        let err = super::resolve_configured_upload_pack(Some("origin"), None, true, |_key| async {
            Err("database is corrupt".to_string())
        })
        .await
        .expect_err("config read error must propagate");
        match err {
            FetchError::ConfigRead { key, message } => {
                assert_eq!(key, "remote.origin.uploadpack");
                assert!(
                    message.contains("database is corrupt"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected FetchError::ConfigRead, got {other:?}"),
        }
    }

    #[test]
    fn partial_clone_rollback_guard_and_failure_surfacing() {
        use crate::storage::{ConfigBatchAppliedOp, ConfigBatchOp, ConfigEntry};

        let write_ops = vec![
            ConfigBatchOp::Set {
                key: "core.repositoryformatversion".to_string(),
                value: "1".to_string(),
                encrypted: false,
            },
            ConfigBatchOp::SetIfAbsent {
                key: "extensions.partialClone".to_string(),
                value: "origin".to_string(),
                encrypted: false,
            },
            ConfigBatchOp::Set {
                key: "remote.origin.promisor".to_string(),
                value: "true".to_string(),
                encrypted: false,
            },
            ConfigBatchOp::Set {
                key: "remote.origin.partialclonefilter".to_string(),
                value: "blob:none".to_string(),
                encrypted: false,
            },
        ];
        let applied = vec![
            ConfigBatchAppliedOp {
                applied: true,
                previous: vec![ConfigEntry {
                    key: "core.repositoryformatversion".to_string(),
                    value: "0".to_string(),
                    encrypted: false,
                }],
            },
            ConfigBatchAppliedOp {
                applied: false,
                previous: vec![ConfigEntry {
                    key: "extensions.partialClone".to_string(),
                    value: "upstream".to_string(),
                    encrypted: false,
                }],
            },
            ConfigBatchAppliedOp {
                applied: true,
                previous: Vec::new(),
            },
            ConfigBatchAppliedOp {
                applied: true,
                previous: Vec::new(),
            },
        ];

        let guard = super::build_partial_clone_rollback_guard("origin", &write_ops, applied)
            .expect("build rollback guard");
        assert_eq!(
            guard.written_keys,
            vec![
                "core.repositoryformatversion".to_string(),
                "remote.origin.promisor".to_string(),
                "remote.origin.partialclonefilter".to_string(),
            ],
            "SetIfAbsent no-op must be omitted from rollback written_keys"
        );
        assert!(matches!(
            guard.ops.as_slice(),
            [
                ConfigBatchOp::RestoreIfEq {
                    expected_key: k0,
                    expected_value: v0,
                    expected_encrypted: false,
                    restore_entries: r0,
                },
                ConfigBatchOp::RestoreIfEq {
                    expected_key: k1,
                    expected_value: v1,
                    expected_encrypted: false,
                    restore_entries: r1,
                },
                ConfigBatchOp::RestoreIfEq {
                    expected_key: k2,
                    expected_value: v2,
                    expected_encrypted: false,
                    restore_entries: r2,
                },
            ] if k0 == "core.repositoryformatversion"
                && v0 == "1"
                && r0.len() == 1
                && r0[0].value == "0"
                && k1 == "remote.origin.promisor"
                && v1 == "true"
                && r1.is_empty()
                && k2 == "remote.origin.partialclonefilter"
                && v2 == "blob:none"
                && r2.is_empty()
        ));

        let combined = super::combine_partial_clone_rollback_result(
            &guard,
            FetchError::RefUpdateRejected {
                message: "non-fast-forward".to_string(),
            },
            Err("disk read-only".to_string()),
        );
        let display = combined.to_string();
        assert!(
            display.contains("non-fast-forward")
                && display.contains("roll back")
                && display.contains("disk read-only"),
            "combined rollback failure must retain both causes: {display}"
        );

        let cli = crate::utils::error::CliError::from(combined);
        assert_eq!(
            cli.stable_code(),
            crate::utils::error::StableErrorCode::IoWriteFailed
        );
        assert_eq!(cli.stable_code().as_str(), "LBR-IO-002");
        let hint = cli.hints()[0].as_str();
        assert!(
            hint.contains("remote.origin.promisor")
                && hint.contains("remote.origin.partialclonefilter")
                && hint.contains("libra config --list --local"),
            "repair hint must name written keys and repair command: {hint}"
        );
    }

    #[test]
    fn lazy_object_probe_propagates_storage_errors_with_context() {
        let oid = ObjectHash::from_bytes(&[0x42; 20]).unwrap();
        assert!(
            super::check_lazy_fetched_object_present("origin", &oid, Ok(true))
                .expect("present object should return true")
        );
        assert!(
            !super::check_lazy_fetched_object_present("origin", &oid, Ok(false))
                .expect("missing object should return false")
        );

        let io_err = super::check_lazy_fetched_object_present(
            "origin",
            &oid,
            Err(git_internal::errors::GitError::IOError(
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
            )),
        )
        .expect_err("I/O error must propagate as LazyObjectProbe");
        let io_msg = io_err.to_string();
        assert!(
            io_msg.contains("origin") && io_msg.contains(&oid.to_string()),
            "error must retain remote and oid context: {io_msg}"
        );
        assert_eq!(
            crate::utils::error::CliError::from(io_err).stable_code(),
            crate::utils::error::StableErrorCode::IoReadFailed
        );

        let corrupt_err = super::check_lazy_fetched_object_present(
            "upstream",
            &oid,
            Err(git_internal::errors::GitError::InvalidObjectInfo(
                "corrupt loose header".to_string(),
            )),
        )
        .expect_err("corrupt object probe error must propagate as LazyObjectProbe");
        assert_eq!(
            crate::utils::error::CliError::from(corrupt_err).stable_code(),
            crate::utils::error::StableErrorCode::RepoCorrupt
        );
    }
}
