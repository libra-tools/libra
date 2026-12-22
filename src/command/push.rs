//! Push command wiring that reads remote configuration, negotiates with servers, and sends local refs and pack data for update.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    path::Path,
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::{
        metadata::{EntryMeta, MetaAttached},
        object::{
            blob::Blob,
            commit::Commit,
            tag::Tag as GitTagObject,
            tree::{Tree, TreeItemMode},
        },
        pack::{encode::PackEncoder, entry::Entry},
    },
};
use sea_orm::TransactionError;
use serde::Serialize;
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::{Digest as Sha256Digest, Sha256};
use tokio::sync::mpsc;
use url::Url;

use crate::{
    command::{branch, fetch::RemoteClient, lfs_schema::LfsUploadSummary},
    git_protocol::{
        PKT_LINE_PROTOCOL_ERROR_PREFIX, PktLineError, ServiceType::ReceivePack,
        add_pkt_line_string, read_pkt_line,
    },
    info_println,
    internal::{
        ai::automation::{VCS_EVENT_POST_PUSH, dispatch_current_repo_vcs_event_to_history},
        branch::{Branch, BranchStoreError},
        config::ConfigKv,
        db::get_db_conn_instance,
        head::Head,
        protocol::{ProtocolClient, get_wire_hash_kind, lfs_client::LFSClient, set_wire_hash_kind},
        reflog::{Reflog, ReflogAction, ReflogContext},
        tag,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_warning},
        object_ext::{BlobExt, CommitExt, TreeExt},
        output::{OutputConfig, ProgressMode, ProgressReporter, emit_json_data},
        redact::redact_url_credentials,
        text::levenshtein,
    },
};

const ISSUE_URL: &str = "https://github.com/libra-tools/libra/issues";

/// Total timeout for push reference discovery and initial connection setup.
pub(crate) const PUSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// Idle timeout for push send-pack / receive-pack operations.
pub(crate) const PUSH_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Push local refs and objects to a remote repository.
///
/// See `libra push --help` for the same examples rendered through clap.
///
/// `--help` examples shown in `libra push --help` output. The list
/// covers the six most common scenarios (default upstream push, named
/// remote/branch push, `-u` upstream setup, forced overwrite, dry-run,
/// JSON for agents) so a user does not need to read the design doc to
/// remember the canonical flags. Cross-cutting `--help` EXAMPLES rollout
/// per `docs/development/commands/_general.md` item B.
pub const PUSH_EXAMPLES: &str = "\
EXAMPLES:
    libra push                          Push current branch to tracking remote
    libra push origin main              Push main branch to origin
    libra push origin main feature:release
                                        Push multiple refspecs in one request
    libra push origin :feature          Delete the remote feature branch
    libra push -d origin feature        Delete the remote feature branch (short form)
    libra push --all origin             Push all local branches to origin
    libra push --tags origin            Push local tags
    libra push --mirror --dry-run origin
                                        Preview a mirror sync without writing
    libra push -u origin feature-x      Push and set upstream tracking
    libra push --force origin main      Force push (overwrites remote history)
    libra push --force-with-lease origin main
                                        Force push only if the remote still matches your tracking ref
    libra push --porcelain origin main  Machine-readable per-ref status lines
    libra push --progress origin main   Force progress reporting on stderr
    libra push --dry-run                Preview what would be pushed without sending
    libra push --json                   Structured JSON output for agents";

#[derive(Parser, Debug, Clone)]
#[command(after_help = PUSH_EXAMPLES)]
pub struct PushArgs {
    /// repository, e.g. origin
    repository: Option<String>,
    /// refs to push, e.g. master or local_branch:remote_branch
    #[clap(value_name = "REFSPEC")]
    refspecs: Vec<String>,

    /// Whether the refspecs came from `remote.<name>.push` rather than the CLI.
    #[clap(skip)]
    refspecs_from_config: bool,

    /// Record the upstream tracking ref so future pushes/pulls default to it
    #[clap(long, short = 'u')]
    set_upstream: bool,

    /// force push to remote repository
    #[clap(long, short = 'f')]
    pub force: bool,

    /// Delete the named remote refs (each REFSPEC is rewritten to a `:<ref>`
    /// deletion request).
    #[clap(long, short = 'd')]
    pub delete: bool,

    /// Force the update only if the remote ref still matches the expected (lease) OID.
    /// Forms: bare `--force-with-lease`, `=<refname>`, or `=<refname>:<expect>`
    #[clap(long, num_args = 0..=1, require_equals = true)]
    pub force_with_lease: Option<Option<String>>,

    /// With --force-with-lease (All/Ref forms): additionally require the
    /// remote-tracking tip to be integrated locally (reachable from the
    /// pushed branch's reflog) — Git's safety refinement against pushing
    /// over fetched-but-unseen updates. Silent no-op with the exact
    /// `=<ref>:<oid>` lease form or without a lease (Git parity).
    #[clap(long)]
    pub force_if_includes: bool,

    /// Accepted for compatibility; thin-pack encoding is not implemented (no-op)
    #[clap(long, conflicts_with = "no_thin")]
    pub thin: bool,

    /// Accepted for compatibility; thin-pack encoding is not implemented (no-op)
    #[clap(long = "no-thin", conflicts_with = "thin")]
    pub no_thin: bool,

    /// Delete remote refs that match the pushed refspecs but have no matching
    /// local source any more (Git's `push --prune`).
    #[clap(long)]
    pub prune: bool,

    /// Request an atomic push: the remote applies all ref updates together or
    /// none at all. Errors if the remote does not advertise the `atomic`
    /// capability.
    #[clap(long)]
    pub atomic: bool,

    /// Transmit a server-side option (repeatable). Errors if the remote does not
    /// advertise the `push-options` capability.
    #[clap(long = "push-option", short = 'o', value_name = "OPTION")]
    pub push_option: Vec<String>,

    /// Also push annotated tags that point at commits being pushed and are
    /// missing on the remote.
    #[clap(long)]
    pub follow_tags: bool,

    /// GPG-sign the push with a push certificate (`true`, `false`, or `if-asked`).
    /// Errors if `true` and the remote does not advertise the `push-cert`
    /// capability or no signing key is configured.
    #[clap(
        long = "signed",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_name = "MODE",
        overrides_with = "no_signed"
    )]
    pub signed: Option<String>,

    /// Do not GPG-sign the push certificate (overrides `--signed` and `push.gpgSign`).
    #[clap(long = "no-signed", overrides_with = "signed")]
    pub no_signed: bool,

    /// Path to the `git-receive-pack` executable on the remote (alias: `--exec`).
    #[clap(
        long = "receive-pack",
        visible_alias = "exec",
        value_name = "GIT_RECEIVE_PACK"
    )]
    pub receive_pack: Option<String>,

    /// Machine-readable single-line-per-ref output; conflicts with `--json`/`--machine`
    #[clap(long)]
    pub porcelain: bool,

    /// Do everything except actually send the updates
    #[clap(long, short = 'n')]
    pub dry_run: bool,

    /// Push all local branches under refs/heads/* (alias: --branches)
    #[clap(long = "all", visible_alias = "branches", overrides_with = "all")]
    pub all: bool,

    /// Push all local tag refs under refs/tags/*
    #[clap(long)]
    pub tags: bool,

    /// Mirror all local refs/heads/* and refs/tags/* to the remote, deleting remote-only refs
    #[clap(long)]
    pub mirror: bool,

    /// Bypass the `pre-push` hook. Accepted for Git parity and is a no-op:
    /// Libra's push does not run a client-side `pre-push` hook, so there is
    /// nothing to bypass.
    #[clap(long = "no-verify")]
    pub no_verify: bool,

    /// Accepted for Git compatibility; no additional output is currently emitted.
    #[clap(long, short = 'v')]
    pub verbose: bool,

    /// Internal hidden flag rewritten from Git-style boolean `push --progress`
    /// by `src/cli.rs::rewrite_push_progress_args` (ADR-PS-04).
    #[clap(
        long = "force-progress",
        hide = true,
        overrides_with_all = ["force_progress", "no_progress"]
    )]
    pub force_progress: bool,

    /// Do not show the progress meter (the "Compressing objects" / "Writing
    /// objects" reporters) on stderr, matching `git push --no-progress`.
    #[clap(
        long = "no-progress",
        overrides_with_all = ["force_progress", "no_progress"]
    )]
    pub no_progress: bool,
}

impl PushArgs {
    /// Build a programmatic push invocation for wrappers that pin the remote
    /// and exact refspecs instead of accepting the full `libra push` flag set.
    pub(crate) fn for_refspecs(repository: String, refspecs: Vec<String>) -> Self {
        Self {
            repository: Some(repository),
            refspecs,
            refspecs_from_config: false,
            set_upstream: false,
            force: false,
            delete: false,
            force_with_lease: None,
            force_if_includes: false,
            thin: false,
            no_thin: false,
            atomic: false,
            prune: false,
            push_option: Vec::new(),
            follow_tags: false,
            signed: None,
            no_signed: false,
            receive_pack: None,
            porcelain: false,
            dry_run: false,
            all: false,
            tags: false,
            mirror: false,
            no_verify: false,
            verbose: false,
            force_progress: false,
            no_progress: false,
        }
    }

    /// Like [`Self::for_refspecs`] but with a `--force-with-lease=<spec>`
    /// lease attached (`<refname>` or `<refname>:<expect>` forms). Used by
    /// `libra agent push --force-rewrite`, whose Libra-managed
    /// `refs/libra/traces` ref is rewritten wholesale by `agent clean`
    /// prunes: the lease permits the non-fast-forward update while still
    /// failing closed when the remote moved past the expected tip.
    pub(crate) fn for_refspecs_with_lease(
        repository: String,
        refspecs: Vec<String>,
        force_with_lease: String,
    ) -> Self {
        Self {
            force_with_lease: Some(Some(force_with_lease)),
            ..Self::for_refspecs(repository, refspecs)
        }
    }
}

// ---------------------------------------------------------------------------
// Structured error types
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum PushError {
    DetachedHead,

    NoRemoteConfigured,

    NoRefsInCommon,

    RemoteNotFound {
        name: String,
        suggestion: Option<String>,
    },

    LocalUpstream {
        branch: String,
    },

    InvalidRefspec(String),

    InvalidArguments(String),

    IncompatibleOptions(String),

    SourceRefNotFound(String),

    DeleteRefNotFound {
        name: String,
    },

    AmbiguousDeleteRef(String),

    UnsupportedLocalFileRemote,

    LocalPush(String),

    InvalidRemoteUrl {
        url: String,
        detail: String,
    },

    SshHostKeyPolicy(crate::command::fetch::SshHostKeyPolicyError),

    AuthenticationFailed {
        url: String,
    },

    SshPublicKeyAuthenticationFailed,

    SshConnectionFailed(crate::internal::protocol::ssh_client::SshConnectionFailed),

    DiscoveryFailed {
        url: String,
        detail: String,
    },

    Timeout {
        phase: String,
        seconds: u64,
    },

    ForceIfIncludesRejected {
        remote_ref: String,
        tracking_oid: String,
    },

    NonFastForward {
        local_ref: String,
        remote_ref: String,
    },

    PartialPushRejected {
        url: String,
        count: usize,
    },

    StaleLease {
        remote_ref: String,
        expected: String,
        found: String,
    },

    HashKindMismatch {
        remote: String,
        local: String,
    },

    ObjectCollection(String),

    PackEncoding(String),

    RemoteUnpackFailed,

    RemoteRefUpdateFailed {
        refname: String,
        reason: String,
    },

    /// A pkt-line failure whose detail starts with the shared protocol marker.
    Protocol {
        detail: String,
    },

    Network(String),

    LfsUploadFailed {
        path: String,
        oid: String,
        detail: String,
    },

    TrackingRefUpdate(String),

    RepoState(String),

    AtomicUnsupported,

    PushOptionsUnsupported,

    PushSignUnsupported,

    PushSignNoKey,

    PushSignFailed(String),
}

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every dynamic field is redacted at the Display boundary so a future
        // constructor cannot re-introduce a credential leak through stderr or JSON.
        match self {
            Self::DetachedHead => f.write_str("HEAD is detached; cannot determine what to push"),
            Self::NoRemoteConfigured => f.write_str("no configured push destination"),
            Self::NoRefsInCommon => f.write_str(
                "No refs in common and none specified; doing nothing.\nPerhaps you should specify a branch.",
            ),
            Self::RemoteNotFound { name, .. } => {
                write!(f, "remote '{}' not found", redact_url_credentials(name))
            }
            Self::LocalUpstream { branch } => write!(
                f,
                "cannot push: branch '{}' tracks a local upstream; network commands do not operate on local upstreams (issues/480 HP-16)",
                redact_url_credentials(branch)
            ),
            Self::InvalidRefspec(refspec) => {
                write!(f, "invalid refspec '{}'", redact_url_credentials(refspec))
            }
            Self::InvalidArguments(message) | Self::IncompatibleOptions(message) => {
                f.write_str(&redact_url_credentials(message))
            }
            Self::SourceRefNotFound(source) => {
                write!(
                    f,
                    "source ref '{}' not found",
                    redact_url_credentials(source)
                )
            }
            Self::DeleteRefNotFound { name } => write!(
                f,
                "unable to delete '{}': remote ref does not exist",
                redact_url_credentials(name)
            ),
            Self::AmbiguousDeleteRef(name) => write!(
                f,
                "dst refspec '{}' matches more than one remote ref",
                redact_url_credentials(name)
            ),
            Self::UnsupportedLocalFileRemote => {
                f.write_str("pushing to local file repositories is not supported")
            }
            Self::LocalPush(detail) => {
                write!(f, "local push failed: {}", redact_url_credentials(detail))
            }
            Self::InvalidRemoteUrl { url, detail } => write!(
                f,
                "invalid remote URL '{}': {}",
                redact_url_credentials(url),
                redact_url_credentials(detail)
            ),
            Self::SshHostKeyPolicy(error) => {
                f.write_str(&redact_url_credentials(&error.to_string()))
            }
            Self::AuthenticationFailed { url } => write!(
                f,
                "authentication failed for '{}'",
                redact_url_credentials(url)
            ),
            Self::SshPublicKeyAuthenticationFailed => f.write_str(
                crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE,
            ),
            Self::SshConnectionFailed(failure) => {
                f.write_str(&redact_url_credentials(&failure.to_string()))
            }
            Self::DiscoveryFailed { url, detail } => write!(
                f,
                "failed to discover references from '{}': {}",
                redact_url_credentials(url),
                redact_url_credentials(detail)
            ),
            Self::Timeout { phase, seconds } => write!(
                f,
                "network timeout during {} after {seconds}s",
                redact_url_credentials(phase)
            ),
            Self::ForceIfIncludesRejected {
                remote_ref,
                tracking_oid,
            } => write!(
                f,
                "updates were rejected for '{}': the remote-tracking tip {} has not been integrated locally (remote ref updated since checkout)",
                redact_url_credentials(remote_ref),
                redact_url_credentials(tracking_oid)
            ),
            Self::NonFastForward { remote_ref, .. } => write!(
                f,
                "cannot push to '{}': non-fast-forward update",
                redact_url_credentials(remote_ref)
            ),
            Self::PartialPushRejected { url, .. } => write!(
                f,
                "failed to push some refs to '{}'",
                redact_url_credentials(url)
            ),
            Self::StaleLease {
                remote_ref,
                expected,
                found,
            } => write!(
                f,
                "cannot push to '{}': non-fast-forward update (stale info \u{2014} the lease expects {}, but the remote ref is {})",
                redact_url_credentials(remote_ref),
                redact_url_credentials(expected),
                redact_url_credentials(found)
            ),
            Self::HashKindMismatch { remote, local } => write!(
                f,
                "remote object format '{}' does not match local '{}'",
                redact_url_credentials(remote),
                redact_url_credentials(local)
            ),
            Self::ObjectCollection(detail) => write!(
                f,
                "failed to collect objects for push: {}",
                redact_url_credentials(detail)
            ),
            Self::PackEncoding(detail) => write!(
                f,
                "pack encoding failed: {}",
                redact_url_credentials(detail)
            ),
            Self::RemoteUnpackFailed => f.write_str("remote rejected push: unpack failed"),
            Self::RemoteRefUpdateFailed { refname, reason } => write!(
                f,
                "remote rejected ref update for '{}': {}",
                redact_url_credentials(refname),
                redact_url_credentials(reason)
            ),
            Self::Protocol { detail } => f.write_str(&redact_url_credentials(detail)),
            Self::Network(detail) => write!(f, "network error: {}", redact_url_credentials(detail)),
            Self::LfsUploadFailed { path, detail, .. } => write!(
                f,
                "LFS upload failed for '{}': {}",
                redact_url_credentials(path),
                redact_url_credentials(detail)
            ),
            Self::TrackingRefUpdate(detail) => write!(
                f,
                "failed to update local tracking ref: {}",
                redact_url_credentials(detail)
            ),
            Self::RepoState(detail) => write!(
                f,
                "failed to read repository state: {}",
                redact_url_credentials(detail)
            ),
            Self::AtomicUnsupported => {
                f.write_str("the receiving end does not support --atomic push")
            }
            Self::PushOptionsUnsupported => {
                f.write_str("the receiving end does not support push options")
            }
            Self::PushSignUnsupported => {
                f.write_str("the receiving end does not support signed push")
            }
            Self::PushSignNoKey => {
                f.write_str("--signed requires a configured signing key, but none was found")
            }
            Self::PushSignFailed(detail) => write!(
                f,
                "failed to create push certificate signature: {}",
                redact_url_credentials(detail)
            ),
        }
    }
}

impl std::error::Error for PushError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SshHostKeyPolicy(error) => Some(error),
            Self::SshConnectionFailed(error) => Some(error),
            _ => None,
        }
    }
}

impl From<crate::command::fetch::SshHostKeyPolicyError> for PushError {
    fn from(error: crate::command::fetch::SshHostKeyPolicyError) -> Self {
        Self::SshHostKeyPolicy(error)
    }
}

impl From<PktLineError> for PushError {
    fn from(error: PktLineError) -> Self {
        Self::Protocol {
            detail: error.to_string(),
        }
    }
}

fn map_push_discovery_error(repo_url: &str, error: GitError) -> PushError {
    let redacted_url = redact_url_credentials(repo_url);
    match error {
        GitError::UnAuthorized(_) => PushError::AuthenticationFailed { url: redacted_url },
        GitError::IOError(error)
            if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(
                &error,
            ) =>
        {
            PushError::SshPublicKeyAuthenticationFailed
        }
        GitError::IOError(error)
            if let Some(failure) =
                crate::internal::protocol::ssh_client::ssh_connection_failed(&error) =>
        {
            PushError::SshConnectionFailed(failure)
        }
        GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) => {
            PushError::Protocol {
                detail: redact_url_credentials(&detail),
            }
        }
        GitError::NetworkError(detail)
            if crate::internal::protocol::is_protocol_v2_unsupported(&detail) =>
        {
            PushError::Protocol {
                detail: redact_url_credentials(&detail),
            }
        }
        GitError::NetworkError(detail) => {
            let lower = detail.to_lowercase();
            if lower.contains("timeout") || lower.contains("timed out") {
                PushError::Timeout {
                    phase: "discovery".to_string(),
                    seconds: PUSH_CONNECT_TIMEOUT.as_secs(),
                }
            } else {
                PushError::DiscoveryFailed {
                    url: redacted_url,
                    detail: redact_url_credentials(&detail),
                }
            }
        }
        other => PushError::DiscoveryFailed {
            url: redacted_url,
            detail: redact_url_credentials(&other.to_string()),
        },
    }
}

impl From<PushError> for CliError {
    fn from(error: PushError) -> Self {
        match &error {
            PushError::DetachedHead => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("checkout a branch before pushing")
                .with_hint("use 'libra switch <branch>' to switch"),
            PushError::NoRemoteConfigured => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("use 'libra remote add <name> <url>' to configure a remote")
                .with_hint("or specify the remote explicitly: 'libra push <remote> <branch>'"),
            PushError::NoRefsInCommon => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(1),
            PushError::RemoteNotFound { suggestion, .. } => {
                let mut err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra remote -v' to see configured remotes");
                if let Some(s) = suggestion {
                    err = err.with_priority_hint(format!("did you mean '{s}'?"));
                }
                err
            }
            PushError::LocalUpstream { .. } => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_detail("remote", ".")
                .with_detail("upstream_kind", "local")
                .with_hint("use 'libra branch --unset-upstream' to clear the local upstream")
                .with_hint("local-upstream network operations are tracked as issues/480 HP-16"),
            PushError::InvalidRefspec(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use '<name>' or '<src>:<dst>'"),
            PushError::InvalidArguments(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            PushError::IncompatibleOptions(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            PushError::SourceRefNotFound(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("verify the local branch/ref exists before pushing"),
            PushError::DeleteRefNotFound { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("check the remote's refs with 'libra ls-remote <remote>'"),
            PushError::AmbiguousDeleteRef(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("qualify the target as refs/heads/<name> or refs/tags/<name>"),
            PushError::UnsupportedLocalFileRemote => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(
                    "push to a local Libra repository is supported; a local Git target is tracked as issues/480 HP-08",
                ),
            PushError::LocalPush(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            PushError::InvalidRemoteUrl { .. } => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("check the remote URL with 'libra remote get-url <name>'"),
            PushError::SshHostKeyPolicy(policy) => policy.to_cli_error(),
            PushError::AuthenticationFailed { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("check SSH key or HTTP credentials")
                .with_hint("use 'libra config --list' to verify auth settings"),
            PushError::SshPublicKeyAuthenticationFailed => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthPermissionDenied)
                .with_hint(crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_HINT),
            PushError::SshConnectionFailed(failure) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint(libra_protocol::root_internal::ssh_connection_failed_hint(*failure)),
            PushError::DiscoveryFailed { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("check the remote URL and network connectivity"),
            PushError::Timeout { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity and retry"),
            PushError::ForceIfIncludesRejected { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_hint("integrate the remote update first: 'libra pull' (or fetch + rebase)")
                .with_hint(
                    "drop --force-if-includes only if discarding the remote update is intended",
                ),
            PushError::StaleLease { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_hint("fetch first, or pass --force to overwrite intentionally"),
            PushError::NonFastForward { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_hint("pull and integrate remote changes first: 'libra pull'")
                .with_hint("or use --force to overwrite (data loss risk)"),
            PushError::PartialPushRejected { count, .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_detail("rejected_count", count.to_string())
                .with_hint("pull and integrate remote changes first: 'libra pull'")
                .with_hint("or use --force to overwrite (data loss risk)"),
            PushError::HashKindMismatch { remote, local } => {
                let mut err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkProtocol);
                if remote == "blake3" || local == "blake3" {
                    err = err.with_hint(
                        "BLAKE3 object format is a Libra extension; standard Git does not support blake3",
                    );
                }
                err
            }
            PushError::ObjectCollection(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::InternalInvariant)
                .with_hint(format!("this is a bug; please report it at {ISSUE_URL}")),
            PushError::PackEncoding(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::InternalInvariant)
                .with_hint(format!("this is a bug; please report it at {ISSUE_URL}")),
            PushError::RemoteUnpackFailed => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("the remote server failed to process the pack; retry or check server logs"),
            PushError::RemoteRefUpdateFailed { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("the remote rejected the update; check branch protection rules"),
            PushError::Protocol { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check the remote Git service or proxy response and retry"),
            PushError::Network(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity and retry"),
            PushError::LfsUploadFailed { path, oid, .. } => {
                let mut err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint("check LFS endpoint configuration");
                if oid != "(unknown)" {
                    err = err.with_detail("oid", oid.clone());
                }
                if path != "(unknown)" {
                    err = err.with_detail("path", path.clone());
                }
                err
            }
            PushError::TrackingRefUpdate(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            PushError::RepoState(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("try 'libra status' to verify repository state"),
            PushError::AtomicUnsupported => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry without --atomic, or push to a remote that supports atomic updates"),
            PushError::PushOptionsUnsupported => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry without -o/--push-option, or push to a remote that supports push options"),
            PushError::PushSignUnsupported => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry without --signed, or push to a remote that supports signed push"),
            PushError::PushSignNoKey => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("configure a signing key (see 'libra config user.signingkey' / vault setup)"),
            PushError::PushSignFailed(_) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::InternalInvariant),
        }
    }
}

/// Decide whether to advertise the `atomic` capability. With `--atomic`, the
/// remote must have advertised `atomic` during reference discovery; otherwise
/// the push is refused up-front (matching Git's client behaviour).
fn resolve_atomic_capability(
    atomic_requested: bool,
    server_capabilities: &[String],
) -> Result<bool, PushError> {
    if !atomic_requested {
        return Ok(false);
    }
    if server_capabilities.iter().any(|cap| cap == "atomic") {
        Ok(true)
    } else {
        Err(PushError::AtomicUnsupported)
    }
}

/// Decide whether to send a push-options section. When options are supplied the
/// remote must have advertised the `push-options` capability during discovery;
/// otherwise the push is refused up-front (matching Git).
fn resolve_push_options_capability(
    options: &[String],
    server_capabilities: &[String],
) -> Result<bool, PushError> {
    if options.is_empty() {
        return Ok(false);
    }
    if server_capabilities.iter().any(|cap| cap == "push-options") {
        Ok(true)
    } else {
        Err(PushError::PushOptionsUnsupported)
    }
}

/// Encode the push-options protocol section: one pkt-line per option followed by
/// a flush-pkt, appended after the ref-update command flush and before the pack.
fn encode_push_options(options: &[String], data: &mut BytesMut) {
    for option in options {
        add_pkt_line_string(data, option.clone());
    }
    data.extend_from_slice(b"0000");
}

/// Effective signed-push mode resolved from `--signed[=<val>]`, `--no-signed`,
/// and `push.gpgSign`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignedPushMode {
    Disabled,
    True,
    IfAsked,
}

fn parse_signed_push_mode(raw: &str) -> Result<SignedPushMode, PushError> {
    parse_signed_push_mode_with_context(raw, None)
}

fn parse_signed_push_mode_with_context(
    raw: &str,
    config_key: Option<&str>,
) -> Result<SignedPushMode, PushError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(SignedPushMode::True),
        "false" | "0" | "no" | "off" => Ok(SignedPushMode::Disabled),
        "if-asked" => Ok(SignedPushMode::IfAsked),
        _ => match config_key {
            Some(key) => Err(PushError::InvalidArguments(format!(
                "bad config value '{raw}' for '{key}' (expected true, false, or if-asked)"
            ))),
            None => Err(PushError::InvalidArguments(format!(
                "bad signed argument: {raw}"
            ))),
        },
    }
}

async fn resolve_signed_push_mode(args: &PushArgs) -> Result<SignedPushMode, PushError> {
    resolve_signed_push_mode_for_target(
        args,
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
    )
    .await
}

async fn resolve_signed_push_mode_for_target(
    args: &PushArgs,
    local_target: crate::internal::config::LocalIdentityTarget<'_>,
) -> Result<SignedPushMode, PushError> {
    if args.no_signed {
        return Ok(SignedPushMode::Disabled);
    }
    if let Some(raw) = args.signed.as_deref() {
        return parse_signed_push_mode(raw);
    }
    if let Some(cfg_val) = crate::internal::config::read_cascaded_config_value_fail_closed(
        local_target,
        "push.gpgSign",
    )
    .await
    .map_err(|error| {
        PushError::RepoState(format!("failed to read config 'push.gpgSign': {error:#}"))
    })? {
        return parse_signed_push_mode_with_context(&cfg_val, Some("push.gpgSign"));
    }
    Ok(SignedPushMode::Disabled)
}

/// Resolve the push-certificate nonce for `--signed[=<val>]`.
///
/// - `Disabled`: returns `(None, None)`.
/// - `True`: requires the server to advertise `push-cert[=<nonce>]`; refuses otherwise.
/// - `IfAsked`: signs when the server advertises `push-cert[=<nonce>]`, and
///   emits Git's warning without failing when the server does not advertise it.
fn resolve_push_cert_nonce(
    mode: SignedPushMode,
    server_capabilities: &[String],
) -> Result<(Option<String>, Option<String>), PushError> {
    if mode == SignedPushMode::Disabled {
        return Ok((None, None));
    }
    for cap in server_capabilities {
        if let Some(nonce) = cap.strip_prefix("push-cert=") {
            return Ok((Some(nonce.to_string()), None));
        }
        if cap == "push-cert" {
            return Ok((Some(String::new()), None));
        }
    }
    match mode {
        SignedPushMode::True => Err(PushError::PushSignUnsupported),
        SignedPushMode::IfAsked => Ok((
            None,
            Some(
                "not sending a push certificate since the receiving end does not support --signed push"
                    .to_string(),
            ),
        )),
        SignedPushMode::Disabled => Ok((None, None)),
    }
}

/// Build the signed payload of a push certificate (Git's `certificate
/// version 0.1` text): a header block, a blank line, then one `<old> <new>
/// <ref>` command per line. This exact text is what gets GPG-signed.
fn build_push_certificate(
    pusher: &str,
    pushee: &str,
    nonce: &str,
    commands: &[(String, String, String)],
) -> String {
    let mut cert = String::new();
    cert.push_str("certificate version 0.1\n");
    cert.push_str(&format!("pusher {pusher}\n"));
    cert.push_str(&format!("pushee {pushee}\n"));
    cert.push_str(&format!("nonce {nonce}\n"));
    cert.push('\n');
    for (old, new, refname) in commands {
        cert.push_str(&format!("{old} {new} {refname}\n"));
    }
    cert
}

async fn external_gpg_sign_push_certificate(
    program: &str,
    certificate: &str,
) -> Result<String, PushError> {
    let signing_key = crate::internal::config::read_cascaded_config_value_fail_closed(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "user.signingkey",
    )
    .await
    .map_err(|e| PushError::PushSignFailed(format!("failed to read user.signingkey: {e:#}")))?
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty());

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(["--status-fd=2", "-bsa"]);
    if let Some(key) = signing_key.as_deref() {
        cmd.arg("-u").arg(key);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        PushError::PushSignFailed(format!("failed to invoke gpg program '{program}': {e}"))
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin
            .write_all(certificate.as_bytes())
            .await
            .map_err(|e| PushError::PushSignFailed(format!("failed to write cert to gpg: {e}")))?;
        let _ = stdin.shutdown().await;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| PushError::PushSignFailed(format!("gpg program '{program}' failed: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(PushError::PushSignFailed(format!(
            "gpg program '{program}' failed (exit {:?}): {stderr}",
            output.status.code()
        )));
    }
    let armored = String::from_utf8(output.stdout).map_err(|_| {
        PushError::PushSignFailed(format!("gpg program '{program}' produced non-UTF-8 output"))
    })?;
    if !armored.contains("-----BEGIN PGP SIGNATURE-----") {
        return Err(PushError::PushSignFailed(format!(
            "gpg program '{program}' did not produce an armored PGP signature"
        )));
    }
    Ok(armored)
}

/// GPG-sign a push certificate body using `gpg.program` when configured,
/// the repository's vault PGP signing key when available, or external `gpg`
/// when `user.signingkey` / `GNUPGHOME` is configured.
async fn sign_push_certificate(certificate: &str) -> Result<String, PushError> {
    if let Some(program) = crate::command::config::resolve_gpg_program()
        .await
        .map_err(|e| PushError::PushSignFailed(format!("failed to read gpg.program: {e:#}")))?
    {
        return external_gpg_sign_push_certificate(&program, certificate).await;
    }
    if let Some(unseal_key) = crate::internal::vault::load_unseal_key().await {
        let sig_hex = crate::internal::vault::pgp_sign(
            &crate::utils::util::storage_path(),
            &unseal_key,
            certificate.as_bytes(),
        )
        .await
        .map_err(|e| PushError::PushSignFailed(e.to_string()))?;
        return crate::internal::vault::signature_to_armored(&sig_hex)
            .map_err(|e| PushError::PushSignFailed(e.to_string()));
    }
    let has_signing_key = crate::internal::config::read_cascaded_config_value_fail_closed(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "user.signingkey",
    )
    .await
    .map_err(|e| PushError::PushSignFailed(format!("failed to read user.signingkey: {e:#}")))?
    .is_some_and(|v| !v.trim().is_empty());
    if has_signing_key || std::env::var_os("GNUPGHOME").is_some() {
        return external_gpg_sign_push_certificate("gpg", certificate).await;
    }
    Err(PushError::PushSignNoKey)
}

/// Frame a signed push certificate into the send-pack stream: the `push-cert`
/// announcement (carrying the capability list), the signed certificate body,
/// the armored signature, and the `push-cert-end` terminator, then a flush.
fn encode_push_cert_section(
    capability: &str,
    certificate: &str,
    armored_signature: &str,
    data: &mut BytesMut,
) {
    add_pkt_line_string(data, format!("push-cert\0{capability}\n"));
    for line in certificate.lines() {
        add_pkt_line_string(data, format!("{line}\n"));
    }
    for line in armored_signature.lines() {
        add_pkt_line_string(data, format!("{line}\n"));
    }
    add_pkt_line_string(data, "push-cert-end\n".to_string());
    data.extend_from_slice(b"0000");
}

// ---------------------------------------------------------------------------
// Structured output types
// ---------------------------------------------------------------------------

pub use libra_protocol::local_push::{PushRefUpdate, PushRefUpdateKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushUpstreamSet {
    pub branch: String,
    pub upstream: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushRefRejection {
    pub local_ref: String,
    pub remote_ref: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PushOutput {
    /// Push target remote name
    pub remote: String,
    /// Credential-redacted push target URL
    pub url: String,
    /// Ref updates performed
    pub updates: Vec<PushRefUpdate>,
    /// Refs rejected during a non-atomic push (`DEFER-PS-03`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<PushRefRejection>,
    /// Number of objects pushed
    pub objects_pushed: usize,
    /// Bytes of pack data pushed
    pub bytes_pushed: u64,
    /// Number of LFS files uploaded
    pub lfs_files_uploaded: usize,
    pub lfs_upload: LfsUploadSummary,
    /// Whether this was a dry-run
    pub dry_run: bool,
    /// Whether everything was already up-to-date
    pub up_to_date: bool,
    /// Upstream tracking branch set when exactly one upstream was recorded
    pub upstream_set: Option<String>,
    /// All upstream tracking mappings recorded by `--set-upstream` (in refname order)
    pub upstreams_set: Vec<PushUpstreamSet>,
    /// Warning messages (e.g. force push)
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Refspec parsing
// ---------------------------------------------------------------------------

/// Parsed refspec before repository state resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedRefspec {
    /// Update a remote ref from a local source ref (optional leading `+` force).
    Update {
        src: String,
        dst: String,
        force: bool,
    },
    /// Delete a remote ref by sending a zero object id.
    Delete { dst: String },
    /// A wildcard spec (`[+]refs/heads/x/*` or `[+]refs/heads/x/*:refs/heads/y/*`).
    Wildcard {
        src: String,
        dst: String,
        force: bool,
    },
    /// Push same-named branches that exist on both sides (`:` or `+:`).
    Match { force: bool },
    /// A negative refspec (`^<pattern>`) scoping the other refspecs.
    Exclude { pattern: String },
}

/// Parse a refspec string into an update or deletion request.
///
/// Supported forms:
/// - `<name>` — push local `<name>` to remote `<name>`
/// - `<src>:<dst>` — push local `<src>` to remote `<dst>`
/// - `:<dst>` — delete remote `<dst>`
///
/// Empty destinations (e.g. `src:`) are rejected.
/// Match `name` against a single-`*` wildcard pattern, returning the captured
/// middle segment.
fn wildcard_capture(pattern: &str, name: &str) -> Option<String> {
    let (prefix, suffix) = pattern.split_once('*')?;
    let rest = name.strip_prefix(prefix)?;
    let captured = rest.strip_suffix(suffix)?;
    Some(captured.to_string())
}

/// Whether a negative refspec matches `name` (an exact name or a single-`*`
/// pattern, like Git's `refspec_match`).
fn negative_refspec_matches(pattern: &str, name: &str) -> bool {
    if pattern.contains('*') {
        wildcard_capture(pattern, name).is_some()
    } else {
        name == pattern || name == format!("refs/heads/{pattern}")
    }
}

/// Every local branch and tag whose full name matches `pattern`, paired with its
/// resolved tip so the planner can build an update per ref.
async fn expand_wildcard_local_refs(
    pattern: &str,
) -> Result<Vec<(String, ResolvedLocalRef)>, PushError> {
    let mut names: Vec<String> = Vec::new();
    if let Some((prefix, _)) = pattern.split_once('*')
        && (prefix.is_empty() || prefix.starts_with("refs/heads/"))
    {
        for branch in crate::internal::branch::Branch::list_branches_result(None)
            .await
            .unwrap_or_default()
        {
            names.push(format!("refs/heads/{}", branch.name));
        }
    }
    if let Some((prefix, _)) = pattern.split_once('*')
        && (prefix.is_empty() || prefix.starts_with("refs/tags/"))
        && let Ok(tags) = crate::internal::tag::list().await
    {
        for tag in tags {
            names.push(format!("refs/tags/{}", tag.name));
        }
    }
    names.sort();
    names.dedup();
    let mut out = Vec::new();
    for name in names {
        if wildcard_capture(pattern, &name).is_none() {
            continue;
        }
        let resolved = resolve_local_ref(&name).await?;
        out.push((name, resolved));
    }
    Ok(out)
}

fn parse_refspec(refspec: &str) -> Result<ParsedRefspec, PushError> {
    if refspec.is_empty() {
        return Err(PushError::InvalidRefspec(refspec.to_string()));
    }
    if let Some(pattern) = refspec.strip_prefix('^') {
        if pattern.is_empty()
            || pattern.contains(':')
            || pattern.starts_with('+')
            || pattern.starts_with('^')
        {
            return Err(PushError::InvalidRefspec(refspec.to_string()));
        }
        return Ok(ParsedRefspec::Exclude {
            pattern: pattern.to_string(),
        });
    }

    let (force, body) = match refspec.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, refspec),
    };
    if body.is_empty() || body.starts_with('^') {
        return Err(PushError::InvalidRefspec(refspec.to_string()));
    }
    if body == ":" {
        return Ok(ParsedRefspec::Match { force });
    }

    // Only 0 or 1 colon is valid; reject multi-colon forms like "a:b:c"
    if body.matches(':').count() > 1 {
        return Err(PushError::InvalidRefspec(refspec.to_string()));
    }

    if let Some((src, dst)) = body.split_once(':') {
        if dst.is_empty() {
            return Err(PushError::InvalidRefspec(refspec.to_string()));
        }
        if src.is_empty() {
            Ok(ParsedRefspec::Delete {
                dst: dst.to_string(),
            })
        } else if src.contains('*') || dst.contains('*') {
            Ok(ParsedRefspec::Wildcard {
                src: src.to_string(),
                dst: dst.to_string(),
                force,
            })
        } else {
            Ok(ParsedRefspec::Update {
                src: src.to_string(),
                dst: dst.to_string(),
                force,
            })
        }
    } else if body.contains('*') {
        Ok(ParsedRefspec::Wildcard {
            src: body.to_string(),
            dst: body.to_string(),
            force,
        })
    } else {
        Ok(ParsedRefspec::Update {
            src: body.to_string(),
            dst: body.to_string(),
            force,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRefKind {
    Branch,
    Tag,
    DetachedHead,
}

#[derive(Debug, Clone)]
struct ResolvedLocalRef {
    full_ref: String,
    oid: ObjectHash,
    kind: LocalRefKind,
}

#[derive(Debug, Clone)]
struct RefUpdatePlan {
    update: PushRefUpdate,
    old_oid: ObjectHash,
    new_oid: Option<ObjectHash>,
    local_kind: Option<LocalRefKind>,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

pub async fn execute(args: PushArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Reads current branch and remote configuration.
/// - Negotiates with the remote server and uploads pack data/ref updates.
/// - May update upstream tracking configuration when `--set-upstream` is used.
/// - Renders push status in human or JSON form.
///
/// # Errors
/// Returns [`CliError`] when arguments are incomplete, HEAD is detached, remote
/// configuration is missing, authentication/network negotiation fails, pack data
/// cannot be read, or upstream config cannot be written.
/// Expand Git's two-token `tag <name>` refspec shorthand (matching
/// `builtin/push.c::set_refspecs`): each `"tag"` followed by `<name>` collapses
/// into `refs/tags/<name>`. A lone trailing `"tag"` without a following name is
/// left unchanged so it resolves as an ordinary ref or returns `SourceRefNotFound`.
fn expand_tag_shorthand(refspecs: Vec<String>) -> Result<Vec<String>, PushError> {
    let mut out = Vec::with_capacity(refspecs.len());
    let mut iter = refspecs.into_iter().peekable();
    while let Some(token) = iter.next() {
        if token == "tag"
            && let Some(name) = iter.next()
        {
            if name.is_empty() || name.contains(':') {
                return Err(PushError::InvalidRefspec(format!("tag {name}")));
            }
            if name.starts_with("refs/tags/") {
                out.push(name);
            } else {
                out.push(format!("refs/tags/{name}"));
            }
        } else {
            out.push(token);
        }
    }
    Ok(out)
}

/// Look up `remotes.<group>` remote group configuration (space-separated list
/// of configured remote names; supports multi-valued entries and `-c` overrides).
async fn resolve_remote_group(name: &str) -> Result<Option<Vec<String>>, PushError> {
    let key = format!("remotes.{name}");
    let values = crate::internal::config::read_cascaded_config_values_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        &key,
    )
    .await
    .map_err(|error| PushError::RepoState(format!("failed to read config '{key}': {error}")))?;
    let members: Vec<String> = values
        .into_iter()
        .flat_map(|v| {
            v.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if members.is_empty() {
        Ok(None)
    } else {
        Ok(Some(members))
    }
}

fn validate_source_ref_name(input: &str, original: &str) -> Result<(), PushError> {
    if input == "HEAD" {
        return Ok(());
    }
    if input.starts_with("refs/heads/") || input.starts_with("refs/tags/") {
        return ensure_valid_ref(input.to_string(), original).map(|_| ());
    }
    if input.starts_with("refs/") {
        return Err(PushError::InvalidRefspec(original.to_string()));
    }
    ensure_valid_ref(format!("refs/heads/{input}"), original).map(|_| ())
}

fn validate_destination_ref_name(input: &str, original: &str) -> Result<(), PushError> {
    if input.starts_with("refs/") {
        ensure_valid_ref(input.to_string(), original).map(|_| ())
    } else {
        ensure_valid_ref(format!("refs/heads/{input}"), original).map(|_| ())
    }
}

fn validate_refspec_syntax(refspecs: &[String]) -> Result<(), PushError> {
    for refspec in refspecs {
        match parse_refspec(refspec)? {
            ParsedRefspec::Update { src, dst, .. } => {
                validate_source_ref_name(&src, refspec)?;
                validate_destination_ref_name(&dst, refspec)?;
            }
            ParsedRefspec::Delete { dst } => {
                normalize_delete_ref(&dst)?;
            }
            ParsedRefspec::Wildcard { src, dst, .. } => {
                if src.matches('*').count() != 1 || dst.matches('*').count() != 1 {
                    return Err(PushError::InvalidRefspec(refspec.clone()));
                }
                let src_candidate = src.replacen('*', "x", 1);
                let dst_candidate = dst.replacen('*', "x", 1);
                validate_source_ref_name(&src_candidate, refspec)?;
                validate_destination_ref_name(&dst_candidate, refspec)?;
            }
            ParsedRefspec::Exclude { pattern } => {
                let stars = pattern.matches('*').count();
                if stars > 1 {
                    return Err(PushError::InvalidRefspec(refspec.clone()));
                }
                if stars == 1 {
                    let candidate = pattern.replacen('*', "x", 1);
                    validate_destination_ref_name(&candidate, refspec)?;
                } else {
                    validate_destination_ref_name(&pattern, refspec)?;
                }
            }
            ParsedRefspec::Match { .. } => {}
        }
    }
    Ok(())
}

fn validate_and_rewrite_cli_args(args: &PushArgs, output: &OutputConfig) -> CliResult<Vec<String>> {
    validate_ref_set_selectors(args).map_err(CliError::from)?;
    // Expand `tag <name>` shorthand BEFORE `--delete` rewriting so both
    // `push origin tag v1.0` and `push --delete origin tag v1.0` work cleanly.
    let refspecs = expand_tag_shorthand(args.refspecs.clone()).map_err(CliError::from)?;
    // `-d`/`--delete`: rewrite each positional REFSPEC into a `:<ref>` deletion
    // request, reusing the existing deletion path.
    let refspecs = apply_delete_flag(
        refspecs,
        args.delete,
        args.set_upstream,
        args.tags,
        args.mirror,
    )
    .map_err(CliError::from)?;

    // `--porcelain` is mutually exclusive with any JSON mode. The global
    // `--json`/`--machine` flags live on `Cli`, not `PushArgs`, so clap cannot
    // express this — enforce it here (`is_json()` covers both, since `--machine`
    // implies `--json=ndjson`).
    if args.porcelain && output.is_json() {
        return Err(CliError::command_usage(
            "--porcelain cannot be combined with --json or --machine",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("choose one machine-readable format: --porcelain or --json/--machine"));
    }

    let validated_args = PushArgs {
        refspecs: refspecs.clone(),
        ..args.clone()
    };
    validate_push_args(&validated_args).map_err(CliError::from)?;
    if !args.no_signed
        && let Some(raw) = args.signed.as_deref()
    {
        parse_signed_push_mode(raw).map_err(CliError::from)?;
    }
    validate_refspec_syntax(&refspecs).map_err(CliError::from)?;

    Ok(refspecs)
}

/// Validate pure CLI option conflicts, `--delete`/`tag` syntax,
/// `validate_push_args` rules, `--signed=<val>`, and explicit refspec syntax
/// before entering the central operation boundary so exit-129 refusals perform
/// no pre-snapshot or operation-log writes.
pub(crate) fn validate_cli_args(args: &PushArgs, output: &OutputConfig) -> CliResult<()> {
    validate_and_rewrite_cli_args(args, output).map(|_| ())
}

pub async fn execute_safe(args: PushArgs, output: &OutputConfig) -> CliResult<()> {
    let mut args = args;
    args.refspecs = validate_and_rewrite_cli_args(&args, output)?;

    // `remotes.<group>` expansion (CFP-20 / t5566-push-group.sh): checked after
    // `ConfigKv::remote_config` returns `None` and before local-path fallback.
    if let Some(repo_arg) = args.repository.clone()
        && !should_fail_remote_config_read()
        && ConfigKv::remote_config(&repo_arg)
            .await
            .map_err(|error| CliError::from(PushError::RepoState(error.to_string())))?
            .is_none()
        && let Some(group_remotes) = resolve_remote_group(&repo_arg)
            .await
            .map_err(CliError::from)?
    {
        if args.atomic {
            return Err(CliError::from(PushError::IncompatibleOptions(format!(
                "--atomic can only be used when pushing to one remote (cannot use --atomic with remote group '{repo_arg}')"
            ))));
        }
        let porcelain = args.porcelain;
        let mut any_mutated = false;
        let mut first_error: Option<CliError> = None;
        for member in group_remotes {
            if !output.quiet && !output.is_json() {
                println!("Pushing to {member}");
            }
            let mut member_args = args.clone();
            member_args.repository = Some(member.clone());
            if member_args.refspecs.is_empty()
                && !member_args.all
                && !member_args.tags
                && !member_args.mirror
            {
                member_args.refspecs = configured_push_refspecs(&member).await;
                member_args.refspecs_from_config = true;
            }
            match run_push(member_args, output).await.map_err(CliError::from) {
                Ok(result) => {
                    if !result.dry_run && !result.up_to_date && !result.updates.is_empty() {
                        any_mutated = true;
                    }
                    render_push_output(&result, output, porcelain)?;
                    if !result.rejected.is_empty() {
                        let partial_err = CliError::from(PushError::PartialPushRejected {
                            url: result.url.clone(),
                            count: result.rejected.len(),
                        });
                        if first_error.is_none() {
                            first_error = Some(partial_err);
                        } else {
                            partial_err.print_stderr();
                        }
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    } else {
                        err.print_stderr();
                    }
                }
            }
        }
        if any_mutated {
            dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_PUSH).await;
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        return Ok(());
    }

    // `remote.<name>.push` supplies the refspecs for a repository-only push;
    // explicit command-line refspecs (or `--all`/`--tags`/`--mirror`) win outright.
    if args.refspecs.is_empty()
        && !args.all
        && !args.tags
        && !args.mirror
        && let Some(repository) = args.repository.clone()
    {
        args.refspecs = configured_push_refspecs(&repository).await;
        args.refspecs_from_config = true;
    }

    validate_push_args(&args).map_err(CliError::from)?;

    let porcelain = args.porcelain;
    let result = run_push(args, output).await.map_err(CliError::from)?;
    render_push_output(&result, output, porcelain)?;
    if !result.dry_run && !result.up_to_date && !result.updates.is_empty() {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_PUSH).await;
    }
    if !result.rejected.is_empty() {
        return Err(CliError::from(PushError::PartialPushRejected {
            url: result.url,
            count: result.rejected.len(),
        }));
    }
    Ok(())
}

/// Apply `-d`/`--delete`: turn each plain ref name into a `:<ref>` deletion
/// refspec. `--delete` requires at least one ref, rejects refspecs that already
/// carry a `:`, and cannot be combined with `--set-upstream`/`--tags`/`--mirror`.
fn apply_delete_flag(
    refspecs: Vec<String>,
    delete: bool,
    set_upstream: bool,
    tags: bool,
    mirror: bool,
) -> Result<Vec<String>, PushError> {
    if !delete {
        return Ok(refspecs);
    }
    if set_upstream || tags || mirror {
        return Err(PushError::InvalidArguments(
            "--delete cannot be combined with --set-upstream, --tags, or --mirror".to_string(),
        ));
    }
    if refspecs.is_empty() {
        return Err(PushError::InvalidArguments(
            "--delete requires at least one ref to delete".to_string(),
        ));
    }
    refspecs
        .into_iter()
        .map(|refspec| {
            if refspec.contains(':') {
                Err(PushError::InvalidArguments(format!(
                    "--delete does not accept a ':' refspec: '{refspec}'"
                )))
            } else {
                Ok(format!(":{refspec}"))
            }
        })
        .collect()
}

/// Every `remote.<name>.push` value, in configuration order.
async fn configured_push_refspecs(remote: &str) -> Vec<String> {
    let prefix = format!("remote.{remote}.");
    crate::internal::config::ConfigKv::get_var_all_case_insensitive(&prefix, "push")
        .await
        .map(|entries| {
            entries
                .into_iter()
                .filter(|entry| !entry.value.trim().is_empty())
                .map(|entry| entry.value)
                .collect()
        })
        .unwrap_or_default()
}

/// Enforce Git's `--all`/`--branches` mutual-exclusion rules before repository
/// resolution or `--delete` rewriting (issues/531 ADR-PS-02):
/// - Combining `--all`/`--branches` with any of `--delete`, `--tags`, `--mirror`
///   formats Git's `die_for_incompatible_opt4` message in fixed option order.
/// - Combining `--all`/`--branches` with positional refspecs reports
///   `--all can't be combined with refspecs`.
fn validate_ref_set_selectors(args: &PushArgs) -> Result<(), PushError> {
    if !args.all {
        return Ok(());
    }
    let mut active = Vec::with_capacity(4);
    if args.delete {
        active.push("--delete");
    }
    if args.tags {
        active.push("--tags");
    }
    active.push("--all/--branches");
    if args.mirror {
        active.push("--mirror");
    }
    if active.len() >= 2 {
        let msg = match active.as_slice() {
            [a, b] => format!("options '{a}' and '{b}' cannot be used together"),
            [a, b, c] => format!("options '{a}', '{b}', and '{c}' cannot be used together"),
            [a, b, c, d] => {
                format!("options '{a}', '{b}', '{c}', and '{d}' cannot be used together")
            }
            _ => unreachable!("active has at most 4 elements"),
        };
        return Err(PushError::IncompatibleOptions(msg));
    }
    if !args.refspecs.is_empty() {
        return Err(PushError::IncompatibleOptions(
            "--all can't be combined with refspecs".to_string(),
        ));
    }
    Ok(())
}

/// Git's `push.default` policy controlling repository-only / bare `push` when
/// no explicit refspec or `remote.<name>.push` is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushDefault {
    Simple,
    Current,
    Upstream,
    Matching,
    Nothing,
}

async fn resolve_push_default() -> Result<PushDefault, PushError> {
    let raw = crate::internal::config::read_cascaded_config_value(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "push.default",
    )
    .await
    .map_err(|e| PushError::RepoState(format!("failed to read push.default: {e}")))?;
    let Some(val) = raw else {
        return Ok(PushDefault::Simple);
    };
    match val.trim().to_ascii_lowercase().as_str() {
        "" | "simple" => Ok(PushDefault::Simple),
        "current" => Ok(PushDefault::Current),
        "upstream" | "tracking" => Ok(PushDefault::Upstream),
        "matching" => Ok(PushDefault::Matching),
        "nothing" => Ok(PushDefault::Nothing),
        other => Err(PushError::InvalidArguments(format!(
            "malformed value for push.default: '{other}'"
        ))),
    }
}

async fn resolve_push_auto_setup_remote() -> bool {
    crate::internal::config::read_cascaded_config_value(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "push.autoSetupRemote",
    )
    .await
    .ok()
    .flatten()
    .and_then(|v| crate::internal::config::parse_git_config_bool(&v))
    .unwrap_or(false)
}

/// Planned default-push action resolved from `push.default`.
enum DefaultPushResolution {
    /// Push one local branch to a specific remote branch ref (optionally
    /// auto-setting upstream when `push.autoSetupRemote` is enabled).
    SingleBranch {
        local_branch: String,
        remote_ref: String,
        auto_set_upstream: bool,
    },
    /// Push every local branch that already exists on the remote (`matching`).
    Matching,
}

async fn resolve_default_push_plan(
    push_default: PushDefault,
    repository: &str,
    current_branch: Option<&str>,
) -> Result<DefaultPushResolution, PushError> {
    match push_default {
        PushDefault::Nothing => Err(PushError::InvalidArguments(
            "You didn't specify any refspecs to push, and push.default is \"nothing\".".to_string(),
        )),
        PushDefault::Matching => Ok(DefaultPushResolution::Matching),
        PushDefault::Current => {
            let branch = current_branch.ok_or(PushError::DetachedHead)?;
            let auto_set_upstream = resolve_push_auto_setup_remote().await
                && ConfigKv::get(&format!("branch.{branch}.merge"))
                    .await
                    .ok()
                    .flatten()
                    .is_none();
            Ok(DefaultPushResolution::SingleBranch {
                local_branch: branch.to_string(),
                remote_ref: format!("refs/heads/{branch}"),
                auto_set_upstream,
            })
        }
        PushDefault::Upstream => {
            let branch = current_branch.ok_or(PushError::DetachedHead)?;
            let configured_remote = ConfigKv::get_remote(branch).await.ok().flatten();
            let configured_merge = ConfigKv::get(&format!("branch.{branch}.merge"))
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let (Some(up_remote), Some(up_merge)) = (configured_remote, configured_merge) else {
                return Err(PushError::InvalidArguments(format!(
                    "The current branch '{branch}' has no upstream branch. \
                     To push the current branch and set the remote as upstream, use \
                     'libra push --set-upstream {repository} {branch}'"
                )));
            };
            if up_remote != repository {
                return Err(PushError::InvalidArguments(format!(
                    "You are pushing to remote '{repository}', which is not the upstream of \
                     your current branch '{branch}', without telling me what to push to update \
                     which remote branch."
                )));
            }
            let remote_ref = normalize_branch_ref(&up_merge)?;
            Ok(DefaultPushResolution::SingleBranch {
                local_branch: branch.to_string(),
                remote_ref,
                auto_set_upstream: false,
            })
        }
        PushDefault::Simple => {
            let branch = current_branch.ok_or(PushError::DetachedHead)?;
            let fetch_remote = ConfigKv::get_remote(branch)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "origin".to_string());
            let is_triangular = fetch_remote != repository;
            if is_triangular {
                return Ok(DefaultPushResolution::SingleBranch {
                    local_branch: branch.to_string(),
                    remote_ref: format!("refs/heads/{branch}"),
                    auto_set_upstream: false,
                });
            }
            let configured_merge = ConfigKv::get(&format!("branch.{branch}.merge"))
                .await
                .ok()
                .flatten()
                .map(|e| e.value);
            let Some(up_merge) = configured_merge else {
                if resolve_push_auto_setup_remote().await {
                    return Ok(DefaultPushResolution::SingleBranch {
                        local_branch: branch.to_string(),
                        remote_ref: format!("refs/heads/{branch}"),
                        auto_set_upstream: true,
                    });
                }
                return Err(PushError::InvalidArguments(format!(
                    "The current branch '{branch}' has no upstream branch. \
                     To push the current branch and set the remote as upstream, use \
                     'libra push --set-upstream {repository} {branch}'"
                )));
            };
            let normalized_merge = normalize_branch_ref(&up_merge)?;
            let expected = format!("refs/heads/{branch}");
            if normalized_merge != expected {
                return Err(PushError::InvalidArguments(format!(
                    "The upstream branch of your current branch does not match the name of your \
                     current branch ('{branch}' vs '{up_merge}')."
                )));
            }
            Ok(DefaultPushResolution::SingleBranch {
                local_branch: branch.to_string(),
                remote_ref: expected,
                auto_set_upstream: false,
            })
        }
    }
}

fn validate_push_args(args: &PushArgs) -> Result<(), PushError> {
    if args.repository.is_none() && (!args.refspecs.is_empty() || args.tags || args.mirror) {
        return Err(PushError::InvalidArguments(
            "repository is required when specifying refspecs, --tags, or --mirror".to_string(),
        ));
    }
    if args.set_upstream && !args.all && (args.refspecs.len() > 1 || args.tags) {
        return Err(PushError::InvalidArguments(
            "--set-upstream requires exactly one branch refspec".to_string(),
        ));
    }
    if args.mirror && (!args.refspecs.is_empty() || args.tags || args.set_upstream) {
        return Err(PushError::InvalidArguments(
            "--mirror cannot be combined with refspecs, --tags, or --set-upstream".to_string(),
        ));
    }

    Ok(())
}

/// Resolve the default push destination when no `<repository>` argument was
/// supplied (`DEFER-PS-04` / `DEFER-PS-06`), following Git's precedence:
/// `branch.<current>.pushRemote` -> `remote.pushDefault` -> `branch.<current>.remote`
/// -> configured `origin` -> sole configured remote.
async fn resolve_default_push_remote(current_branch: Option<&str>) -> Result<String, PushError> {
    if let Some(branch) = current_branch
        && let Some(val) = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            &format!("branch.{branch}.pushRemote"),
        )
        .await
        .map_err(|error| {
            PushError::RepoState(format!(
                "failed to read branch.{branch}.pushRemote: {error:#}"
            ))
        })?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return Ok(val);
    }
    if let Some(val) = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "remote.pushDefault",
    )
    .await
    .map_err(|error| PushError::RepoState(format!("failed to read remote.pushDefault: {error:#}")))?
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty())
    {
        return Ok(val);
    }
    if let Some(branch) = current_branch
        && let Some(remote) = ConfigKv::get_remote(branch).await.ok().flatten()
    {
        return Ok(remote);
    }
    if ConfigKv::remote_config("origin")
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?
        .is_some()
    {
        return Ok("origin".to_string());
    }
    let remotes = ConfigKv::all_remote_configs()
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    if remotes.len() == 1 {
        return Ok(remotes[0].name.clone());
    }
    Err(PushError::NoRemoteConfigured)
}

async fn validate_local_refspecs(args: &PushArgs) -> Result<(), PushError> {
    if args.mirror || args.all {
        return Ok(());
    }

    validate_refspec_syntax(&args.refspecs)?;

    for refspec in &args.refspecs {
        if let ParsedRefspec::Update { src, dst, .. } = parse_refspec(refspec)? {
            let local_ref = resolve_local_ref(&src).await?;
            normalize_destination_ref_for_source(&src, &dst, &local_ref)?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Pure execution
// ---------------------------------------------------------------------------

#[cfg(debug_assertions)]
fn should_fail_remote_config_read() -> bool {
    std::env::var_os("LIBRA_TEST").as_deref() == Some(std::ffi::OsStr::new("1"))
        && std::env::var_os("LIBRA_TEST_PUSH_FAIL_REMOTE_CONFIG_READ").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

#[cfg(not(debug_assertions))]
fn should_fail_remote_config_read() -> bool {
    false
}

#[cfg(debug_assertions)]
fn should_fail_upstream_write(branch: &str) -> bool {
    std::env::var_os("LIBRA_TEST").as_deref() == Some(std::ffi::OsStr::new("1"))
        && std::env::var_os("LIBRA_TEST_BRANCH_FAIL_UPSTREAM_WRITE").as_deref()
            == Some(std::ffi::OsStr::new(branch))
}

#[cfg(not(debug_assertions))]
fn should_fail_upstream_write(_branch: &str) -> bool {
    false
}

fn git_target_has_receive_hooks(target_path: &Path) -> bool {
    let git_dir = if target_path.join(".git").is_dir() {
        target_path.join(".git")
    } else {
        target_path.to_path_buf()
    };
    let hooks_dir = git_dir.join("hooks");
    for name in ["pre-receive", "update", "post-receive"] {
        let hook = hooks_dir.join(name);
        if let Ok(meta) = std::fs::metadata(&hook)
            && meta.is_file()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
            #[cfg(not(unix))]
            {
                return true;
            }
        }
    }
    false
}

/// Active local `receive-pack` subprocess spawned via `--receive-pack`/`--exec`
/// (or for a local Git target that has receive hooks / `receive.certNonceSeed`
/// / `--signed`). Holds stdin/stdout open across discovery and pack transfer so
/// stateful wrappers and live push-cert nonces work identically to Git.
struct LocalReceivePackChild {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
}

fn build_local_receive_pack_command(
    program: &str,
    target_path: &Path,
) -> Result<tokio::process::Command, PushError> {
    #[cfg(unix)]
    {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c")
            .arg(format!("{program} \"$1\""))
            .arg("sh")
            .arg(target_path);
        Ok(c)
    }
    #[cfg(not(unix))]
    {
        // Unlike cmd.exe or raw CreateProcess, the shared Windows tokenizer
        // preserves native backslashes in both quoted and unquoted executable
        // paths while still splitting a multi-word receive-pack command into
        // argv without invoking a shell. Append the repository path as the
        // final argument, matching Git's local receive-pack invocation.
        let (envs, executable, args) = parse_local_receive_pack_command(program)?;
        let mut c = tokio::process::Command::new(executable);
        c.envs(envs).args(args).arg(target_path);
        Ok(c)
    }
}

#[cfg(not(unix))]
type LocalReceivePackCommand = (Vec<(String, String)>, String, Vec<String>);

#[cfg(not(unix))]
fn parse_local_receive_pack_command(program: &str) -> Result<LocalReceivePackCommand, PushError> {
    let parts =
        crate::utils::command_line::split_windows_command_line(program).map_err(|error| {
            PushError::LocalPush(format!("invalid receive-pack command '{program}': {error}"))
        })?;
    let mut parts = parts.into_iter().peekable();
    let mut envs = Vec::new();
    while let Some(token) = parts.peek() {
        let Some((key, value)) = token.split_once('=') else {
            break;
        };
        let mut bytes = key.bytes();
        let valid_name = bytes.next().is_some_and(|first| {
            (first.is_ascii_alphabetic() || first == b'_')
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if !valid_name {
            break;
        }
        let key = key.to_string();
        let value = value.to_string();
        parts.next();
        envs.push((key, value));
    }
    let Some(executable) = parts.next() else {
        return Err(PushError::LocalPush(format!(
            "invalid receive-pack command '{program}': missing executable"
        )));
    };
    if executable.is_empty() {
        return Err(PushError::LocalPush(format!(
            "invalid receive-pack command '{program}': executable cannot be empty"
        )));
    }
    Ok((envs, executable, parts.collect()))
}

impl LocalReceivePackChild {
    async fn spawn_and_discover(
        program: &str,
        target_path: &Path,
    ) -> Result<(Self, crate::internal::protocol::DiscoveryResult), PushError> {
        let mut cmd = build_local_receive_pack_command(program, target_path)?;
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            PushError::LocalPush(format!("failed to spawn receive-pack '{program}': {e}"))
        })?;
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().ok_or_else(|| {
            PushError::LocalPush("receive-pack child stdout not captured".to_string())
        })?;
        let stderr = child.stderr.take();

        // Read v0/v1 reference advertisement pkt-lines until flush `0000`.
        let adv_bytes = tokio::time::timeout(PUSH_CONNECT_TIMEOUT, async {
            use tokio::io::AsyncReadExt;
            let mut out = BytesMut::new();
            let mut header = [0u8; 4];
            loop {
                match stdout.read_exact(&mut header).await {
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                        break;
                    }
                    Err(err) => return Err(err),
                }
                out.extend_from_slice(&header);
                let header_str = std::str::from_utf8(&header).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "non-UTF-8 pkt-line header from receive-pack",
                    )
                })?;
                let len = usize::from_str_radix(header_str, 16).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("invalid pkt-line header '{header_str}' from receive-pack"),
                    )
                })?;
                if len == 0 {
                    break;
                }
                if len < 4 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("invalid pkt-line length {len} from receive-pack"),
                    ));
                }
                let payload_len = len - 4;
                let mut payload = vec![0u8; payload_len];
                stdout.read_exact(&mut payload).await?;
                out.extend_from_slice(&payload);
            }
            Ok::<Bytes, std::io::Error>(out.freeze())
        })
        .await
        .map_err(|_| PushError::Timeout {
            phase: "discovery".to_string(),
            seconds: PUSH_CONNECT_TIMEOUT.as_secs(),
        })?
        .map_err(|e| {
            PushError::LocalPush(format!(
                "receive-pack '{program}' discovery read failed: {e}"
            ))
        })?;

        if adv_bytes.is_empty() {
            let mut err_buf = Vec::new();
            if let Some(mut se) = stderr {
                use tokio::io::AsyncReadExt;
                let _ = se.read_to_end(&mut err_buf).await;
            }
            let status = child.wait().await.ok();
            let detail = String::from_utf8_lossy(&err_buf).trim().to_string();
            return Err(PushError::LocalPush(format!(
                "receive-pack '{program}' exited ({status:?}) without advertising refs{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }

        let discovery =
            crate::internal::protocol::parse_discovered_references(adv_bytes, ReceivePack)
                .map_err(|e| map_push_discovery_error(&target_path.display().to_string(), e))?;

        Ok((
            Self {
                child,
                stdin,
                stdout: Some(stdout),
                stderr,
            },
            discovery,
        ))
    }

    async fn close_without_push(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(b"0000").await;
            let _ = stdin.shutdown().await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }

    async fn send_and_finish(mut self, payload: Bytes) -> Result<Bytes, PushError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Some(mut stdin) = self.stdin.take() {
            tokio::time::timeout(PUSH_IDLE_TIMEOUT, stdin.write_all(&payload))
                .await
                .map_err(|_| PushError::Timeout {
                    phase: "send-pack".to_string(),
                    seconds: PUSH_IDLE_TIMEOUT.as_secs(),
                })?
                .map_err(|e| {
                    PushError::LocalPush(format!("failed to write to receive-pack: {e}"))
                })?;
            let _ = stdin.shutdown().await;
        }

        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let stdout_fut = async {
            if let Some(mut so) = self.stdout.take() {
                so.read_to_end(&mut stdout_buf).await
            } else {
                Ok(0)
            }
        };
        let stderr_fut = async {
            if let Some(mut se) = self.stderr.take() {
                se.read_to_end(&mut stderr_buf).await
            } else {
                Ok(0)
            }
        };
        let (so_res, _se_res) = tokio::time::timeout(PUSH_IDLE_TIMEOUT, async {
            tokio::join!(stdout_fut, stderr_fut)
        })
        .await
        .map_err(|_| PushError::Timeout {
            phase: "receive-pack".to_string(),
            seconds: PUSH_IDLE_TIMEOUT.as_secs(),
        })?;
        so_res.map_err(|e| {
            PushError::LocalPush(format!("failed to read receive-pack output: {e}"))
        })?;

        let stderr_text = String::from_utf8_lossy(&stderr_buf);
        for line in stderr_text.lines() {
            if !line.is_empty() {
                eprintln!("remote: {line}");
            }
        }

        let status = tokio::time::timeout(PUSH_IDLE_TIMEOUT, self.child.wait())
            .await
            .map_err(|_| PushError::Timeout {
                phase: "receive-pack".to_string(),
                seconds: PUSH_IDLE_TIMEOUT.as_secs(),
            })?
            .map_err(|e| PushError::LocalPush(format!("failed waiting on receive-pack: {e}")))?;

        if stdout_buf.is_empty() && !status.success() {
            let detail = stderr_text.trim();
            return Err(PushError::LocalPush(if detail.is_empty() {
                format!("receive-pack failed with exit status {:?}", status.code())
            } else {
                detail.to_string()
            }));
        }

        Ok(Bytes::from(stdout_buf))
    }
}

/// Pure execution entry point. Does NOT render output — returns [`PushOutput`]
/// on success for the caller to render.
pub async fn run_push(args: PushArgs, output: &OutputConfig) -> Result<PushOutput, PushError> {
    let mut args = args;
    validate_ref_set_selectors(&args)?;
    validate_push_args(&args)?;

    let signed_mode = resolve_signed_push_mode(&args).await?;

    let current_branch = match Head::current().await {
        Head::Branch(name) => Some(name),
        Head::Detached(_) => None,
    };
    let repository = match args.repository.clone() {
        Some(repo) => repo,
        None => match resolve_default_push_remote(current_branch.as_deref()).await {
            Ok(repo) => repo,
            Err(PushError::NoRemoteConfigured)
                if current_branch.is_none() && !args.all && !args.mirror && !args.tags =>
            {
                return Err(PushError::DetachedHead);
            }
            Err(err) => return Err(err),
        },
    };

    let configured_remote = if should_fail_remote_config_read() {
        return Err(PushError::RepoState(
            "LIBRA_TEST_PUSH_FAIL_REMOTE_CONFIG_READ failpoint".to_string(),
        ));
    } else {
        ConfigKv::remote_config(&repository)
            .await
            .map_err(|error| PushError::RepoState(error.to_string()))?
    };
    let is_configured_remote = configured_remote.is_some();
    if !is_configured_remote
        && let Some(_group) = resolve_remote_group(&repository).await?
        && args.atomic
    {
        return Err(PushError::IncompatibleOptions(format!(
            "--atomic can only be used when pushing to one remote (cannot use --atomic with remote group '{repository}')"
        )));
    }
    let repo_url = match configured_remote {
        Some(cfg) => cfg.url,
        None => {
            // `ADR-PS-01`: an unconfigured name that is an explicit URL/path or
            // exists on disk is forwarded verbatim as an anonymous local target
            // (a configured remote of the same name already won above, and a
            // config read failure returned `RepoState` without falling back).
            // `FP-02`/`ADR-FP-01`: also preserve sibling Libra bare-dir lookup.
            if crate::internal::protocol::repository_arg::is_anonymous_repository_spec(&repository)
                || crate::internal::protocol::repository_arg::is_existing_local_repository_arg(
                    &repository,
                )
            {
                repository.clone()
            } else if crate::internal::protocol::repository_arg::is_anonymous_repository_spec_with_bare_dir(
                &repository,
            ) {
                crate::internal::protocol::repository_arg::resolve_anonymous_local_spec(&repository)
            } else {
                // Cross-Cutting F: fuzzy match for remote name suggestion
                let suggestion = suggest_remote_name(&repository).await;
                return Err(PushError::RemoteNotFound {
                    name: repository.clone(),
                    suggestion,
                });
            }
        }
    };
    // Keep the real URL for transport/auth, but never copy credentials into
    // structured output or errors derived from it.
    let display_repository = redact_url_credentials(&repository);
    let display_repo_url = redact_url_credentials(&repo_url);

    // Load `remote.<repository>.push` when no explicit refspecs or selectors
    // were provided (covers bare `libra push` as well as `libra push <remote>`).
    if args.refspecs.is_empty() && !args.all && !args.tags && !args.mirror {
        args.refspecs = configured_push_refspecs(&repository).await;
        args.refspecs_from_config = true;
    }

    // Resolve `push.default` BEFORE opening any transport when no explicit
    // refspec / `remote.<name>.push` / `--all` / `--tags` / `--mirror` is set.
    let default_push_plan = if args.refspecs.is_empty() && !args.all && !args.tags && !args.mirror {
        let push_default = resolve_push_default().await?;
        let plan =
            resolve_default_push_plan(push_default, &repository, current_branch.as_deref()).await?;
        if let DefaultPushResolution::SingleBranch {
            ref local_branch, ..
        } = plan
        {
            resolve_local_ref(local_branch).await?;
        }
        Some(plan)
    } else {
        None
    };

    validate_local_refspecs(&args).await?;

    let effective_receive_pack = match args.receive_pack.clone() {
        Some(rp) if !rp.trim().is_empty() => Some(rp),
        _ => ConfigKv::get(&format!("remote.{repository}.receivepack"))
            .await
            .ok()
            .flatten()
            .map(|e| e.value)
            .filter(|v| !v.trim().is_empty()),
    };

    let host_key_confirmation =
        crate::internal::protocol::ssh_client::host_key_confirmation_for_output(output);
    let remote_client = RemoteClient::from_spec_with_remote_and_confirmation(
        &repo_url,
        Some(&repository),
        host_key_confirmation,
    )
    .await
    .map_err(|e| match e {
        crate::command::fetch::RemoteClientInitError::SshHostKeyPolicy(policy) => {
            PushError::SshHostKeyPolicy(policy)
        }
        crate::command::fetch::RemoteClientInitError::InvalidSpec(detail) => {
            PushError::InvalidRemoteUrl {
                url: display_repo_url.clone(),
                detail: redact_url_credentials(&detail),
            }
        }
    })?;
    let remote_client = match remote_client {
        RemoteClient::Ssh(ssh) => {
            RemoteClient::Ssh(ssh.with_receive_pack(effective_receive_pack.clone()))
        }
        other => other,
    };
    let remote_client = remote_client
        .with_network_timeouts(PUSH_CONNECT_TIMEOUT, PUSH_IDLE_TIMEOUT)
        .map_err(|e| {
            PushError::Network(redact_url_credentials(&format!(
                "failed to configure remote transport: {e}"
            )))
        })?;

    // Determine whether a local target should run over an external receive-pack
    // subprocess (explicit `--receive-pack`/`--exec`/`remote.<name>.receivepack`,
    // or a local Git target that has hooks / `receive.certNonceSeed` / `--signed`).
    let mut local_rp_child: Option<LocalReceivePackChild> = None;
    let discovery = match &remote_client {
        RemoteClient::Local(local_client) => {
            let target_path = local_client.repo_path();
            let spawn_program: Option<String> = if let Some(ref custom) = effective_receive_pack {
                Some(custom.clone())
            } else if !local_client.is_libra_source()
                && (signed_mode != SignedPushMode::Disabled
                    || crate::internal::protocol::local_client::read_git_repo_receive_cert_nonce_seed(
                        target_path,
                    )
                    .is_some()
                    || git_target_has_receive_hooks(target_path))
            {
                Some("git-receive-pack".to_string())
            } else {
                None
            };
            if let Some(program) = spawn_program {
                let (child, disc) =
                    LocalReceivePackChild::spawn_and_discover(&program, target_path).await?;
                local_rp_child = Some(child);
                disc
            } else {
                tokio::time::timeout(
                    PUSH_CONNECT_TIMEOUT,
                    remote_client.discovery_reference(ReceivePack),
                )
                .await
                .map_err(|_| PushError::Timeout {
                    phase: "discovery".to_string(),
                    seconds: PUSH_CONNECT_TIMEOUT.as_secs(),
                })?
                .map_err(|error| map_push_discovery_error(&repo_url, error))?
            }
        }
        _ => tokio::time::timeout(
            PUSH_CONNECT_TIMEOUT,
            remote_client.discovery_reference(ReceivePack),
        )
        .await
        .map_err(|_| PushError::Timeout {
            phase: "discovery".to_string(),
            seconds: PUSH_CONNECT_TIMEOUT.as_secs(),
        })?
        .map_err(|error| map_push_discovery_error(&repo_url, error))?,
    };

    let local_kind = git_internal::hash::get_hash_kind();
    if discovery.hash_kind != local_kind {
        if let Some(child) = local_rp_child.take() {
            child.close_without_push().await;
        }
        return Err(PushError::HashKindMismatch {
            remote: discovery.hash_kind.to_string(),
            local: local_kind.to_string(),
        });
    }
    set_wire_hash_kind(discovery.hash_kind);
    let remote_refs = remote_ref_map(&discovery.refs);

    let mut warnings = Vec::new();
    // Validate `--signed` capability up front (before up-to-date short-circuit,
    // matching Git `send-pack`: `--signed=true` fails even when up-to-date if
    // the remote does not advertise `push-cert`).
    let (push_cert_nonce, signed_warning) =
        match resolve_push_cert_nonce(signed_mode, &discovery.capabilities) {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(child) = local_rp_child.take() {
                    child.close_without_push().await;
                }
                return Err(err);
            }
        };
    if let Some(warn) = signed_warning {
        warnings.push(warn);
    }

    // `--force-with-lease` permits a non-fast-forward update into the plan; the
    // lease check below is the real gate (so the plain non-ff rejection in
    // `add_update_ref_plan` does not pre-empt it).
    let effective_force = args.force || args.force_with_lease.is_some();
    let allow_partial = !args.atomic;
    let mut rejected: Vec<PushRefRejection> = Vec::new();
    let mut auto_set_upstream = false;
    let mut matching_candidates = 0usize;
    let mut matching_selection_only = !args.refspecs.is_empty();
    let mut has_negative_refspec = false;
    let mut plans = if args.mirror {
        build_mirror_update_plan(&remote_refs, &mut warnings).await?
    } else {
        let mut plans = Vec::new();
        let mut seen_remote_refs = HashSet::new();

        if args.all {
            add_all_branch_update_plans(
                &remote_refs,
                effective_force,
                allow_partial,
                &mut warnings,
                &mut seen_remote_refs,
                &mut plans,
                &mut rejected,
            )
            .await?;
        } else if let Some(default_plan) = default_push_plan {
            match default_plan {
                DefaultPushResolution::SingleBranch {
                    local_branch,
                    remote_ref,
                    auto_set_upstream: auto_u,
                } => {
                    auto_set_upstream = auto_u;
                    add_update_ref_plan(
                        resolve_local_ref(&local_branch).await?,
                        remote_ref,
                        &remote_refs,
                        effective_force,
                        allow_partial,
                        &mut warnings,
                        &mut seen_remote_refs,
                        &mut plans,
                        &mut rejected,
                    )?;
                }
                DefaultPushResolution::Matching => {
                    add_matching_branch_update_plans(
                        &remote_refs,
                        effective_force,
                        allow_partial,
                        &[],
                        &mut warnings,
                        &mut seen_remote_refs,
                        &mut plans,
                        &mut rejected,
                    )
                    .await?;
                }
            }
        }

        // Negative refspecs scope every other one; collect them first.
        let mut excludes: Vec<String> = Vec::new();
        let mut destination_patterns: Vec<String> = Vec::new();
        for refspec in &args.refspecs {
            match parse_refspec(refspec)? {
                ParsedRefspec::Exclude { pattern } => {
                    has_negative_refspec = true;
                    excludes.push(pattern);
                }
                ParsedRefspec::Update { dst, .. } => {
                    matching_selection_only = false;
                    destination_patterns.push(dst);
                }
                ParsedRefspec::Wildcard { dst, .. } => {
                    matching_selection_only = false;
                    destination_patterns.push(dst);
                }
                ParsedRefspec::Delete { .. } => matching_selection_only = false,
                ParsedRefspec::Match { .. } => {}
            }
        }

        for refspec in &args.refspecs {
            match parse_refspec(refspec)? {
                ParsedRefspec::Exclude { .. } => {}
                ParsedRefspec::Match { force } => {
                    matching_candidates += add_matching_branch_update_plans(
                        &remote_refs,
                        effective_force || force,
                        allow_partial,
                        &excludes,
                        &mut warnings,
                        &mut seen_remote_refs,
                        &mut plans,
                        &mut rejected,
                    )
                    .await?;
                }
                ParsedRefspec::Wildcard { src, dst, force } => {
                    let plan_force = effective_force || force;
                    let local_refs = expand_wildcard_local_refs(&src).await?;
                    for (name, local_ref) in local_refs {
                        let Some(captured) = wildcard_capture(&src, &name) else {
                            continue;
                        };
                        if excludes
                            .iter()
                            .any(|pattern| negative_refspec_matches(pattern, &name))
                        {
                            continue;
                        }
                        let mapped = if dst.contains('*') {
                            dst.replacen('*', &captured, 1)
                        } else {
                            dst.clone()
                        };
                        if excludes
                            .iter()
                            .any(|pattern| negative_refspec_matches(pattern, &mapped))
                        {
                            continue;
                        }
                        let remote_ref =
                            normalize_destination_ref_for_source(&name, &mapped, &local_ref)?;
                        add_update_ref_plan(
                            local_ref,
                            remote_ref,
                            &remote_refs,
                            plan_force,
                            allow_partial,
                            &mut warnings,
                            &mut seen_remote_refs,
                            &mut plans,
                            &mut rejected,
                        )?;
                    }
                }
                ParsedRefspec::Update { src, dst, force } => {
                    let plan_force = effective_force || force;
                    let local_ref = resolve_local_ref(&src).await?;
                    let remote_ref = normalize_destination_ref_for_source(&src, &dst, &local_ref)?;
                    add_update_ref_plan(
                        local_ref,
                        remote_ref,
                        &remote_refs,
                        plan_force,
                        allow_partial,
                        &mut warnings,
                        &mut seen_remote_refs,
                        &mut plans,
                        &mut rejected,
                    )?;
                }
                ParsedRefspec::Delete { dst } => {
                    let target = resolve_delete_target(&dst, &remote_refs)?;
                    add_delete_ref_plan_named(
                        target.full_ref,
                        &target.display,
                        &remote_refs,
                        &mut seen_remote_refs,
                        &mut plans,
                    )?;
                }
            }
        }

        // `--prune`: delete remote refs inside the pushed destination patterns
        // that no longer have a local source, minus the negative refspecs.
        if args.prune {
            let mut prune_targets: Vec<String> = remote_refs
                .keys()
                .filter(|name| {
                    destination_patterns.iter().any(|pattern| {
                        if pattern.contains('*') {
                            wildcard_capture(pattern, name).is_some()
                        } else {
                            // A non-wildcard spec prunes only its own destination.
                            name.as_str() == pattern.as_str()
                        }
                    })
                })
                .filter(|name| {
                    !excludes
                        .iter()
                        .any(|pattern| negative_refspec_matches(pattern, name))
                })
                .cloned()
                .collect();
            prune_targets.sort();
            for name in prune_targets {
                if seen_remote_refs.contains(&name) {
                    continue;
                }
                let display = name.clone();
                add_delete_ref_plan_named(
                    name,
                    &display,
                    &remote_refs,
                    &mut seen_remote_refs,
                    &mut plans,
                )?;
            }
        }

        if args.tags {
            add_all_tag_update_plans(
                &remote_refs,
                effective_force,
                allow_partial,
                &mut warnings,
                &mut seen_remote_refs,
                &mut plans,
                &mut rejected,
            )
            .await?;
        }

        if args.follow_tags {
            // Tips of the refs already scheduled for update drive reachability.
            let pushed_tips: Vec<ObjectHash> = plans
                .iter()
                .filter(|plan| plan.update.kind == PushRefUpdateKind::Update)
                .filter_map(|plan| {
                    crate::internal::object_format::parse_repo_oid(&plan.update.new_oid).ok()
                })
                .collect();
            for tag_ref in collect_follow_tag_refs(&pushed_tips, &remote_refs).await? {
                let remote_ref = tag_ref.full_ref.clone();
                add_update_ref_plan(
                    tag_ref,
                    remote_ref,
                    &remote_refs,
                    effective_force,
                    allow_partial,
                    &mut warnings,
                    &mut seen_remote_refs,
                    &mut plans,
                    &mut rejected,
                )?;
            }
        }

        plans
    };

    validate_set_upstream_plan(&args, &plans)?;
    let should_set_upstream = (args.set_upstream || auto_set_upstream) && !args.dry_run;
    let upstream_plans: Vec<RefUpdatePlan> = if should_set_upstream {
        plans
            .iter()
            .filter(|plan| {
                plan.local_kind == Some(LocalRefKind::Branch)
                    && plan.update.kind == PushRefUpdateKind::Update
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let no_refs_selected = plans.is_empty() && !args.refspecs.is_empty();
    let configured_matching_fully_excluded = args.refspecs_from_config
        && matching_selection_only
        && has_negative_refspec
        && matching_candidates > 0;
    plans.retain(|plan| plan.update.old_oid.as_deref() != Some(&plan.update.new_oid));

    if plans.is_empty() {
        if let Some(child) = local_rp_child.take() {
            child.close_without_push().await;
        }
        if !rejected.is_empty() {
            if rejected.len() == 1 {
                let rej = &rejected[0];
                return Err(PushError::NonFastForward {
                    local_ref: rej.local_ref.clone(),
                    remote_ref: rej.remote_ref.clone(),
                });
            }
            return Ok(PushOutput {
                remote: display_repository.clone(),
                url: display_repo_url.clone(),
                updates: vec![],
                rejected,
                objects_pushed: 0,
                bytes_pushed: 0,
                lfs_files_uploaded: 0,
                lfs_upload: LfsUploadSummary { files_uploaded: 0 },
                dry_run: args.dry_run,
                up_to_date: false,
                upstream_set: None,
                upstreams_set: Vec::new(),
                warnings,
            });
        }
        if no_refs_selected && !configured_matching_fully_excluded {
            return Err(PushError::NoRefsInCommon);
        }
        let (upstream_set, upstreams_set) = set_upstreams_from_push_plans(
            &repository,
            &upstream_plans,
            args.all,
            is_configured_remote,
            output,
        )
        .await?;
        return Ok(PushOutput {
            remote: display_repository.clone(),
            url: display_repo_url.clone(),
            updates: vec![],
            rejected: Vec::new(),
            objects_pushed: 0,
            bytes_pushed: 0,
            lfs_files_uploaded: 0,
            lfs_upload: LfsUploadSummary { files_uploaded: 0 },
            dry_run: args.dry_run,
            up_to_date: true,
            upstream_set,
            upstreams_set,
            warnings,
        });
    }

    // `--force-with-lease`: validate the lease against the server's advertised
    // OIDs (from discovery) before collecting objects, encoding a pack, uploading
    // LFS, or sending anything. A failed lease aborts with no remote/local change.
    if let Some(lease) = parse_force_with_lease(&args.force_with_lease) {
        let tracking = collect_lease_tracking_oids(&repository, &plans).await;
        // `--force` overrides a stale lease (Git marks the update forced instead
        // of refusing); without it the lease keeps its full strength.
        let lease = resolve_lease_expectation(lease).await?;
        if args.force {
            let stale_refs = stale_lease_refs(&lease, &plans, &tracking);
            for plan in &mut plans {
                if plan.update.kind == PushRefUpdateKind::Update
                    && stale_refs.contains(&plan.update.remote_ref)
                {
                    plan.update.forced = true;
                }
            }
        } else {
            validate_force_with_lease(&lease, &plans, &tracking)?;
        }
        // `--force-if-includes` (lore.md 2.10): a lease REFINEMENT — beyond
        // "the remote still points where my tracking ref says", require the
        // tracking tip to have been INTEGRATED locally (reachable from a
        // local reflog entry of the pushed branch, per Git's semantics).
        // Active only for the All/Ref lease forms; with the Exact form (or
        // no lease at all) it is Git's documented silent no-op.
        if args.force_if_includes && !matches!(lease, ForceWithLease::Exact { .. }) {
            validate_force_if_includes(&lease, &plans, &tracking).await?;
        }
    }

    let advertised_haves = collect_advertised_haves(&discovery.refs).await;
    let obj_result = collect_push_objects(&plans, &advertised_haves).await?;
    let objs = obj_result.objs;
    warnings.extend(obj_result.warnings);
    let obj_count = objs.len();

    // Dry-run: compute what would be pushed but do not send
    if args.dry_run {
        if let Some(child) = local_rp_child.take() {
            child.close_without_push().await;
        }
        return Ok(PushOutput {
            remote: display_repository.clone(),
            url: display_repo_url.clone(),
            updates: plans.iter().map(|plan| plan.update.clone()).collect(),
            rejected,
            objects_pushed: obj_count,
            bytes_pushed: 0,
            lfs_files_uploaded: 0,
            lfs_upload: LfsUploadSummary { files_uploaded: 0 },
            dry_run: true,
            up_to_date: false,
            upstream_set: None,
            upstreams_set: Vec::new(),
            warnings,
        });
    }

    // `--atomic` / `-o` / `--signed`: only advertise these capabilities if the
    // remote supports them, otherwise refuse before sending anything (Git).
    // An in-process local target applies its ref updates itself (Libra: one
    // metadata transaction; Git: locked ref files), so `--atomic` is supported
    // without a wire capability advertisement; an external receive-pack process
    // uses its advertised capabilities directly.
    let in_process_local =
        matches!(&remote_client, RemoteClient::Local(_)) && local_rp_child.is_none();
    let use_atomic = if args.atomic && in_process_local {
        true
    } else {
        resolve_atomic_capability(args.atomic, &discovery.capabilities)?
    };
    let use_push_options =
        resolve_push_options_capability(&args.push_option, &discovery.capabilities)?;

    let mut data = BytesMut::new();
    let mut capabilities = vec!["report-status"];
    match get_wire_hash_kind() {
        HashKind::Sha1 => {}
        HashKind::Sha256 => capabilities.push("object-format=sha256"),
        HashKind::Blake3 => capabilities.push("object-format=blake3"),
    }
    if use_atomic {
        capabilities.push("atomic");
    }
    if use_push_options {
        capabilities.push("push-options");
    }
    if push_cert_nonce.is_some() {
        capabilities.push("push-cert");
    }
    let capability = capabilities.join(" ");
    let zero_oid = ObjectHash::zero_str(git_internal::hash::get_hash_kind());

    // Build the `<old> <new> <ref>` command tuples shared by both wire forms.
    let commands: Vec<(String, String, String)> = plans
        .iter()
        .map(|plan| {
            let old_oid = plan
                .update
                .old_oid
                .as_deref()
                .unwrap_or(&zero_oid)
                .to_string();
            let new_oid = match plan.update.kind {
                PushRefUpdateKind::Update => plan.update.new_oid.clone(),
                PushRefUpdateKind::Delete => zero_oid.clone(),
            };
            (old_oid, new_oid, plan.update.remote_ref.clone())
        })
        .collect();

    let mut local_push_cert: Option<crate::internal::protocol::local_push::LocalPushCert> = None;
    if let Some(nonce) = push_cert_nonce {
        // Signed push: build, GPG-sign, and frame a push certificate.
        let identity = crate::command::commit::resolve_committer_identity()
            .await
            .map_err(|e| PushError::PushSignFailed(e.to_string()))?;
        let pusher = format!(
            "{} <{}> {} +0000",
            identity.name,
            identity.email,
            chrono::Utc::now().timestamp()
        );
        let certificate = build_push_certificate(&pusher, &repo_url, &nonce, &commands);
        let armored = sign_push_certificate(&certificate).await?;
        encode_push_cert_section(&capability, &certificate, &armored, &mut data);
        local_push_cert = Some(crate::internal::protocol::local_push::LocalPushCert {
            cert_body: certificate,
            signature: armored,
            nonce: (!nonce.is_empty()).then_some(nonce.clone()),
            advertised_nonce: (!nonce.is_empty()).then_some(nonce),
        });
    } else {
        for (index, (old_oid, new_oid, remote_ref)) in commands.iter().enumerate() {
            let suffix = if index == 0 {
                format!("\0{capability}")
            } else {
                String::new()
            };
            add_pkt_line_string(
                &mut data,
                format!("{old_oid} {new_oid} {remote_ref}{suffix}\n"),
            );
        }
        data.extend_from_slice(b"0000");
        // Push-options section follows the command flush, before the pack.
        if use_push_options {
            encode_push_options(&args.push_option, &mut data);
        }
    }
    tracing::debug!("{:?}", data);

    // Upload LFS files (only for HTTP remotes)
    let mut lfs_files_uploaded = 0;
    if matches!(&remote_client, RemoteClient::Http(_)) && !objs.is_empty() {
        let url = Url::parse(&repo_url).map_err(|e| PushError::InvalidRemoteUrl {
            url: display_repo_url.clone(),
            detail: redact_url_credentials(&e.to_string()),
        })?;
        let lfs_client = LFSClient::from_url(&url);
        lfs_files_uploaded =
            lfs_client
                .push_objects(&objs)
                .await
                .map_err(|error| PushError::LfsUploadFailed {
                    path: error.path.unwrap_or_else(|| "(unknown)".to_string()),
                    oid: error.oid.unwrap_or_else(|| "(unknown)".to_string()),
                    detail: redact_url_credentials(&error.detail),
                })?;
    }

    let mut pack_data = Vec::new();
    let mut delta_count = 0usize;
    let needs_pack = plans.iter().any(|plan| plan.new_oid.is_some());
    if !objs.is_empty() && args.thin {
        // `--thin` (lore.md 2.10): REF_DELTA entries against SERVER-KNOWN
        // bases. Base harvesting is deliberately conservative: only blobs
        // modified at the same path between a plan's advertised old tip
        // (non-zero old_oid = the server told us it has it) and the pushed
        // tip qualify. Anything without a net wire win ships full; the
        // receiving `git receive-pack` completes the pack via
        // index-pack --fix-thin / unpack-objects.
        let bases = harvest_thin_bases(&plans, &objs).await;
        let progress_output = progress_output_config(output, args.no_progress);
        let progress = ProgressReporter::new(
            "Compressing objects (thin)",
            Some(objs.len() as u64),
            &progress_output,
        );
        let mut entries = Vec::with_capacity(objs.len());
        for (i, obj) in objs.iter().enumerate() {
            let mut entry = crate::utils::thin_pack::ThinPackEntry {
                hash: obj.hash,
                obj_type: obj.obj_type,
                data: obj.data.clone(),
                delta_base: None,
            };
            // Size caps guard both CPU (byte-level matching) and the wire
            // (correctness margin far below the 16 MiB copy ceiling — our
            // ops are capped at 64 KiB regardless).
            const DELTA_SIZE_CAP: usize = 8 * 1024 * 1024;
            if obj.obj_type == git_internal::internal::object::types::ObjectType::Blob
                && obj.data.len() <= DELTA_SIZE_CAP
                && let Some(base_hash) = bases.get(&obj.hash)
                && let Ok(base_data) = load_object_data(base_hash)
                && base_data.len() <= DELTA_SIZE_CAP
            {
                let delta = crate::utils::thin_pack::delta_encode(&base_data, &obj.data);
                // Net win only: the delta plus the raw base hash must beat
                // the full payload with margin.
                if delta.len() + base_hash.to_data().len() < obj.data.len() * 3 / 4 {
                    entry.data = delta;
                    entry.delta_base = Some(*base_hash);
                    delta_count += 1;
                }
            }
            entries.push(entry);
            progress.tick((i + 1) as u64);
        }
        progress.finish();
        pack_data = crate::utils::thin_pack::encode_thin_pack(&entries)
            .map_err(|e| PushError::PackEncoding(format!("thin pack encoding failed: {e}")))?;
        if delta_count > 0 && !output.quiet {
            info_println!(
                output,
                "thin pack: {delta_count} delta object(s) against server-known bases"
            );
        }
    } else if objs.is_empty() && needs_pack {
        // receive-pack expects a valid pack stream for every non-delete
        // update, even when all wanted objects are already advertised.
        pack_data = encode_empty_pack(discovery.hash_kind);
    } else if needs_pack {
        let (entry_tx, entry_rx) = mpsc::channel::<MetaAttached<Entry, EntryMeta>>(1_000_000);
        let (stream_tx, mut stream_rx) = mpsc::channel(1_000_000);

        let encoder =
            PackEncoder::new_with_hash_kind(discovery.hash_kind, objs.len(), 0, stream_tx);
        encoder
            .encode_async(entry_rx)
            .await
            .map_err(|e| PushError::PackEncoding(e.to_string()))?;

        let progress_output = progress_output_config(output, args.no_progress);
        let progress = ProgressReporter::new(
            "Compressing objects",
            Some(objs.len() as u64),
            &progress_output,
        );
        for (i, obj) in objs.iter().cloned().enumerate() {
            let meta_entry = MetaAttached {
                inner: obj,
                meta: EntryMeta::default(),
            };
            if let Err(e) = entry_tx.send(meta_entry).await {
                return Err(PushError::PackEncoding(format!(
                    "failed to send entry: {e}"
                )));
            }
            progress.tick((i + 1) as u64);
        }
        drop(entry_tx);
        progress.finish();

        let progress = ProgressReporter::new("Writing objects", None, &progress_output);
        while let Some(chunk) = stream_rx.recv().await {
            pack_data.extend(chunk);
            progress.tick(pack_data.len() as u64);
        }
        progress.finish();
    }

    let local_progress = if args.force_progress {
        Some(true)
    } else if args.no_progress {
        Some(false)
    } else {
        None
    };
    if !objs.is_empty()
        && push_progress_line_enabled(
            output.is_json(),
            output.quiet,
            local_progress,
            output.progress,
        )
    {
        eprintln!("Enumerating objects: {obj_count}, done.");
        eprintln!("Counting objects: 100% ({obj_count}/{obj_count}), done.");
        eprintln!("Compressing objects: 100% ({obj_count}/{obj_count}), done.");
        eprintln!("Writing objects: 100% ({obj_count}/{obj_count}), done.");
        eprintln!("Total {obj_count} (delta {delta_count}), reused 0 (delta 0), pack-reused 0");
    }

    let bytes_pushed = pack_data.len() as u64;
    data.extend_from_slice(&pack_data);

    // Send pack via the appropriate transport. SSH wraps each read/write/wait
    // operation with the push idle timeout, and HTTPS uses reqwest's
    // connect_timeout + read_timeout.
    let mut remote_rejected_refs: HashSet<String> = HashSet::new();
    match &remote_client {
        RemoteClient::Ssh(ssh_client) => {
            let response_bytes = ssh_client
                .send_pack(data.freeze())
                .await
                .map_err(|e| classify_transport_error("send-pack", e))?;
            let remote_rejs =
                parse_receive_pack_response_partial(response_bytes, &plans, allow_partial)?;
            for rej in remote_rejs {
                remote_rejected_refs.insert(rej.remote_ref.clone());
                rejected.push(rej);
            }
        }
        RemoteClient::Http(http_client) => {
            let res = http_client.send_pack(data.freeze()).await.map_err(|e| {
                // reqwest's Display can embed the credentialed remote URL; redact
                // before it reaches an error surfaced to the user (lore.md §0.2).
                classify_transport_error(
                    "send-pack",
                    std::io::Error::other(crate::utils::redact::redact_url_credentials(
                        &e.to_string(),
                    )),
                )
            })?;
            if res.status() != 200 {
                return Err(PushError::Network(format!(
                    "unexpected server response (status {})",
                    res.status()
                )));
            }
            let data = res.bytes().await.map_err(|e| {
                classify_transport_error(
                    "receive-pack",
                    std::io::Error::other(crate::utils::redact::redact_url_credentials(
                        &e.to_string(),
                    )),
                )
            })?;
            let remote_rejs = parse_receive_pack_response_partial(data, &plans, allow_partial)?;
            for rej in remote_rejs {
                remote_rejected_refs.insert(rej.remote_ref.clone());
                rejected.push(rej);
            }
        }
        RemoteClient::Local(local_client) => {
            if let Some(child) = local_rp_child.take() {
                let response_bytes = child.send_and_finish(data.freeze()).await?;
                let remote_rejs =
                    parse_receive_pack_response_partial(response_bytes, &plans, allow_partial)?;
                for rej in remote_rejs {
                    remote_rejected_refs.insert(rej.remote_ref.clone());
                    rejected.push(rej);
                }
            } else {
                // Local path push (issues/480 HP-07/HP-08): write objects and refs to
                // the target repo BY PATH (no process cwd switch).
                let target_path = local_client.repo_path().to_path_buf();
                let updates = plans
                    .iter()
                    .map(|plan| plan.update.clone())
                    .collect::<Vec<_>>();
                let any_forced_ref = args.force
                    || args.force_with_lease.is_some()
                    || updates.iter().any(|u| u.forced);
                if local_client.is_libra_source() {
                    let local_warnings =
                        crate::internal::protocol::local_push::apply_local_push_to_libra_with_cert(
                            &target_path,
                            discovery.hash_kind,
                            &updates,
                            &objs,
                            args.dry_run,
                            any_forced_ref,
                            local_push_cert.as_ref(),
                        )
                        .await
                        .map_err(|e| PushError::LocalPush(e.to_string()))?;
                    warnings.extend(local_warnings);
                } else {
                    crate::internal::protocol::local_push_git::apply_local_push_to_git(
                        &target_path,
                        discovery.hash_kind,
                        &updates,
                        &objs,
                        args.dry_run,
                        any_forced_ref,
                    )
                    .await
                    .map_err(|e| PushError::LocalPush(e.to_string()))?;
                }
            }
        }
        RemoteClient::Git(_) | RemoteClient::Bundle(_) => {
            return Err(PushError::UnsupportedLocalFileRemote);
        }
    }

    if !remote_rejected_refs.is_empty() {
        plans.retain(|plan| !remote_rejected_refs.contains(&plan.update.remote_ref));
    }
    let accepted_upstream_plans: Vec<RefUpdatePlan> = upstream_plans
        .into_iter()
        .filter(|plan| !remote_rejected_refs.contains(&plan.update.remote_ref))
        .collect();

    // `DEFER-PS-10`: update local `refs/remotes/<remote>/<branch>` tracking
    // rows ONLY for configured remotes; anonymous path/URL/bare-name targets
    // keep config-only upstream records without inventing tracking refs.
    if is_configured_remote {
        update_remote_tracking_refs(&repository, &plans).await?;
    }

    let (upstream_set, upstreams_set) = set_upstreams_from_push_plans(
        &repository,
        &accepted_upstream_plans,
        args.all,
        is_configured_remote,
        output,
    )
    .await?;

    Ok(PushOutput {
        remote: display_repository,
        url: display_repo_url,
        updates: plans.iter().map(|plan| plan.update.clone()).collect(),
        rejected,
        objects_pushed: obj_count,
        bytes_pushed,
        lfs_files_uploaded,
        lfs_upload: LfsUploadSummary {
            files_uploaded: lfs_files_uploaded,
        },
        dry_run: false,
        up_to_date: false,
        upstream_set,
        upstreams_set,
        warnings,
    })
}

fn validate_set_upstream_plan(args: &PushArgs, plans: &[RefUpdatePlan]) -> Result<(), PushError> {
    if !args.set_upstream || args.all || args.refspecs.is_empty() {
        return Ok(());
    }
    if plans.is_empty() {
        return Ok(());
    }

    let [plan] = plans else {
        return Err(PushError::InvalidRefspec(
            "--set-upstream requires exactly one branch refspec".to_string(),
        ));
    };
    // Git (`t5523-push-upstream.sh#8` / TC-2244): deletion refspecs under `-u`
    // delete the remote ref and simply leave upstream unset.
    if plan.update.kind == PushRefUpdateKind::Delete {
        return Ok(());
    }
    if plan.local_kind != Some(LocalRefKind::Branch) {
        return Err(PushError::InvalidRefspec(
            "--set-upstream only supports branch update refspecs".to_string(),
        ));
    }

    Ok(())
}

async fn set_upstreams_atomic(entries: &[(String, String, String)]) -> Result<(), PushError> {
    if entries.is_empty() {
        return Ok(());
    }

    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| PushError::TrackingRefUpdate(e.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let owned = entries.to_vec();
            crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    for (branch, remote, merge_short) in owned {
                        let merge_ref = format!("refs/heads/{merge_short}");
                        let remote_key = format!("branch.{branch}.remote");
                        let merge_key = format!("branch.{branch}.merge");
                        let existing_remote = ConfigKv::get_with_conn(txn, &remote_key)
                            .await
                            .map_err(|e| PushError::TrackingRefUpdate(e.to_string()))?
                            .map(|e| e.value);
                        let existing_merge = ConfigKv::get_with_conn(txn, &merge_key)
                            .await
                            .map_err(|e| PushError::TrackingRefUpdate(e.to_string()))?
                            .map(|e| e.value);
                        let should_write = existing_remote.as_deref() != Some(remote.as_str())
                            || existing_merge.as_deref() != Some(merge_ref.as_str());
                        if should_write {
                            ConfigKv::set_with_conn(txn, &remote_key, &remote, false)
                                .await
                                .map_err(|e| {
                                    PushError::TrackingRefUpdate(format!(
                                        "failed to record {remote_key}: {e}"
                                    ))
                                })?;
                            if should_fail_upstream_write(&branch) {
                                return Err(PushError::TrackingRefUpdate(format!(
                                    "LIBRA_TEST_BRANCH_FAIL_UPSTREAM_WRITE failpoint (branch {branch})"
                                )));
                            }
                            ConfigKv::set_with_conn(txn, &merge_key, &merge_ref, false)
                                .await
                                .map_err(|e| {
                                    PushError::TrackingRefUpdate(format!(
                                        "failed to record {merge_key}: {e}"
                                    ))
                                })?;
                        }
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|err| match err {
                sea_orm::TransactionError::Connection(db_err) => {
                    PushError::TrackingRefUpdate(db_err.to_string())
                }
                sea_orm::TransactionError::Transaction(push_err) => push_err,
            })?;
        }
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| PushError::TrackingRefUpdate(e.to_string()))?;
            let mut backups: Vec<(String, Vec<(String, bool)>)> = Vec::new();
            let mut write_err: Option<PushError> = None;
            for (branch, remote, merge_short) in entries {
                let merge_ref = format!("refs/heads/{merge_short}");
                let remote_key = format!("branch.{branch}.remote");
                let merge_key = format!("branch.{branch}.merge");
                let existing_remote = match store.get(&remote_key).await {
                    Ok(v) => v.map(|e| e.value),
                    Err(e) => {
                        write_err = Some(PushError::TrackingRefUpdate(e.to_string()));
                        break;
                    }
                };
                let existing_merge = match store.get(&merge_key).await {
                    Ok(v) => v.map(|e| e.value),
                    Err(e) => {
                        write_err = Some(PushError::TrackingRefUpdate(e.to_string()));
                        break;
                    }
                };
                let should_write = existing_remote.as_deref() != Some(remote.as_str())
                    || existing_merge.as_deref() != Some(merge_ref.as_str());
                if !should_write {
                    continue;
                }
                let prior_remote = match store.get_all(&remote_key).await {
                    Ok(v) => v.into_iter().map(|e| (e.value, e.encrypted)).collect(),
                    Err(e) => {
                        write_err = Some(PushError::TrackingRefUpdate(e.to_string()));
                        break;
                    }
                };
                let prior_merge = match store.get_all(&merge_key).await {
                    Ok(v) => v.into_iter().map(|e| (e.value, e.encrypted)).collect(),
                    Err(e) => {
                        write_err = Some(PushError::TrackingRefUpdate(e.to_string()));
                        break;
                    }
                };
                backups.push((remote_key.clone(), prior_remote));
                if let Err(e) =
                    ConfigKv::set_with_store(store.as_ref(), &remote_key, remote, false).await
                {
                    write_err = Some(PushError::TrackingRefUpdate(format!(
                        "failed to record {remote_key}: {e}"
                    )));
                    break;
                }
                if should_fail_upstream_write(branch) {
                    write_err = Some(PushError::TrackingRefUpdate(format!(
                        "LIBRA_TEST_BRANCH_FAIL_UPSTREAM_WRITE failpoint (branch {branch})"
                    )));
                    break;
                }
                backups.push((merge_key.clone(), prior_merge));
                if let Err(e) =
                    ConfigKv::set_with_store(store.as_ref(), &merge_key, &merge_ref, false).await
                {
                    write_err = Some(PushError::TrackingRefUpdate(format!(
                        "failed to record {merge_key}: {e}"
                    )));
                    break;
                }
            }
            if let Some(err) = write_err {
                for (key, prior) in backups.into_iter().rev() {
                    let _ = store.unset_all(&key).await;
                    for (val, encrypted) in prior {
                        let _ = store.add(&key, &val, encrypted).await;
                    }
                }
                return Err(err);
            }
        }
    }

    Ok(())
}

async fn set_upstreams_from_push_plans(
    repository: &str,
    plans: &[RefUpdatePlan],
    is_all: bool,
    is_configured_remote: bool,
    output: &OutputConfig,
) -> Result<(Option<String>, Vec<PushUpstreamSet>), PushError> {
    if plans.is_empty() {
        return Ok((None, Vec::new()));
    }

    if !is_all && is_configured_remote && plans.len() == 1 {
        let plan = &plans[0];
        let local_branch = plan
            .update
            .local_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&plan.update.local_ref);
        let upstream = set_upstream_from_push_plan(repository, plan, output).await?;
        let recorded = vec![PushUpstreamSet {
            branch: local_branch.to_string(),
            upstream: upstream.clone(),
        }];
        return Ok((Some(upstream), recorded));
    }

    let mut entries = Vec::with_capacity(plans.len());
    let mut recorded = Vec::with_capacity(plans.len());
    for plan in plans {
        if plan.local_kind != Some(LocalRefKind::Branch)
            || plan.update.kind != PushRefUpdateKind::Update
        {
            continue;
        }
        let local_branch = plan
            .update
            .local_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&plan.update.local_ref);
        let remote_branch = plan
            .update
            .remote_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&plan.update.remote_ref);
        let upstream = format!("{repository}/{remote_branch}");
        entries.push((
            local_branch.to_string(),
            repository.to_string(),
            remote_branch.to_string(),
        ));
        recorded.push(PushUpstreamSet {
            branch: local_branch.to_string(),
            upstream,
        });
    }

    set_upstreams_atomic(&entries).await?;
    let upstream_set = if recorded.len() == 1 {
        Some(recorded[0].upstream.clone())
    } else {
        None
    };
    Ok((upstream_set, recorded))
}

async fn set_upstream_from_push_plan(
    repository: &str,
    plan: &RefUpdatePlan,
    output: &OutputConfig,
) -> Result<String, PushError> {
    if plan.local_kind != Some(LocalRefKind::Branch)
        || plan.update.kind != PushRefUpdateKind::Update
    {
        return Err(PushError::InvalidRefspec(
            "--set-upstream only supports branch update refspecs".to_string(),
        ));
    }

    let local_branch = plan
        .update
        .local_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&plan.update.local_ref);
    let remote_branch = plan
        .update
        .remote_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&plan.update.remote_ref);
    let upstream = format!("{repository}/{remote_branch}");
    // A local path/URL target is an anonymous remote: there is no configured
    // `remote.<name>` and no `refs/remotes/<name>` tracking branch for
    // `branch --set-upstream-to` to validate. Record the same two config keys
    // Git writes for `push -u <path>`.
    if repository.contains('/') || repository.contains("://") || repository.starts_with('.') {
        crate::internal::config::ConfigKv::set(
            &format!("branch.{local_branch}.remote"),
            repository,
            false,
        )
        .await
        .map_err(|error| {
            PushError::TrackingRefUpdate(format!(
                "failed to record branch.{local_branch}.remote: {error}"
            ))
        })?;
        crate::internal::config::ConfigKv::set(
            &format!("branch.{local_branch}.merge"),
            &format!("refs/heads/{remote_branch}"),
            false,
        )
        .await
        .map_err(|error| {
            PushError::TrackingRefUpdate(format!(
                "failed to record branch.{local_branch}.merge: {error}"
            ))
        })?;
        return Ok(upstream);
    }
    let silent_output = silent_output_config(output);
    branch::set_upstream_safe_with_output(local_branch, &upstream, &silent_output)
        .await
        .map_err(|e| PushError::TrackingRefUpdate(e.message().to_string()))?;
    Ok(upstream)
}

fn remote_ref_map(refs: &[crate::internal::protocol::DiscRef]) -> HashMap<String, String> {
    refs.iter()
        .filter(|reference| !reference.name().ends_with("^{}"))
        .map(|reference| (reference.name().to_string(), reference.hash().to_string()))
        .collect()
}

fn validate_ref_name(refname: &str) -> bool {
    let Some(short) = refname.strip_prefix("refs/") else {
        return false;
    };
    if short.is_empty()
        || short.starts_with('/')
        || short.ends_with('/')
        || short.ends_with('.')
        || short.ends_with(".lock")
        || short.contains("//")
        || short.contains("..")
        || short.contains("@{")
    {
        return false;
    }
    !short.chars().any(|c| {
        c.is_ascii_control()
            || c.is_whitespace()
            || matches!(c, ':' | '\\' | '~' | '^' | '?' | '*' | '[')
    })
}

fn ensure_valid_ref(refname: String, original: &str) -> Result<String, PushError> {
    if validate_ref_name(&refname) {
        Ok(refname)
    } else {
        Err(PushError::InvalidRefspec(original.to_string()))
    }
}

fn normalize_branch_ref(input: &str) -> Result<String, PushError> {
    if input.starts_with("refs/heads/") {
        ensure_valid_ref(input.to_string(), input)
    } else if input.starts_with("refs/") {
        Err(PushError::InvalidRefspec(input.to_string()))
    } else {
        ensure_valid_ref(format!("refs/heads/{input}"), input)
    }
}

fn normalize_tag_ref(input: &str) -> Result<String, PushError> {
    if input.starts_with("refs/tags/") {
        ensure_valid_ref(input.to_string(), input)
    } else if input.starts_with("refs/") {
        Err(PushError::InvalidRefspec(input.to_string()))
    } else {
        ensure_valid_ref(format!("refs/tags/{input}"), input)
    }
}

fn normalize_destination_ref_for_source(
    src: &str,
    dst: &str,
    local_ref: &ResolvedLocalRef,
) -> Result<String, PushError> {
    // Bare `HEAD` refspec (no explicit `:dst`) pushes to the currently checked-out
    // branch name on the remote (TC-2246 / Git `remote.c`); detached HEAD must
    // specify an explicit destination (`HEAD:<dst>`).
    if src == "HEAD" && dst == "HEAD" {
        return match local_ref.kind {
            LocalRefKind::Branch | LocalRefKind::Tag => Ok(local_ref.full_ref.clone()),
            LocalRefKind::DetachedHead => Err(PushError::DetachedHead),
        };
    }
    if dst.starts_with("refs/") {
        return ensure_valid_ref(dst.to_string(), dst);
    }
    match local_ref.kind {
        LocalRefKind::Branch | LocalRefKind::DetachedHead => normalize_branch_ref(dst),
        LocalRefKind::Tag => normalize_tag_ref(dst),
    }
}

fn normalize_delete_ref(input: &str) -> Result<String, PushError> {
    if input.starts_with("refs/") {
        ensure_valid_ref(input.to_string(), input)
    } else {
        normalize_branch_ref(input)
    }
}

/// A resolved deletion target: the fully-qualified remote ref plus the name as
/// the user typed it (used in error messages, matching git's
/// `unable to delete '<name>': remote ref does not exist`).
#[derive(Debug, Clone)]
struct DeleteTarget {
    full_ref: String,
    display: String,
}

/// Resolve a deletion refspec against the refs the remote actually advertises.
///
/// A short name is tried as `refs/heads/<name>` then `refs/tags/<name>`; a name
/// matching both is ambiguous and refused (Git's `dst refspec matches more than
/// one`). Fully-qualified targets are passed through unchanged (no
/// mis-resolution or ambiguity error). Existence on the remote is enforced for
/// every target downstream by `add_delete_ref_plan` — an unadvertised ref is
/// refused regardless of how it was spelled.
fn resolve_delete_target(
    input: &str,
    remote_refs: &HashMap<String, String>,
) -> Result<DeleteTarget, PushError> {
    if input.starts_with("refs/") {
        return normalize_delete_ref(input).map(|full_ref| DeleteTarget {
            full_ref,
            display: input.to_string(),
        });
    }
    let branch_ref = format!("refs/heads/{input}");
    let tag_ref = format!("refs/tags/{input}");
    let branch_matches = remote_refs.contains_key(&branch_ref);
    let tag_matches = remote_refs.contains_key(&tag_ref);
    match (branch_matches, tag_matches) {
        (true, true) => Err(PushError::AmbiguousDeleteRef(input.to_string())),
        (true, false) => Ok(DeleteTarget {
            full_ref: branch_ref,
            display: input.to_string(),
        }),
        (false, true) => Ok(DeleteTarget {
            full_ref: tag_ref,
            display: input.to_string(),
        }),
        // The short name matches nothing the remote advertises; keep the
        // heads-qualified spelling for the downstream error message (git
        // refuses too — "remote ref does not exist").
        (false, false) => normalize_delete_ref(input).map(|full_ref| DeleteTarget {
            full_ref,
            display: input.to_string(),
        }),
    }
}

async fn resolve_local_ref(input: &str) -> Result<ResolvedLocalRef, PushError> {
    if input == "HEAD" {
        return match Head::current().await {
            Head::Branch(name) => resolve_branch_ref(&name, "HEAD").await,
            Head::Detached(oid) => Ok(ResolvedLocalRef {
                full_ref: "HEAD".to_string(),
                oid,
                kind: LocalRefKind::DetachedHead,
            }),
        };
    }
    if input.starts_with("refs/heads/") {
        let short_name = input
            .strip_prefix("refs/heads/")
            .unwrap_or(input)
            .to_string();
        return resolve_branch_ref(&short_name, input).await;
    }
    if input.starts_with("refs/tags/") {
        let short_name = input
            .strip_prefix("refs/tags/")
            .unwrap_or(input)
            .to_string();
        return resolve_tag_ref(&short_name, input).await;
    }
    if input.starts_with("refs/") {
        return Err(PushError::InvalidRefspec(input.to_string()));
    }

    if let Some(branch) = Branch::find_branch_result(input, None)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?
    {
        return Ok(ResolvedLocalRef {
            full_ref: normalize_branch_ref(input)?,
            oid: branch.commit,
            kind: LocalRefKind::Branch,
        });
    }
    if let Some(target) = tag::find_tag_ref(input)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?
        .and_then(|reference| reference.target)
    {
        let oid = crate::internal::object_format::parse_repo_oid(&target).map_err(|error| {
            PushError::RepoState(format!("invalid tag target '{input}': {error}"))
        })?;
        return Ok(ResolvedLocalRef {
            full_ref: normalize_tag_ref(input)?,
            oid,
            kind: LocalRefKind::Tag,
        });
    }
    Err(PushError::SourceRefNotFound(input.to_string()))
}

async fn resolve_branch_ref(
    short_name: &str,
    original: &str,
) -> Result<ResolvedLocalRef, PushError> {
    let branch = Branch::find_branch_result(short_name, None)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?
        .ok_or_else(|| PushError::SourceRefNotFound(original.to_string()))?;
    Ok(ResolvedLocalRef {
        full_ref: ensure_valid_ref(format!("refs/heads/{short_name}"), original)?,
        oid: branch.commit,
        kind: LocalRefKind::Branch,
    })
}

async fn resolve_tag_ref(short_name: &str, original: &str) -> Result<ResolvedLocalRef, PushError> {
    let target = tag::find_tag_ref(short_name)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?
        .and_then(|reference| reference.target)
        .ok_or_else(|| PushError::SourceRefNotFound(original.to_string()))?;
    let oid = crate::internal::object_format::parse_repo_oid(&target).map_err(|error| {
        PushError::RepoState(format!("invalid tag target '{short_name}': {error}"))
    })?;
    Ok(ResolvedLocalRef {
        full_ref: normalize_tag_ref(short_name)?,
        oid,
        kind: LocalRefKind::Tag,
    })
}

/// One-time warning emitted when `--force-if-includes` is paired with
/// `--force-with-lease` (the flag is accepted but not yet implemented).
/// `--force-if-includes` (lore.md 2.10): for every leased Update plan whose
/// expectation came from a TRACKING ref, require the tracking tip to be
/// integrated locally — the tip must be the plan's new OID, an ancestor of
/// it, or REACHABLE from a reflog entry of the pushed local branch (Git's
/// remote.c contract: reachability, not entry equality — a merged-then-
/// rewound tip still counts as seen). Conservative directions: an empty
/// reflog, an unloadable tip, or no reachability proof all REJECT (never
/// fail-open). Divergences (documented): no timestamp cutoff (we check the
/// whole reflog — strictly a git performance heuristic), and rejection is a
/// whole-push error rather than a per-ref porcelain row.
async fn validate_force_if_includes(
    lease: &ForceWithLease,
    plans: &[RefUpdatePlan],
    tracking: &HashMap<String, Option<String>>,
) -> Result<(), PushError> {
    for plan in plans {
        let remote_ref = &plan.update.remote_ref;
        match lease {
            ForceWithLease::All => {}
            ForceWithLease::Ref(name) if lease_ref_matches(remote_ref, name) => {}
            _ => continue,
        }
        // Delete plans have no local integration question.
        let Some(new_oid) = plan.new_oid else {
            continue;
        };
        let Some(Some(tracking_oid)) = tracking.get(remote_ref) else {
            continue; // no tracking expectation — the lease already handled it
        };
        let Ok(tip) = crate::internal::object_format::parse_repo_oid(tracking_oid) else {
            return Err(PushError::ForceIfIncludesRejected {
                remote_ref: remote_ref.clone(),
                tracking_oid: tracking_oid.clone(),
            });
        };
        // CONSERVATIVE: the tip must load as a commit before ANY acceptance
        // path (equality included) — a corrupt/partial local store must
        // reject, never fail open (Codex P1).
        if Commit::try_load(&tip).is_none() {
            return Err(PushError::ForceIfIncludesRejected {
                remote_ref: remote_ref.clone(),
                tracking_oid: tracking_oid.clone(),
            });
        }
        // Fast paths: pushing the tip itself, or a descendant of it.
        if tip == new_oid || is_ancestor(&tip, &new_oid) {
            continue;
        }
        // Reflog integration: one reverse walk from the union of the pushed
        // branch's reflog OIDs (new first, then old), shared visited set —
        // the tip must be REACHABLE from some entry, not merely equal.
        let branch_ref = &plan.update.local_ref;
        let entries = match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                match crate::storage::runtime::open_current_git_store_read_only().await {
                    Ok(store) => {
                        crate::internal::reflog::Reflog::find_all_with_store(&*store, branch_ref)
                            .await
                            .unwrap_or_default()
                    }
                    Err(_) => Vec::new(),
                }
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => {
                let db = crate::internal::db::get_db_conn_instance().await;
                crate::internal::reflog::Reflog::find_all(&db, branch_ref)
                    .await
                    .unwrap_or_default()
            }
        };
        let mut starts: Vec<ObjectHash> = Vec::new();
        for entry in &entries {
            for oid_text in [&entry.new_oid, &entry.old_oid] {
                if let Ok(oid) = crate::internal::object_format::parse_repo_oid(oid_text) {
                    starts.push(oid);
                }
            }
        }
        if !reachable_from_any(&tip, &starts) {
            return Err(PushError::ForceIfIncludesRejected {
                remote_ref: remote_ref.clone(),
                tracking_oid: tracking_oid.clone(),
            });
        }
    }
    Ok(())
}

/// Whether `target` is reachable (ancestor-or-equal) from ANY of `starts`,
/// with one shared visited set across the whole walk.
fn reachable_from_any(target: &ObjectHash, starts: &[ObjectHash]) -> bool {
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    for start in starts {
        if visited.insert(*start) {
            queue.push_back(*start);
        }
    }
    while let Some(commit_id) = queue.pop_front() {
        if &commit_id == target {
            return true;
        }
        let Some(commit) = Commit::try_load(&commit_id) else {
            continue;
        };
        for parent in commit.parent_commit_ids {
            if visited.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    false
}

/// Parsed `--force-with-lease[=<refname>[:<expect>]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ForceWithLease {
    /// Bare `--force-with-lease`: every pushed ref must still match its tracking ref.
    All,
    /// `--force-with-lease=<refname>`: only this ref must match its tracking ref.
    Ref(String),
    /// `--force-with-lease=<refname>:<expect>`: this ref must match an explicit OID.
    Exact { refname: String, expect: String },
}

/// Decode the raw clap value into a [`ForceWithLease`] (None when the flag is absent).
fn parse_force_with_lease(raw: &Option<Option<String>>) -> Option<ForceWithLease> {
    match raw {
        None => None,
        Some(None) => Some(ForceWithLease::All),
        Some(Some(spec)) => match spec.split_once(':') {
            Some((refname, expect)) => Some(ForceWithLease::Exact {
                refname: refname.to_string(),
                expect: expect.to_string(),
            }),
            None => Some(ForceWithLease::Ref(spec.clone())),
        },
    }
}

/// Resolve a lease `<expect>` revision expression (e.g. `main^`) to a full OID.
///
/// Failure keeps the raw value, so an abbreviated hash still compares by prefix.
async fn resolve_lease_expectation(lease: ForceWithLease) -> Result<ForceWithLease, PushError> {
    match lease {
        ForceWithLease::Exact { refname, expect } if !expect.is_empty() => {
            let resolved = crate::utils::util::resolve_object_spec_with_auto_merge_typed(&expect)
                .await
                .ok()
                .map(|oid| oid.to_string())
                .unwrap_or(expect.clone());
            Ok(ForceWithLease::Exact {
                refname,
                expect: resolved,
            })
        }
        other => Ok(other),
    }
}

/// Whether a full remote ref (`refs/heads/main`) is named by a lease `<refname>`
/// (which may be short `main` or fully qualified `refs/heads/main`).
fn lease_ref_matches(remote_ref: &str, name: &str) -> bool {
    remote_ref == name
        || remote_ref.strip_prefix("refs/heads/") == Some(name)
        || remote_ref.strip_prefix("refs/tags/") == Some(name)
}

/// Lease OID equality, tolerant of an abbreviated `<expect>` value (git allows a
/// short hash). `None` means the ref is absent on that side.
fn lease_oid_matches(expected: Option<&str>, server: Option<&str>) -> bool {
    match (expected, server) {
        // `--force-with-lease=<ref>:` (empty expectation) requires the remote ref
        // to be ABSENT; an existing ref is stale whatever its position.
        (Some(""), None) => true,
        (Some(""), Some(_)) => false,
        (None, None) => true,
        (Some(expected), Some(server)) => {
            server == expected || server.starts_with(expected) || expected.starts_with(server)
        }
        _ => false,
    }
}

/// Check a single ref update plan against the active lease.
fn check_plan_lease(
    lease: &ForceWithLease,
    plan: &RefUpdatePlan,
    tracking: &HashMap<String, Option<String>>,
) -> Result<(), PushError> {
    let remote_ref = &plan.update.remote_ref;
    let expected: Option<String> = match lease {
        ForceWithLease::All => tracking.get(remote_ref).cloned().flatten(),
        ForceWithLease::Ref(name) => {
            if !lease_ref_matches(remote_ref, name) {
                return Ok(());
            }
            tracking.get(remote_ref).cloned().flatten()
        }
        ForceWithLease::Exact { refname, expect } => {
            if !lease_ref_matches(remote_ref, refname) {
                return Ok(());
            }
            Some(expect.clone())
        }
    };
    if !lease_oid_matches(expected.as_deref(), plan.update.old_oid.as_deref()) {
        return Err(PushError::StaleLease {
            remote_ref: remote_ref.clone(),
            // An empty expectation means "must not exist".
            expected: match expected.as_deref() {
                None | Some("") => "(absent)".to_string(),
                Some(value) => value.to_string(),
            },
            found: plan
                .update
                .old_oid
                .clone()
                .unwrap_or_else(|| "(absent)".to_string()),
        });
    }
    Ok(())
}

/// Return the remote ref names whose lease expectation does not match the
/// server's advertised OID. Used under `--force` so overridden stale leases
/// still mark their updates as forced (matching Git `set_ref_status_for_push`).
fn stale_lease_refs(
    lease: &ForceWithLease,
    plans: &[RefUpdatePlan],
    tracking: &HashMap<String, Option<String>>,
) -> HashSet<String> {
    plans
        .iter()
        .filter(|plan| check_plan_lease(lease, plan, tracking).is_err())
        .map(|plan| plan.update.remote_ref.clone())
        .collect()
}

/// Validate the lease against the build plans: the server's currently-advertised
/// OID (`plan.update.old_oid`) must equal the expected OID (the local tracking
/// ref OID for `All`/`Ref`, or the explicit OID for `Exact`). A mismatch means
/// the remote moved since we last saw it — reject before sending any pack.
///
/// `tracking` maps each plan's remote ref to its local tracking OID (or `None`).
fn validate_force_with_lease(
    lease: &ForceWithLease,
    plans: &[RefUpdatePlan],
    tracking: &HashMap<String, Option<String>>,
) -> Result<(), PushError> {
    for plan in plans {
        check_plan_lease(lease, plan, tracking)?;
    }
    Ok(())
}

/// Read each plan's local remote-tracking ref OID (`refs/remotes/<remote>/<branch>`),
/// used as the expected value for `--force-with-lease` forms ① and ②.
async fn collect_lease_tracking_oids(
    repository: &str,
    plans: &[RefUpdatePlan],
) -> HashMap<String, Option<String>> {
    let mut map = HashMap::new();
    for plan in plans {
        let tracking_oid = if let Some(branch) = plan.update.remote_ref.strip_prefix("refs/heads/")
        {
            // Tracking refs are written under their fully-qualified
            // `refs/remotes/<remote>/<branch>` name — probe that FIRST so a
            // fresh row wins over a stale legacy short row (same precedence as
            // status's `resolve_upstream_info`). The short-name probe is kept
            // for repositories written by older binaries that stored a short
            // row.
            let full = Branch::find_branch_result(
                &format!("refs/remotes/{repository}/{branch}"),
                Some(repository),
            )
            .await
            .ok()
            .flatten();
            let short = if full.is_none() {
                Branch::find_branch_result(branch, Some(repository))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            full.or(short).map(|b| b.commit.to_string())
        } else {
            None
        };
        map.insert(plan.update.remote_ref.clone(), tracking_oid);
    }
    map
}

#[allow(clippy::too_many_arguments)]
async fn add_matching_branch_update_plans(
    remote_refs: &HashMap<String, String>,
    force: bool,
    allow_partial: bool,
    excludes: &[String],
    warnings: &mut Vec<String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
    rejected: &mut Vec<PushRefRejection>,
) -> Result<usize, PushError> {
    let mut branches = Branch::list_branches_result(None)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    branches.sort_by(|a, b| a.name.cmp(&b.name));
    let mut candidates = 0usize;
    for branch in branches {
        let full_ref = format!("refs/heads/{}", branch.name);
        if remote_refs.contains_key(&full_ref) {
            candidates += 1;
            if excludes
                .iter()
                .any(|pattern| negative_refspec_matches(pattern, &full_ref))
            {
                continue;
            }
            add_update_ref_plan(
                ResolvedLocalRef {
                    full_ref: full_ref.clone(),
                    oid: branch.commit,
                    kind: LocalRefKind::Branch,
                },
                full_ref,
                remote_refs,
                force,
                allow_partial,
                warnings,
                seen_remote_refs,
                plans,
                rejected,
            )?;
        }
    }
    Ok(candidates)
}

#[allow(clippy::too_many_arguments)]
fn add_update_ref_plan(
    local_ref: ResolvedLocalRef,
    remote_ref: String,
    remote_refs: &HashMap<String, String>,
    force: bool,
    allow_partial: bool,
    warnings: &mut Vec<String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
    rejected: &mut Vec<PushRefRejection>,
) -> Result<(), PushError> {
    if !seen_remote_refs.insert(remote_ref.clone()) {
        return Err(PushError::InvalidRefspec(format!(
            "duplicate destination ref '{remote_ref}'"
        )));
    }

    let zero_oid = zero_object_hash();
    let remote_hash = remote_refs
        .get(&remote_ref)
        .cloned()
        .unwrap_or_else(|| ObjectHash::zero_str(git_internal::hash::get_hash_kind()));
    let old_oid = crate::internal::object_format::parse_repo_oid(&remote_hash)
        .map_err(|_| PushError::RepoState(format!("invalid remote hash: {remote_hash}")))?;

    let can_update = match local_ref.kind {
        LocalRefKind::Branch | LocalRefKind::DetachedHead => {
            old_oid == zero_oid || is_ancestor(&old_oid, &local_ref.oid)
        }
        LocalRefKind::Tag => old_oid == zero_oid || old_oid == local_ref.oid,
    };
    if !can_update && !force {
        if allow_partial {
            rejected.push(PushRefRejection {
                local_ref: local_ref.full_ref,
                remote_ref,
                reason: "non-fast-forward".to_string(),
            });
            return Ok(());
        }
        return Err(PushError::NonFastForward {
            local_ref: local_ref.full_ref,
            remote_ref,
        });
    }
    let forced = !can_update && force;
    if forced
        && !warnings
            .iter()
            .any(|w| w == "force push overwrites remote history")
    {
        warnings.push("force push overwrites remote history".to_string());
    }

    plans.push(RefUpdatePlan {
        update: PushRefUpdate {
            kind: PushRefUpdateKind::Update,
            local_ref: local_ref.full_ref,
            remote_ref,
            old_oid: (old_oid != zero_oid).then_some(remote_hash),
            new_oid: local_ref.oid.to_string(),
            forced,
        },
        old_oid,
        new_oid: Some(local_ref.oid),
        local_kind: Some(local_ref.kind),
    });
    Ok(())
}

fn add_delete_ref_plan(
    remote_ref: String,
    remote_refs: &HashMap<String, String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
) -> Result<(), PushError> {
    let display = remote_ref.clone();
    add_delete_ref_plan_named(remote_ref, &display, remote_refs, seen_remote_refs, plans)
}

fn add_delete_ref_plan_named(
    remote_ref: String,
    display_name: &str,
    remote_refs: &HashMap<String, String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
) -> Result<(), PushError> {
    if !seen_remote_refs.insert(remote_ref.clone()) {
        return Err(PushError::InvalidRefspec(format!(
            "duplicate destination ref '{remote_ref}'"
        )));
    }
    let Some(remote_hash) = remote_refs.get(&remote_ref).cloned() else {
        return Err(PushError::DeleteRefNotFound {
            name: display_name.to_string(),
        });
    };
    let old_oid = crate::internal::object_format::parse_repo_oid(&remote_hash)
        .map_err(|_| PushError::RepoState(format!("invalid remote hash: {remote_hash}")))?;
    plans.push(RefUpdatePlan {
        update: PushRefUpdate {
            kind: PushRefUpdateKind::Delete,
            local_ref: String::new(),
            remote_ref,
            old_oid: Some(remote_hash),
            new_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()),
            forced: false,
        },
        old_oid,
        new_oid: None,
        local_kind: None,
    });
    Ok(())
}

async fn add_all_branch_update_plans(
    remote_refs: &HashMap<String, String>,
    force: bool,
    allow_partial: bool,
    warnings: &mut Vec<String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
    rejected: &mut Vec<PushRefRejection>,
) -> Result<(), PushError> {
    let branches = Branch::list_branches_result(None)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    let mut normalized = Vec::with_capacity(branches.len());
    for branch in branches {
        let full_ref = normalize_branch_ref(&branch.name)?;
        normalized.push((full_ref, branch.commit));
    }
    normalized.sort_by(|a, b| a.0.cmp(&b.0));
    for (full_ref, oid) in normalized {
        add_update_ref_plan(
            ResolvedLocalRef {
                full_ref: full_ref.clone(),
                oid,
                kind: LocalRefKind::Branch,
            },
            full_ref,
            remote_refs,
            force,
            allow_partial,
            warnings,
            seen_remote_refs,
            plans,
            rejected,
        )?;
    }
    Ok(())
}

async fn add_all_tag_update_plans(
    remote_refs: &HashMap<String, String>,
    force: bool,
    allow_partial: bool,
    warnings: &mut Vec<String>,
    seen_remote_refs: &mut HashSet<String>,
    plans: &mut Vec<RefUpdatePlan>,
    rejected: &mut Vec<PushRefRejection>,
) -> Result<(), PushError> {
    let tags = tag::list()
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    for local_tag in tags {
        let oid = tag_object_hash(&local_tag.object);
        let full_ref = normalize_tag_ref(&local_tag.name)?;
        add_update_ref_plan(
            ResolvedLocalRef {
                full_ref: full_ref.clone(),
                oid,
                kind: LocalRefKind::Tag,
            },
            full_ref,
            remote_refs,
            force,
            allow_partial,
            warnings,
            seen_remote_refs,
            plans,
            rejected,
        )?;
    }
    Ok(())
}

/// Decide whether `--follow-tags` should push a given tag: only annotated tags
/// whose target is reachable from a ref being pushed and which the remote does
/// not already have.
fn follow_tag_should_push(
    is_annotated: bool,
    target_reachable: bool,
    full_ref: &str,
    remote_refs: &HashMap<String, String>,
) -> bool {
    is_annotated && target_reachable && !remote_refs.contains_key(full_ref)
}

/// Collect the annotated tags that `--follow-tags` should add to the push: those
/// whose target commit is reachable from one of `pushed_tips` and that are
/// missing on the remote.
async fn collect_follow_tag_refs(
    pushed_tips: &[ObjectHash],
    remote_refs: &HashMap<String, String>,
) -> Result<Vec<ResolvedLocalRef>, PushError> {
    let tags = tag::list()
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    let mut selected = Vec::new();
    for local_tag in tags {
        let (is_annotated, target) = match &local_tag.object {
            tag::TagObject::Tag(tag_object) => (true, tag_object.object_hash),
            other => (false, tag_object_hash(other)),
        };
        let target_reachable = pushed_tips.iter().any(|tip| is_ancestor(&target, tip));
        let full_ref = normalize_tag_ref(&local_tag.name)?;
        if follow_tag_should_push(is_annotated, target_reachable, &full_ref, remote_refs) {
            selected.push(ResolvedLocalRef {
                full_ref,
                oid: tag_object_hash(&local_tag.object),
                kind: LocalRefKind::Tag,
            });
        }
    }
    Ok(selected)
}

async fn build_mirror_update_plan(
    remote_refs: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<RefUpdatePlan>, PushError> {
    let mut plans = Vec::new();
    let mut seen_remote_refs = HashSet::new();
    let mut local_refs = HashSet::new();
    let mut mirror_rejected = Vec::new();

    let branches = Branch::list_branches_result(None)
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    for branch in branches {
        let full_ref = normalize_branch_ref(&branch.name)?;
        local_refs.insert(full_ref.clone());
        add_update_ref_plan(
            ResolvedLocalRef {
                full_ref: full_ref.clone(),
                oid: branch.commit,
                kind: LocalRefKind::Branch,
            },
            full_ref,
            remote_refs,
            true,
            false,
            warnings,
            &mut seen_remote_refs,
            &mut plans,
            &mut mirror_rejected,
        )?;
    }

    let tags = tag::list()
        .await
        .map_err(|error| PushError::RepoState(error.to_string()))?;
    for local_tag in tags {
        let full_ref = normalize_tag_ref(&local_tag.name)?;
        let oid = tag_object_hash(&local_tag.object);
        local_refs.insert(full_ref.clone());
        add_update_ref_plan(
            ResolvedLocalRef {
                full_ref: full_ref.clone(),
                oid,
                kind: LocalRefKind::Tag,
            },
            full_ref,
            remote_refs,
            true,
            false,
            warnings,
            &mut seen_remote_refs,
            &mut plans,
            &mut mirror_rejected,
        )?;
    }

    for remote_ref in remote_refs.keys() {
        if !(remote_ref.starts_with("refs/heads/") || remote_ref.starts_with("refs/tags/")) {
            continue;
        }
        if local_refs.contains(remote_ref) {
            continue;
        }
        add_delete_ref_plan(
            remote_ref.clone(),
            remote_refs,
            &mut seen_remote_refs,
            &mut plans,
        )?;
    }

    if plans
        .iter()
        .any(|plan| plan.update.kind == PushRefUpdateKind::Delete)
        && !warnings
            .iter()
            .any(|w| w == "mirror push will delete remote-only refs")
    {
        warnings.push("mirror push will delete remote-only refs".to_string());
    }

    Ok(plans)
}

fn tag_object_hash(object: &tag::TagObject) -> ObjectHash {
    match object {
        tag::TagObject::Commit(commit) => commit.id,
        tag::TagObject::Tag(tag) => tag.id,
        tag::TagObject::Tree(tree) => tree.id,
        tag::TagObject::Blob(blob) => blob.id,
    }
}

#[derive(Debug, Default)]
struct AdvertisedHaves {
    objects: HashSet<ObjectHash>,
    commits: HashSet<ObjectHash>,
}

/// Build the pack exclusion boundary from every object the server advertised
/// and the local repository can load. Git send-pack follows the same
/// conservative rule: an advertised OID missing locally cannot be used as a
/// negative have because its type and reachable graph are unknown.
async fn collect_advertised_haves(refs: &[crate::internal::protocol::DiscRef]) -> AdvertisedHaves {
    let mut haves = AdvertisedHaves::default();
    let mut commit_tips = HashSet::new();

    for reference in refs {
        let Ok(oid) = crate::internal::object_format::parse_repo_oid(reference.hash()) else {
            continue;
        };
        let Ok(object) = tag::load_object_trait(&oid).await else {
            continue;
        };

        haves.objects.insert(oid);
        if let tag::TagObject::Commit(commit) = object {
            commit_tips.insert(commit.id);
        }
    }

    haves.commits = collect_history_commits_from_tips(commit_tips.iter());
    haves
}

async fn collect_push_objects(
    plans: &[RefUpdatePlan],
    advertised_haves: &AdvertisedHaves,
) -> Result<IncrementalObjsResult, PushError> {
    let mut combined = IncrementalObjsResult {
        objs: HashSet::new(),
        warnings: Vec::new(),
    };
    for plan in plans {
        let Some(new_oid) = plan.new_oid else {
            continue;
        };
        let result = collect_objects_for_ref(new_oid, advertised_haves).await?;
        combined.objs.extend(result.objs);
        combined.warnings.extend(result.warnings);
    }
    Ok(combined)
}

/// Objects that one update to `new_oid` must send, given the server's
/// advertisement. Used by the Mega2 traces push, which builds its own
/// single-ref receive-pack request.
pub(crate) async fn collect_objects_for_tip(
    new_oid: ObjectHash,
    advertised: &[crate::internal::protocol::DiscRef],
) -> Result<(Vec<Entry>, Vec<String>), PushError> {
    let haves = collect_advertised_haves(advertised).await;
    let result = collect_objects_for_ref(new_oid, &haves).await?;
    Ok((result.objs.into_iter().collect(), result.warnings))
}

async fn collect_objects_for_ref(
    new_oid: ObjectHash,
    advertised_haves: &AdvertisedHaves,
) -> Result<IncrementalObjsResult, PushError> {
    if advertised_haves.objects.contains(&new_oid) {
        return Ok(IncrementalObjsResult::default());
    }

    let mut result = match tag::load_object_trait(&new_oid)
        .await
        .map_err(|error| PushError::ObjectCollection(error.to_string()))?
    {
        tag::TagObject::Commit(commit) => {
            incremental_objs_from_haves(commit.id, &advertised_haves.commits)?
        }
        tag::TagObject::Tag(tag_object) => {
            collect_tag_object_chain(tag_object, advertised_haves).await?
        }
        tag::TagObject::Tree(tree) => {
            let mut warnings = Vec::new();
            IncrementalObjsResult {
                objs: diff_tree_objs(None, &tree.id, &mut warnings)?,
                warnings,
            }
        }
        tag::TagObject::Blob(blob) => IncrementalObjsResult {
            objs: HashSet::from([blob.into()]),
            warnings: Vec::new(),
        },
    };
    result
        .objs
        .retain(|entry| !advertised_haves.objects.contains(&entry.hash));
    Ok(result)
}

async fn collect_tag_object_chain(
    mut tag_object: GitTagObject,
    advertised_haves: &AdvertisedHaves,
) -> Result<IncrementalObjsResult, PushError> {
    let mut result = IncrementalObjsResult {
        objs: HashSet::new(),
        warnings: Vec::new(),
    };
    let mut seen_tags = HashSet::new();

    loop {
        if !seen_tags.insert(tag_object.id) {
            return Err(PushError::ObjectCollection(format!(
                "detected cycle while collecting tag object '{}'",
                tag_object.id
            )));
        }

        let target_oid = tag_object.object_hash;
        result.objs.insert(tag_object.into());
        if advertised_haves.objects.contains(&target_oid) {
            return Ok(result);
        }

        match tag::load_object_trait(&target_oid)
            .await
            .map_err(|error| PushError::ObjectCollection(error.to_string()))?
        {
            tag::TagObject::Commit(commit) => {
                let commit_result =
                    incremental_objs_from_haves(commit.id, &advertised_haves.commits)?;
                result.objs.extend(commit_result.objs);
                result.warnings.extend(commit_result.warnings);
                return Ok(result);
            }
            tag::TagObject::Tree(tree) => {
                result
                    .objs
                    .extend(diff_tree_objs(None, &tree.id, &mut result.warnings)?);
                return Ok(result);
            }
            tag::TagObject::Blob(blob) => {
                result.objs.insert(blob.into());
                return Ok(result);
            }
            tag::TagObject::Tag(next_tag_object) => {
                tag_object = next_tag_object;
            }
        }
    }
}

/// Escape terminal controls before limiting each displayed remote field to
/// 200 Unicode characters, plus an ellipsis when truncated. Never split an
/// escape sequence or UTF-8 character; processing stops at the display limit.
fn sanitize_remote_ref_rejection(value: &str) -> String {
    const LIMIT: usize = 200;
    let mut result = String::new();
    let mut retained = 0;
    for ch in value.chars() {
        let escaped = if ch.is_control() {
            ch.escape_default().to_string()
        } else {
            ch.to_string()
        };
        let width = escaped.chars().count();
        if retained + width > LIMIT {
            result.push('…');
            break;
        }
        result.push_str(&escaped);
        retained += width;
    }
    result
}

#[cfg(test)]
fn validate_receive_pack_response(
    response_data: Bytes,
    plans: &[RefUpdatePlan],
) -> Result<(), PushError> {
    parse_receive_pack_response_partial(response_data, plans, false).map(|_| ())
}

fn parse_receive_pack_response_partial(
    mut response_data: Bytes,
    plans: &[RefUpdatePlan],
    allow_partial: bool,
) -> Result<Vec<PushRefRejection>, PushError> {
    // Validate framing through an actual flush before an unpack/ng rejection
    // can return early. Bytes clones and slices share the response allocation.
    let mut frames = response_data.clone();
    loop {
        if frames.is_empty() {
            return Err(PushError::Protocol {
                detail: format!(
                    "{PKT_LINE_PROTOCOL_ERROR_PREFIX}missing receive-pack status flush"
                ),
            });
        }
        let (len, _) = read_pkt_line(&mut frames)?;
        if len == 0 {
            break;
        }
    }
    let (_, pkt_line) = read_pkt_line(&mut response_data)?;
    if pkt_line != "unpack ok\n" {
        return Err(PushError::RemoteUnpackFailed);
    }

    let expected_refs: HashMap<&str, &str> = plans
        .iter()
        .map(|plan| {
            (
                plan.update.remote_ref.as_str(),
                plan.update.local_ref.as_str(),
            )
        })
        .collect();
    let mut seen_refs = HashSet::new();
    let mut rejected = Vec::new();
    loop {
        let (len, pkt_line) = read_pkt_line(&mut response_data)?;
        if len == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&pkt_line).trim().to_string();
        if let Some(refname) = line.strip_prefix("ok ") {
            seen_refs.insert(refname.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("ng ") {
            let (refname, reason) = rest
                .split_once(' ')
                .unwrap_or((rest, "remote rejected update"));
            let Some(&local_ref) = expected_refs.get(refname) else {
                return Err(PushError::Protocol {
                    detail: format!(
                        "{PKT_LINE_PROTOCOL_ERROR_PREFIX}receive-pack rejected an unexpected ref"
                    ),
                });
            };
            seen_refs.insert(refname.to_string());
            let sanitized_ref = sanitize_remote_ref_rejection(refname);
            let sanitized_reason = sanitize_remote_ref_rejection(reason);
            if !allow_partial {
                return Err(PushError::RemoteRefUpdateFailed {
                    refname: sanitized_ref,
                    reason: sanitized_reason,
                });
            }
            rejected.push(PushRefRejection {
                local_ref: local_ref.to_string(),
                remote_ref: sanitized_ref,
                reason: sanitized_reason,
            });
            continue;
        }
        return Err(PushError::Protocol {
            detail: format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}unexpected receive-pack status line"),
        });
    }

    for expected in expected_refs.keys() {
        if !seen_refs.contains(*expected) {
            return Err(PushError::RemoteRefUpdateFailed {
                refname: (*expected).to_string(),
                reason: "missing status from remote".to_string(),
            });
        }
    }
    // If every pushed ref was rejected by the remote and there was only one
    // ref in the batch, preserve the single-ref `RemoteRefUpdateFailed` error
    // contract (matching existing remote-rejection tests).
    if rejected.len() == plans.len() && rejected.len() == 1 {
        let only = rejected.remove(0);
        return Err(PushError::RemoteRefUpdateFailed {
            refname: only.remote_ref,
            reason: only.reason,
        });
    }
    Ok(rejected)
}

async fn update_remote_tracking_refs(
    repository: &str,
    plans: &[RefUpdatePlan],
) -> Result<(), PushError> {
    for plan in plans {
        let Some(remote_branch) = plan.update.remote_ref.strip_prefix("refs/heads/") else {
            continue;
        };
        let remote_tracking_branch = format!("refs/remotes/{repository}/{remote_branch}");
        match plan.update.kind {
            PushRefUpdateKind::Update => {
                update_remote_tracking(&remote_tracking_branch, &plan.update.new_oid, repository)
                    .await
                    .map_err(|e| PushError::TrackingRefUpdate(e.message().to_string()))?
            }
            PushRefUpdateKind::Delete => {
                match Branch::delete_branch_result(&remote_tracking_branch, Some(repository)).await
                {
                    Ok(()) | Err(BranchStoreError::NotFound(_)) => {}
                    Err(error) => return Err(PushError::TrackingRefUpdate(error.to_string())),
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Render push output according to OutputConfig (human / JSON / machine).
fn render_push_output(
    result: &PushOutput,
    output: &OutputConfig,
    porcelain: bool,
) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("push", result, output);
    }

    if porcelain {
        return render_push_porcelain(result);
    }

    if output.quiet {
        emit_push_warnings(&result.warnings);
        return Ok(());
    }

    if result.up_to_date {
        let stdout = std::io::stdout();
        let mut w = stdout.lock();
        writeln!(w, "Everything up-to-date")
            .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
        write_upstream_lines(&mut w, &result.upstreams_set)?;
        return Ok(());
    }

    let stdout = std::io::stdout();
    let mut w = stdout.lock();

    writeln!(w, "To {}", result.url)
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;

    for update in &result.updates {
        let remote_short_name = update
            .remote_ref
            .strip_prefix("refs/heads/")
            .or_else(|| update.remote_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&update.remote_ref);
        let local_short_name = update
            .local_ref
            .strip_prefix("refs/heads/")
            .or_else(|| update.local_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&update.local_ref);

        if update.kind == PushRefUpdateKind::Delete {
            if result.dry_run {
                writeln!(w, " - [deleted]         {} (dry run)", remote_short_name)
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
            } else {
                writeln!(w, " - [deleted]         {}", remote_short_name)
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
            }
            continue;
        }

        match &update.old_oid {
            None => {
                let kind_label = if update.remote_ref.starts_with("refs/tags/") {
                    "tag"
                } else {
                    "branch"
                };
                if result.dry_run {
                    writeln!(
                        w,
                        " * [new {kind_label}]      {} -> {} (dry run)",
                        local_short_name, remote_short_name
                    )
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
                } else {
                    writeln!(
                        w,
                        " * [new {kind_label}]      {} -> {}",
                        local_short_name, remote_short_name
                    )
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
                }
            }
            Some(old_oid) => {
                let old_short = &old_oid[..7.min(old_oid.len())];
                let new_short = &update.new_oid[..7.min(update.new_oid.len())];
                if update.forced {
                    writeln!(
                        w,
                        " + {}...{} {} -> {} (forced update)",
                        old_short, new_short, local_short_name, remote_short_name
                    )
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
                } else if result.dry_run {
                    writeln!(
                        w,
                        "   {}..{}  {} -> {} (dry run)",
                        old_short, new_short, local_short_name, remote_short_name
                    )
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
                } else {
                    writeln!(
                        w,
                        "   {}..{}  {} -> {}",
                        old_short, new_short, local_short_name, remote_short_name
                    )
                    .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
                }
            }
        }
    }

    for rejection in &result.rejected {
        let remote_short_name = rejection
            .remote_ref
            .strip_prefix("refs/heads/")
            .or_else(|| rejection.remote_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&rejection.remote_ref);
        let local_short_name = rejection
            .local_ref
            .strip_prefix("refs/heads/")
            .or_else(|| rejection.local_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&rejection.local_ref);
        writeln!(
            w,
            " ! [rejected]        {local_short_name} -> {remote_short_name} ({})",
            rejection.reason
        )
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }

    if result.lfs_files_uploaded > 0 {
        let files_word = if result.lfs_files_uploaded == 1 {
            "file"
        } else {
            "files"
        };
        writeln!(
            w,
            " {} {} changed via LFS",
            result.lfs_files_uploaded, files_word
        )
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }

    if result.objects_pushed > 0 {
        if result.dry_run {
            writeln!(w, " {} objects would be pushed", result.objects_pushed)
                .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
        } else {
            let size_str = format_bytes(result.bytes_pushed);
            writeln!(
                w,
                " {} objects pushed ({})",
                result.objects_pushed, size_str
            )
            .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
        }
    }

    emit_push_warnings(&result.warnings);

    // Print upstream tracking info
    write_upstream_lines(&mut w, &result.upstreams_set)?;

    Ok(())
}

fn write_upstream_lines<W: Write>(w: &mut W, upstreams: &[PushUpstreamSet]) -> CliResult<()> {
    for item in upstreams {
        writeln!(
            w,
            "branch '{}' set up to track '{}'",
            item.branch, item.upstream
        )
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }
    Ok(())
}

/// Render `git push --porcelain`-style output: a `To <url>` header (credential
/// redacted) followed by one tab-separated line per ref
/// (`<flag>\t<from>:<to>\t<summary>`). On the success path every ref was
/// accepted, so rejected (`!`) lines never appear here — failures are reported
/// on stderr via the typed error path.
fn render_push_porcelain(result: &PushOutput) -> CliResult<()> {
    let stdout = std::io::stdout();
    let mut w = stdout.lock();
    let url = crate::command::fetch::redact_url_credentials(&result.url);
    writeln!(w, "To {url}")
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;

    for update in &result.updates {
        let (flag, summary) = porcelain_ref_fields(update);
        let from = if update.kind == PushRefUpdateKind::Delete {
            ""
        } else {
            update.local_ref.as_str()
        };
        writeln!(w, "{flag}\t{from}:{}\t{summary}", update.remote_ref)
            .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }

    for rejection in &result.rejected {
        writeln!(
            w,
            "!\t{}:{}\t[rejected] ({})",
            rejection.local_ref, rejection.remote_ref, rejection.reason
        )
        .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }

    if result.updates.is_empty() && result.rejected.is_empty() {
        writeln!(w, "Done")
            .map_err(|e| CliError::io(format!("failed to write push output: {e}")))?;
    }
    Ok(())
}

/// Compute the porcelain `(flag, summary)` for one ref update. Flags follow
/// `git push --porcelain`: ` ` ok, `+` forced, `-` deleted, `*` new ref,
/// `=` up-to-date.
fn porcelain_ref_fields(update: &PushRefUpdate) -> (char, String) {
    if update.kind == PushRefUpdateKind::Delete {
        return ('-', "[deleted]".to_string());
    }
    match &update.old_oid {
        None => {
            let label = if update.remote_ref.starts_with("refs/tags/") {
                "[new tag]"
            } else {
                "[new branch]"
            };
            ('*', label.to_string())
        }
        Some(old_oid) => {
            let old_short = &old_oid[..7.min(old_oid.len())];
            let new_short = &update.new_oid[..7.min(update.new_oid.len())];
            if update.forced {
                ('+', format!("{old_short}...{new_short} (forced update)"))
            } else {
                (' ', format!("{old_short}..{new_short}"))
            }
        }
    }
}

/// Classify a transport-layer I/O error into a typed `PushError`.
///
/// A pkt-line protocol carrier takes precedence over timeout text and keeps its
/// fixed protocol diagnostic. Other transport errors mentioning "timed out"
/// (from SSH idle timeout or reqwest read_timeout) become `PushError::Timeout`;
/// remaining errors become `PushError::Network`.
fn classify_transport_error(phase: &str, e: std::io::Error) -> PushError {
    if let Some(failure) = crate::internal::protocol::ssh_client::ssh_connection_failed(&e) {
        return PushError::SshConnectionFailed(failure);
    }
    if crate::command::fetch::is_pkt_line_io_error(&e) {
        return PushError::Protocol {
            detail: redact_url_credentials(&e.to_string()),
        };
    }
    let detail = redact_url_credentials(&e.to_string());
    let lower = detail.to_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        PushError::Timeout {
            phase: phase.to_string(),
            seconds: PUSH_IDLE_TIMEOUT.as_secs(),
        }
    } else {
        PushError::Network(format!("{phase} failed: {detail}"))
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Single source of truth for whether `push` writes Git-style progress lines
/// (`Enumerating`/`Counting`/`Compressing`/`Writing`/`Total`) to stderr
/// (`ADR-PS-04` / `DEFER-PS-07`).
fn push_progress_line_enabled(
    json_output: bool,
    quiet: bool,
    local: Option<bool>,
    mode: ProgressMode,
) -> bool {
    if json_output || mode == ProgressMode::Json {
        return false;
    }
    match local {
        Some(true) => true,
        Some(false) => false,
        None => !quiet && mode == ProgressMode::Text,
    }
}

fn progress_output_config(output: &OutputConfig, no_progress: bool) -> OutputConfig {
    let mut config = output.clone();
    // `--no-progress` (or JSON mode) forces the "Compressing/Writing objects"
    // reporters off, matching `git push --no-progress`.
    if config.is_json() || no_progress {
        config.progress = ProgressMode::None;
        config.progress_preference = crate::utils::output::ProgressPreference::None;
    }
    config
}

fn silent_output_config(output: &OutputConfig) -> OutputConfig {
    let mut config = output.clone();
    config.quiet = true;
    config.progress = ProgressMode::None;
    config.progress_preference = crate::utils::output::ProgressPreference::None;
    config
}

/// Cross-Cutting F: suggest the closest configured remote name using edit distance.
async fn suggest_remote_name(input: &str) -> Option<String> {
    let entries = ConfigKv::get_by_prefix("remote.").await.ok()?;
    let mut names: HashSet<String> = HashSet::new();
    for entry in &entries {
        // Keys look like "remote.origin.url", "remote.origin.fetch", etc.
        if let Some(rest) = entry.key.strip_prefix("remote.")
            && let Some(name) = rest.split('.').next()
        {
            names.insert(name.to_string());
        }
    }
    let mut best: Option<(String, usize)> = None;
    for name in &names {
        let dist = levenshtein(input, name);
        // Only suggest if edit distance is at most 2 and less than the input length
        if dist <= 2 && dist < input.len() && best.as_ref().is_none_or(|(_, d)| dist < *d) {
            best = Some((name.clone(), dist));
        }
    }
    best.map(|(name, _)| name)
}

fn emit_push_warnings(warnings: &[String]) {
    for warning in warnings {
        emit_warning(warning);
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Updates the remote tracking branch reference and records a Push action in the reflog.
///
/// This operation is performed atomically within a database transaction to keep the branch
/// pointer and reflog entry consistent.
async fn update_remote_tracking(
    remote_tracking_branch: &str,
    commit_hash: &str,
    remote_name: &str,
) -> CliResult<()> {
    let remote_tracking_branch = remote_tracking_branch.to_string();
    let commit_hash = commit_hash.to_string();
    let remote_name = remote_name.to_string();
    let remote_tracking_branch_for_error = remote_tracking_branch.clone();

    match crate::storage::runtime::detect_current_repo_backend().map_err(|source| {
        CliError::fatal(format!(
            "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|source| {
                    CliError::fatal(format!(
                        "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|source| {
                    CliError::fatal(format!(
                        "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            let (short, full) = crate::internal::branch::remote_branch_name_variants(
                &remote_tracking_branch,
                &remote_name,
            )
            .map_err(|source| {
                CliError::fatal(format!(
                    "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            let short_key = RefKey::RemoteBranch {
                remote: remote_name.clone(),
                name: short,
            };
            let short_existing = git_store.get_ref(&short_key).await.map_err(|source| {
                CliError::fatal(format!(
                    "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let full_key = RefKey::RemoteBranch {
                remote: remote_name.clone(),
                name: full,
            };
            let full_existing = git_store.get_ref(&full_key).await.map_err(|source| {
                CliError::fatal(format!(
                    "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let (key, existing) = match (short_existing, full_existing) {
                (Some(_), Some(_)) => {
                    return Err(CliError::fatal(format!(
                        "corrupt reference store: duplicate short and full remote branch rows for '{remote_tracking_branch_for_error}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                (Some(val), None) => (short_key, Some(val)),
                (None, Some(val)) => (full_key, Some(val)),
                (None, None) => (short_key, None),
            };
            let old_oid = match &existing {
                Some(RefTarget::Direct(oid) | RefTarget::Symbolic(oid)) => oid.clone(),
                None => ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
            };
            let context = ReflogContext {
                old_oid,
                new_oid: commit_hash.clone(),
                action: ReflogAction::Push,
            };
            let reflog_write = Reflog::build_reflog_write_with_store(
                &*cfg_store,
                &context,
                &remote_tracking_branch,
            )
            .await
            .map_err(|source| {
                CliError::fatal(format!(
                    "failed to build reflog for remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let new_target = RefTarget::Direct(commit_hash);
            match git_store
                .update_ref_cas(&key, existing.as_ref(), Some(&new_target), &[reflog_write])
                .await
                .map_err(|source| {
                    CliError::fatal(format!(
                        "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })? {
                RefCasOutcome::Applied { .. } => {}
                RefCasOutcome::CasConflict { .. } => {
                    return Err(CliError::fatal(format!(
                        "failed to update remote tracking branch '{remote_tracking_branch_for_error}': concurrent modification"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            // Reads the remote-tracking ref before it moves it.
            let transaction_result = crate::internal::db::write_transaction(&db, |txn| {
                Box::pin(async move {
                    let old_oid = Branch::find_branch_result_with_conn(
                        txn,
                        &remote_tracking_branch,
                        Some(&remote_name),
                    )
                    .await
                    .map_err(|error| {
                        map_update_remote_tracking_branch_error(&remote_tracking_branch, error)
                    })?
                    .map_or(
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                        |b| b.commit.to_string(),
                    );

                    Branch::update_branch_with_conn(
                        txn,
                        &remote_tracking_branch,
                        &commit_hash,
                        Some(&remote_name),
                    )
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!(
                            "failed to update remote tracking branch '{remote_tracking_branch}': {source}"
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;

                    let context = ReflogContext {
                        old_oid,
                        new_oid: commit_hash.clone(),
                        action: ReflogAction::Push,
                    };
                    Reflog::insert_single_entry(txn, &context, &remote_tracking_branch)
                        .await
                        .map_err(|source| {
                            CliError::fatal(format!(
                                "failed to update remote tracking branch '{remote_tracking_branch}': {source}"
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                        })?;
                    Ok::<_, CliError>(())
                })
            })
            .await;

            if let Err(error) = transaction_result {
                return Err(match error {
                    TransactionError::Connection(source) => CliError::fatal(format!(
                        "failed to update remote tracking branch '{remote_tracking_branch_for_error}': {source}"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
                    TransactionError::Transaction(cli) => cli,
                });
            }
        }
    }
    Ok(())
}

fn map_update_remote_tracking_branch_error(
    remote_tracking_branch: &str,
    error: BranchStoreError,
) -> CliError {
    match error {
        BranchStoreError::AlreadyExists(name) => {
            CliError::fatal(format!("branch '{name}' already exists"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        BranchStoreError::Query(detail) => CliError::fatal(format!(
            "failed to inspect remote tracking branch '{remote_tracking_branch}': {detail}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed),
        BranchStoreError::Corrupt { .. } => CliError::fatal(format!(
            "failed to inspect remote tracking branch '{remote_tracking_branch}': {error}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt),
        BranchStoreError::NotFound(_) => CliError::fatal(format!(
            "failed to inspect remote tracking branch '{remote_tracking_branch}': {error}"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        BranchStoreError::Delete { name, detail } => CliError::fatal(format!(
            "failed to inspect remote tracking branch '{name}': {detail}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed),
        // §C.13 LBR-CONFLICT-002. Remote-tracking refs are never checked
        // out, so this is unreachable here — it is mapped anyway rather than
        // wildcarded, so a future caller cannot inherit a wrong code.
        BranchStoreError::CheckedOutElsewhere { .. } => CliError::fatal(format!(
            "failed to inspect remote tracking branch '{remote_tracking_branch}': {error}"
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
    }
}

#[allow(dead_code)]
fn is_local_file_remote(spec: &str) -> bool {
    if let Ok(url) = Url::parse(spec) {
        if url.scheme() == "file" || url.scheme().len() == 1 {
            return true;
        }
        return false;
    }
    Path::new(spec).exists()
}

/// collect all commits from `commit_id` to root commit
#[cfg(test)]
fn collect_history_commits(commit_id: &ObjectHash) -> HashSet<ObjectHash> {
    collect_history_commits_from_tips(std::iter::once(commit_id))
}

fn collect_history_commits_from_tips<'a>(
    commit_ids: impl IntoIterator<Item = &'a ObjectHash>,
) -> HashSet<ObjectHash> {
    let mut commits = HashSet::new();
    let mut queue = VecDeque::new();
    for commit_id in commit_ids {
        if commit_id.as_ref().iter().any(|byte| *byte != 0)
            && Commit::try_load(commit_id).is_some()
            && commits.insert(*commit_id)
        {
            queue.push_back(*commit_id);
        }
    }
    while let Some(commit) = queue.pop_front() {
        let commit = match Commit::try_load(&commit) {
            Some(c) => c,
            None => continue,
        };

        for parent in commit.parent_commit_ids.iter() {
            // Dedupe at enqueue time: without this, every merge commit
            // re-enqueues its shared ancestry, and a merge-heavy history
            // makes the walk exponential — pushing any merge tip then
            // spins for hours (observed on this repo, 2026-07-05).
            if commits.insert(*parent) {
                queue.push_back(*parent);
            }
        }
    }
    commits
}

/// Collected objects and any warnings emitted during object traversal.
/// Harvest thin-pack delta bases (lore.md 2.10): for each Update plan whose
/// advertised old tip is non-zero (the SERVER declared it during ref
/// discovery — known by construction), diff the old and new trees and map
/// same-path modified blobs `new → old`. Conservative by design: type
/// changes, adds, deletes, and anything not in the outgoing object set are
/// ignored; a failed load just skips the candidate (thin is an optimization,
/// never a failure source).
async fn harvest_thin_bases(
    plans: &[RefUpdatePlan],
    objs: &HashSet<Entry>,
) -> HashMap<ObjectHash, ObjectHash> {
    use crate::utils::object_ext::TreeExt;
    let outgoing: HashSet<ObjectHash> = objs.iter().map(|obj| obj.hash).collect();
    let mut bases = HashMap::new();
    for plan in plans {
        let Some(new_oid) = plan.new_oid else {
            continue;
        };
        let zero = plan.old_oid.to_string().chars().all(|c| c == '0');
        if zero {
            continue; // creating a new ref: the server has nothing yet
        }
        let Some(old_commit) = Commit::try_load(&plan.old_oid) else {
            continue;
        };
        let Some(new_commit) = Commit::try_load(&new_oid) else {
            continue;
        };
        let Some(old_tree) = Tree::try_load(&old_commit.tree_id) else {
            continue;
        };
        let Some(new_tree) = Tree::try_load(&new_commit.tree_id) else {
            continue;
        };
        // Thin packs are an optimization. A tree that cannot be read is skipped.
        let Ok(old_list) = old_tree.get_plain_items() else {
            continue;
        };
        let old_items: HashMap<std::path::PathBuf, ObjectHash> = old_list.into_iter().collect();
        let Ok(new_list) = new_tree.get_plain_items() else {
            continue;
        };
        for (path, new_blob) in new_list {
            if let Some(old_blob) = old_items.get(&path)
                && *old_blob != new_blob
                && outgoing.contains(&new_blob)
            {
                // First-wins keeps the mapping deterministic.
                bases.entry(new_blob).or_insert(*old_blob);
            }
        }
    }
    bases
}

/// Load a local object's raw data (base blobs for thin deltas).
fn load_object_data(hash: &ObjectHash) -> Result<Vec<u8>, GitError> {
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())
            .map_err(GitError::IOError)?;
    storage.get(hash)
}

impl From<std::io::Error> for PushError {
    fn from(error: std::io::Error) -> Self {
        PushError::ObjectCollection(error.to_string())
    }
}

fn encode_empty_pack(hash_kind: HashKind) -> Vec<u8> {
    let mut pack = Vec::with_capacity(12 + hash_kind.size());
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2_u32.to_be_bytes());
    pack.extend_from_slice(&0_u32.to_be_bytes());

    let checksum = match hash_kind {
        HashKind::Sha1 => <Sha1 as Sha1Digest>::digest(&pack).to_vec(),
        HashKind::Sha256 => <Sha256 as Sha256Digest>::digest(&pack).to_vec(),
        HashKind::Blake3 => {
            let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Blake3);
            hasher.update(&pack);
            hasher.finalize_object_hash().as_ref().to_vec()
        }
    };
    pack.extend_from_slice(&checksum);
    pack
}

#[derive(Default)]
struct IncrementalObjsResult {
    objs: HashSet<Entry>,
    warnings: Vec<String>,
}

#[cfg(test)]
fn incremental_objs(local_ref: ObjectHash, remote_ref: ObjectHash) -> IncrementalObjsResult {
    tracing::debug!("local_ref: {}, remote_ref: {}", local_ref, remote_ref);

    let empty = IncrementalObjsResult {
        objs: HashSet::new(),
        warnings: vec![],
    };
    let mut warnings = Vec::new();

    let zero_oid = zero_object_hash();
    if remote_ref != zero_oid {
        let mut commit = match Commit::try_load(&local_ref) {
            Some(c) => c,
            None => return empty,
        };
        let mut commits = Vec::new();
        let mut ok = true;
        loop {
            commits.push(commit.id);
            if commit.id == remote_ref {
                break;
            }
            if commit.parent_commit_ids.len() != 1 {
                ok = false;
                break;
            }
            commit = match Commit::try_load(&commit.parent_commit_ids[0]) {
                Some(c) => c,
                None => {
                    ok = false;
                    break;
                }
            };
        }
        if ok {
            let mut objs = HashSet::new();
            commits.reverse();
            for i in 0..commits.len() - 1 {
                let old_commit = match Commit::try_load(&commits[i]) {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Commit {} became inaccessible during push (fast-forward object collection)",
                            commits[i]
                        );
                        return empty;
                    }
                };
                let old_tree = old_commit.tree_id;
                let new_commit = match Commit::try_load(&commits[i + 1]) {
                    Some(c) => c,
                    None => {
                        tracing::error!(
                            "Commit {} became inaccessible during push (fast-forward object collection)",
                            commits[i + 1]
                        );
                        return empty;
                    }
                };
                objs.extend(
                    diff_tree_objs(Some(&old_tree), &new_commit.tree_id, &mut warnings)
                        .expect("storage"),
                );
                objs.insert(new_commit.into());
            }
            return IncrementalObjsResult { objs, warnings };
        }
    }

    let exist_commits = collect_history_commits(&remote_ref);
    incremental_objs_from_haves(local_ref, &exist_commits).expect("storage")
}

fn incremental_objs_from_haves(
    local_ref: ObjectHash,
    exist_commits: &HashSet<ObjectHash>,
) -> Result<IncrementalObjsResult, PushError> {
    let mut objs = HashSet::new();
    let mut warnings = Vec::new();
    let mut visit = HashSet::new();
    let mut queue = VecDeque::new();
    if !exist_commits.contains(&local_ref) {
        queue.push_back(local_ref);
        visit.insert(local_ref);
    }
    let mut root_commit = None;

    while let Some(commit_id) = queue.pop_front() {
        let commit = match Commit::try_load(&commit_id) {
            Some(c) => c,
            None => continue,
        };
        let parents = &commit.parent_commit_ids;
        if parents.is_empty() {
            if root_commit.is_none() {
                root_commit = Some(commit.id);
            } else if root_commit != Some(commit.id) {
                tracing::warn!("multiple root commits detected during push object collection");
            }
        }
        for parent in parents.iter() {
            let parent_commit = match Commit::try_load(parent) {
                Some(c) => c,
                None => continue,
            };
            let parent_tree = parent_commit.tree_id;
            objs.extend(diff_tree_objs(
                Some(&parent_tree),
                &commit.tree_id,
                &mut warnings,
            )?);
            if !exist_commits.contains(parent) && !visit.contains(parent) {
                queue.push_back(*parent);
                visit.insert(*parent);
            }
        }
        objs.insert(commit.into());

        tracing::debug!("counting objects: {}", objs.len());
    }

    // root commit has no parent
    if let Some(root_commit) = root_commit {
        let root_tree = Commit::load(&root_commit)?.tree_id;
        objs.extend(diff_tree_objs(None, &root_tree, &mut warnings)?);
    }

    tracing::debug!("counting objects: {} done", objs.len());
    Ok(IncrementalObjsResult { objs, warnings })
}

fn zero_object_hash() -> ObjectHash {
    match git_internal::hash::get_hash_kind() {
        HashKind::Sha1 => ObjectHash::Sha1([0; 20]),
        HashKind::Sha256 => ObjectHash::Sha256([0; 32]),
        HashKind::Blake3 => ObjectHash::Blake3([0; 32]),
    }
}

/// Check if `ancestor` is an ancestor of `descendant` using breadth-first search.
///
/// Returns `true` if `ancestor` is reachable by traversing parent commits from `descendant`,
/// or if `ancestor` and `descendant` are the same commit. Returns `false` otherwise.
pub(crate) fn is_ancestor(ancestor: &ObjectHash, descendant: &ObjectHash) -> bool {
    if ancestor == descendant {
        return true;
    }

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();

    queue.push_back(*descendant);
    visited.insert(*descendant);

    while let Some(commit_id) = queue.pop_front() {
        if &commit_id == ancestor {
            return true;
        }

        let commit = match Commit::try_load(&commit_id) {
            Some(c) => c,
            None => continue,
        };

        for parent_id in &commit.parent_commit_ids {
            if parent_id == ancestor {
                return true;
            }
            if !visited.contains(parent_id) {
                visited.insert(*parent_id);
                queue.push_back(*parent_id);
            }
        }
    }

    false
}

/// calc objects that in `new_tree` but not in `old_tree`
///
/// Warnings (e.g. unsupported submodule entries) are collected into `warnings`
/// instead of being emitted directly, so callers can render them under
/// `OutputConfig` control without polluting stderr in JSON/machine mode.
fn diff_tree_objs(
    old_tree: Option<&ObjectHash>,
    new_tree: &ObjectHash,
    warnings: &mut Vec<String>,
) -> Result<HashSet<Entry>, PushError> {
    let mut objs = HashSet::new();
    if let Some(old_tree) = old_tree
        && old_tree == new_tree
    {
        return Ok(objs);
    }

    let new_tree = Tree::load(new_tree)?;
    objs.insert(new_tree.clone().into());

    let old_items = match old_tree {
        Some(tree) => Tree::load(tree)?
            .tree_items
            .into_iter()
            .map(|item| (item.name, (item.id, item.mode)))
            .collect::<HashMap<_, _>>(),
        None => HashMap::new(),
    };

    for item in new_tree.tree_items.iter() {
        let old_item = old_items.get(&item.name);
        if old_item.is_some_and(|(old_id, old_mode)| old_id == &item.id && old_mode == &item.mode) {
            continue;
        }

        match item.mode {
            TreeItemMode::Tree => {
                let old_subtree = old_item.and_then(|(old_id, old_mode)| {
                    (*old_mode == TreeItemMode::Tree).then_some(old_id)
                });
                objs.extend(diff_tree_objs(old_subtree, &item.id, warnings)?);
            }
            TreeItemMode::Commit => {
                warnings.push("submodule is not supported yet".to_string());
            }
            _ => {
                let blob = Blob::load(&item.id)?;
                objs.insert(blob.into());
            }
        }
    }

    Ok(objs)
}

#[cfg(test)]
mod test {

    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            blob::Blob,
            commit::Commit,
            signature::{Signature, SignatureType},
            tag::Tag as GitTag,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        },
    };

    use super::*;

    #[test]
    #[serial_test::serial(hash_kind)]
    fn pkt_line_push_ng_reason_escaped_and_capped() {
        assert_eq!(
            sanitize_remote_ref_rejection("protected branch hook declined"),
            "protected branch hook declined"
        );
        assert_eq!(
            sanitize_remote_ref_rejection("a\n\r\t\0\x1b[31m\x7f\u{9b}31mz"),
            r"a\n\r\t\u{0}\u{1b}[31m\u{7f}\u{9b}31mz"
        );
        for ch in (0u8..=31).chain([127, 155]).map(char::from) {
            let actual = sanitize_remote_ref_rejection(&format!("a{ch}z"));
            assert!(!actual.chars().any(char::is_control));
            assert!(actual.starts_with('a') && actual.ends_with('z'));
            assert!(actual.contains('\\'));
        }
        for ch in ['x', '保', '🙂'] {
            let exact = ch.to_string().repeat(200);
            assert_eq!(sanitize_remote_ref_rejection(&exact), exact);
            assert_eq!(
                sanitize_remote_ref_rejection(&format!("{exact}{ch}")),
                format!("{exact}…")
            );
        }
        // Escaping is included in the displayed character budget. A final
        // escape sequence which cannot fit is omitted whole, then ellipsis.
        assert_eq!(
            sanitize_remote_ref_rejection(&format!("{}\x1bTAIL", "x".repeat(198))),
            format!("{}…", "x".repeat(198))
        );
        assert_eq!(
            sanitize_remote_ref_rejection(&format!("{}\n", "x".repeat(198))),
            format!("{}\\n", "x".repeat(198))
        );
        assert_eq!(
            sanitize_remote_ref_rejection(&format!("{}\nZ", "x".repeat(198))),
            format!("{}\\n…", "x".repeat(198))
        );
        assert_eq!(sanitize_remote_ref_rejection(""), "");
        // The direct enum construction covers both algorithms without a
        // fallible conversion, allocation, or a production expect.
        let previous = git_internal::hash::get_hash_kind();
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            git_internal::hash::set_hash_kind(kind);
            let oid = zero_object_hash();
            assert_eq!(oid.as_ref(), vec![0u8; kind.size()]);
            assert_eq!(oid.to_string(), "0".repeat(kind.size() * 2));
            assert!(matches!(
                (kind, oid),
                (HashKind::Sha1, ObjectHash::Sha1(_)) | (HashKind::Sha256, ObjectHash::Sha256(_))
            ));
        }
        git_internal::hash::set_hash_kind(previous);
    }

    #[test]
    fn pkt_line_push_refname_validated_or_protocol() {
        let plans = [test_ref_update_plan("refs/heads/main")];
        for unexpected in [
            "refs/heads/main-extra",
            "refs/heads/other",
            "refs/heads/REMOTE_STATUS_SECRET_7c41\x1b[31m",
            "refs/heads/main\u{9b}",
        ] {
            let line = format!("ng {unexpected} {STATUS_SENTINEL}\n");
            assert_status_protocol(
                validate_receive_pack_response(
                    receive_pack_response(&["unpack ok\n", &line]),
                    &plans,
                )
                .unwrap_err(),
                "receive-pack rejected an unexpected ref",
            );
        }
        assert_status_protocol(
            validate_receive_pack_response(
                receive_pack_response(&["unpack ok\n", "ng refs/heads/main rejected\n"]),
                &[],
            )
            .unwrap_err(),
            "receive-pack rejected an unexpected ref",
        );
        // Synthetic local plans prove refname sanitation uses the same rule as
        // reason sanitation even if an earlier local ref validator is bypassed.
        for (name, rendered) in [
            (
                "refs/heads/a\x1b[31m\u{9b}31mb".to_string(),
                r"refs/heads/a\u{1b}[31m\u{9b}31mb".to_string(),
            ),
            (
                format!("refs/heads/{}", "保".repeat(205)),
                format!("refs/heads/{}…", "保".repeat(189)),
            ),
        ] {
            let plans = [test_ref_update_plan(&name)];
            let line = format!("ng {name} denied\rspoof\n");
            let error = validate_receive_pack_response(
                receive_pack_response(&["unpack ok\n", &line]),
                &plans,
            )
            .unwrap_err();
            assert!(
                matches!(&error, PushError::RemoteRefUpdateFailed { refname, reason } if refname == &rendered && reason == r"denied\rspoof")
            );
            let cli = CliError::from(error);
            let expected = format!("remote rejected ref update for '{rendered}': denied\\rspoof");
            assert_eq!(cli.message(), expected);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&cli.render_json()).unwrap()["message"]
                    .as_str(),
                Some(expected.as_str())
            );
            assert!(!cli.message().chars().any(char::is_control));
            for text in [
                cli.render(),
                cli.render_report(),
                cli.render_json().to_string(),
            ] {
                assert!(!text.contains('\x1b') && !text.contains('\u{9b}') && !text.contains('\r'));
            }
        }
        let error = validate_receive_pack_response(
            receive_pack_response(&["unpack ok\n", "ng refs/heads/main\n"]),
            &plans,
        )
        .unwrap_err();
        assert!(
            matches!(error, PushError::RemoteRefUpdateFailed { reason, .. } if reason == "remote rejected update")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_push_ng_sentinel_human_and_json() {
        use crate::utils::test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in};
        let _storage = ScopedEnvVar::set("LIBRA_STORAGE_TYPE", "local");
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let tracking = "refs/remotes/origin/main";
        let oid = "1111111111111111111111111111111111111111";
        Branch::update_branch(tracking, oid, Some("origin"))
            .await
            .unwrap();
        let mut server = ReceivePackTestServer::start().await;
        ConfigKv::set("remote.origin.url", &server.url, false)
            .await
            .unwrap();
        let ordinary_hint = "the remote rejected the update; check branch protection rules";
        let cases = [
            ("ng refs/heads/main blocked\x1b[31m\rspoof\u{9b}31m\x7fEND\n".to_string(), r"remote rejected ref update for 'refs/heads/main': blocked\u{1b}[31m\rspoof\u{9b}31m\u{7f}END".to_string(), ordinary_hint),
            (format!("ng refs/heads/main {}\n", "保".repeat(205)), format!("remote rejected ref update for 'refs/heads/main': {}…", "保".repeat(200)), ordinary_hint),
            (format!("ng refs/heads/{}\x1b[31m {}\rspoof\n", STATUS_SENTINEL, STATUS_SENTINEL), format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}receive-pack rejected an unexpected ref"), STATUS_PROTOCOL_HINT),
            ("ng refs/heads/main protected branch hook declined\n".to_string(), "remote rejected ref update for 'refs/heads/main': protected branch hook declined".to_string(), ordinary_hint),
        ];
        for (line, expected, hint) in cases {
            *server.state.response.lock().unwrap() = receive_pack_response(&["unpack ok\n", &line]);
            let before = server.state.transcript.lock().unwrap().len();
            let args = PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"]).unwrap();
            let error = tokio::time::timeout(
                Duration::from_secs(45),
                execute_safe(args, &OutputConfig::default()),
            )
            .await
            .expect("bounded push command")
            .expect_err("remote rejection must fail");
            assert_eq!(error.message(), expected);
            assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(
                error.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                [hint]
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&error.render_json()).unwrap()["message"]
                    .as_str(),
                Some(expected.as_str())
            );
            assert!(!expected.chars().any(char::is_control));
            for output in [
                error.render(),
                error.render_report(),
                error.render_json().to_string(),
            ] {
                assert!(
                    !output.contains('\x1b')
                        && !output.contains('\r')
                        && !output.contains('\u{9b}')
                        && !output.contains('\x7f')
                );
                assert!(!output.contains(STATUS_SENTINEL));
            }
            let requests = server.state.transcript.lock().unwrap()[before..].to_vec();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                (&requests[0].0[..], &requests[0].1[..]),
                ("GET", "/repo/info/refs?service=git-receive-pack")
            );
            assert_eq!(
                (&requests[1].0[..], &requests[1].1[..]),
                ("POST", "/repo/git-receive-pack")
            );
            let mut post = Bytes::copy_from_slice(&requests[1].2);
            let (_, command) = read_pkt_line(&mut post).unwrap();
            assert_eq!(
                command.as_ref(),
                format!("{oid} {} refs/heads/main\0report-status\n", "0".repeat(40)).as_bytes()
            );
            assert_eq!(post, "0000");
            let branch = Branch::find_branch_result(tracking, Some("origin"))
                .await
                .unwrap()
                .expect("rejection preserves tracking ref");
            assert_eq!(branch.commit.to_string(), oid);
        }
        server.stop().await;
    }

    const STATUS_SENTINEL: &str = "REMOTE_STATUS_SECRET_7c41";
    const STATUS_PROTOCOL_HINT: &str = "check the remote Git service or proxy response and retry";

    fn assert_status_protocol(error: PushError, reason: &str) {
        let expected = format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}{reason}");
        assert!(matches!(&error, PushError::Protocol { detail } if detail == &expected));
        assert_eq!(error.to_string(), expected);
        let error = CliError::from(error);
        assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
        assert_eq!(error.stable_code().exit_code().as_i32(), 128);
        assert_eq!(
            error
                .hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            [STATUS_PROTOCOL_HINT]
        );
        for rendered in [
            error.render(),
            error.render_report(),
            error.render_json().to_string(),
        ] {
            assert!(!rendered.contains(STATUS_SENTINEL), "{rendered}");
        }
    }

    #[test]
    fn pkt_line_push_status_line_is_protocol_variant() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        for line in ["ready refs/heads/main\n", "ok\n", "ng\n", "\n"] {
            let response = receive_pack_response(&["unpack ok\n", line]);
            assert_status_protocol(
                validate_receive_pack_response(response, &plans).unwrap_err(),
                "unexpected receive-pack status line",
            );
        }
        for statuses in [
            &["unpack ok\n"][..],
            &["unpack ok\n", "ok refs/heads/main\n"][..],
            &["unpack failed\n"][..],
            &["unpack ok\n", "ng refs/heads/main rejected\n"][..],
        ] {
            let response = receive_pack_response(statuses);
            let truncated = response.slice(..response.len() - 4);
            assert_status_protocol(
                validate_receive_pack_response(truncated, &plans).unwrap_err(),
                "missing receive-pack status flush",
            );
        }
        assert_status_protocol(
            validate_receive_pack_response(Bytes::new(), &plans).unwrap_err(),
            "missing receive-pack status flush",
        );
        let response = receive_pack_response(&["unpack ok\n"]);
        assert_status_protocol(
            validate_receive_pack_response(response.slice(..response.len() - 4), &[]).unwrap_err(),
            "missing receive-pack status flush",
        );
        validate_receive_pack_response(response, &[]).expect("an actual flush is accepted");
        validate_receive_pack_response(
            receive_pack_response(&["unpack ok\n", "ok refs/heads/main\n"]),
            &plans,
        )
        .expect("complete status report remains valid");
    }

    #[test]
    fn pkt_line_push_status_line_locked_test_updated() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        let status = validate_receive_pack_response(
            receive_pack_response(&["unpack ok\n", "ready refs/heads/main\n"]),
            &plans,
        )
        .unwrap_err();
        assert!(matches!(&status, PushError::Protocol { .. }));
        let unpack =
            validate_receive_pack_response(receive_pack_response(&["unpack failed\n"]), &plans)
                .unwrap_err();
        assert!(matches!(&unpack, PushError::RemoteUnpackFailed));
        let rejected = validate_receive_pack_response(
            receive_pack_response(&[
                "unpack ok\n",
                "ng refs/heads/main protected branch hook declined\n",
            ]),
            &plans,
        )
        .unwrap_err();
        assert!(
            matches!(&rejected, PushError::RemoteRefUpdateFailed { refname, reason } if refname == "refs/heads/main" && reason == "protected branch hook declined")
        );
        for (error, hint) in [
            (status, STATUS_PROTOCOL_HINT),
            (
                unpack,
                "the remote server failed to process the pack; retry or check server logs",
            ),
            (
                rejected,
                "the remote rejected the update; check branch protection rules",
            ),
        ] {
            let error = CliError::from(error);
            assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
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
        assert!(
            matches!(validate_receive_pack_response(receive_pack_response(&["unpack ok\n"]), &plans), Err(PushError::RemoteRefUpdateFailed { reason, .. }) if reason == "missing status from remote")
        );
    }

    #[test]
    fn pkt_line_push_status_line_zero_echo_sentinel() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        for line in [
            format!("ready {STATUS_SENTINEL}\n"),
            format!("timeout host key verification failed {STATUS_SENTINEL}\n"),
            format!("\u{1b}[31m{STATUS_SENTINEL}\u{1b}[0m\n"),
        ] {
            let response = receive_pack_response(&["unpack ok\n", &line]);
            assert_status_protocol(
                validate_receive_pack_response(response, &plans).unwrap_err(),
                "unexpected receive-pack status line",
            );
        }
    }

    type ReceivePackTranscript = std::sync::Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>;

    #[derive(Clone)]
    struct ReceivePackServerState {
        response: std::sync::Arc<std::sync::Mutex<Bytes>>,
        transcript: ReceivePackTranscript,
    }

    struct ReceivePackTestServer {
        url: String,
        state: ReceivePackServerState,
        task: tokio::task::JoinHandle<()>,
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Drop for ReceivePackTestServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            self.task.abort();
        }
    }

    async fn receive_pack_mock_response(
        axum::extract::State(state): axum::extract::State<ReceivePackServerState>,
        request: axum::http::Request<axum::body::Body>,
    ) -> axum::response::Response {
        use axum::{
            body::{Body, to_bytes},
            http::StatusCode,
            response::Response,
        };
        let method = request.method().to_string();
        let path = request.uri().path_and_query().unwrap().to_string();
        let body = to_bytes(request.into_body(), 64 * 1024)
            .await
            .expect("bounded mock push body");
        state
            .transcript
            .lock()
            .unwrap()
            .push((method.clone(), path.clone(), body.to_vec()));
        let (content_type, response) = if method == "GET"
            && path == "/repo/info/refs?service=git-receive-pack"
        {
            let mut advertisement = BytesMut::new();
            add_pkt_line_string(
                &mut advertisement,
                "# service=git-receive-pack\n".to_string(),
            );
            advertisement.extend_from_slice(b"0000");
            add_pkt_line_string(&mut advertisement, "1111111111111111111111111111111111111111 refs/heads/main\0report-status delete-refs object-format=sha1\n".to_string());
            advertisement.extend_from_slice(b"0000");
            (
                "application/x-git-receive-pack-advertisement",
                advertisement.freeze(),
            )
        } else if method == "POST" && path == "/repo/git-receive-pack" {
            (
                "application/x-git-receive-pack-result",
                state.response.lock().unwrap().clone(),
            )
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

    impl ReceivePackTestServer {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let state = ReceivePackServerState {
                response: Default::default(),
                transcript: Default::default(),
            };
            let app = axum::Router::new()
                .fallback(receive_pack_mock_response)
                .with_state(state.clone());
            let (shutdown, request) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = request.await;
                    })
                    .await
                    .expect("mock push server healthy");
            });
            Self {
                url: format!("http://{address}/repo/"),
                state,
                task,
                shutdown: Some(shutdown),
            }
        }
        async fn stop(&mut self) {
            self.shutdown
                .take()
                .expect("stop once")
                .send(())
                .expect("mock running");
            tokio::time::timeout(Duration::from_secs(5), &mut self.task)
                .await
                .expect("bounded shutdown")
                .expect("mock shutdown succeeds");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_push_malformed_receive_pack_end_to_end_lbr_net_002() {
        use crate::utils::test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in};
        // The delete-only transaction may look up advertised haves. Select the
        // existing local-only fallback even when live cloud env is loaded.
        let _storage = ScopedEnvVar::set("LIBRA_STORAGE_TYPE", "local");
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let tracking = "refs/remotes/origin/main";
        let oid = "1111111111111111111111111111111111111111";
        Branch::update_branch(tracking, oid, Some("origin"))
            .await
            .unwrap();
        let mut server = ReceivePackTestServer::start().await;
        ConfigKv::set("remote.origin.url", &server.url, false)
            .await
            .unwrap();
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        let mut cases = Vec::new();
        for malformed in [
            b"0".as_slice(),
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
            for later in [false, true] {
                let mut response = BytesMut::new();
                if later {
                    add_pkt_line_string(&mut response, "unpack ok\n".to_string());
                }
                response.extend_from_slice(malformed);
                cases.push(response.freeze());
            }
        }
        let complete = receive_pack_response(&["unpack ok\n", "ok refs/heads/main\n"]);
        cases.push(complete.slice(..complete.len() - 4));
        for statuses in [
            &["unpack failed\n"][..],
            &["unpack ok\n", "ng refs/heads/main rejected\n"][..],
        ] {
            let complete = receive_pack_response(statuses);
            cases.push(complete.slice(..complete.len() - 4));
        }
        cases.push(Bytes::new());
        cases.push(receive_pack_response(&[
            "unpack ok\n",
            &format!("ready {STATUS_SENTINEL}\n"),
        ]));
        for (index, response) in cases.into_iter().enumerate() {
            let expected = CliError::from(
                validate_receive_pack_response(response.clone(), &plans)
                    .expect_err("malformed fixture"),
            );
            assert_eq!(expected.stable_code(), StableErrorCode::NetworkProtocol);
            *server.state.response.lock().unwrap() = response;
            let before = server.state.transcript.lock().unwrap().len();
            let args = PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"]).unwrap();
            let error = tokio::time::timeout(
                Duration::from_secs(45),
                execute_safe(args, &OutputConfig::default()),
            )
            .await
            .expect("push command bounded")
            .expect_err("malformed receive-pack must fail");
            assert_eq!(
                error.stable_code(),
                StableErrorCode::NetworkProtocol,
                "case{index}: {error:?}"
            );
            assert_eq!(error.message(), expected.message(), "case{index}");
            assert_eq!(error.stable_code().exit_code().as_i32(), 128);
            assert_eq!(
                error
                    .hints()
                    .iter()
                    .map(|hint| hint.as_str())
                    .collect::<Vec<_>>(),
                [STATUS_PROTOCOL_HINT]
            );
            for rendered in [
                error.render(),
                error.render_report(),
                error.render_json().to_string(),
            ] {
                assert!(
                    !rendered.contains(STATUS_SENTINEL),
                    "case{index}: {rendered}"
                );
            }
            let requests = server.state.transcript.lock().unwrap()[before..].to_vec();
            assert_eq!(requests.len(), 2, "case{index}: {requests:?}");
            assert_eq!(
                (&requests[0].0[..], &requests[0].1[..]),
                ("GET", "/repo/info/refs?service=git-receive-pack")
            );
            assert_eq!(
                (&requests[1].0[..], &requests[1].1[..]),
                ("POST", "/repo/git-receive-pack")
            );
            let mut post = Bytes::copy_from_slice(&requests[1].2);
            let (_, command) = read_pkt_line(&mut post).unwrap();
            let expected_command =
                format!("{oid} {} refs/heads/main\0report-status\n", "0".repeat(40));
            assert_eq!(command.as_ref(), expected_command.as_bytes());
            assert_eq!(post, "0000");
            let branch = Branch::find_branch_result(tracking, Some("origin"))
                .await
                .unwrap()
                .expect("failed response must preserve tracking ref");
            assert_eq!(branch.commit.to_string(), oid);
        }
        server.stop().await;
    }

    #[test]
    fn pkt_line_push_protocol_variant_exists() {
        let error = PushError::from(PktLineError::TruncatedHeader);
        assert!(
            matches!(&error, PushError::Protocol { detail } if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX))
        );
        assert_eq!(
            error.to_string(),
            "pkt-line protocol error: incomplete four-byte header"
        );
    }

    #[test]
    fn pkt_line_push_discovery_marker_maps_to_protocol() {
        // Feed the real discovery parser result through the production mapper.
        for response in [b"".as_slice(), b"0001", b"0008abc"] {
            let error = crate::internal::protocol::parse_discovered_references(
                Bytes::copy_from_slice(response),
                ReceivePack,
            )
            .expect_err("malformed discovery");
            let error = map_push_discovery_error("https://example.invalid/repo", error);
            assert!(
                matches!(&error, PushError::Protocol { detail } if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX))
            );
            assert_eq!(
                CliError::from(error).stable_code(),
                StableErrorCode::NetworkProtocol
            );
        }
        let detail = format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}timeout in malformed frame");
        assert!(matches!(
            map_push_discovery_error("remote", GitError::NetworkError(detail)),
            PushError::Protocol { .. }
        ));
    }

    #[test]
    fn pkt_line_empty_discovery_push_tail_maps_net_002() {
        use crate::git_protocol::PktFrameError;

        for (width, cap) in [(40, "object-format=sha1"), (64, "object-format=sha256")] {
            for (tail, expected) in [
                (
                    b"zzzzREMOTE_EMPTY_TAIL_SECRET".as_slice(),
                    PktLineError::InvalidHexHeader,
                ),
                (
                    b"0001REMOTE_EMPTY_TAIL_SECRET",
                    PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
                ),
                (
                    b"ffffREMOTE_EMPTY_TAIL_SECRET",
                    PktLineError::TruncatedPayload,
                ),
            ] {
                let mut bytes = BytesMut::new();
                add_pkt_line_string(&mut bytes, "# service=git-receive-pack\n".to_string());
                bytes.extend_from_slice(b"0000");
                add_pkt_line_string(
                    &mut bytes,
                    format!(
                        "{} capabilities^{{}}\0report-status {cap}\n",
                        "0".repeat(width)
                    ),
                );
                bytes.extend_from_slice(tail);
                let source = crate::internal::protocol::parse_discovered_references(
                    bytes.freeze(),
                    ReceivePack,
                )
                .expect_err("empty receive-pack advertisement must reject malformed tail");
                let error = map_push_discovery_error("https://example.invalid/repo", source);
                assert!(
                    matches!(&error, PushError::Protocol { detail } if detail == &expected.to_string())
                );
                let error = CliError::from(error);
                assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
                assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                assert_eq!(
                    error
                        .hints()
                        .iter()
                        .map(|hint| hint.as_str())
                        .collect::<Vec<_>>(),
                    ["check the remote Git service or proxy response and retry"]
                );
                for rendered in [error.render(), error.render_report(), error.render_json()] {
                    assert!(!rendered.contains("REMOTE_EMPTY_TAIL_SECRET"));
                    assert!(!rendered.contains("zzzz"));
                }
                let json: serde_json::Value = serde_json::from_str(&error.render_json()).unwrap();
                assert_eq!(json["ok"], false);
                assert_eq!(json["error_code"], "LBR-NET-002");
                assert_eq!(json["exit_code"], 128);
            }
        }
    }

    #[test]
    fn pkt_line_push_cli_maps_protocol_to_lbr_net_002() {
        let error = CliError::from(PushError::from(PktLineError::TruncatedPayload));
        assert_eq!(error.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
    }

    #[test]
    fn pkt_line_push_malformed_response_unit() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        for malformed in [
            b"0".as_slice(),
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
            for later_frame in [false, true] {
                let mut response = BytesMut::new();
                if later_frame {
                    add_pkt_line_string(&mut response, "unpack ok\n".to_string());
                }
                response.extend_from_slice(malformed);
                let error = validate_receive_pack_response(response.freeze(), &plans)
                    .expect_err("malformed frame must fail");
                assert!(
                    matches!(&error, PushError::Protocol { detail } if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX))
                );
                assert_eq!(
                    CliError::from(error).stable_code(),
                    StableErrorCode::NetworkProtocol
                );
            }
        }
    }

    #[test]
    fn pkt_line_push_discovery_failed_regression_stays_net_001() {
        for detail in [
            "connection refused".to_string(),
            format!("wrapper: {PKT_LINE_PROTOCOL_ERROR_PREFIX}malformed"),
            format!(" {PKT_LINE_PROTOCOL_ERROR_PREFIX}malformed"),
        ] {
            let error = map_push_discovery_error("remote", GitError::NetworkError(detail));
            assert!(matches!(&error, PushError::DiscoveryFailed { .. }));
            assert_eq!(
                CliError::from(error).stable_code(),
                StableErrorCode::NetworkUnavailable
            );
        }
        let timeout = map_push_discovery_error(
            "remote",
            GitError::NetworkError("operation timed out".to_string()),
        );
        assert!(matches!(&timeout, PushError::Timeout { .. }));
        assert_eq!(
            CliError::from(timeout).stable_code(),
            StableErrorCode::NetworkUnavailable
        );
        assert!(matches!(
            map_push_discovery_error("remote", GitError::UnAuthorized("denied".to_string())),
            PushError::AuthenticationFailed { .. }
        ));
    }

    #[test]
    fn pkt_line_push_network_variant_regression_stays_net_001() {
        let error = CliError::from(PushError::Network(
            "failed to configure remote transport".to_string(),
        ));
        assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
    }

    fn save_test_blob(content: &str) -> Blob {
        let blob = Blob::from_content(content);
        crate::command::save_object(&blob, &blob.id).expect("test blob should save");
        blob
    }

    fn save_test_tree(items: Vec<TreeItem>) -> Tree {
        let tree = Tree::from_tree_items(items).expect("test tree should be valid");
        crate::command::save_object(&tree, &tree.id).expect("test tree should save");
        tree
    }

    fn save_test_commit(tree_id: ObjectHash, parents: Vec<ObjectHash>, message: &str) -> Commit {
        let commit = Commit::from_tree_id(tree_id, parents, message);
        crate::command::save_object(&commit, &commit.id).expect("test commit should save");
        commit
    }

    fn advertised_ref(name: &str, oid: &str) -> crate::internal::protocol::DiscRef {
        libra_protocol::root_internal::new_discovered_reference(oid.to_string(), name.to_string())
    }

    fn test_ref_update_plan(remote_ref: &str) -> RefUpdatePlan {
        let old_oid = crate::internal::object_format::parse_repo_oid(
            "1111111111111111111111111111111111111111",
        )
        .expect("test old oid should parse");
        let new_oid = crate::internal::object_format::parse_repo_oid(
            "2222222222222222222222222222222222222222",
        )
        .expect("test new oid should parse");
        RefUpdatePlan {
            update: PushRefUpdate {
                kind: PushRefUpdateKind::Update,
                local_ref: remote_ref.to_string(),
                remote_ref: remote_ref.to_string(),
                old_oid: Some(old_oid.to_string()),
                new_oid: new_oid.to_string(),
                forced: false,
            },
            old_oid,
            new_oid: Some(new_oid),
            local_kind: Some(LocalRefKind::Branch),
        }
    }

    /// A plan whose server-advertised OID (`update.old_oid`) is controllable, for
    /// force-with-lease unit tests.
    fn lease_plan(remote_ref: &str, server_oid: Option<&str>) -> RefUpdatePlan {
        let placeholder = crate::internal::object_format::parse_repo_oid(
            "3333333333333333333333333333333333333333",
        )
        .expect("placeholder oid should parse");
        RefUpdatePlan {
            update: PushRefUpdate {
                kind: PushRefUpdateKind::Update,
                local_ref: remote_ref.to_string(),
                remote_ref: remote_ref.to_string(),
                old_oid: server_oid.map(str::to_string),
                new_oid: "4444444444444444444444444444444444444444".to_string(),
                forced: true,
            },
            old_oid: placeholder,
            new_oid: None,
            local_kind: Some(LocalRefKind::Branch),
        }
    }

    #[test]
    fn force_with_lease_parses_bare_ref_and_exact() {
        assert_eq!(parse_force_with_lease(&None), None);
        assert_eq!(
            parse_force_with_lease(&Some(None)),
            Some(ForceWithLease::All)
        );
        assert_eq!(
            parse_force_with_lease(&Some(Some("main".to_string()))),
            Some(ForceWithLease::Ref("main".to_string()))
        );
        assert_eq!(
            parse_force_with_lease(&Some(Some("main:a1b2c3d".to_string()))),
            Some(ForceWithLease::Exact {
                refname: "main".to_string(),
                expect: "a1b2c3d".to_string(),
            })
        );
    }

    #[test]
    fn force_with_lease_combines_with_force() {
        use clap::Parser as _;
        let args = PushArgs::try_parse_from([
            "push",
            "--force",
            "--force-with-lease=main",
            "origin",
            "main",
        ])
        .expect("--force and --force-with-lease may be given together");
        assert!(args.force);
        assert!(args.force_with_lease.is_some());
    }

    #[test]
    fn force_with_lease_does_not_swallow_positionals() {
        use clap::Parser as _;
        let args = PushArgs::try_parse_from(["push", "--force-with-lease", "origin", "main"])
            .expect("bare --force-with-lease origin main should parse");
        assert!(!args.force);
        assert_eq!(args.force_with_lease, Some(None));
        assert_eq!(args.repository.as_deref(), Some("origin"));
        assert_eq!(args.refspecs, vec!["main".to_string()]);

        let exact = PushArgs::try_parse_from(["push", "--force-with-lease=main:abc", "origin"])
            .expect("--force-with-lease=main:abc origin should parse");
        assert_eq!(exact.force_with_lease, Some(Some("main:abc".to_string())));
        assert_eq!(exact.repository.as_deref(), Some("origin"));
    }

    #[test]
    fn force_with_lease_all_matches_and_rejects() {
        let mut tracking = HashMap::new();
        tracking.insert("refs/heads/main".to_string(), Some("aaaa".to_string()));

        // server still at the OID we last tracked → ok
        let ok = vec![lease_plan("refs/heads/main", Some("aaaa"))];
        assert!(validate_force_with_lease(&ForceWithLease::All, &ok, &tracking).is_ok());

        // server moved on → reject as a stale lease
        let moved = vec![lease_plan("refs/heads/main", Some("bbbb"))];
        assert!(matches!(
            validate_force_with_lease(&ForceWithLease::All, &moved, &tracking),
            Err(PushError::StaleLease { .. })
        ));
    }

    #[test]
    fn force_with_lease_exact_uses_expect_oid() {
        let full = "abcdef1234567890abcdef1234567890abcdef12";
        let plans = vec![lease_plan("refs/heads/main", Some(full))];
        let tracking = HashMap::new(); // ignored for Exact

        let good = ForceWithLease::Exact {
            refname: "main".to_string(),
            expect: "abcdef1".to_string(), // abbreviated, matches by prefix
        };
        assert!(validate_force_with_lease(&good, &plans, &tracking).is_ok());

        let bad = ForceWithLease::Exact {
            refname: "main".to_string(),
            expect: "9999999".to_string(),
        };
        assert!(validate_force_with_lease(&bad, &plans, &tracking).is_err());
    }

    #[test]
    fn force_with_lease_ref_only_checks_named_ref() {
        // `main` would mismatch but is not named; only `dev` is checked.
        let plans = vec![
            lease_plan("refs/heads/main", Some("bbbb")),
            lease_plan("refs/heads/dev", Some("dddd")),
        ];
        let mut tracking = HashMap::new();
        tracking.insert("refs/heads/main".to_string(), Some("aaaa".to_string()));
        tracking.insert("refs/heads/dev".to_string(), Some("dddd".to_string()));
        assert!(
            validate_force_with_lease(&ForceWithLease::Ref("dev".to_string()), &plans, &tracking)
                .is_ok()
        );
    }

    #[test]
    fn stale_lease_refs_identifies_mismatched_refs() {
        let plans = vec![
            lease_plan("refs/heads/main", Some("cccc")),
            lease_plan("refs/heads/dev", Some("dddd")),
        ];
        let mut tracking = HashMap::new();
        tracking.insert("refs/heads/main".to_string(), Some("aaaa".to_string()));
        tracking.insert("refs/heads/dev".to_string(), Some("dddd".to_string()));

        // Exact lease mismatch marks only the mismatched ref stale.
        let exact_stale = stale_lease_refs(
            &ForceWithLease::Exact {
                refname: "main".to_string(),
                expect: "eeee".to_string(),
            },
            &plans,
            &tracking,
        );
        assert_eq!(exact_stale, HashSet::from(["refs/heads/main".to_string()]));

        // All lease marks only refs whose remote tip differs from tracking.
        let all_stale = stale_lease_refs(&ForceWithLease::All, &plans, &tracking);
        assert_eq!(all_stale, HashSet::from(["refs/heads/main".to_string()]));

        // Matching lease produces an empty stale set.
        let ok = stale_lease_refs(&ForceWithLease::Ref("dev".to_string()), &plans, &tracking);
        assert!(ok.is_empty());
    }

    #[test]
    fn porcelain_ref_fields_flags() {
        let new_branch = PushRefUpdate {
            kind: PushRefUpdateKind::Update,
            local_ref: "refs/heads/main".to_string(),
            remote_ref: "refs/heads/main".to_string(),
            old_oid: None,
            new_oid: "2222222222222222222222222222222222222222".to_string(),
            forced: false,
        };
        assert_eq!(porcelain_ref_fields(&new_branch).0, '*');

        let forced = PushRefUpdate {
            old_oid: Some("1111111111111111111111111111111111111111".to_string()),
            forced: true,
            ..new_branch.clone()
        };
        let (flag, summary) = porcelain_ref_fields(&forced);
        assert_eq!(flag, '+');
        assert!(summary.contains("forced update"));

        let fast_forward = PushRefUpdate {
            old_oid: Some("1111111111111111111111111111111111111111".to_string()),
            forced: false,
            ..new_branch.clone()
        };
        assert_eq!(porcelain_ref_fields(&fast_forward).0, ' ');

        let deleted = PushRefUpdate {
            kind: PushRefUpdateKind::Delete,
            ..new_branch
        };
        assert_eq!(porcelain_ref_fields(&deleted).0, '-');
    }

    fn receive_pack_response(lines: &[&str]) -> Bytes {
        let mut bytes = BytesMut::new();
        for line in lines {
            add_pkt_line_string(&mut bytes, (*line).to_string());
        }
        bytes.extend_from_slice(b"0000");
        bytes.freeze()
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn incremental_objs_fast_forward_skips_unchanged_subtree_blobs() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let existing_blob = save_test_blob("existing file content");
        let added_blob = save_test_blob("ignore rule\n");
        let old_subtree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            existing_blob.id,
            "keep.txt".to_string(),
        )]);
        let new_subtree = save_test_tree(vec![
            TreeItem::new(
                TreeItemMode::Blob,
                added_blob.id,
                ".libraignore".to_string(),
            ),
            TreeItem::new(TreeItemMode::Blob, existing_blob.id, "keep.txt".to_string()),
        ]);
        let old_root = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Tree,
            old_subtree.id,
            "moon".to_string(),
        )]);
        let new_root = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Tree,
            new_subtree.id,
            "moon".to_string(),
        )]);
        let old_commit = save_test_commit(old_root.id, vec![], "initial");
        let new_commit = save_test_commit(new_root.id, vec![old_commit.id], "add ignore");

        let result = incremental_objs(new_commit.id, old_commit.id);
        let hashes = result
            .objs
            .iter()
            .map(|entry| entry.hash)
            .collect::<HashSet<_>>();

        assert!(result.warnings.is_empty());
        assert!(hashes.contains(&new_commit.id));
        assert!(hashes.contains(&new_root.id));
        assert!(hashes.contains(&new_subtree.id));
        assert!(hashes.contains(&added_blob.id));
        assert!(
            !hashes.contains(&existing_blob.id),
            "fast-forward push must not repack unchanged blobs inside changed subtrees"
        );
        assert_eq!(hashes.len(), 4);
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn advertised_haves_same_tip_commit_sends_nothing() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let blob = save_test_blob("already remote");
        let tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "tracked.txt".to_string(),
        )]);
        let commit = save_test_commit(tree.id, vec![], "already remote");
        let refs = vec![advertised_ref("refs/heads/main", &commit.id.to_string())];

        let haves = collect_advertised_haves(&refs).await;
        let result = collect_objects_for_ref(commit.id, &haves)
            .await
            .expect("advertised commit should be reusable");

        assert!(haves.objects.contains(&commit.id));
        assert!(haves.commits.contains(&commit.id));
        assert!(result.objs.is_empty());
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn advertised_haves_empty_pack_tracks_explicit_hash_kind() {
        let header = b"PACK\0\0\0\x02\0\0\0\0";

        let sha1_pack = encode_empty_pack(HashKind::Sha1);
        assert_eq!(&sha1_pack[..12], header);
        assert_eq!(sha1_pack.len(), 32);
        assert_eq!(
            sha1_pack[12..],
            <Sha1 as Sha1Digest>::digest(&sha1_pack[..12])[..]
        );

        let sha256_pack = encode_empty_pack(HashKind::Sha256);
        assert_eq!(&sha256_pack[..12], header);
        assert_eq!(sha256_pack.len(), 44);
        assert_eq!(
            sha256_pack[12..],
            <Sha256 as Sha256Digest>::digest(&sha256_pack[..12])[..]
        );

        let blake3_pack = encode_empty_pack(HashKind::Blake3);
        assert_eq!(&blake3_pack[..12], header);
        assert_eq!(
            blake3_pack.len(),
            44,
            "blake3 empty pack trailer is 32 bytes"
        );
        let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Blake3);
        hasher.update(&blake3_pack[..12]);
        assert_eq!(
            blake3_pack[12..],
            hasher.finalize_object_hash().as_ref()[..]
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn advertised_haves_direct_tree_and_blob_refs_send_nothing() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let blob = save_test_blob("already advertised");
        let tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "tracked.txt".to_string(),
        )]);
        let refs = vec![
            advertised_ref("refs/tags/tree", &tree.id.to_string()),
            advertised_ref("refs/tags/blob", &blob.id.to_string()),
        ];

        let haves = collect_advertised_haves(&refs).await;
        let tree_result = collect_objects_for_ref(tree.id, &haves)
            .await
            .expect("advertised tree should be reusable");
        let blob_result = collect_objects_for_ref(blob.id, &haves)
            .await
            .expect("advertised blob should be reusable");

        assert!(haves.objects.contains(&tree.id));
        assert!(haves.objects.contains(&blob.id));
        assert!(haves.commits.is_empty());
        assert!(tree_result.objs.is_empty());
        assert!(tree_result.warnings.is_empty());
        assert!(blob_result.objs.is_empty());
        assert!(blob_result.warnings.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn advertised_haves_descendant_sends_only_new_delta() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let old_blob = save_test_blob("old content");
        let old_tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            old_blob.id,
            "tracked.txt".to_string(),
        )]);
        let old_commit = save_test_commit(old_tree.id, vec![], "old");
        let new_blob = save_test_blob("new content");
        let new_tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            new_blob.id,
            "tracked.txt".to_string(),
        )]);
        let new_commit = save_test_commit(new_tree.id, vec![old_commit.id], "new");
        let refs = vec![advertised_ref(
            "refs/heads/main",
            &old_commit.id.to_string(),
        )];

        let haves = collect_advertised_haves(&refs).await;
        let result = collect_objects_for_ref(new_commit.id, &haves)
            .await
            .expect("descendant objects should collect");
        let hashes = result
            .objs
            .iter()
            .map(|entry| entry.hash)
            .collect::<HashSet<_>>();

        assert!(result.warnings.is_empty());
        assert_eq!(
            hashes,
            HashSet::from([new_commit.id, new_tree.id, new_blob.id])
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn advertised_haves_annotated_tag_sends_only_tag_object() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let blob = save_test_blob("release content");
        let tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "tracked.txt".to_string(),
        )]);
        let commit = save_test_commit(tree.id, vec![], "release");
        let tag = GitTag::new(
            commit.id,
            ObjectType::Commit,
            "v1.0".to_string(),
            Signature {
                signature_type: SignatureType::Tagger,
                name: "Test User".to_string(),
                email: "test@example.com".to_string(),
                timestamp: 1,
                timezone: "+0000".to_string(),
            },
            "release v1.0".to_string(),
        );
        crate::command::save_object(&tag, &tag.id).expect("test tag should save");
        let refs = vec![
            advertised_ref("refs/heads/main", &commit.id.to_string()),
            advertised_ref("refs/tags/existing^{}", &commit.id.to_string()),
        ];

        let haves = collect_advertised_haves(&refs).await;
        let result = collect_objects_for_ref(tag.id, &haves)
            .await
            .expect("annotated tag objects should collect");
        let hashes = result
            .objs
            .iter()
            .map(|entry| entry.hash)
            .collect::<HashSet<_>>();

        assert!(result.warnings.is_empty());
        assert_eq!(hashes, HashSet::from([tag.id]));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn advertised_haves_invalid_or_unavailable_oids_are_ignored() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let blob = save_test_blob("must be sent");
        let tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "tracked.txt".to_string(),
        )]);
        let commit = save_test_commit(tree.id, vec![], "must be sent");
        let refs = vec![
            advertised_ref("refs/heads/invalid", "not-an-object-id"),
            advertised_ref(
                "refs/heads/unavailable",
                "1111111111111111111111111111111111111111",
            ),
        ];

        let haves = collect_advertised_haves(&refs).await;
        let result = collect_objects_for_ref(commit.id, &haves)
            .await
            .expect("unknown advertised objects must not block collection");
        let hashes = result
            .objs
            .iter()
            .map(|entry| entry.hash)
            .collect::<HashSet<_>>();

        assert!(haves.objects.is_empty());
        assert!(haves.commits.is_empty());
        assert!(result.warnings.is_empty());
        assert_eq!(hashes, HashSet::from([commit.id, tree.id, blob.id]));
    }

    /// Regression (#464 follow-up + SY-09/SY-14): updating a remote-tracking
    /// branch via its fully-qualified `refs/remotes/<remote>/<branch>` name
    /// after a legacy short row exists must update the single canonical row in
    /// place (never creating duplicate short + full rows rejected by SY-14),
    /// and `collect_lease_tracking_oids` must read the fresh OID so
    /// `--force-with-lease` never sees a stale legacy OID.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn collect_lease_tracking_oids_prefers_fully_qualified_row() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());
        let db_path = repo.path().join(".libra").join("libra.db");

        let short_oid = "bbbb000000000000000000000000000000000002";
        let full_oid = "aaaa000000000000000000000000000000000001";
        Branch::update_branch("main", short_oid, Some("origin"))
            .await
            .expect("create legacy short tracking row");
        Branch::update_branch("refs/remotes/origin/main", full_oid, Some("origin"))
            .await
            .expect("update tracking row via fully-qualified name without SY-14 duplicate");

        let origin_branches = Branch::list_branches_result(Some("origin"))
            .await
            .expect("list origin tracking branches");
        assert_eq!(
            origin_branches.len(),
            1,
            "SY-14: must keep a single canonical tracking row, got {origin_branches:?}"
        );

        let plan = RefUpdatePlan {
            update: PushRefUpdate {
                kind: PushRefUpdateKind::Update,
                local_ref: "refs/heads/main".to_string(),
                remote_ref: "refs/heads/main".to_string(),
                old_oid: Some(full_oid.to_string()),
                new_oid: "cccc000000000000000000000000000000000003".to_string(),
                forced: false,
            },
            old_oid: crate::internal::object_format::parse_repo_oid(full_oid)
                .expect("full oid should parse"),
            new_oid: Some(
                crate::internal::object_format::parse_repo_oid(
                    "cccc000000000000000000000000000000000003",
                )
                .expect("new oid should parse"),
            ),
            local_kind: Some(LocalRefKind::Branch),
        };

        let tracking = collect_lease_tracking_oids("origin", &[plan]).await;
        assert_eq!(
            tracking.get("refs/heads/main").map(Option::as_deref),
            Some(Some(full_oid)),
            "lease expectation must observe the fresh OID after full-ref update of a legacy short row"
        );

        crate::internal::db::reset_db_conn_instance_for_path(&db_path).await;
    }

    /// Regression (2026-07-05): `collect_history_commits` enqueued parents
    /// without a visited check, so every merge commit re-enqueued its
    /// shared ancestry — a merge-heavy history made the walk exponential
    /// and pushing any merge tip effectively hung forever. 40 stacked
    /// merges are infeasible pre-fix (~2^40 queue operations) and
    /// instantaneous post-fix.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn collect_history_commits_dedupes_merge_heavy_history() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let blob = save_test_blob("shared content");
        let tree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob.id,
            "file.txt".to_string(),
        )]);

        let root = save_test_commit(tree.id, vec![], "root");
        let mut tip = root.id;
        let mut expected = 1usize;
        for i in 0..40 {
            let side = save_test_commit(tree.id, vec![tip], &format!("side {i}"));
            let merge = save_test_commit(tree.id, vec![tip, side.id], &format!("merge {i}"));
            tip = merge.id;
            expected += 2;
        }

        let commits = collect_history_commits(&tip);
        assert_eq!(commits.len(), expected, "every commit visited exactly once");
        assert!(commits.contains(&root.id));
        assert!(commits.contains(&tip));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn diff_tree_objs_recurses_by_path_for_changed_subtrees() {
        let repo = tempfile::tempdir().expect("repo tempdir should be created");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());

        let existing_blob = save_test_blob("existing file content");
        let added_blob = save_test_blob("ignore rule\n");
        let old_subtree = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            existing_blob.id,
            "keep.txt".to_string(),
        )]);
        let new_subtree = save_test_tree(vec![
            TreeItem::new(
                TreeItemMode::Blob,
                added_blob.id,
                ".libraignore".to_string(),
            ),
            TreeItem::new(TreeItemMode::Blob, existing_blob.id, "keep.txt".to_string()),
        ]);
        let old_root = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Tree,
            old_subtree.id,
            "moon".to_string(),
        )]);
        let new_root = save_test_tree(vec![TreeItem::new(
            TreeItemMode::Tree,
            new_subtree.id,
            "moon".to_string(),
        )]);

        let mut warnings = Vec::new();
        let objs =
            diff_tree_objs(Some(&old_root.id), &new_root.id, &mut warnings).expect("storage");
        let hashes = objs.iter().map(|entry| entry.hash).collect::<HashSet<_>>();

        assert!(warnings.is_empty());
        assert!(hashes.contains(&new_root.id));
        assert!(hashes.contains(&new_subtree.id));
        assert!(hashes.contains(&added_blob.id));
        assert!(
            !hashes.contains(&existing_blob.id),
            "unchanged blobs inside a changed subtree must not be repacked"
        );
        assert_eq!(hashes.len(), 3);
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`PushError`]. These strings are used as the
    /// `CliError` message via `From<PushError> for CliError` and
    /// surface in both human and `--json` envelopes.
    ///
    /// Source-chained variants (ObjectCollection, PackEncoding, Network,
    /// TrackingRefUpdate, RepoState) wrap upstream error strings via `{0}`
    /// and are intentionally skipped — their content is owned by the
    /// wrapped error type.
    #[test]
    fn push_error_display_pins_static_message_variants() {
        assert_eq!(
            PushError::DetachedHead.to_string(),
            "HEAD is detached; cannot determine what to push",
        );
        assert_eq!(
            PushError::NoRemoteConfigured.to_string(),
            "no configured push destination",
        );
        assert_eq!(
            PushError::RemoteNotFound {
                name: "upstream".to_string(),
                suggestion: None,
            }
            .to_string(),
            "remote 'upstream' not found",
        );
        assert_eq!(
            PushError::LocalUpstream {
                branch: "alpha".to_string(),
            }
            .to_string(),
            "cannot push: branch 'alpha' tracks a local upstream; \
             network commands do not operate on local upstreams (issues/480 HP-16)",
        );
        assert_eq!(
            PushError::InvalidRefspec("@invalid".to_string()).to_string(),
            "invalid refspec '@invalid'",
        );
        assert_eq!(
            PushError::InvalidArguments("bad push arguments".to_string()).to_string(),
            "bad push arguments",
        );
        assert_eq!(
            PushError::SourceRefNotFound("topic/x".to_string()).to_string(),
            "source ref 'topic/x' not found",
        );
        assert_eq!(
            PushError::UnsupportedLocalFileRemote.to_string(),
            "pushing to local file repositories is not supported",
        );
        assert_eq!(
            PushError::InvalidRemoteUrl {
                url: "ftp://example.com/repo".to_string(),
                detail: "unsupported scheme".to_string(),
            }
            .to_string(),
            "invalid remote URL 'ftp://example.com/repo': unsupported scheme",
        );
        assert_eq!(
            PushError::AuthenticationFailed {
                url: "https://example.com/repo".to_string(),
            }
            .to_string(),
            "authentication failed for 'https://example.com/repo'",
        );
        assert_eq!(
            PushError::SshPublicKeyAuthenticationFailed.to_string(),
            crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE,
        );
        assert_eq!(
            PushError::DiscoveryFailed {
                url: "https://example.com/repo".to_string(),
                detail: "timed out".to_string(),
            }
            .to_string(),
            "failed to discover references from 'https://example.com/repo': timed out",
        );
        assert_eq!(
            PushError::Timeout {
                phase: "fetch-refs".to_string(),
                seconds: 30,
            }
            .to_string(),
            "network timeout during fetch-refs after 30s",
        );
        assert_eq!(
            PushError::NonFastForward {
                local_ref: "refs/heads/main".to_string(),
                remote_ref: "refs/heads/main".to_string(),
            }
            .to_string(),
            "cannot push to 'refs/heads/main': non-fast-forward update",
        );
        assert_eq!(
            PushError::HashKindMismatch {
                remote: "sha1".to_string(),
                local: "sha256".to_string(),
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'sha256'",
        );
        assert_eq!(
            PushError::HashKindMismatch {
                remote: "sha1".to_string(),
                local: "blake3".to_string(),
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'blake3'",
        );
        assert_eq!(
            PushError::RemoteUnpackFailed.to_string(),
            "remote rejected push: unpack failed",
        );
        assert_eq!(
            PushError::RemoteRefUpdateFailed {
                refname: "refs/heads/main".to_string(),
                reason: "non-fast-forward".to_string(),
            }
            .to_string(),
            "remote rejected ref update for 'refs/heads/main': non-fast-forward",
        );
        assert_eq!(
            PushError::LfsUploadFailed {
                path: "src/big.bin".to_string(),
                oid: "abc123".to_string(),
                detail: "remote did not provide an upload action".to_string(),
            }
            .to_string(),
            "LFS upload failed for 'src/big.bin': remote did not provide an upload action",
        );
    }

    #[test]
    fn push_errors_redact_url_credentials_in_display_and_cli_conversion() {
        let credentialed =
            "https://alice:secret_tok@example.com/repo.git?access_token=query_secret";
        let errors = vec![
            PushError::InvalidRemoteUrl {
                url: credentialed.to_string(),
                detail: format!("could not use {credentialed}"),
            },
            PushError::AuthenticationFailed {
                url: credentialed.to_string(),
            },
            PushError::DiscoveryFailed {
                url: credentialed.to_string(),
                detail: format!("request failed for {credentialed}"),
            },
            PushError::PartialPushRejected {
                url: credentialed.to_string(),
                count: 1,
            },
            PushError::Network(format!("request failed for {credentialed}")),
        ];
        for error in errors {
            let rendered = error.to_string();
            assert!(!rendered.contains("secret_tok"), "{rendered}");
            assert!(!rendered.contains("query_secret"), "{rendered}");
            assert!(rendered.contains("<REDACTED>"), "{rendered}");
            let cli: CliError = error.into();
            assert!(!cli.message().contains("secret_tok"), "{}", cli.message());
            assert!(!cli.message().contains("query_secret"), "{}", cli.message());
        }

        let mapped = map_push_discovery_error(
            credentialed,
            GitError::NetworkError(format!("connection failed for {credentialed}")),
        );
        let rendered = mapped.to_string();
        assert!(!rendered.contains("secret_tok"), "{rendered}");
        assert!(!rendered.contains("query_secret"), "{rendered}");
        assert!(rendered.contains("<REDACTED>"), "{rendered}");
    }

    #[test]
    fn validate_receive_pack_response_accepts_all_expected_ref_statuses() {
        let plans = vec![
            test_ref_update_plan("refs/heads/main"),
            test_ref_update_plan("refs/heads/release"),
        ];
        let response = receive_pack_response(&[
            "unpack ok\n",
            "ok refs/heads/main\n",
            "ok refs/heads/release\n",
        ]);

        validate_receive_pack_response(response, &plans).expect("all ref statuses should pass");
    }

    #[test]
    fn validate_receive_pack_response_reports_remote_ng_status() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        let response = receive_pack_response(&[
            "unpack ok\n",
            "ng refs/heads/main protected branch hook declined\n",
        ]);

        assert!(matches!(
            validate_receive_pack_response(response, &plans),
            Err(PushError::RemoteRefUpdateFailed { refname, reason })
                if refname == "refs/heads/main" && reason == "protected branch hook declined"
        ));
    }

    #[test]
    fn validate_receive_pack_response_rejects_missing_expected_ref_status() {
        let plans = vec![
            test_ref_update_plan("refs/heads/main"),
            test_ref_update_plan("refs/heads/release"),
        ];
        let response = receive_pack_response(&["unpack ok\n", "ok refs/heads/main\n"]);

        assert!(matches!(
            validate_receive_pack_response(response, &plans),
            Err(PushError::RemoteRefUpdateFailed { refname, reason })
                if refname == "refs/heads/release" && reason == "missing status from remote"
        ));
    }

    #[test]
    fn validate_receive_pack_response_rejects_unexpected_status_line() {
        let plans = vec![test_ref_update_plan("refs/heads/main")];
        let response = receive_pack_response(&["unpack ok\n", "ready refs/heads/main\n"]);

        assert!(matches!(
            validate_receive_pack_response(response, &plans),
            Err(PushError::Protocol { detail })
                if detail == format!("{PKT_LINE_PROTOCOL_ERROR_PREFIX}unexpected receive-pack status line")
        ));
    }

    #[test]
    /// Tests successful parsing of push command arguments with different parameter combinations.
    fn test_parse_args_success() {
        let args = vec!["push"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, None);
        assert!(args.refspecs.is_empty());
        assert!(!args.set_upstream);
        assert!(!args.force);
        assert!(!args.dry_run);
        assert!(!args.tags);
        assert!(!args.mirror);

        let args = vec!["push", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(args.refspecs, vec!["master".to_string()]);
        assert!(!args.set_upstream);
        assert!(!args.force);
        assert!(!args.dry_run);

        let args = vec!["push", "-u", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(args.refspecs, vec!["master".to_string()]);
        assert!(args.set_upstream);
        assert!(!args.force);

        let args = vec!["push", "--force", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(args.refspecs, vec!["master".to_string()]);
        assert!(!args.set_upstream);
        assert!(args.force);
        assert!(!args.dry_run);

        let args = vec!["push", "-f", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(args.refspecs, vec!["master".to_string()]);
        assert!(!args.set_upstream);
        assert!(args.force);
        assert!(!args.dry_run);

        let args = vec!["push", "origin", "master", "feature:release"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(
            args.refspecs,
            vec!["master".to_string(), "feature:release".to_string()]
        );

        let args = vec!["push", "--tags", "origin"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert!(args.refspecs.is_empty());
        assert!(args.tags);

        let args = vec!["push", "--mirror", "--dry-run", "origin"];
        let args = PushArgs::parse_from(args);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert!(args.refspecs.is_empty());
        assert!(args.mirror);
        assert!(args.dry_run);
    }

    #[test]
    /// Tests parsing of --dry-run/-n argument for push command.
    fn test_parse_dry_run_args() {
        let args = vec!["push", "--dry-run", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert!(args.dry_run);
        assert_eq!(args.repository, Some("origin".to_string()));
        assert_eq!(args.refspecs, vec!["master".to_string()]);

        let args = vec!["push", "-n", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert!(args.dry_run);

        let args = vec!["push", "--dry-run"];
        let args = PushArgs::parse_from(args);
        assert!(args.dry_run);
        assert_eq!(args.repository, None);

        let args = vec!["push", "-n", "-f", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert!(args.dry_run);
        assert!(args.force);

        let args = vec!["push", "--dry-run", "--force", "-u", "origin", "master"];
        let args = PushArgs::parse_from(args);
        assert!(args.dry_run);
        assert!(args.force);
        assert!(args.set_upstream);
    }

    #[test]
    /// Tests argument validation for `push -u` without repository (`DEFER-PS-06`).
    fn test_parse_args_fail() {
        // `DEFER-PS-06`: bare `push -u` is accepted and resolves its remote +
        // refspec from `push.default` + default remote configuration.
        let args = PushArgs::parse_from(["push", "-u"]);
        assert!(validate_push_args(&args).is_ok());
    }

    #[test]
    fn apply_delete_flag_rewrites_and_validates() {
        // Without --delete, the refspecs pass through unchanged.
        assert_eq!(
            apply_delete_flag(vec!["main".to_string()], false, false, false, false).unwrap(),
            vec!["main".to_string()]
        );
        // --delete rewrites each plain ref name to a `:<ref>` deletion request.
        assert_eq!(
            apply_delete_flag(
                vec!["main".to_string(), "feature".to_string()],
                true,
                false,
                false,
                false
            )
            .unwrap(),
            vec![":main".to_string(), ":feature".to_string()]
        );
        // --delete requires at least one ref.
        assert!(apply_delete_flag(vec![], true, false, false, false).is_err());
        // --delete rejects a refspec that already carries a ':'.
        assert!(apply_delete_flag(vec!["a:b".to_string()], true, false, false, false).is_err());
        // --delete cannot combine with --set-upstream / --tags / --mirror.
        assert!(apply_delete_flag(vec!["main".to_string()], true, true, false, false).is_err());
        assert!(apply_delete_flag(vec!["main".to_string()], true, false, true, false).is_err());
        assert!(apply_delete_flag(vec!["main".to_string()], true, false, false, true).is_err());
    }

    #[test]
    fn test_validate_push_args_rejects_invalid_combinations() {
        // CFP-03: repository-only `push origin` is now accepted and resolved via
        // `remote.<name>.push` or `push.default`.
        let args = PushArgs::parse_from(["push", "origin"]);
        assert!(validate_push_args(&args).is_ok());

        let args = PushArgs::parse_from(["push", "-u", "origin", "main", "topic"]);
        assert!(matches!(
            validate_push_args(&args),
            Err(PushError::InvalidArguments(message))
                if message == "--set-upstream requires exactly one branch refspec"
        ));

        let args = PushArgs::parse_from(["push", "-u", "--tags", "origin", "main"]);
        assert!(matches!(
            validate_push_args(&args),
            Err(PushError::InvalidArguments(message))
                if message == "--set-upstream requires exactly one branch refspec"
        ));

        let args = PushArgs::parse_from(["push", "--mirror", "--tags", "origin"]);
        assert!(matches!(
            validate_push_args(&args),
            Err(PushError::InvalidArguments(message))
                if message == "--mirror cannot be combined with refspecs, --tags, or --set-upstream"
        ));

        let args = PushArgs {
            repository: None,
            refspecs: vec!["main".to_string()],
            refspecs_from_config: false,
            set_upstream: false,
            force: false,
            delete: false,
            force_with_lease: None,
            force_if_includes: false,
            thin: false,
            no_thin: false,
            atomic: false,
            prune: false,
            push_option: Vec::new(),
            follow_tags: false,
            signed: None,
            no_signed: false,
            receive_pack: None,
            porcelain: false,
            dry_run: false,
            all: false,
            tags: false,
            mirror: false,
            no_verify: false,
            verbose: false,
            force_progress: false,
            no_progress: false,
        };
        assert!(matches!(
            validate_push_args(&args),
            Err(PushError::InvalidArguments(message))
                if message == "repository is required when specifying refspecs, --tags, or --mirror"
        ));
    }

    #[test]
    fn atomic_capability_resolution() {
        // Not requested: never advertised, regardless of server support.
        assert!(!resolve_atomic_capability(false, &[]).unwrap());
        assert!(!resolve_atomic_capability(false, &["atomic".to_string()]).unwrap());
        // Requested and advertised by the server: include the capability.
        assert!(
            resolve_atomic_capability(true, &["report-status".to_string(), "atomic".to_string()])
                .unwrap()
        );
        // Requested but unsupported: refuse up-front.
        assert!(matches!(
            resolve_atomic_capability(true, &["report-status".to_string()]),
            Err(PushError::AtomicUnsupported)
        ));
    }

    #[test]
    fn push_options_capability_resolution() {
        // No options: never advertised.
        assert!(!resolve_push_options_capability(&[], &["push-options".to_string()]).unwrap());
        // Options + server support: advertise.
        assert!(
            resolve_push_options_capability(
                &["ci.skip".to_string()],
                &["report-status".to_string(), "push-options".to_string()]
            )
            .unwrap()
        );
        // Options + no support: refuse up-front.
        assert!(matches!(
            resolve_push_options_capability(
                &["ci.skip".to_string()],
                &["report-status".to_string()]
            ),
            Err(PushError::PushOptionsUnsupported)
        ));
    }

    #[test]
    fn push_options_section_encoding() {
        let mut data = BytesMut::new();
        encode_push_options(
            &["ci.skip".to_string(), "notify=false".to_string()],
            &mut data,
        );
        let bytes = &data[..];
        assert!(
            bytes.ends_with(b"0000"),
            "push-options section ends with a flush-pkt"
        );
        assert!(
            bytes.windows(7).any(|w| w == b"ci.skip"),
            "first option is present in the encoded section"
        );
        assert!(
            bytes.windows(12).any(|w| w == b"notify=false"),
            "second option is present in the encoded section"
        );
    }

    #[test]
    fn follow_tags_selection_predicate() {
        let mut remote = HashMap::new();
        remote.insert("refs/tags/v1".to_string(), "abc".to_string());
        // Annotated, reachable, and absent on the remote: push it.
        assert!(follow_tag_should_push(true, true, "refs/tags/v2", &remote));
        // Lightweight tags are never followed.
        assert!(!follow_tag_should_push(
            false,
            true,
            "refs/tags/v2",
            &remote
        ));
        // Target not reachable from a pushed ref: skip.
        assert!(!follow_tag_should_push(
            true,
            false,
            "refs/tags/v2",
            &remote
        ));
        // Already present on the remote: skip.
        assert!(!follow_tag_should_push(true, true, "refs/tags/v1", &remote));
    }

    #[test]
    fn push_cert_nonce_resolution() {
        // Not signing: never resolves a nonce.
        assert_eq!(
            resolve_push_cert_nonce(SignedPushMode::Disabled, &["push-cert=abc".to_string()])
                .unwrap(),
            (None, None)
        );
        // Signing + server nonce: extract it.
        assert_eq!(
            resolve_push_cert_nonce(SignedPushMode::True, &["push-cert=abc123".to_string()])
                .unwrap(),
            (Some("abc123".to_string()), None)
        );
        // Signing + bare push-cert: empty (stateless) nonce.
        assert_eq!(
            resolve_push_cert_nonce(SignedPushMode::True, &["push-cert".to_string()]).unwrap(),
            (Some(String::new()), None)
        );
        // Signing + no support: refuse up-front.
        assert!(matches!(
            resolve_push_cert_nonce(SignedPushMode::True, &["report-status".to_string()]),
            Err(PushError::PushSignUnsupported)
        ));
        // IfAsked + server nonce: sign with server nonce.
        assert_eq!(
            resolve_push_cert_nonce(SignedPushMode::IfAsked, &["push-cert=xyz".to_string()])
                .unwrap(),
            (Some("xyz".to_string()), None)
        );
        // IfAsked + no support: warn and stay silent without failing.
        let (nonce, warning) =
            resolve_push_cert_nonce(SignedPushMode::IfAsked, &["report-status".to_string()])
                .unwrap();
        assert!(nonce.is_none());
        assert!(warning.is_some());
    }

    #[test]
    fn signed_push_mode_parsing_matches_git() {
        for raw in ["true", "1", "yes", "on", "TRUE", "Yes"] {
            assert_eq!(parse_signed_push_mode(raw).unwrap(), SignedPushMode::True);
        }
        for raw in ["false", "0", "no", "off", "FALSE", "No"] {
            assert_eq!(
                parse_signed_push_mode(raw).unwrap(),
                SignedPushMode::Disabled
            );
        }
        for raw in ["if-asked", "IF-ASKED", "If-Asked"] {
            assert_eq!(
                parse_signed_push_mode(raw).unwrap(),
                SignedPushMode::IfAsked
            );
        }
        assert!(parse_signed_push_mode("bogus").is_err());

        let bare = PushArgs::parse_from(["push", "--signed", "origin", "main"]);
        assert_eq!(bare.signed.as_deref(), Some("true"));
        assert!(!bare.no_signed);

        let if_asked = PushArgs::parse_from(["push", "--signed=if-asked", "origin", "main"]);
        assert_eq!(if_asked.signed.as_deref(), Some("if-asked"));

        let disabled = PushArgs::parse_from(["push", "--signed", "--no-signed", "origin", "main"]);
        assert!(disabled.no_signed);

        let rp = PushArgs::parse_from(["push", "--receive-pack=/custom/rp", "origin", "main"]);
        assert_eq!(rp.receive_pack.as_deref(), Some("/custom/rp"));
        let exec = PushArgs::parse_from(["push", "--exec=/custom/rp", "origin", "main"]);
        assert_eq!(exec.receive_pack.as_deref(), Some("/custom/rp"));
    }

    #[test]
    fn expand_tag_shorthand_handles_pairs_and_trailing() {
        assert_eq!(
            expand_tag_shorthand(vec!["tag".to_string(), "v1.0".to_string()]).unwrap(),
            vec!["refs/tags/v1.0".to_string()]
        );
        assert_eq!(
            expand_tag_shorthand(vec![
                "main".to_string(),
                "tag".to_string(),
                "v1.0".to_string(),
                "tag".to_string(),
                "v2.0".to_string()
            ])
            .unwrap(),
            vec![
                "main".to_string(),
                "refs/tags/v1.0".to_string(),
                "refs/tags/v2.0".to_string()
            ]
        );
        // Trailing lone `tag` is preserved as an ordinary ref name.
        assert_eq!(
            expand_tag_shorthand(vec!["tag".to_string()]).unwrap(),
            vec!["tag".to_string()]
        );
    }

    #[test]
    fn push_certificate_payload_and_framing() {
        let commands = vec![(
            "old1".to_string(),
            "new1".to_string(),
            "refs/heads/main".to_string(),
        )];
        let cert = build_push_certificate(
            "A U Thor <a@e> 1000000000 +0000",
            "https://example.com/r.git",
            "nonceXYZ",
            &commands,
        );
        assert_eq!(
            cert,
            "certificate version 0.1\n\
pusher A U Thor <a@e> 1000000000 +0000\n\
pushee https://example.com/r.git\n\
nonce nonceXYZ\n\
\n\
old1 new1 refs/heads/main\n"
        );

        let mut data = BytesMut::new();
        encode_push_cert_section(
            "report-status push-cert",
            &cert,
            "-----BEGIN PGP SIGNATURE-----\nSIGDATA\n-----END PGP SIGNATURE-----",
            &mut data,
        );
        let bytes = &data[..];
        assert!(
            bytes.windows(9).any(|w| w == b"push-cert"),
            "section announces push-cert"
        );
        assert!(
            bytes.windows(13).any(|w| w == b"push-cert-end"),
            "section ends with push-cert-end"
        );
        assert!(
            bytes.windows(7).any(|w| w == b"SIGDATA"),
            "armored signature is embedded"
        );
        assert!(bytes.ends_with(b"0000"), "section flushed before the pack");
    }

    #[test]
    fn test_is_ancestor() {
        let commit_id = crate::internal::object_format::parse_repo_oid(
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0",
        )
        .unwrap();
        assert!(is_ancestor(&commit_id, &commit_id));
    }

    #[test]
    fn test_parse_refspec_simple_name() {
        let parsed = parse_refspec("main").unwrap();
        assert_eq!(
            parsed,
            ParsedRefspec::Update {
                src: "main".to_string(),
                dst: "main".to_string(),
                force: false,
            }
        );
    }

    #[test]
    fn test_parse_refspec_src_dst() {
        let parsed = parse_refspec("local_branch:release").unwrap();
        assert_eq!(
            parsed,
            ParsedRefspec::Update {
                src: "local_branch".to_string(),
                dst: "release".to_string(),
                force: false,
            }
        );
    }

    #[test]
    fn test_parse_refspec_force_prefix() {
        assert_eq!(
            parse_refspec("+noff").unwrap(),
            ParsedRefspec::Update {
                src: "noff".to_string(),
                dst: "noff".to_string(),
                force: true,
            }
        );
        assert_eq!(
            parse_refspec("+local:remote").unwrap(),
            ParsedRefspec::Update {
                src: "local".to_string(),
                dst: "remote".to_string(),
                force: true,
            }
        );
        assert_eq!(
            parse_refspec("+refs/heads/*:refs/heads/*").unwrap(),
            ParsedRefspec::Wildcard {
                src: "refs/heads/*".to_string(),
                dst: "refs/heads/*".to_string(),
                force: true,
            }
        );
        assert_eq!(
            parse_refspec("+:gone").unwrap(),
            ParsedRefspec::Delete {
                dst: "gone".to_string(),
            }
        );
        assert!(parse_refspec("+").is_err());
        assert!(parse_refspec("+^main").is_err());
    }

    #[test]
    fn test_parse_refspec_matching() {
        assert_eq!(
            parse_refspec(":").unwrap(),
            ParsedRefspec::Match { force: false }
        );
        assert_eq!(
            parse_refspec("+:").unwrap(),
            ParsedRefspec::Match { force: true }
        );
        assert!(parse_refspec("src:").is_err());
        assert!(matches!(
            parse_refspec(":dst"),
            Ok(ParsedRefspec::Delete { dst }) if dst == "dst"
        ));
    }

    #[test]
    fn test_parse_refspec_delete_dst() {
        let parsed = parse_refspec(":release").unwrap();
        assert_eq!(
            parsed,
            ParsedRefspec::Delete {
                dst: "release".to_string()
            }
        );
    }

    #[test]
    fn test_parse_refspec_empty_rejected() {
        assert!(parse_refspec("").is_err());
    }

    #[test]
    fn test_parse_refspec_empty_src_rejected() {
        assert!(matches!(
            parse_refspec(":dst"),
            Ok(ParsedRefspec::Delete { dst }) if dst == "dst"
        ));
    }

    #[test]
    fn test_parse_refspec_empty_dst_rejected() {
        assert!(parse_refspec("src:").is_err());
    }

    #[test]
    fn test_parse_refspec_multi_colon_rejected() {
        assert!(parse_refspec("a:b:c").is_err());
        assert!(parse_refspec("a::b").is_err());
        assert!(parse_refspec(":a:b").is_err());
        assert!(parse_refspec("^refs/heads/secret:refs/heads/secret").is_err());
        assert!(parse_refspec("^+refs/heads/main").is_err());
        assert!(parse_refspec("^^refs/heads/main").is_err());
    }

    #[test]
    fn test_validate_refspec_syntax_covers_update_wildcard_exclude() {
        for invalid in [
            "^refs/heads/secret:refs/heads/secret",
            "^refs/heads/*/*",
            "^bad..name",
            "^+refs/heads/main",
            "^^refs/heads/main",
            "^refs/heads/",
            "refs/heads/*/*:refs/heads/*/*",
            "refs/heads/*:refs/heads/main",
            "refs/libra/*:refs/libra/*",
            "refs/heads/bad..*:refs/heads/bad..*",
            "refs/heads/bad..name:main",
            "bad..name:main",
            "bad..name",
            "refs/libra/traces",
        ] {
            let specs = vec![invalid.to_string()];
            assert!(
                matches!(
                    validate_refspec_syntax(&specs),
                    Err(PushError::InvalidRefspec(_))
                ),
                "expected InvalidRefspec for {invalid:?}"
            );
        }

        for valid in [
            "HEAD",
            "main",
            "nonexistent",
            "main:refs/libra/traces",
            "refs/heads/*:refs/heads/mirror/*",
            "refs/tags/*:refs/tags/*",
            "^refs/heads/keep",
            "^refs/heads/theirs/*",
            "^topic",
            ":refs/heads/gone",
        ] {
            let specs = vec![valid.to_string()];
            assert!(
                validate_refspec_syntax(&specs).is_ok(),
                "expected valid refspec for {valid:?}, got {:?}",
                validate_refspec_syntax(&specs)
            );
        }
    }

    #[test]
    fn test_normalize_destination_ref_accepts_private_refs_namespace() {
        let local_ref = ResolvedLocalRef {
            full_ref: "refs/heads/main".to_string(),
            oid: ObjectHash::from_hex_for_kind(
                HashKind::Sha1,
                &ObjectHash::zero_str(HashKind::Sha1),
            )
            .unwrap(),
            kind: LocalRefKind::Branch,
        };
        let remote_ref =
            normalize_destination_ref_for_source("main", "refs/libra/traces", &local_ref).unwrap();
        assert_eq!(remote_ref, "refs/libra/traces");
    }

    #[test]
    fn test_normalize_branch_ref_still_rejects_private_refs_source() {
        assert!(matches!(
            normalize_branch_ref("refs/libra/traces"),
            Err(PushError::InvalidRefspec(refspec)) if refspec == "refs/libra/traces"
        ));
    }

    fn remote_refs_fixture() -> HashMap<String, String> {
        HashMap::from([
            (
                "refs/heads/main".to_string(),
                "1111111111111111111111111111111111111111".to_string(),
            ),
            (
                "refs/tags/v1.0".to_string(),
                "2222222222222222222222222222222222222222".to_string(),
            ),
        ])
    }

    #[test]
    fn resolve_delete_target_short_name_prefers_advertised_namespace() {
        let refs = remote_refs_fixture();
        assert_eq!(
            resolve_delete_target("v1.0", &refs).unwrap().full_ref,
            "refs/tags/v1.0"
        );
        assert_eq!(
            resolve_delete_target("main", &refs).unwrap().full_ref,
            "refs/heads/main"
        );
    }

    #[test]
    fn resolve_delete_target_preserves_display_name() {
        let refs = remote_refs_fixture();
        let target = resolve_delete_target("v1.0", &refs).unwrap();
        assert_eq!(target.display, "v1.0");
        let qualified = resolve_delete_target("refs/tags/v1.0", &refs).unwrap();
        assert_eq!(qualified.display, "refs/tags/v1.0");
    }

    #[test]
    fn resolve_delete_target_ambiguous_short_name_rejected() {
        let mut refs = remote_refs_fixture();
        refs.insert(
            "refs/heads/v1.0".to_string(),
            "3333333333333333333333333333333333333333".to_string(),
        );
        assert!(matches!(
            resolve_delete_target("v1.0", &refs),
            Err(PushError::AmbiguousDeleteRef(name)) if name == "v1.0"
        ));
    }

    #[test]
    fn resolve_delete_target_fully_qualified_passes_through() {
        let refs = HashMap::new();
        assert_eq!(
            resolve_delete_target("refs/heads/gone", &refs)
                .unwrap()
                .full_ref,
            "refs/heads/gone"
        );
        assert_eq!(
            resolve_delete_target("refs/tags/gone", &refs)
                .unwrap()
                .full_ref,
            "refs/tags/gone"
        );
    }

    #[test]
    fn resolve_delete_target_invalid_name_rejected() {
        let refs = HashMap::new();
        assert!(matches!(
            resolve_delete_target("bad..name", &refs),
            Err(PushError::InvalidRefspec(_))
        ));
    }

    #[test]
    fn add_delete_ref_plan_missing_remote_ref_errors() {
        let refs = HashMap::new();
        let mut seen = HashSet::new();
        let mut plans = Vec::new();
        let err = add_delete_ref_plan("refs/heads/nope".to_string(), &refs, &mut seen, &mut plans)
            .expect_err("deleting an unadvertised ref must fail, not report up-to-date");
        assert!(
            err.to_string()
                .contains("unable to delete 'refs/heads/nope': remote ref does not exist"),
            "unexpected error: {err}"
        );
        assert!(plans.is_empty());
    }

    #[test]
    fn add_delete_ref_plan_named_reports_typed_name() {
        let refs = HashMap::new();
        let mut seen = HashSet::new();
        let mut plans = Vec::new();
        let err = add_delete_ref_plan_named(
            "refs/tags/gone".to_string(),
            "gone",
            &refs,
            &mut seen,
            &mut plans,
        )
        .expect_err("unadvertised delete must name the ref as the user typed it");
        assert!(
            err.to_string()
                .contains("unable to delete 'gone': remote ref does not exist"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn add_delete_ref_plan_advertised_remote_ref_plans_deletion() {
        let refs = remote_refs_fixture();
        let mut seen = HashSet::new();
        let mut plans = Vec::new();
        add_delete_ref_plan("refs/tags/v1.0".to_string(), &refs, &mut seen, &mut plans)
            .expect("deleting an advertised tag must plan the deletion");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].update.kind, PushRefUpdateKind::Delete);
        assert_eq!(plans[0].update.remote_ref, "refs/tags/v1.0");
    }

    #[test]
    fn test_push_error_to_cli_error_detached_head() {
        let err: CliError = PushError::DetachedHead.into();
        assert_eq!(err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(err.exit_code(), 128);
    }

    #[test]
    fn test_push_error_to_cli_error_no_remote() {
        let err: CliError = PushError::NoRemoteConfigured.into();
        assert_eq!(err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(err.exit_code(), 128);
        assert!(!err.hints().is_empty());
    }

    #[test]
    fn test_push_error_to_cli_error_invalid_refspec() {
        let err: CliError = PushError::InvalidRefspec(":bad".to_string()).into();
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn test_push_error_to_cli_error_non_fast_forward() {
        let err: CliError = PushError::NonFastForward {
            local_ref: "main".to_string(),
            remote_ref: "refs/heads/main".to_string(),
        }
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::ConflictOperationBlocked);
        assert_eq!(err.exit_code(), 1);
    }

    #[test]
    fn test_push_error_to_cli_error_refusals_exit_one() {
        for err in [
            PushError::NonFastForward {
                local_ref: "main".to_string(),
                remote_ref: "refs/heads/main".to_string(),
            },
            PushError::ForceIfIncludesRejected {
                remote_ref: "refs/heads/main".to_string(),
                tracking_oid: "0".repeat(40),
            },
            PushError::StaleLease {
                remote_ref: "refs/heads/main".to_string(),
                expected: "0".repeat(40),
                found: "1".repeat(40),
            },
            PushError::PartialPushRejected {
                url: "https://example.com/repo.git".to_string(),
                count: 2,
            },
        ] {
            let cli: CliError = err.into();
            assert_eq!(cli.stable_code(), StableErrorCode::ConflictOperationBlocked);
            assert_eq!(cli.exit_code(), 1);
        }
    }

    #[test]
    fn test_push_error_to_cli_error_auth_failed() {
        let err: CliError = PushError::AuthenticationFailed {
            url: "https://example.com".to_string(),
        }
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::AuthMissingCredentials);
    }

    #[test]
    fn test_push_error_to_cli_error_timeout() {
        let err: CliError = PushError::Timeout {
            phase: "discovery".to_string(),
            seconds: PUSH_CONNECT_TIMEOUT.as_secs(),
        }
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::NetworkUnavailable);
    }

    #[test]
    fn multi_word_receive_pack_command_preserves_windows_paths_and_arguments() {
        let parts = crate::utils::command_line::split_windows_command_line(
            r#""C:\Program Files\Git\git-receive-pack.exe" --stateless-rpc"#,
        )
        .expect("quoted multi-word receive-pack command must parse");
        assert_eq!(
            parts,
            vec![
                r"C:\Program Files\Git\git-receive-pack.exe",
                "--stateless-rpc"
            ]
        );
        let unquoted = crate::utils::command_line::split_windows_command_line(
            r#"C:\Git\bin\git-receive-pack.exe --stateless-rpc"#,
        )
        .expect("unquoted native receive-pack path must preserve backslashes");
        assert_eq!(
            unquoted,
            vec![r"C:\Git\bin\git-receive-pack.exe", "--stateless-rpc"]
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn windows_local_receive_pack_command_uses_parsed_program_and_arguments() {
        for (raw, expected_program) in [
            (
                r#""C:\Program Files\Git\git-receive-pack.exe" --stateless-rpc"#,
                r"C:\Program Files\Git\git-receive-pack.exe",
            ),
            (
                r#"C:\Git\bin\git-receive-pack.exe --stateless-rpc"#,
                r"C:\Git\bin\git-receive-pack.exe",
            ),
        ] {
            let command = build_local_receive_pack_command(raw, Path::new(r"D:\repo.git"))
                .expect("receive-pack command should build");
            let command = command.as_std();
            assert_eq!(
                command.get_program(),
                std::ffi::OsStr::new(expected_program)
            );
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(
                args,
                vec![
                    std::ffi::OsStr::new("--stateless-rpc"),
                    std::ffi::OsStr::new(r"D:\repo.git"),
                ]
            );
        }
        let (envs, executable, args) = parse_local_receive_pack_command(
            r#"GIT_TRACE=1 "C:\Program Files\Git\git-receive-pack.exe" --stateless-rpc"#,
        )
        .expect("receive-pack environment assignments should parse");
        assert_eq!(envs, vec![("GIT_TRACE".to_string(), "1".to_string())]);
        assert_eq!(executable, r"C:\Program Files\Git\git-receive-pack.exe");
        assert_eq!(args, vec!["--stateless-rpc".to_string()]);
    }

    #[test]
    fn transport_timeout_uses_push_idle_timeout() {
        let err = classify_transport_error(
            "send-pack",
            std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"),
        );
        assert!(matches!(
            err,
            PushError::Timeout { phase, seconds }
                if phase == "send-pack" && seconds == PUSH_IDLE_TIMEOUT.as_secs()
        ));
        let marker = crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX;
        let protocol_detail = format!("{marker}timed out fixture");
        assert!(matches!(
            classify_transport_error("send-pack", std::io::Error::other(protocol_detail.clone())),
            PushError::Protocol { detail } if detail == protocol_detail
        ));
        assert!(matches!(
            classify_transport_error(
                "send-pack",
                std::io::Error::other(format!("context: {marker}ordinary failure"))
            ),
            PushError::Network(_)
        ));
        assert!(matches!(
            classify_transport_error("send-pack", std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset")),
            PushError::Network(detail) if detail == "send-pack failed: connection reset"
        ));
    }

    #[test]
    fn test_push_error_to_cli_error_source_ref_not_found() {
        let err: CliError = PushError::SourceRefNotFound("missing-branch".to_string()).into();
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn test_push_error_to_cli_error_unsupported_local_remote() {
        let err: CliError = PushError::UnsupportedLocalFileRemote.into();
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    #[test]
    fn test_push_error_to_cli_error_remote_not_found() {
        let err: CliError = PushError::RemoteNotFound {
            name: "upstream".to_string(),
            suggestion: None,
        }
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn test_push_error_to_cli_error_remote_not_found_with_suggestion() {
        let err: CliError = PushError::RemoteNotFound {
            name: "origni".to_string(),
            suggestion: Some("origin".to_string()),
        }
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(
            err.hints()
                .iter()
                .any(|h| h.as_str().contains("did you mean"))
        );
    }

    #[test]
    fn test_push_error_to_cli_error_object_collection_has_issue_url() {
        let err: CliError = PushError::ObjectCollection("test failure".to_string()).into();
        assert_eq!(err.stable_code(), StableErrorCode::InternalInvariant);
        assert!(err.hints().iter().any(|h| h.as_str().contains("issues")));
    }

    #[test]
    fn test_push_error_to_cli_error_pack_encoding_has_issue_url() {
        let err: CliError = PushError::PackEncoding("test failure".to_string()).into();
        assert_eq!(err.stable_code(), StableErrorCode::InternalInvariant);
        assert!(err.hints().iter().any(|h| h.as_str().contains("issues")));
    }

    #[test]
    fn test_map_update_remote_tracking_branch_error_query() {
        let err = map_update_remote_tracking_branch_error(
            "refs/remotes/origin/main",
            BranchStoreError::Query("database is locked".to_string()),
        );
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_map_update_remote_tracking_branch_error_corrupt() {
        let err = map_update_remote_tracking_branch_error(
            "refs/remotes/origin/main",
            BranchStoreError::Corrupt {
                name: "refs/remotes/origin/main".to_string(),
                detail: "invalid object id".to_string(),
            },
        );
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    }

    #[test]
    fn test_levenshtein_basic() {
        assert_eq!(levenshtein("origin", "origin"), 0);
        assert_eq!(levenshtein("origni", "origin"), 2);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", ""), 3);
    }
}

#[cfg(test)]
mod push_certificate_signing_tests {
    use serial_test::serial;

    use super::*;

    const FIXTURE_PASSPHRASE: &str = "libra-test-fixture-passphrase";

    /// plan-20260921 (`push_certificate_payload_uses_imported_signing_key`):
    /// the certificate that goes on the wire must verify against the imported
    /// GPG key, not against a generated fallback.
    #[tokio::test]
    #[serial(env)]
    #[serial(cwd)]
    async fn push_certificate_payload_uses_imported_signing_key() {
        // Owns a temp HOME/XDG so the global vault cannot reach the real one.
        let _env = crate::utils::test::ConfigDbFixture::new().expect("env sandbox");
        let repo = tempfile::tempdir().expect("temp repo");
        let _cwd = crate::utils::test::ChangeDirGuard::new(repo.path());
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/fake-gpg/protected-secret.asc");
        let armor = std::fs::read_to_string(&fixture).expect("fixture armor");
        let material = crate::internal::vault::prepare_imported_key(&armor, FIXTURE_PASSPHRASE)
            .expect("fixture key must unlock");
        let unseal_key = crate::internal::vault::lazy_init_vault_for_scope("local")
            .await
            .expect("local vault");
        crate::internal::vault::persist_imported_gpg_key(&unseal_key, &material)
            .await
            .expect("persist imported key");
        crate::internal::config::ConfigKv::set("vault.gpg.source", "imported", false)
            .await
            .expect("record imported source");

        // Isolation guard: the imported key must live in the sandbox HOME.
        let sandbox_scope = crate::internal::vault::gpg_source().await;
        assert_eq!(sandbox_scope.as_deref(), Some("imported"));

        let certificate = build_push_certificate(
            "Fixture <fixture@example.invalid> 1 +0000",
            "file:///remote",
            "nonce-1",
            &[(
                "0".repeat(40),
                "1".repeat(40),
                "refs/heads/main".to_string(),
            )],
        );
        let armored = sign_push_certificate(&certificate)
            .await
            .expect("sign the push certificate");
        let sig_hex = crate::internal::vault::armored_to_signature_hex(&armored)
            .expect("armored signature round-trips");
        assert!(
            crate::internal::vault::verify_signature_hex(
                &sig_hex,
                certificate.as_bytes(),
                std::slice::from_ref(&material.pubkey_armor),
            ),
            "the push certificate must verify against the imported key"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::error::{CliError, StableErrorCode};

    #[test]
    fn ssh_policy_config_error_mapping_push() {
        use crate::command::fetch::{SshHostKeyPolicyError, SshPolicyScope};

        let read_err = PushError::SshHostKeyPolicy(SshHostKeyPolicyError::ReadFailed {
            scope: SshPolicyScope::Global,
        });
        let cli_read: CliError = read_err.into();
        assert_eq!(cli_read.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(cli_read.exit_code(), 128);
        assert!(cli_read.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_read.message().contains("global config"));
        assert!(!cli_read.message().contains("invalid remote URL"));
        assert!(!cli_read.hints().is_empty());
        let json_read: serde_json::Value =
            serde_json::from_str(&cli_read.render_json()).expect("valid json");
        assert_eq!(json_read["error_code"], "LBR-IO-001");

        let invalid_err = PushError::SshHostKeyPolicy(SshHostKeyPolicyError::InvalidValue {
            scope: SshPolicyScope::Local,
        });
        let cli_invalid: CliError = invalid_err.into();
        assert_eq!(
            cli_invalid.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_eq!(cli_invalid.exit_code(), 129);
        assert!(cli_invalid.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_invalid.message().contains("local repository config"));
        assert!(!cli_invalid.message().contains("invalid remote URL"));
        assert!(!cli_invalid.hints().is_empty());

        // Ordinary invalid URL mapping must stay command_usage (exit 129) with URL hint.
        let url_err: CliError = PushError::InvalidRemoteUrl {
            url: "ftp://example.invalid/repo".to_string(),
            detail: "unsupported remote scheme 'ftp'".to_string(),
        }
        .into();
        assert_eq!(url_err.exit_code(), 129);
        assert!(url_err.message().contains("invalid remote URL"));
    }

    #[test]
    fn parse_signed_push_mode_rejects_invalid_and_empty_config_values() {
        for raw in ["true", "TRUE", "1", "yes", "on", "  yes "] {
            assert_eq!(
                parse_signed_push_mode_with_context(raw, Some("push.gpgSign")).expect("valid true"),
                SignedPushMode::True
            );
        }
        for raw in ["false", "FALSE", "0", "no", "off", " no "] {
            assert_eq!(
                parse_signed_push_mode_with_context(raw, Some("push.gpgSign"))
                    .expect("valid false"),
                SignedPushMode::Disabled
            );
        }
        for raw in ["if-asked", "IF-ASKED", " if-asked "] {
            assert_eq!(
                parse_signed_push_mode_with_context(raw, Some("push.gpgSign"))
                    .expect("valid if-asked"),
                SignedPushMode::IfAsked
            );
        }
        for bad in ["", "   ", "bogus", "maybe", "2"] {
            let cfg_err = parse_signed_push_mode_with_context(bad, Some("push.gpgSign"))
                .expect_err("invalid push.gpgSign value must fail closed");
            assert!(
                matches!(cfg_err, PushError::InvalidArguments(ref msg) if msg.contains("push.gpgSign")),
                "expected InvalidArguments mentioning push.gpgSign for '{bad}', got: {cfg_err:?}"
            );
            let cli_err = parse_signed_push_mode(bad)
                .expect_err("invalid --signed argument must fail closed");
            assert!(
                matches!(cli_err, PushError::InvalidArguments(ref msg) if msg.contains("bad signed argument")),
                "expected bad signed argument for '{bad}', got: {cli_err:?}"
            );
        }
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn resolve_signed_push_mode_sqlite_fails_closed_on_invalid_or_corrupt_config() {
        use sea_orm::ConnectionTrait;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dot_libra = tmp.path().join(".libra");
        std::fs::create_dir_all(&dot_libra).expect("mkdir .libra");
        let db_path = dot_libra.join("libra.db");
        let db = crate::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
            .await
            .expect("create sqlite db");

        let default_args = PushArgs::parse_from(["push", "origin", "main"]);
        let target = crate::internal::config::LocalIdentityTarget::ExplicitDb(&db_path);

        // 1. Lowercase `push.gpgsign=true` is honored case-insensitively.
        ConfigKv::set_with_conn(&db, "push.gpgsign", "true", false)
            .await
            .expect("set push.gpgsign=true");
        assert_eq!(
            resolve_signed_push_mode_for_target(&default_args, target)
                .await
                .expect("push.gpgsign=true"),
            SignedPushMode::True
        );

        // `--no-signed` explicitly overrides configured `push.gpgSign`.
        let no_signed_args = PushArgs::parse_from(["push", "--no-signed", "origin", "main"]);
        assert_eq!(
            resolve_signed_push_mode_for_target(&no_signed_args, target)
                .await
                .expect("--no-signed override"),
            SignedPushMode::Disabled
        );

        // 2. Invalid and empty `push.gpgSign` values fail closed (not treated as false).
        for bad in ["bogus", "", "   "] {
            ConfigKv::set_with_conn(&db, "push.gpgsign", bad, false)
                .await
                .expect("set invalid push.gpgsign");
            let err = resolve_signed_push_mode_for_target(&default_args, target)
                .await
                .expect_err("invalid push.gpgSign must fail closed");
            assert!(
                matches!(err, PushError::InvalidArguments(ref msg) if msg.contains("push.gpgSign")),
                "expected InvalidArguments for '{bad}', got: {err:?}"
            );
        }

        // 3. Encrypted `push.gpgSign` without a decryptable vault fails closed (not Disabled).
        ConfigKv::set_with_conn(&db, "push.gpgsign", "not-valid-ciphertext", true)
            .await
            .expect("set encrypted push.gpgsign");
        let enc_err = resolve_signed_push_mode_for_target(&default_args, target)
            .await
            .expect_err("undecryptable push.gpgSign must fail closed");
        assert!(
            matches!(enc_err, PushError::RepoState(ref msg) if msg.contains("push.gpgSign")),
            "expected RepoState mentioning push.gpgSign, got: {enc_err:?}"
        );

        // 4. Broken `config_kv` schema fails closed on SQL query error.
        db.execute_unprepared("DROP TABLE config_kv")
            .await
            .expect("drop config_kv");
        db.execute_unprepared("CREATE TABLE config_kv (broken INTEGER)")
            .await
            .expect("create broken config_kv");
        drop(db);
        crate::internal::db::reset_db_conn_instance_for_path(&db_path).await;

        let schema_err = resolve_signed_push_mode_for_target(&default_args, target)
            .await
            .expect_err("broken config_kv schema must fail closed");
        assert!(
            matches!(schema_err, PushError::RepoState(ref msg) if msg.contains("push.gpgSign")),
            "expected RepoState mentioning push.gpgSign, got: {schema_err:?}"
        );

        // 5. Corrupt non-SQLite database file fails closed.
        crate::internal::db::reset_db_conn_instance_for_path(&db_path).await;
        std::fs::write(&db_path, b"corrupt-sqlite-database-bytes").expect("corrupt libra.db");
        let corrupt_err = resolve_signed_push_mode_for_target(&default_args, target)
            .await
            .expect_err("corrupt sqlite db must fail closed");
        assert!(
            matches!(corrupt_err, PushError::RepoState(ref msg) if msg.contains("push.gpgSign")),
            "expected RepoState mentioning push.gpgSign, got: {corrupt_err:?}"
        );
        crate::internal::db::reset_db_conn_instance_for_path(&db_path).await;
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn resolve_signed_push_mode_redb_fails_closed_on_invalid_or_corrupt_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dot_libra = tmp.path().join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("mkdir objects");
        let paths = crate::storage::runtime::init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb storage");
        let db_path = dot_libra.join("libra.db");
        let default_args = PushArgs::parse_from(["push", "origin", "main"]);
        let target = crate::internal::config::LocalIdentityTarget::ExplicitDb(&db_path);

        // 1. Lowercase `push.gpgsign=if-asked` is honored on Redb.
        let cs = crate::storage::runtime::open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open redb config store");
        ConfigKv::set_with_store(&*cs, "push.gpgsign", "if-asked", false)
            .await
            .expect("set push.gpgsign=if-asked");
        drop(cs);
        assert_eq!(
            resolve_signed_push_mode_for_target(&default_args, target)
                .await
                .expect("push.gpgsign=if-asked on redb"),
            SignedPushMode::IfAsked
        );

        // 2. Invalid and empty `push.gpgSign` values fail closed on Redb.
        for bad in ["bogus", "", "   "] {
            let cs = crate::storage::runtime::open_repo_config_store_read_write(&dot_libra)
                .await
                .expect("open redb config store");
            ConfigKv::set_with_store(&*cs, "push.gpgSign", bad, false)
                .await
                .expect("set invalid push.gpgSign");
            drop(cs);
            let err = resolve_signed_push_mode_for_target(&default_args, target)
                .await
                .expect_err("invalid push.gpgSign must fail closed on redb");
            assert!(
                matches!(err, PushError::InvalidArguments(ref msg) if msg.contains("push.gpgSign")),
                "expected InvalidArguments for '{bad}', got: {err:?}"
            );
        }

        // 3. Corrupt redb config store fails closed instead of defaulting to unsigned push.
        std::fs::write(&paths.git_db_path, b"corrupt-redb-database-bytes")
            .expect("corrupt redb file");
        let corrupt_err = resolve_signed_push_mode_for_target(&default_args, target)
            .await
            .expect_err("corrupt redb config store must fail closed");
        assert!(
            matches!(corrupt_err, PushError::RepoState(ref msg) if msg.contains("push.gpgSign")),
            "expected RepoState mentioning push.gpgSign, got: {corrupt_err:?}"
        );
    }
}
