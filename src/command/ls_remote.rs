//! Implements `ls-remote` to list refs advertised by a remote repository.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use bytes::Bytes;
use clap::Parser;
use git_internal::errors::GitError;
use path_absolutize::Absolutize;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use crate::{
    command::fetch::{RemoteClient, is_pkt_line_io_error, resolve_remote_default_branch},
    git_protocol::{
        PKT_LINE_PROTOCOL_ERROR_PREFIX, ServiceType::UploadPack, decode_pkt_line_header,
        pkt_frame_payload_len,
    },
    internal::{
        config::ConfigKv,
        protocol::{
            DiscRef, DiscoveryResult, parse_discovered_references, ssh_client::is_ssh_spec,
        },
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

/// Maximum pkt-line advertisement bytes accepted from a local `--upload-pack` helper (16 MiB).
const UPLOAD_PACK_ADVERTISEMENT_LIMIT: usize = 16 * 1024 * 1024;

/// Maximum consecutive idle wait for advertisement bytes from a local `--upload-pack` helper.
const UPLOAD_PACK_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

#[path = "ls_remote_filter.rs"]
mod ls_remote_filter;
#[path = "ls_remote_redaction.rs"]
mod ls_remote_redaction;
#[cfg(test)]
#[path = "ls_remote_tests.rs"]
mod ls_remote_tests;

use ls_remote_filter::{compile_patterns, include_reference, sort_entries};
use ls_remote_redaction::{
    sanitize_discovery_error, sanitize_remote_error_reason, visible_remote_display,
    visible_remote_url,
};

const LS_REMOTE_EXAMPLES: &str = "\
EXAMPLES:
    libra ls-remote origin                          List all refs on a configured remote
    libra ls-remote https://example.com/repo.git    List all refs on a remote URL (no remote setup)
    libra ls-remote --get-url origin                Resolve a remote URL without contacting it
    libra ls-remote --heads origin main             List only branch heads matching `main`
    libra ls-remote --exit-code origin main         Exit 2 when no refs match
    libra ls-remote --symref origin                 Show symbolic-ref targets (e.g. HEAD)
    libra --json ls-remote --tags origin            Structured JSON output for agents (tags only)";

#[derive(Parser, Debug)]
#[command(after_help = LS_REMOTE_EXAMPLES)]
pub struct LsRemoteArgs {
    /// Show only branch refs (refs/heads/)
    #[clap(long)]
    pub heads: bool,

    /// Show only tag refs (refs/tags/)
    #[clap(long, short = 't')]
    pub tags: bool,

    /// Do not show HEAD or peeled tag refs (refs ending in ^{})
    #[clap(long)]
    pub refs: bool,

    /// Expand the remote URL and exit without contacting the remote
    #[clap(long)]
    pub get_url: bool,

    /// Exit with status 2 when no refs match
    #[clap(long = "exit-code")]
    pub exit_code: bool,

    /// Sort refs by key: refname, -refname, version:refname, or -version:refname
    #[clap(long, value_name = "KEY")]
    pub sort: Option<String>,

    /// Show the targets of symbolic refs advertised by the remote (e.g.
    /// `ref: refs/heads/main\tHEAD`)
    #[clap(long)]
    pub symref: bool,

    /// Program path used instead of built-in upload-pack for local repositories
    /// (executed directly as `[program, <repo_path>]`, not via a shell)
    #[clap(long = "upload-pack", value_name = "EXEC")]
    pub upload_pack: Option<String>,

    /// Remote name, URL, or local repository path (defaults to the sole
    /// configured remote or `origin`)
    pub repository: Option<String>,

    /// Optional ref patterns. Plain names match full refs or path components.
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct LsRemoteEntry {
    hash: String,
    refname: String,
}

/// A symbolic ref advertised by the remote: `name` (e.g. `HEAD`) points at
/// `target` (e.g. `refs/heads/main`).
#[derive(Debug, Clone, Serialize)]
struct LsRemoteSymref {
    name: String,
    target: String,
}

#[derive(Debug, Clone, Serialize)]
struct LsRemoteOutput {
    remote: String,
    url: String,
    heads_only: bool,
    tags_only: bool,
    refs_only: bool,
    get_url: bool,
    exit_code: bool,
    sort: Option<String>,
    patterns: Vec<String>,
    entries: Vec<LsRemoteEntry>,
    /// Symbolic-ref targets, populated only with `--symref`. Prefer advertised
    /// `symref=` capabilities; when they are absent, a visible HEAD may be
    /// derived from advertised branch tips (notably for local Libra sources).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    symrefs: Vec<LsRemoteSymref>,
    /// True when the repository argument was omitted and resolved via the
    /// default remote rule (controls stderr `From <url>` emission).
    #[serde(skip)]
    defaulted_repository: bool,
}

/// Parse `symref=<from>:<to>` capability tokens advertised by `git-upload-pack`
/// into `(name, target)` pairs (e.g. `symref=HEAD:refs/heads/main` →
/// `("HEAD", "refs/heads/main")`). Capabilities without a `symref=` prefix or a
/// well-formed `from:to` body are ignored.
fn parse_symrefs(capabilities: &[String]) -> Vec<LsRemoteSymref> {
    capabilities
        .iter()
        .filter_map(|cap| {
            let body = cap.strip_prefix("symref=")?;
            let (name, target) = body.split_once(':')?;
            if name.is_empty() || target.is_empty() {
                return None;
            }
            Some(LsRemoteSymref {
                name: name.to_string(),
                target: target.to_string(),
            })
        })
        .collect()
}

/// Resolve the symbolic refs to surface for `--symref`: parse the remote's
/// advertised `symref=` capabilities (e.g. `symref=HEAD:refs/heads/main`) and
/// keep only those whose `name` survives the active ref filters. Returns empty
/// when `--symref` was not requested. When a transport has no `symref=`
/// capability (notably a local Libra source), derive HEAD from the advertised
/// HEAD and branch tips with the same deterministic resolver used by fetch.
fn resolve_output_symrefs(
    capabilities: &[String],
    entries: &[LsRemoteEntry],
    discovered: &[DiscRef],
    want: bool,
) -> Vec<LsRemoteSymref> {
    if !want {
        return Vec::new();
    }
    let parsed = parse_symrefs(capabilities)
        .into_iter()
        .filter(|symref| entries.iter().any(|entry| entry.refname == symref.name))
        .collect::<Vec<_>>();
    if !parsed.is_empty() {
        return parsed;
    }
    if !entries.iter().any(|entry| entry.refname == "HEAD") {
        return Vec::new();
    }
    let remote_head = discovered
        .iter()
        .find(|reference| reference.name() == "HEAD");
    let heads = discovered
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect::<Vec<_>>();
    resolve_remote_default_branch(capabilities, &heads, remote_head)
        .map(|branch| {
            vec![LsRemoteSymref {
                name: "HEAD".to_string(),
                target: format!("refs/heads/{branch}"),
            }]
        })
        .unwrap_or_default()
}

#[derive(thiserror::Error, Debug)]
enum LsRemoteError {
    #[error("failed to read remote configuration: {0}")]
    ConfigRead(String),
    #[error("{0}")]
    SshHostKeyPolicy(#[from] crate::command::fetch::SshHostKeyPolicyError),
    #[error("No remote configured to list refs from.")]
    NoRemoteConfigured,
    #[error("invalid remote '{spec}': {reason}")]
    InvalidRemote { spec: String, reason: String },
    #[error("invalid ref pattern '{pattern}': {reason}")]
    InvalidPattern { pattern: String, reason: String },
    #[error("unsupported ls-remote sort key '{0}'")]
    UnsupportedSortKey(String),
    #[error("{0}")]
    InvalidUploadPack(String),
    #[error("failed to discover references from '{remote}': {source}")]
    Discovery { remote: String, source: GitError },
}

impl From<LsRemoteError> for CliError {
    fn from(error: LsRemoteError) -> Self {
        match &error {
            LsRemoteError::ConfigRead(_) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            LsRemoteError::SshHostKeyPolicy(policy) => policy.to_cli_error(),
            LsRemoteError::NoRemoteConfigured => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            LsRemoteError::InvalidRemote { .. } | LsRemoteError::InvalidPattern { .. } => {
                CliError::command_usage(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra remote -v' to inspect configured remotes")
            }
            LsRemoteError::UnsupportedSortKey(_) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use '--sort=refname' or '--sort=version:refname'."),
            LsRemoteError::InvalidUploadPack(_) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            LsRemoteError::Discovery { source, .. } => match source {
                GitError::UnAuthorized(_) => CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::AuthPermissionDenied)
                    .with_hint("check SSH key / HTTP credentials and repository access rights"),
                GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) => {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkProtocol)
                        .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
                }
                GitError::NetworkError(detail)
                    if crate::internal::protocol::is_protocol_v2_unsupported(detail) =>
                {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkProtocol)
                        .with_hint(crate::internal::protocol::PROTOCOL_V2_UNSUPPORTED_HINT)
                }
                GitError::IOError(source)
                    if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(source) =>
                {
                    CliError::fatal(source.to_string())
                        .with_stable_code(StableErrorCode::AuthPermissionDenied)
                        .with_hint(crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_HINT)
                }
                GitError::IOError(source)
                    if let Some(failure) =
                        crate::internal::protocol::ssh_client::ssh_connection_failed(source) =>
                {
                    CliError::fatal(failure.to_string())
                        .with_stable_code(StableErrorCode::NetworkUnavailable)
                        .with_hint(libra_protocol::root_internal::ssh_connection_failed_hint(failure))
                }
                GitError::IOError(source) if is_pkt_line_io_error(source) => {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkProtocol)
                        .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
                }
                GitError::NetworkError(_) | GitError::IOError(_) => {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::NetworkUnavailable)
                        .with_hint("check the remote URL and network connectivity")
                }
                _ => CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol),
            },
        }
    }
}

pub async fn execute_safe(args: LsRemoteArgs, output: &OutputConfig) -> CliResult<()> {
    let data = run_ls_remote(args, output).await.map_err(CliError::from)?;
    render_ls_remote_output(&data, output)?;
    if data.exit_code && !data.get_url && data.entries.is_empty() {
        return Err(CliError::silent_exit(2));
    }
    Ok(())
}

async fn run_ls_remote(
    args: LsRemoteArgs,
    output: &OutputConfig,
) -> Result<LsRemoteOutput, LsRemoteError> {
    let defaulted_repository = args.repository.is_none();
    let (remote_display, remote_url, remote_name) = match args.repository.as_deref() {
        Some(repository) => resolve_remote(repository).await?,
        None => resolve_default_remote().await?,
    };
    let visible_remote = visible_remote_display(&remote_display, remote_name.as_deref());
    if args.get_url {
        return Ok(LsRemoteOutput {
            remote: visible_remote,
            url: visible_remote_url(&remote_url),
            heads_only: args.heads,
            tags_only: args.tags,
            refs_only: args.refs,
            get_url: true,
            exit_code: args.exit_code,
            sort: args.sort,
            patterns: args.patterns,
            entries: Vec::new(),
            symrefs: Vec::new(),
            defaulted_repository,
        });
    }

    let discovery = if let Some(program) = args.upload_pack.as_deref() {
        discover_via_local_upload_pack(program, &remote_url, &visible_remote).await?
    } else {
        let host_key_confirmation =
            crate::internal::protocol::ssh_client::host_key_confirmation_for_output(output);
        let aliased_spec = resolve_missing_dot_git_libra_alias(&remote_url);
        let client_spec = aliased_spec.as_deref().unwrap_or(&remote_url);
        let client = RemoteClient::from_spec_with_remote_and_confirmation(
            client_spec,
            remote_name.as_deref(),
            host_key_confirmation,
        )
        .await
        .map_err(|err| match err {
            crate::command::fetch::RemoteClientInitError::SshHostKeyPolicy(policy) => {
                LsRemoteError::SshHostKeyPolicy(policy)
            }
            crate::command::fetch::RemoteClientInitError::InvalidSpec(reason) => {
                LsRemoteError::InvalidRemote {
                    spec: visible_remote.clone(),
                    reason: sanitize_remote_error_reason(&reason, &remote_url),
                }
            }
        })?;
        client
            .discovery_reference(UploadPack)
            .await
            .map_err(|source| {
                let source = match &source {
                    GitError::IOError(error)
                        if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(error)
                            || crate::internal::protocol::ssh_client::is_ssh_connection_failed(error) =>
                    {
                        source
                    }
                    _ => sanitize_discovery_error(source, &remote_url),
                };
                LsRemoteError::Discovery {
                    remote: visible_remote.clone(),
                    source,
                }
            })?
    };
    let patterns = compile_patterns(&args.patterns)?;
    let mut entries: Vec<LsRemoteEntry> = discovery
        .refs
        .iter()
        .filter(|reference| include_reference(reference, &args, &patterns))
        .map(|reference| LsRemoteEntry {
            hash: reference.hash().to_string(),
            refname: reference.name().to_string(),
        })
        .collect();
    sort_entries(&mut entries, args.sort.as_deref())?;

    let symrefs = resolve_output_symrefs(
        &discovery.capabilities,
        &entries,
        &discovery.refs,
        args.symref,
    );

    Ok(LsRemoteOutput {
        remote: visible_remote,
        url: visible_remote_url(&remote_url),
        heads_only: args.heads,
        tags_only: args.tags,
        refs_only: args.refs,
        get_url: false,
        exit_code: args.exit_code,
        sort: args.sort,
        patterns: args.patterns,
        entries,
        symrefs,
        defaulted_repository,
    })
}

async fn resolve_default_remote() -> Result<(String, String, Option<String>), LsRemoteError> {
    if util::try_get_storage_path(None).is_err() {
        return Err(LsRemoteError::NoRemoteConfigured);
    }

    let remotes = ConfigKv::all_remote_configs()
        .await
        .map_err(|error| LsRemoteError::ConfigRead(error.to_string()))?;
    if remotes.len() == 1 {
        let remote = remotes
            .into_iter()
            .next()
            .ok_or(LsRemoteError::NoRemoteConfigured)?;
        return Ok((remote.name.clone(), remote.url, Some(remote.name)));
    }
    if let Some(origin) = remotes.into_iter().find(|remote| remote.name == "origin") {
        return Ok((origin.name.clone(), origin.url, Some(origin.name)));
    }
    Err(LsRemoteError::NoRemoteConfigured)
}

async fn resolve_remote(
    repository: &str,
) -> Result<(String, String, Option<String>), LsRemoteError> {
    if is_unambiguous_direct_remote_spec(repository) {
        return Ok((repository.to_string(), repository.to_string(), None));
    }

    if util::try_get_storage_path(None).is_ok() {
        let configured = ConfigKv::remote_config(repository)
            .await
            .map_err(|error| LsRemoteError::ConfigRead(error.to_string()))?;
        if let Some(remote) = configured {
            return Ok((remote.name.clone(), remote.url, Some(remote.name)));
        }
    }

    Ok((repository.to_string(), repository.to_string(), None))
}

fn is_unambiguous_direct_remote_spec(repository: &str) -> bool {
    if crate::internal::protocol::allow_policy::is_ext_spec(repository)
        || is_ssh_spec(repository)
        || Url::parse(repository).is_ok()
    {
        return true;
    }

    let path = Path::new(repository);
    path.is_absolute()
        || repository.starts_with("./")
        || repository.starts_with("../")
        || repository.starts_with(".\\")
        || repository.starts_with("..\\")
}

/// Return `true` for a Windows drive-rooted local path such as `C:\repo` or
/// `C:/repo`. `Url::parse` otherwise accepts the drive letter as a URL scheme.
#[cfg(windows)]
fn is_windows_drive_path(spec: &str) -> bool {
    let bytes = spec.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

#[cfg(not(windows))]
fn is_windows_drive_path(_spec: &str) -> bool {
    false
}

/// Resolve a remote specification to an absolute local directory path for
/// `--upload-pack`. Network URLs (SSH, HTTP(S), Git, etc.) and bundle files are
/// rejected with `InvalidUploadPack` (exit 129, `LBR-CLI-002`).
fn resolve_local_upload_pack_target(
    remote_url: &str,
    visible_remote: &str,
) -> Result<PathBuf, LsRemoteError> {
    let local_path =
        if is_windows_drive_path(remote_url) || (cfg!(windows) && remote_url.starts_with("\\\\")) {
            PathBuf::from(remote_url)
        } else if is_ssh_spec(remote_url) {
            return Err(LsRemoteError::InvalidUploadPack(
                "--upload-pack is only supported for local repositories".to_string(),
            ));
        } else if let Ok(url) = Url::parse(remote_url) {
            if url.scheme() != "file" {
                return Err(LsRemoteError::InvalidUploadPack(
                    "--upload-pack is only supported for local repositories".to_string(),
                ));
            }
            url.to_file_path()
                .map_err(|()| LsRemoteError::InvalidRemote {
                    spec: visible_remote.to_string(),
                    reason: "invalid file:// repository URL".to_string(),
                })?
        } else {
            PathBuf::from(remote_url)
        };

    if local_path.is_file() {
        return Err(LsRemoteError::InvalidUploadPack(
            "--upload-pack is only supported for local repositories".to_string(),
        ));
    }

    if let Ok(canon) = std::fs::canonicalize(&local_path) {
        return Ok(canon);
    }
    let abs = local_path
        .absolutize()
        .map(|p| p.into_owned())
        .map_err(|err| LsRemoteError::InvalidRemote {
            spec: visible_remote.to_string(),
            reason: format!("failed to resolve local repository path: {err}"),
        })?;
    Ok(abs)
}

/// Rewrite a plain local `<dir>/.git` path to `<dir>` exclusively for
/// `ls-remote` (without `--upload-pack`) when `<dir>/.git` does not exist
/// (`symlink_metadata` fails with `NotFound`, so existing dirs and dangling
/// symlinks are left untouched) and `<dir>` contains a sibling Libra store
/// (`.libra/libra.db` or redb storage markers).
///
/// The original URL is preserved for `From <url>`, `--get-url`, `--json`, and
/// diagnostic messages (ADR-I1044-03).
fn resolve_missing_dot_git_libra_alias(spec: &str) -> Option<String> {
    let is_windows_local_path =
        is_windows_drive_path(spec) || (cfg!(windows) && spec.starts_with("\\\\"));
    if crate::internal::protocol::allow_policy::is_ext_spec(spec)
        || (!is_windows_local_path && (is_ssh_spec(spec) || Url::parse(spec).is_ok()))
    {
        return None;
    }

    let trimmed = if cfg!(windows) {
        spec.trim_end_matches(['/', '\\'])
    } else {
        spec.trim_end_matches('/')
    };
    let path = Path::new(trimmed);
    if path.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return None;
    }

    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => return None,
    };

    let libra_dir = parent.join(util::ROOT_DIR);
    let has_libra_repo = libra_dir.join(util::DATABASE).try_exists().unwrap_or(false)
        || crate::storage::runtime::has_redb_storage_markers(&libra_dir);
    if !has_libra_repo {
        return None;
    }

    Some(parent.to_string_lossy().into_owned())
}

async fn reap_upload_pack_child(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Discover references by invoking a local `--upload-pack=<program>` executable
/// directly as `[program, <absolute_repo_path>]` (no shell), writing pkt-line
/// flush `0000` and closing stdin before reading up to
/// [`UPLOAD_PACK_ADVERTISEMENT_LIMIT`] bytes of pkt-line advertisement, with a
/// [`UPLOAD_PACK_IDLE_TIMEOUT`] consecutive read-idle deadline. Any limit
/// overrun, malformed pkt-line header, I/O error, or idle timeout kills and
/// waits the spawned helper before returning.
async fn discover_via_local_upload_pack(
    program: &str,
    remote_url: &str,
    visible_remote: &str,
) -> Result<DiscoveryResult, LsRemoteError> {
    if program.is_empty() || program.starts_with('-') {
        return Err(LsRemoteError::InvalidUploadPack(
            "--upload-pack program path must be non-empty and must not start with '-'".to_string(),
        ));
    }

    let target_path = resolve_local_upload_pack_target(remote_url, visible_remote)?;

    #[cfg(windows)]
    let mut command = {
        let resolved = crate::utils::command_line::resolve_windows_executable(program)
            .unwrap_or_else(|| PathBuf::from(program));
        let args = vec![target_path.to_string_lossy().into_owned()];
        let mut command =
            match libra_core::utils::windows_hooks::windows_hook_command(&resolved, &args) {
                Ok(plan) => {
                    let mut command = tokio::process::Command::new(&plan.program);
                    plan.configure_std_command(command.as_std_mut());
                    command
                }
                Err(_) => {
                    let mut command = tokio::process::Command::new(&resolved);
                    command.arg(&target_path);
                    command
                }
            };
        command.creation_flags(crate::utils::windows_process::CREATE_SUSPENDED_NO_WINDOW);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = tokio::process::Command::new(program);
        command.arg(&target_path);
        command
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn().map_err(|err| LsRemoteError::Discovery {
        remote: visible_remote.to_string(),
        source: GitError::IOError(err),
    })?;
    #[cfg(windows)]
    let _job = match child
        .id()
        .ok_or_else(|| io::Error::other("upload-pack helper has no process id"))
        .and_then(crate::utils::windows_process::CaptureJob::attach_and_resume)
    {
        Ok(job) => job,
        Err(err) => {
            reap_upload_pack_child(&mut child).await;
            return Err(LsRemoteError::Discovery {
                remote: visible_remote.to_string(),
                source: GitError::IOError(err),
            });
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(b"0000").await;
        if let Err(err) = write_res
            && err.kind() != io::ErrorKind::BrokenPipe
        {
            reap_upload_pack_child(&mut child).await;
            return Err(LsRemoteError::Discovery {
                remote: visible_remote.to_string(),
                source: GitError::IOError(err),
            });
        }
        let _ = stdin.shutdown().await;
    }

    let Some(mut stdout) = child.stdout.take() else {
        reap_upload_pack_child(&mut child).await;
        return Err(LsRemoteError::Discovery {
            remote: visible_remote.to_string(),
            source: GitError::IOError(io::Error::other("upload-pack stdout pipe unavailable")),
        });
    };

    let mut advertisement = Vec::new();
    let mut next_frame_offset: usize = 0;
    let mut chunk = [0u8; 8192];
    loop {
        let n = match tokio::time::timeout(UPLOAD_PACK_IDLE_TIMEOUT, stdout.read(&mut chunk)).await
        {
            Ok(Ok(n)) => n,
            Ok(Err(err)) => {
                drop(stdout);
                reap_upload_pack_child(&mut child).await;
                return Err(LsRemoteError::Discovery {
                    remote: visible_remote.to_string(),
                    source: GitError::IOError(err),
                });
            }
            Err(_elapsed) => {
                drop(stdout);
                reap_upload_pack_child(&mut child).await;
                return Err(LsRemoteError::Discovery {
                    remote: visible_remote.to_string(),
                    source: GitError::NetworkError(format!(
                        "{PKT_LINE_PROTOCOL_ERROR_PREFIX}upload-pack helper timed out after {}s without sending advertisement bytes",
                        UPLOAD_PACK_IDLE_TIMEOUT.as_secs()
                    )),
                });
            }
        };
        if n == 0 {
            break;
        }
        if advertisement.len().saturating_add(n) > UPLOAD_PACK_ADVERTISEMENT_LIMIT {
            drop(stdout);
            reap_upload_pack_child(&mut child).await;
            return Err(LsRemoteError::Discovery {
                remote: visible_remote.to_string(),
                source: GitError::NetworkError(format!(
                    "{PKT_LINE_PROTOCOL_ERROR_PREFIX}upload-pack advertisement exceeded {UPLOAD_PACK_ADVERTISEMENT_LIMIT} bytes"
                )),
            });
        }
        advertisement.extend_from_slice(&chunk[..n]);

        while advertisement.len().saturating_sub(next_frame_offset) >= 4 {
            let header = [
                advertisement[next_frame_offset],
                advertisement[next_frame_offset + 1],
                advertisement[next_frame_offset + 2],
                advertisement[next_frame_offset + 3],
            ];
            let frame_len = match decode_pkt_line_header(&header)
                .and_then(|len| pkt_frame_payload_len(len).map(|_| len).map_err(Into::into))
            {
                Ok(0) => 4usize,
                Ok(len) => len as usize,
                Err(err) => {
                    drop(stdout);
                    reap_upload_pack_child(&mut child).await;
                    return Err(LsRemoteError::Discovery {
                        remote: visible_remote.to_string(),
                        source: GitError::NetworkError(err.to_string()),
                    });
                }
            };
            next_frame_offset = next_frame_offset.saturating_add(frame_len);
        }
    }
    drop(stdout);

    let status = match tokio::time::timeout(UPLOAD_PACK_IDLE_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            reap_upload_pack_child(&mut child).await;
            return Err(LsRemoteError::Discovery {
                remote: visible_remote.to_string(),
                source: GitError::IOError(err),
            });
        }
        Err(_elapsed) => {
            reap_upload_pack_child(&mut child).await;
            return Err(LsRemoteError::Discovery {
                remote: visible_remote.to_string(),
                source: GitError::NetworkError(format!(
                    "{PKT_LINE_PROTOCOL_ERROR_PREFIX}upload-pack helper timed out after closing stdout"
                )),
            });
        }
    };
    if !status.success() {
        return Err(LsRemoteError::Discovery {
            remote: visible_remote.to_string(),
            source: GitError::IOError(io::Error::other(format!(
                "upload-pack helper '{program}' exited with {status}"
            ))),
        });
    }

    parse_discovered_references(Bytes::from(advertisement), UploadPack).map_err(|err| {
        let wrapped = match err {
            GitError::NetworkError(detail)
                if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) =>
            {
                GitError::NetworkError(detail)
            }
            GitError::NetworkError(detail) => {
                GitError::NetworkError(format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}{detail}"))
            }
            other => GitError::NetworkError(format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}{other}")),
        };
        LsRemoteError::Discovery {
            remote: visible_remote.to_string(),
            source: wrapped,
        }
    })
}

fn render_ls_remote_output(data: &LsRemoteOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        emit_json_data("ls-remote", data, output)
    } else if output.quiet {
        Ok(())
    } else if data.get_url {
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        writeln!(writer, "{}", data.url)
            .map_err(|error| CliError::io(format!("failed to write ls-remote URL: {error}")))
    } else {
        if data.defaulted_repository {
            let stderr = std::io::stderr();
            let mut err_writer = stderr.lock();
            writeln!(err_writer, "From {}", data.url).map_err(|error| {
                CliError::io(format!("failed to write ls-remote header: {error}"))
            })?;
        }
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        write_ref_lines(&mut writer, data)
            .map_err(|error| CliError::io(format!("failed to write ls-remote output: {error}")))
    }
}

/// Write the human-readable `<oid>\t<name>` ref lines, emitting a
/// `ref: <target>\t<name>` line immediately before a symref's own OID line
/// (matching `git ls-remote --symref`). Generic over the writer so the exact
/// line layout — including symref placement — is unit-testable.
fn write_ref_lines<W: Write>(writer: &mut W, data: &LsRemoteOutput) -> std::io::Result<()> {
    for entry in &data.entries {
        if let Some(symref) = data.symrefs.iter().find(|s| s.name == entry.refname) {
            writeln!(writer, "ref: {}\t{}", symref.target, symref.name)?;
        }
        writeln!(writer, "{}\t{}", entry.hash, entry.refname)?;
    }
    Ok(())
}

#[cfg(test)]
mod pkt_line_boundary_tests {
    use std::{
        fmt, io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Router,
        body::{Body, Bytes, to_bytes},
        extract::State,
        http::{Request, StatusCode},
        response::Response,
    };
    use clap::Parser;
    use git_internal::errors::GitError;
    use serial_test::serial;
    use tempfile::tempdir;
    use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

    use super::{LsRemoteArgs, LsRemoteError};
    use crate::{
        command::{
            clone::{self, CloneArgs, CloneError},
            fetch::{self, FetchArgs, FetchError},
            pull::{self, PullArgs, PullError},
        },
        git_protocol::{
            PKT_LINE_PROTOCOL_ERROR_PREFIX, ServiceType::UploadPack, add_pkt_line_string,
            read_pkt_line,
        },
        internal::{
            config::ConfigKv,
            protocol::{PROTOCOL_V2_UNSUPPORTED_MESSAGE, parse_discovered_references},
        },
        utils::{
            error::{CliError, StableErrorCode},
            output::OutputConfig,
            test::{ChangeDirGuard, setup_with_new_libra_in},
        },
    };

    const PROTOCOL_HINT: &str =
        "check that the remote serves Git data and that a proxy has not altered the response";
    const NETWORK_HINT: &str = "check network connectivity and retry";

    #[derive(Clone, Copy, Debug)]
    enum Boundary {
        LsRemote,
        CloneDiscovery,
        CloneObjects,
        ClonePacket,
        FetchObjects,
        FetchPacket,
        PullDiscovery,
        PullObjects,
        PullPacket,
    }
    const ALL: [Boundary; 9] = [
        Boundary::LsRemote,
        Boundary::CloneDiscovery,
        Boundary::CloneObjects,
        Boundary::ClonePacket,
        Boundary::FetchObjects,
        Boundary::FetchPacket,
        Boundary::PullDiscovery,
        Boundary::PullObjects,
        Boundary::PullPacket,
    ];

    fn discovery_boundary(boundary: Boundary, remote: &str, source: GitError) -> CliError {
        match boundary {
            Boundary::LsRemote => LsRemoteError::Discovery {
                remote: remote.to_string(),
                source,
            }
            .into(),
            Boundary::CloneDiscovery => CloneError::DiscoverRemote {
                source: FetchError::Discovery {
                    remote: remote.to_string(),
                    source,
                },
            }
            .into(),
            Boundary::PullDiscovery => PullError::Fetch(FetchError::Discovery {
                remote: remote.to_string(),
                source,
            })
            .into(),
            _ => panic!("not a discovery boundary: {boundary:?}"),
        }
    }

    fn io_boundary(boundary: Boundary, remote: &str, source: io::Error) -> CliError {
        match boundary {
            Boundary::LsRemote | Boundary::CloneDiscovery | Boundary::PullDiscovery => {
                discovery_boundary(boundary, remote, GitError::IOError(source))
            }
            Boundary::CloneObjects => CloneError::FetchFailed {
                source: FetchError::FetchObjects {
                    remote: remote.to_string(),
                    source,
                },
            }
            .into(),
            Boundary::ClonePacket => CloneError::FetchFailed {
                source: FetchError::PacketRead { source },
            }
            .into(),
            Boundary::FetchObjects => FetchError::FetchObjects {
                remote: remote.to_string(),
                source,
            }
            .into(),
            Boundary::FetchPacket => FetchError::PacketRead { source }.into(),
            Boundary::PullObjects => PullError::Fetch(FetchError::FetchObjects {
                remote: remote.to_string(),
                source,
            })
            .into(),
            Boundary::PullPacket => PullError::Fetch(FetchError::PacketRead { source }).into(),
        }
    }

    fn is_discovery(boundary: Boundary) -> bool {
        matches!(
            boundary,
            Boundary::LsRemote | Boundary::CloneDiscovery | Boundary::PullDiscovery
        )
    }

    fn parser_error(boundary: Boundary, remote: &str, wire: &[u8]) -> CliError {
        if is_discovery(boundary) {
            discovery_boundary(
                boundary,
                remote,
                parse_discovered_references(Bytes::copy_from_slice(wire), UploadPack)
                    .expect_err("malformed advertisement must fail in the parser"),
            )
        } else {
            let source = read_pkt_line(&mut Bytes::copy_from_slice(wire))
                .expect_err("malformed frame must fail in the parser");
            io_boundary(
                boundary,
                remote,
                io::Error::new(io::ErrorKind::InvalidData, source),
            )
        }
    }

    fn assert_protocol(boundary: Boundary, error: &CliError) {
        assert_eq!(
            error.stable_code(),
            StableErrorCode::NetworkProtocol,
            "{boundary:?}: {error:?}"
        );
        assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
        assert_eq!(error.stable_code().exit_code().as_i32(), 128);
        let expected = if matches!(boundary, Boundary::FetchPacket | Boundary::PullPacket) {
            Vec::new()
        } else {
            vec![PROTOCOL_HINT]
        };
        assert_eq!(
            error
                .hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            expected,
            "{boundary:?}"
        );
        if matches!(
            boundary,
            Boundary::PullDiscovery | Boundary::PullObjects | Boundary::PullPacket
        ) {
            assert_eq!(
                error.details().get("phase"),
                Some(&serde_json::json!("fetch"))
            );
        }
    }

    fn marker_cases(boundaries: &[Boundary], remote: &str) {
        for &boundary in boundaries {
            for wire in [b"0001".as_slice(), b"0", b"0008abc", b"SECR", b"\xff000"] {
                assert_protocol(boundary, &parser_error(boundary, remote, wire));
            }
            // The marker has priority over both timeout kind/text and the clone host-key heuristic.
            let detail =
                format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}timeout; host key verification failed");
            assert_protocol(
                boundary,
                &io_boundary(
                    boundary,
                    remote,
                    io::Error::new(io::ErrorKind::TimedOut, detail.clone()),
                ),
            );
            if is_discovery(boundary) {
                assert_protocol(
                    boundary,
                    &discovery_boundary(boundary, remote, GitError::NetworkError(detail)),
                );
            }
        }
    }

    fn non_marker_cases(boundaries: &[Boundary], remote: &str) {
        for &boundary in boundaries {
            for detail in [
                "connection reset".to_string(),
                "timed out".to_string(),
                format!("wrapper: {PKT_LINE_PROTOCOL_ERROR_PREFIX}invalid"),
                format!(" {PKT_LINE_PROTOCOL_ERROR_PREFIX}invalid"),
                format!("prefix {PKT_LINE_PROTOCOL_ERROR_PREFIX}invalid"),
                "PKT-LINE protocol error: invalid".to_string(),
            ] {
                for kind in [
                    io::ErrorKind::ConnectionReset,
                    io::ErrorKind::TimedOut,
                    io::ErrorKind::UnexpectedEof,
                    io::ErrorKind::InvalidData,
                ] {
                    let error = io_boundary(boundary, remote, io::Error::new(kind, detail.clone()));
                    let (code, hint) = match boundary {
                        Boundary::CloneDiscovery => (
                            StableErrorCode::IoReadFailed,
                            "check filesystem permissions and repository integrity",
                        ),
                        Boundary::LsRemote => (
                            StableErrorCode::NetworkUnavailable,
                            "check the remote URL and network connectivity",
                        ),
                        Boundary::CloneObjects | Boundary::ClonePacket => (
                            StableErrorCode::NetworkUnavailable,
                            "network error during transfer; check connectivity and retry",
                        ),
                        _ => (StableErrorCode::NetworkUnavailable, NETWORK_HINT),
                    };
                    assert_eq!(
                        error.stable_code(),
                        code,
                        "{boundary:?}/{kind:?}: {error:?}"
                    );
                    assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                    assert_eq!(
                        error
                            .hints()
                            .iter()
                            .map(|hint| hint.as_str())
                            .collect::<Vec<_>>(),
                        [hint]
                    );
                }
                if is_discovery(boundary) {
                    let error =
                        discovery_boundary(boundary, remote, GitError::NetworkError(detail));
                    assert_eq!(
                        error.stable_code(),
                        StableErrorCode::NetworkUnavailable,
                        "{boundary:?}: {error:?}"
                    );
                    let hint = match boundary {
                        Boundary::LsRemote => "check the remote URL and network connectivity",
                        Boundary::CloneDiscovery => {
                            "check the remote host, DNS, VPN/proxy, and network connectivity"
                        }
                        _ => NETWORK_HINT,
                    };
                    assert_eq!(
                        error
                            .hints()
                            .iter()
                            .map(|hint| hint.as_str())
                            .collect::<Vec<_>>(),
                        [hint]
                    );
                }
            }
            if is_discovery(boundary) {
                let error = discovery_boundary(
                    boundary,
                    remote,
                    GitError::UnAuthorized("permission denied".to_string()),
                );
                assert_eq!(error.stable_code(), StableErrorCode::AuthPermissionDenied);
                assert_eq!(
                    error
                        .hints()
                        .iter()
                        .map(|hint| hint.as_str())
                        .collect::<Vec<_>>(),
                    ["check SSH key / HTTP credentials and repository access rights"]
                );
            }
        }
    }

    #[test]
    fn pkt_line_matrix_ls_remote_marker_maps_net_002() {
        marker_cases(&[Boundary::LsRemote], "origin");
        let remote = "https://user:credential_7c41@example.invalid/repo";
        let source = read_pkt_line(&mut Bytes::from_static(b"SECR")).unwrap_err();
        for source in [
            GitError::NetworkError(source.to_string()),
            GitError::IOError(io::Error::new(io::ErrorKind::InvalidData, source)),
        ] {
            let sanitized = super::sanitize_discovery_error(source, remote);
            let error = discovery_boundary(Boundary::LsRemote, "origin", sanitized);
            assert_protocol(Boundary::LsRemote, &error);
            assert!(!error.render_report().contains("credential_7c41"));
        }
    }
    #[test]
    fn pkt_line_matrix_clone_discovery_marker_maps_net_002() {
        marker_cases(&[Boundary::CloneDiscovery], "origin");
    }
    #[test]
    fn pkt_line_matrix_clone_fetch_phase_marker_maps_net_002() {
        marker_cases(&[Boundary::CloneObjects, Boundary::ClonePacket], "origin");
    }
    #[test]
    fn pkt_line_matrix_fetch_objects_marker_maps_net_002() {
        marker_cases(&[Boundary::FetchObjects], "origin");
    }
    #[test]
    fn pkt_line_matrix_pull_discovery_marker_maps_net_002() {
        marker_cases(&[Boundary::PullDiscovery], "origin");
    }
    #[test]
    fn pkt_line_matrix_pull_fetch_objects_marker_maps_net_002() {
        marker_cases(&[Boundary::PullObjects], "origin");
    }
    #[test]
    fn pkt_line_matrix_non_marker_ls_remote_stays_net_001() {
        non_marker_cases(&[Boundary::LsRemote], "origin");
        let error: CliError =
            LsRemoteError::ConfigRead("unreadable local config".to_string()).into();
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
    }
    #[test]
    fn pkt_line_matrix_non_marker_clone_discovery_stays_net_001() {
        use crate::internal::protocol::ssh_client::{
            SSH_HOST_KEY_CHANGED_GUIDANCE, SSH_HOST_KEY_CHANGED_SIGNAL, SSH_HOST_KEY_GUIDANCE,
            SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
        };

        non_marker_cases(&[Boundary::CloneDiscovery], "origin");
        // Only the local carrier at the start of the inner NetworkError selects
        // host guidance; raw diagnostic lookalikes remain ordinary network errors.
        for detail in [
            "Host key verification failed.".to_string(),
            "REMOTE HOST IDENTIFICATION HAS CHANGED".to_string(),
            format!("context: {SSH_HOST_KEY_UNCONFIRMED_SIGNAL}lookalike"),
            format!("context: {SSH_HOST_KEY_CHANGED_SIGNAL}lookalike"),
        ] {
            let error = discovery_boundary(
                Boundary::CloneDiscovery,
                "ssh://example.invalid/repo",
                GitError::NetworkError(detail),
            );
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                ["check the remote host, DNS, VPN/proxy, and network connectivity"]
            );
        }
        for (signal, message, guidance) in [
            (
                SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
                "SSH host key could not be verified",
                SSH_HOST_KEY_GUIDANCE,
            ),
            (
                SSH_HOST_KEY_CHANGED_SIGNAL,
                "SSH host identity has changed",
                SSH_HOST_KEY_CHANGED_GUIDANCE,
            ),
        ] {
            let error = discovery_boundary(
                Boundary::CloneDiscovery,
                "ssh://example.invalid/repo",
                GitError::NetworkError(format!("{signal}{message}; MATRIX_HOST_SENTINEL")),
            );
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(error.message(), message);
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                [guidance]
            );
            assert!(error.hints()[0].as_str().contains("~/.ssh/known_hosts"));
            for rendered in [error.render(), error.render_report(), error.render_json()] {
                assert!(!rendered.contains(signal));
                assert!(!rendered.contains("MATRIX_HOST_SENTINEL"));
            }
        }
    }
    #[test]
    fn pkt_line_matrix_non_marker_clone_fetch_phase_stays_net_001() {
        non_marker_cases(&[Boundary::CloneObjects, Boundary::ClonePacket], "origin");
        let error = CliError::from(CloneError::FetchFailed {
            source: FetchError::IncompletePack { received: 3 },
        });
        assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(
            error
                .hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            ["network error during transfer; check connectivity and retry"]
        );
    }
    #[test]
    fn pkt_line_matrix_non_marker_fetch_objects_stays_net_001() {
        non_marker_cases(&[Boundary::FetchObjects], "origin");
    }
    #[test]
    fn pkt_line_matrix_non_marker_pull_discovery_stays_net_001() {
        non_marker_cases(&[Boundary::PullDiscovery], "origin");
    }
    #[test]
    fn pkt_line_matrix_non_marker_pull_fetch_objects_stays_net_001() {
        non_marker_cases(&[Boundary::PullObjects], "origin");
    }
    #[test]
    fn pkt_line_matrix_parametrized_git_marker_maps_net_002() {
        marker_cases(&ALL, "git://example.invalid/repo");
    }
    #[test]
    fn pkt_line_matrix_parametrized_git_non_marker_stays_net_001() {
        non_marker_cases(&ALL, "git://example.invalid/repo");
    }
    #[test]
    fn pkt_line_matrix_parametrized_ssh_marker_maps_net_002() {
        marker_cases(&ALL, "ssh://git@example.invalid/repo");
    }
    #[test]
    fn pkt_line_matrix_parametrized_ssh_non_marker_stays_net_001() {
        non_marker_cases(&ALL, "ssh://git@example.invalid/repo");
    }
    #[test]
    fn pkt_line_matrix_parametrized_https_non_marker_stays_net_001() {
        non_marker_cases(&ALL, "https://example.invalid/repo");
        // A marker in the displayed remote must never override a non-marker inner error.
        non_marker_cases(
            &ALL,
            &format!("https://example.invalid/{PKT_LINE_PROTOCOL_ERROR_PREFIX}timeout"),
        );
    }
    #[test]
    fn pkt_line_matrix_fetch_packet_read_non_marker_io_stays_net_001() {
        non_marker_cases(&[Boundary::FetchPacket], "origin");
    }
    #[test]
    fn pkt_line_matrix_pull_packet_read_non_marker_io_stays_net_001() {
        non_marker_cases(&[Boundary::PullPacket], "origin");
    }
    #[test]
    fn pkt_line_matrix_fetch_packet_read_marker_maps_net_002() {
        marker_cases(&[Boundary::FetchPacket], "origin");
    }
    #[test]
    fn pkt_line_matrix_pull_packet_read_marker_maps_net_002() {
        marker_cases(&[Boundary::PullPacket], "origin");
    }

    #[test]
    fn pkt_line_matrix_zero_echo_sentinel() {
        const SENTINEL: &str = "REMOTE_BOUNDARY_SECRET_7c41";
        for boundary in ALL {
            for header in [b"SECR".as_slice(), b"\xff000", b"0001", b"ffff"] {
                let wire = [header, SENTINEL.as_bytes()].concat();
                let error = parser_error(boundary, "https://example.invalid/repo", &wire);
                assert_protocol(boundary, &error);
                for rendered in [error.render(), error.render_report(), error.render_json()] {
                    assert!(!rendered.contains(SENTINEL), "{boundary:?}: {rendered}");
                    assert!(!rendered.contains("SECR"), "{boundary:?}: {rendered}");
                }
            }
        }
    }

    #[test]
    fn pkt_line_matrix_marker_constant_single_source() {
        let forbidden = ["pkt-line", " protocol error: \""].concat();
        for source in [
            include_str!("ls_remote.rs"),
            include_str!("clone.rs"),
            include_str!("fetch.rs"),
            include_str!("pull.rs"),
        ] {
            assert!(source.contains("PKT_LINE_PROTOCOL_ERROR_PREFIX"));
            assert!(
                !source.contains(&forbidden),
                "mapper duplicates marker literal"
            );
        }
        #[derive(Debug)]
        struct Chunked {
            text: String,
            suffix_formatted: Arc<AtomicBool>,
        }
        impl fmt::Display for Chunked {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for ch in self.text.chars() {
                    write!(f, "{ch}")?;
                }
                self.suffix_formatted.store(true, Ordering::SeqCst);
                f.write_str("never needed by the prefix classifier")
            }
        }
        impl std::error::Error for Chunked {}
        for (text, expected) in [
            (PKT_LINE_PROTOCOL_ERROR_PREFIX.to_string(), true),
            (format!(" {PKT_LINE_PROTOCOL_ERROR_PREFIX}"), false),
            (format!("é{PKT_LINE_PROTOCOL_ERROR_PREFIX}"), false),
            (PKT_LINE_PROTOCOL_ERROR_PREFIX[..8].to_string(), false),
        ] {
            let suffix = Arc::new(AtomicBool::new(false));
            let error = io::Error::other(Chunked {
                text: text.clone(),
                suffix_formatted: suffix.clone(),
            });
            assert_eq!(fetch::is_pkt_line_io_error(&error), expected, "{text:?}");
            if expected || text.starts_with(' ') || text.starts_with('é') {
                assert!(!suffix.load(Ordering::SeqCst));
            }
        }
        assert!(!fetch::is_pkt_line_io_error(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
    }

    // HTTP is routed through the production HttpsClient. This tests Git protocol
    // framing and command adapters, not TLS negotiation or certificate validation.
    // Both command-path tests use two runtime workers: synchronous timeout-config
    // lookups must leave the cached SQL pool and HTTP server able to make progress.
    const OID: &str = "1111111111111111111111111111111111111111";
    #[derive(Clone, Copy)]
    enum ResponseMode {
        EmptyAdvertisement,
        EmptyAdvertisementTail {
            width: usize,
            tail: &'static [u8],
        },
        MalformedFetch,
        /// Smart-HTTP discovery answering with a Git wire protocol v2
        /// advertisement (`version 2` + capability list).
        ProtocolV2Advertisement,
    }
    type Transcript = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;
    #[derive(Clone)]
    struct ServerState {
        mode: ResponseMode,
        transcript: Transcript,
    }
    struct TestServer {
        url: String,
        transcript: Transcript,
        task: JoinHandle<()>,
        shutdown: Option<oneshot::Sender<()>>,
    }
    impl Drop for TestServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            self.task.abort();
        }
    }

    async fn respond(State(state): State<ServerState>, request: Request<Body>) -> Response {
        let method = request.method().to_string();
        let path = request
            .uri()
            .path_and_query()
            .expect("mock URI")
            .to_string();
        let body = to_bytes(request.into_body(), 64 * 1024)
            .await
            .expect("bounded mock request");
        state
            .transcript
            .lock()
            .unwrap()
            .push((method.clone(), path.clone(), body.to_vec()));
        let (content_type, response) = if method == "GET"
            && path == "/repo/info/refs?service=git-upload-pack"
        {
            let mut bytes = bytes::BytesMut::new();
            if let ResponseMode::EmptyAdvertisementTail { width, tail } = state.mode {
                add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
                bytes.extend_from_slice(b"0000");
                let format = if width == 64 { "sha256" } else { "sha1" };
                add_pkt_line_string(
                    &mut bytes,
                    format!(
                        "{} capabilities^{{}}\0multi_ack object-format={format}\n",
                        "0".repeat(width)
                    ),
                );
                bytes.extend_from_slice(tail);
            }
            if matches!(state.mode, ResponseMode::MalformedFetch) {
                add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
                bytes.extend_from_slice(b"0000");
                add_pkt_line_string(
                    &mut bytes,
                    format!(
                        "{OID} HEAD\0multi_ack_detailed side-band-64k ofs-delta symref=HEAD:refs/heads/main object-format=sha1\n"
                    ),
                );
                add_pkt_line_string(&mut bytes, format!("{OID} refs/heads/main\n"));
                bytes.extend_from_slice(b"0000");
            }
            if matches!(state.mode, ResponseMode::ProtocolV2Advertisement) {
                // Git wire protocol v2 discovery: the service header is followed
                // by a `version 2` line and a capability list, not by refs.
                add_pkt_line_string(&mut bytes, "# service=git-upload-pack\n".to_string());
                bytes.extend_from_slice(b"0000");
                add_pkt_line_string(&mut bytes, "version 2\n".to_string());
                for capability in [
                    "agent=git/2.43.0",
                    "ls-refs=unborn",
                    "fetch=shallow wait-for-done",
                    "object-format=sha1",
                    "session-id=REMOTE_V2_SESSION_SENTINEL",
                ] {
                    add_pkt_line_string(&mut bytes, format!("{capability}\n"));
                }
                bytes.extend_from_slice(b"0000");
            }
            (
                "application/x-git-upload-pack-advertisement",
                bytes.to_vec(),
            )
        } else if method == "POST" && path == "/repo/git-upload-pack" {
            let response = if matches!(state.mode, ResponseMode::ProtocolV2Advertisement) {
                let mut bytes = bytes::BytesMut::new();
                add_pkt_line_string(
                    &mut bytes,
                    format!("{OID} HEAD symref-target:refs/heads/main\n"),
                );
                add_pkt_line_string(&mut bytes, format!("{OID} refs/heads/main\n"));
                bytes.extend_from_slice(b"0000");
                bytes.to_vec()
            } else {
                b"0008NAK\n0001REMOTE_BOUNDARY_SECRET_7c41".to_vec()
            };
            ("application/x-git-upload-pack-result", response)
        } else {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap();
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", content_type)
            .body(Body::from(response))
            .unwrap()
    }

    /// Upper bound for local loopback pkt-line boundary tests; wide enough to
    /// absorb heavy CI disk contention during SQLite repo initialization while
    /// still catching genuine hangs.
    const PKT_LINE_BOUNDARY_TEST_TIMEOUT: Duration = Duration::from_secs(300);
    const PKT_LINE_MOCK_STOP_TIMEOUT: Duration = Duration::from_secs(30);

    impl TestServer {
        async fn start(mode: ResponseMode) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let transcript = Arc::new(Mutex::new(Vec::new()));
            let state = ServerState {
                mode,
                transcript: transcript.clone(),
            };
            let app = Router::new().fallback(respond).with_state(state);
            let (shutdown, shutdown_requested) = oneshot::channel();
            let task = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_requested.await;
                    })
                    .await
                    .expect("mock server should remain healthy");
            });
            Self {
                url: format!("http://{address}/repo/"),
                transcript,
                task,
                shutdown: Some(shutdown),
            }
        }
        fn requests(&self) -> Vec<(String, String, Vec<u8>)> {
            self.transcript.lock().unwrap().clone()
        }
        async fn stop(&mut self) {
            self.shutdown
                .take()
                .expect("mock stopped once")
                .send(())
                .expect("mock still running");
            tokio::time::timeout(PKT_LINE_MOCK_STOP_TIMEOUT, &mut self.task)
                .await
                .expect("mock shutdown bounded")
                .expect("mock shutdown succeeds");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn pkt_line_matrix_parametrized_https_marker_maps_net_002() {
        marker_cases(&ALL, "https://example.invalid/repo");
        let parent = tempdir().unwrap();
        setup_with_new_libra_in(parent.path()).await;
        let _cwd = ChangeDirGuard::new(parent.path());
        let mut server = TestServer::start(ResponseMode::MalformedFetch).await;
        let destination = parent.path().join("clone-target");
        let args = CloneArgs::try_parse_from([
            "clone",
            server.url.as_str(),
            destination.to_str().unwrap(),
        ])
        .unwrap();
        let error = tokio::time::timeout(
            PKT_LINE_BOUNDARY_TEST_TIMEOUT,
            clone::execute_safe(args, &OutputConfig::default()),
        )
        .await
        .expect("clone bounded")
        .expect_err("bad fetch frame must fail");
        assert_protocol(Boundary::ClonePacket, &error);
        assert!(
            error.message().contains("failed to read fetch stream"),
            "{error:?}"
        );
        assert!(
            !error
                .render_report()
                .contains("REMOTE_BOUNDARY_SECRET_7c41")
        );
        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.0 == "GET" && r.1 == "/repo/info/refs?service=git-upload-pack")
                .count(),
            2,
            "{requests:?}"
        );
        let posts = requests
            .iter()
            .filter(|r| r.0 == "POST" && r.1 == "/repo/git-upload-pack")
            .collect::<Vec<_>>();
        assert_eq!(posts.len(), 1, "{requests:?}");
        assert!(String::from_utf8_lossy(&posts[0].2).contains(&format!("want {OID}")));
        assert_eq!(requests.len(), 3, "{requests:?}");
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn pkt_line_discovery_empty_response_regression_fetch_clone_lsremote_pull() {
        let mut server = TestServer::start(ResponseMode::EmptyAdvertisement).await;
        for command in ["fetch", "clone", "ls-remote", "pull"] {
            let repo = tempdir().unwrap();
            setup_with_new_libra_in(repo.path()).await;
            let _cwd = ChangeDirGuard::new(repo.path());
            if matches!(command, "fetch" | "pull") {
                ConfigKv::set("remote.origin.url", &server.url, false)
                    .await
                    .unwrap();
            }
            let output = OutputConfig::default();
            let destination = repo.path().join("clone-target");
            let before = server.requests().len();
            let error = tokio::time::timeout(PKT_LINE_BOUNDARY_TEST_TIMEOUT, async {
                match command {
                    "fetch" => fetch::execute_safe(
                        FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "clone" => clone::execute_safe(
                        CloneArgs::try_parse_from([
                            "clone",
                            server.url.as_str(),
                            destination.to_str().unwrap(),
                        ])
                        .unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "ls-remote" => super::execute_safe(
                        LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "pull" => pull::execute_safe(
                        PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    _ => unreachable!(),
                }
            })
            .await
            .expect("empty advertisement command must terminate");
            assert_eq!(
                error.stable_code(),
                StableErrorCode::NetworkProtocol,
                "{command}: {error:?}"
            );
            assert_eq!(error.stable_code().exit_code().as_i32(), 128);
            assert!(
                error.message().contains(&format!(
                    "{PKT_LINE_PROTOCOL_ERROR_PREFIX}empty discovery response"
                )),
                "{command}: {error:?}"
            );
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                [PROTOCOL_HINT]
            );
            if command == "pull" {
                assert_eq!(
                    error.details().get("phase"),
                    Some(&serde_json::json!("fetch"))
                );
            }
            let requests = server.requests();
            assert_eq!(requests.len(), before + 1, "{command}: {requests:?}");
            assert_eq!(
                (&requests[before].0[..], &requests[before].1[..]),
                ("GET", "/repo/info/refs?service=git-upload-pack")
            );
        }
        server.stop().await;
    }

    /// A legacy-forced client must reject a v2-only advertisement before
    /// opening a v2 session. The default is now v2, so this regression pins
    /// `protocol.version=0`; the `version 2` line must never be parsed as a
    /// reference or reported as a connectivity failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn pkt_line_forced_legacy_rejects_v2_only_advertisement() {
        let _config = crate::utils::test::ConfigDbFixture::new().unwrap();
        let mut server = TestServer::start(ResponseMode::ProtocolV2Advertisement).await;
        for command in ["fetch", "clone", "ls-remote", "pull"] {
            let repo = tempdir().unwrap();
            setup_with_new_libra_in(repo.path()).await;
            let _cwd = ChangeDirGuard::new(repo.path());
            ConfigKv::set("protocol.version", "0", false).await.unwrap();
            if matches!(command, "fetch" | "pull") {
                ConfigKv::set("remote.origin.url", &server.url, false)
                    .await
                    .unwrap();
            }
            let output = OutputConfig::default();
            let destination = repo.path().join("clone-target");
            let before = server.requests().len();
            let error = tokio::time::timeout(PKT_LINE_BOUNDARY_TEST_TIMEOUT, async {
                match command {
                    "fetch" => fetch::execute_safe(
                        FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "clone" => clone::execute_safe(
                        CloneArgs::try_parse_from([
                            "clone",
                            server.url.as_str(),
                            destination.to_str().unwrap(),
                        ])
                        .unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "ls-remote" => super::execute_safe(
                        LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    "pull" => pull::execute_safe(
                        PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"]).unwrap(),
                        &output,
                    )
                    .await
                    .unwrap_err(),
                    _ => unreachable!(),
                }
            })
            .await
            .expect("v2 advertisement command must terminate");
            let message = error.message();
            assert!(
                message.contains(PROTOCOL_V2_UNSUPPORTED_MESSAGE),
                "{command}: {error:?}"
            );
            assert!(
                !message.contains("Invalid object id"),
                "{command} must not parse the version line as a reference: {error:?}"
            );
            assert!(
                !message.contains("REMOTE_V2_SESSION_SENTINEL"),
                "{command} must not echo remote capability text: {error:?}"
            );
            // A protocol mismatch must not be reported as a connectivity failure.
            assert_eq!(
                error.stable_code(),
                StableErrorCode::NetworkProtocol,
                "{command}: {error:?}"
            );
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                [crate::internal::protocol::PROTOCOL_V2_UNSUPPORTED_HINT],
                "{command}: {error:?}"
            );
            // Discovery fails before any v2 session request is issued: one GET,
            // no POST to /repo/git-upload-pack.
            let requests = server.requests();
            assert_eq!(requests.len(), before + 1, "{command}: {requests:?}");
            assert_eq!(
                (&requests[before].0[..], &requests[before].1[..]),
                ("GET", "/repo/info/refs?service=git-upload-pack")
            );
        }
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn pkt_line_protocol_v2_advertisement_negotiates_ls_refs() {
        let _config = crate::utils::test::ConfigDbFixture::new().unwrap();
        let repo = tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        assert!(ConfigKv::get("protocol.version").await.unwrap().is_none());
        let mut server = TestServer::start(ResponseMode::ProtocolV2Advertisement).await;
        let result = tokio::time::timeout(
            PKT_LINE_BOUNDARY_TEST_TIMEOUT,
            super::run_ls_remote(
                LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()]).unwrap(),
                &OutputConfig::default(),
            ),
        )
        .await
        .expect("v2 discovery must terminate")
        .expect("default negotiation accepts protocol v2");
        assert_eq!(
            result
                .entries
                .iter()
                .map(|entry| entry.refname.as_str())
                .collect::<Vec<_>>(),
            ["HEAD", "refs/heads/main"]
        );
        assert!(result.entries.iter().all(|entry| entry.hash == OID));
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(
            (&requests[0].0[..], &requests[0].1[..]),
            ("GET", "/repo/info/refs?service=git-upload-pack")
        );
        assert_eq!(
            (&requests[1].0[..], &requests[1].1[..]),
            ("POST", "/repo/git-upload-pack")
        );
        assert!(String::from_utf8_lossy(&requests[1].2).contains("command=ls-refs"));
        server.stop().await;
    }

    // Exclude legacy unkeyed cwd mutators as well as named resource lanes.
    // The later bare attribute wraps the named one, taking the legacy lock first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(env, cwd, hash_kind)]
    #[serial]
    async fn pkt_line_empty_discovery_http_tail_maps_net_002() {
        use crate::git_protocol::{PktFrameError, PktLineError};

        // Tokio block_on polls this root future on its calling thread.
        tokio::task::yield_now().await;
        for key in [None, Some("cwd"), Some("env"), Some("hash_kind")] {
            assert!(
                serial_test::is_locked_serially(key),
                "empty-discovery HTTP test must hold legacy and resource locks: {key:?}"
            );
        }

        for width in [40, 64] {
            let repo = tempdir().unwrap();
            setup_with_new_libra_in(repo.path()).await;
            {
                let _cwd = ChangeDirGuard::new(repo.path());
                let mut server = TestServer::start(ResponseMode::EmptyAdvertisementTail {
                    width,
                    tail: b"0000",
                })
                .await;
                let data = tokio::time::timeout(
                    PKT_LINE_BOUNDARY_TEST_TIMEOUT,
                    super::run_ls_remote(
                        LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()]).unwrap(),
                        &OutputConfig::default(),
                    ),
                )
                .await
                .expect("valid empty advertisement must terminate")
                .expect("valid empty remote");
                assert!(data.entries.is_empty());
                assert!(!data.exit_code);
                tokio::time::timeout(
                    PKT_LINE_BOUNDARY_TEST_TIMEOUT,
                    super::execute_safe(
                        LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()]).unwrap(),
                        &OutputConfig::default(),
                    ),
                )
                .await
                .expect("empty command must terminate")
                .expect("empty remote exits successfully");
                assert_eq!(server.requests().len(), 2);
                assert!(server.requests().iter().all(|r| r.0 == "GET"
                    && r.1 == "/repo/info/refs?service=git-upload-pack"
                    && r.2.is_empty()));
                server.stop().await;
            }
            for tail in [
                b"zzzzREMOTE_EMPTY_TAIL_SECRET".as_slice(),
                b"0001REMOTE_EMPTY_TAIL_SECRET",
                b"ffffREMOTE_EMPTY_TAIL_SECRET",
            ] {
                let mut server =
                    TestServer::start(ResponseMode::EmptyAdvertisementTail { width, tail }).await;
                for command in ["fetch", "clone", "ls-remote", "pull"] {
                    let repo = tempdir().unwrap();
                    setup_with_new_libra_in(repo.path()).await;
                    let _cwd = ChangeDirGuard::new(repo.path());
                    if matches!(command, "fetch" | "pull") {
                        ConfigKv::set("remote.origin.url", &server.url, false)
                            .await
                            .unwrap();
                    }
                    let refs_before = crate::storage::runtime::open_current_git_store_read_only()
                        .await
                        .unwrap()
                        .list_refs(None)
                        .await
                        .unwrap();
                    let fetch_head = repo.path().join(".libra/FETCH_HEAD");
                    let fetch_head_before = std::fs::read(&fetch_head).ok();
                    let sentinel = repo.path().join("keep-local.txt");
                    std::fs::write(&sentinel, b"unchanged local data\n").unwrap();
                    let output = OutputConfig::default();
                    let destination = repo.path().join("clone-target");
                    let before = server.requests().len();
                    let error = tokio::time::timeout(PKT_LINE_BOUNDARY_TEST_TIMEOUT, async {
                        match command {
                            "fetch" => fetch::execute_safe(
                                FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                                &output,
                            )
                            .await
                            .unwrap_err(),
                            "clone" => clone::execute_safe(
                                CloneArgs::try_parse_from([
                                    "clone",
                                    server.url.as_str(),
                                    destination.to_str().unwrap(),
                                ])
                                .unwrap(),
                                &output,
                            )
                            .await
                            .unwrap_err(),
                            "ls-remote" => super::execute_safe(
                                LsRemoteArgs::try_parse_from(["ls-remote", server.url.as_str()])
                                    .unwrap(),
                                &output,
                            )
                            .await
                            .unwrap_err(),
                            "pull" => pull::execute_safe(
                                PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"])
                                    .unwrap(),
                                &output,
                            )
                            .await
                            .unwrap_err(),
                            _ => unreachable!(),
                        }
                    })
                    .await
                    .expect("malformed empty advertisement must terminate");
                    assert_eq!(
                        error.stable_code(),
                        StableErrorCode::NetworkProtocol,
                        "{command}: {error:?}"
                    );
                    assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                    let reason = if tail.starts_with(b"zzzz") {
                        PktLineError::InvalidHexHeader
                    } else if tail.starts_with(b"0001") {
                        PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader)
                    } else {
                        PktLineError::TruncatedPayload
                    };
                    assert!(
                        error.message().contains(&reason.to_string()),
                        "{command}: {error:?}"
                    );
                    assert_eq!(
                        error
                            .hints()
                            .iter()
                            .map(|hint| hint.as_str())
                            .collect::<Vec<_>>(),
                        [PROTOCOL_HINT]
                    );
                    for rendered in [error.render(), error.render_report(), error.render_json()] {
                        assert!(
                            !rendered.contains("REMOTE_EMPTY_TAIL_SECRET"),
                            "{command}: {rendered}"
                        );
                        assert!(!rendered.contains("zzzz"), "{command}: {rendered}");
                    }
                    let json: serde_json::Value =
                        serde_json::from_str(&error.render_json()).unwrap();
                    assert_eq!(json["ok"], false);
                    assert_eq!(json["error_code"], "LBR-NET-002");
                    assert_eq!(json["exit_code"], 128);
                    if command == "pull" {
                        assert_eq!(
                            error.details().get("phase"),
                            Some(&serde_json::json!("fetch"))
                        );
                    }
                    assert_eq!(
                        crate::storage::runtime::open_current_git_store_read_only()
                            .await
                            .unwrap()
                            .list_refs(None)
                            .await
                            .unwrap(),
                        refs_before
                    );
                    assert_eq!(std::fs::read(&fetch_head).ok(), fetch_head_before);
                    assert_eq!(std::fs::read(&sentinel).unwrap(), b"unchanged local data\n");
                    let requests = server.requests();
                    assert_eq!(requests.len(), before + 1, "{command}: {requests:?}");
                    assert_eq!(
                        (&requests[before].0[..], &requests[before].1[..]),
                        ("GET", "/repo/info/refs?service=git-upload-pack")
                    );
                    assert!(requests[before].2.is_empty());
                }
                server.stop().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::error::{CliError, StableErrorCode};

    #[test]
    fn ssh_policy_config_error_mapping_ls_remote() {
        use crate::command::fetch::{SshHostKeyPolicyError, SshPolicyScope};

        let read_err: CliError =
            LsRemoteError::SshHostKeyPolicy(SshHostKeyPolicyError::ReadFailed {
                scope: SshPolicyScope::Global,
            })
            .into();
        assert_eq!(read_err.stable_code(), StableErrorCode::IoReadFailed);
        assert_ne!(read_err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(read_err.message().contains("ssh.strictHostKeyChecking"));
        assert!(read_err.message().contains("global config"));
        assert!(!read_err.hints().is_empty());
        let json_read: serde_json::Value =
            serde_json::from_str(&read_err.render_json()).expect("valid json");
        assert_eq!(json_read["error_code"], "LBR-IO-001");

        let invalid_err: CliError =
            LsRemoteError::SshHostKeyPolicy(SshHostKeyPolicyError::InvalidValue {
                scope: SshPolicyScope::System,
            })
            .into();
        assert_eq!(
            invalid_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_ne!(invalid_err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(invalid_err.message().contains("ssh.strictHostKeyChecking"));
        assert!(invalid_err.message().contains("system config"));
        assert!(!invalid_err.hints().is_empty());

        // Ordinary invalid remote stays CliInvalidTarget.
        let url_err: CliError = LsRemoteError::InvalidRemote {
            spec: "ftp://example.invalid/repo".to_string(),
            reason: "unsupported remote scheme 'ftp'".to_string(),
        }
        .into();
        assert_eq!(url_err.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_missing_dot_git_libra_alias_accepts_windows_drive_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let libra_dir = tmp.path().join(util::ROOT_DIR);
        std::fs::create_dir_all(&libra_dir).expect("create .libra");
        std::fs::write(libra_dir.join(util::DATABASE), b"").expect("write libra.db");

        let dot_git = tmp.path().join(".git");
        let dot_git_s = dot_git.to_string_lossy().into_owned();
        let parent_s = tmp.path().to_string_lossy().into_owned();

        assert_eq!(
            resolve_missing_dot_git_libra_alias(&dot_git_s),
            Some(parent_s.clone())
        );
        assert_eq!(
            resolve_missing_dot_git_libra_alias(&format!("{dot_git_s}\\")),
            Some(parent_s)
        );

        assert_eq!(
            resolve_missing_dot_git_libra_alias("http://example.com/.git"),
            None
        );
        assert_eq!(
            resolve_missing_dot_git_libra_alias("file:///C:/repo/.git"),
            None
        );
    }
}
