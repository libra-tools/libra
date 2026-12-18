//! Manages remotes by listing, adding, removing, renaming, mutating URLs, and
//! pruning stale remote-tracking branches.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
};

use clap::{Subcommand, ValueEnum};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DbErr, EntityTrait, QueryFilter,
    TransactionTrait,
};
use serde::Serialize;

use crate::{
    command::{
        config::{ConfigScope, ScopedConfig},
        fetch,
    },
    internal::{
        branch::{Branch, BranchStoreError},
        config::ConfigKv,
        db::{get_db_conn_instance, write_transaction},
        head::Head,
        model::{reference, reflog},
        protocol::{DiscRef, set_wire_hash_kind},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_warning},
        output::{OutputConfig, emit_json_data},
    },
};

/// Whether a URL entry targets the fetch or push side of a remote.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum UrlRole {
    Fetch,
    Push,
}

impl std::fmt::Display for UrlRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UrlRole::Fetch => f.write_str("fetch"),
            UrlRole::Push => f.write_str("push"),
        }
    }
}

/// The mutation performed by `set-url`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SetUrlMode {
    Add,
    Delete,
    Set,
}

/// Value accepted by `remote add --mirror[=MODE]`. `--mirror` may be given
/// bare (treated as fetch+push and emitting Git's deprecation warning) or with
/// an explicit mode. The enum only carries the explicit mode; the bare form is
/// represented by the outer `Option` being `None` (see `Add.mirror`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteMirrorMode {
    /// Fetch mirror: write a `+refs/*:refs/*` fetch refspec.
    Fetch,
    /// Push mirror: mark the remote as push-only, no fetch refspec.
    Push,
}

impl std::fmt::Display for SetUrlMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetUrlMode::Add => f.write_str("add"),
            SetUrlMode::Delete => f.write_str("delete"),
            SetUrlMode::Set => f.write_str("set"),
        }
    }
}

/// `--help` examples shown in `libra remote --help` output (attached
/// in `src/cli.rs` via `after_help` on the `Remote` subcommand).
///
/// `remote` exposes configuration, inspection, update, and ref-management
/// subcommands; the banner pins
/// the most common invocation per sub-command (where it carries enough
/// signal beyond the sub-command name) plus a JSON variant so users can
/// map intent to invocation without reading the design doc. Cross-cutting
/// `--help` EXAMPLES rollout per `docs/development/commands/_general.md` item B.
pub const REMOTE_EXAMPLES: &str = "\
EXAMPLES:
    libra remote -v                                List remotes with fetch/push URLs
    libra remote add origin git@example.com:org/repo.git
                                                   Register a new remote
    libra remote add -f origin git@example.com:org/repo.git
                                                   Register a remote and fetch from it
    libra remote add -t main --tags origin git@example.com:org/repo.git
                                                   Track only main and fetch all tags
    libra remote add --mirror backup git@example.com:org/repo.git
                                                   Register a mirror remote (bare --mirror; also writes +refs/*:refs/*)
    libra remote add --mirror=fetch mirror git@example.com:org/repo.git
                                                   Register a fetch mirror (writes +refs/*:refs/*)
    libra remote add --mirror=push mirror git@example.com:org/repo.git
                                                   Register a push mirror (writes remote.<name>.mirror=true)
    libra remote rename origin upstream            Rename an existing remote
    libra remote remove upstream                   Drop a remote and its tracking refs
    libra remote get-url --all origin              Print every URL configured for origin
    libra remote set-url --push origin https://example.com/org/repo.git
                                                   Replace the push URL only
    libra remote prune --dry-run origin            Preview which tracking refs would be removed
    libra remote update                            Fetch all configured remotes (or named ones)
    libra remote update -p                         Fetch all remotes, then prune stale tracking refs
    libra remote set-branches origin main          Track only the named branch(es)
    libra remote set-head origin main              Point the remote's default branch at main
    libra remote set-head origin --auto            Query the remote and set HEAD automatically
    libra remote show origin                       Query the remote and show tracked/new/stale branches
    libra remote show --no-query origin            Show cached remote-tracking data without contacting the remote
    libra remote --json -v                         Structured JSON output for agents";

#[derive(Subcommand, Debug)]
pub enum RemoteCmds {
    /// Add a remote
    Add {
        /// The name of the remote
        name: String,
        /// The URL of the remote
        url: String,
        /// Immediately fetch from the new remote after adding it.
        #[clap(short = 'f', long = "fetch")]
        fetch: bool,
        /// Track only the given branch(es): write a specific
        /// `remote.<name>.fetch` refspec per branch instead of the default
        /// wildcard. Repeatable.
        #[clap(short = 't', long = "track", value_name = "BRANCH")]
        track: Vec<String>,
        #[cfg_attr(
            doc,
            doc = " Point the remote's HEAD at `<BRANCH>` (`refs/remotes/<name>/HEAD`)."
        )]
        #[cfg_attr(
            not(doc),
            doc = " Point the remote's HEAD at <BRANCH> (`refs/remotes/<name>/HEAD`)."
        )]
        #[clap(short = 'm', long = "master", value_name = "BRANCH")]
        master: Option<String>,
        /// Configure `remote.<name>.tagOpt = --tags` (fetch all tags).
        #[clap(long = "tags", conflicts_with = "no_tags")]
        tags: bool,
        /// Configure `remote.<name>.tagOpt = --no-tags` (fetch no tags).
        #[clap(long = "no-tags")]
        no_tags: bool,
        /// Mark the remote as a mirror. Optional mode: `--mirror` (bare, emits
        /// a deprecation warning), `--mirror=fetch`, or `--mirror=push`. A fetch
        /// mirror writes a `+refs/*:refs/*` refspec; a push mirror writes only
        /// the `remote.<name>.mirror=true` marker. `-t`/`--track` is allowed for
        /// fetch mirrors but rejected for push mirrors; `-m`/`--master` is
        /// rejected for every mirror (matching Git).
        #[clap(
            long = "mirror",
            value_enum,
            num_args(0..=1),
            require_equals = true,
            value_name = "MODE"
        )]
        mirror: Option<Option<RemoteMirrorMode>>,
    },
    /// Remove a remote
    Remove {
        /// The name of the remote
        name: String,
    },
    /// Rename a remote
    Rename {
        /// The current name of the remote
        old: String,
        /// The new name of the remote
        new: String,
    },
    /// List remotes verbosely
    #[command(name = "-v")]
    List,
    /// List configured remote names, or show details for one remote.
    Show {
        /// Remote name to inspect. Omit to list configured remote names.
        name: Option<String>,
        /// Do not contact the remote; show cached remote-tracking refs only
        /// (status `cached`). By default `show` queries the remote and classifies
        /// branches as tracked / new / stale.
        #[arg(short = 'n', long = "no-query")]
        no_query: bool,
        /// Include additional detail where available
        #[arg(short, long)]
        verbose: bool,
    },
    /// Print URLs for the given remote.
    ///
    /// Examples:{n}{n}  libra remote get-url origin              # print the fetch URL (first){n}  libra remote get-url --push origin       # print push URLs{n}  libra remote get-url --all origin        # print all configured URLs
    GetUrl {
        /// Print push URLs instead of fetch URL
        #[arg(long)]
        push: bool,
        /// Print all URLs
        #[arg(long)]
        all: bool,
        /// Remote name
        name: String,
    },
    /// Set or modify URLs for the given remote.
    ///
    /// Examples:{n}{n}  libra remote set-url origin newurl              # replace first url{n}  libra remote set-url --all origin newurl        # replace all urls{n}  libra remote set-url --add origin newurl        # add a new url{n}  libra remote set-url --delete origin urlpattern # delete matching url(s)
    SetUrl {
        /// Add the new URL instead of replacing
        #[arg(long)]
        add: bool,
        /// Delete the URL instead of adding/replacing
        #[arg(long)]
        delete: bool,
        /// Operate on push URLs (pushurl) instead of fetch URLs (url)
        #[arg(long)]
        push: bool,
        /// Apply to all matching entries
        #[arg(long)]
        all: bool,
        /// Remote name
        name: String,
        /// URL value (or pattern for --delete)
        value: String,
    },

    /// Delete stale remote-tracking branches.
    ///
    /// Examples:{n}{n}  libra remote prune origin              # prune stale branches for origin{n}  libra remote prune --dry-run origin   # preview what would be pruned
    Prune {
        /// Remote name
        name: String,
        /// Dry run - show what would be pruned without actually deleting
        #[arg(long)]
        dry_run: bool,
    },
    /// Fetch updates from one or more remotes (all configured remotes when none
    /// are named). A name matching a `remotes.<group>` config is expanded to
    /// that group's member remotes.
    ///
    /// Examples:{n}{n}  libra remote update                    # fetch all remotes{n}  libra remote update origin upstream    # fetch the named remotes
    Update {
        /// Remotes or remote groups to update (default: all remotes).
        #[arg(value_name = "GROUP")]
        groups: Vec<String>,
        /// After fetching, prune remote-tracking branches that no longer exist
        /// on the remote (Git's `remote update -p`).
        #[arg(short = 'p', long = "prune")]
        prune: bool,
    },
    /// Set the branches tracked by a remote (rewrites `remote.<name>.fetch`).
    ///
    /// Examples:{n}{n}  libra remote set-branches origin main          # track only main{n}  libra remote set-branches --add origin dev     # also track dev
    SetBranches {
        /// Add to the tracked branches instead of replacing them
        #[arg(long)]
        add: bool,
        /// Remote name
        name: String,
        /// Branch name(s) to track
        #[arg(required = true, num_args = 1..)]
        branches: Vec<String>,
    },
    /// Set or delete the default branch for a remote (`refs/remotes/<name>/HEAD`).
    ///
    /// Examples:{n}{n}  libra remote set-head origin main   # point remote HEAD at main{n}  libra remote set-head origin --auto # query the remote and set HEAD automatically{n}  libra remote set-head origin -d    # delete the remote HEAD ref
    SetHead {
        /// Query the remote and set its HEAD to the branch the remote points at
        #[arg(short = 'a', long = "auto", conflicts_with_all = ["delete", "branch"])]
        auto: bool,
        /// Delete the remote HEAD ref
        #[arg(short = 'd', long = "delete", conflicts_with = "auto")]
        delete: bool,
        /// Remote name
        name: String,
        /// Branch to set as the remote HEAD
        #[arg(conflicts_with_all = ["auto", "delete"])]
        branch: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
enum RemoteError {
    #[error("remote '{name}' already exists")]
    AlreadyExists { name: String },

    #[error("SSH key namespace for remote '{name}' already exists")]
    SshKeyNamespaceExists { name: String },

    #[error("no such remote: {name}")]
    NotFound { name: String },

    #[error("no URL configured for remote '{name}'")]
    NoUrlConfigured { name: String },

    #[error("no matching {role} URL found for remote '{name}': {pattern}")]
    UrlPatternNotMatched {
        name: String,
        role: UrlRole,
        pattern: String,
    },

    #[error("failed to read remote configuration: {detail}")]
    ConfigRead { detail: String },

    #[error("failed to update remote configuration: {detail}")]
    ConfigWrite { detail: String },

    #[error("failed to list remote-tracking branches: {detail}")]
    BranchList { detail: String },

    #[error("corrupt remote-tracking branch '{name}': {detail}")]
    BranchCorrupt { name: String, detail: String },

    #[error("failed to prune remote-tracking branch '{name}': {detail}")]
    BranchDelete { name: String, detail: String },

    #[error("remote object format '{remote}' does not match local '{local}'")]
    ObjectFormatMismatch { remote: String, local: String },

    #[error("no such remote-tracking branch '{remote}/{branch}'")]
    RemoteTrackingBranchNotFound { remote: String, branch: String },

    #[error("failed to query remote '{remote}': {source}")]
    Discovery {
        remote: String,
        source: fetch::FetchError,
    },

    #[error("could not determine the default branch for remote '{remote}'")]
    NoRemoteHead { remote: String },

    #[error("specifying a master branch makes no sense with --mirror")]
    MirrorWithMaster,

    #[error("specifying branches to track makes sense only with fetch mirrors")]
    MirrorWithTrack,

    #[error(transparent)]
    Fetch(#[from] fetch::FetchError),
}

impl From<RemoteError> for CliError {
    fn from(error: RemoteError) -> Self {
        match error {
            RemoteError::AlreadyExists { name } => {
                CliError::fatal(format!("remote '{name}' already exists"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint("use 'libra remote -v' to inspect configured remotes")
            }
            RemoteError::SshKeyNamespaceExists { name } => CliError::conflict(format!(
                "SSH key namespace for remote '{name}' already exists"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(format!(
                "remove or rename vault.ssh.{name}.* config entries before renaming a remote to '{name}'"
            )),
            RemoteError::NotFound { name } => CliError::fatal(format!("no such remote: {name}"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("use 'libra remote -v' to inspect configured remotes"),
            RemoteError::NoUrlConfigured { name } => {
                CliError::fatal(format!("no URL configured for remote '{name}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra remote get-url --all <name>' to inspect configured URLs")
            }
            RemoteError::UrlPatternNotMatched {
                name,
                role,
                pattern,
            } => CliError::fatal(format!(
                "no matching {role} URL found for remote '{name}': {pattern}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("use 'libra remote get-url --all <name>' to inspect configured URLs"),
            RemoteError::ConfigRead { detail } => {
                CliError::fatal(format!("failed to read remote configuration: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            RemoteError::BranchList { detail } => {
                CliError::fatal(format!("failed to list remote-tracking branches: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            RemoteError::BranchCorrupt { name, detail } => {
                CliError::fatal(format!("corrupt remote-tracking branch '{name}': {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
            RemoteError::ConfigWrite { detail } => {
                CliError::fatal(format!("failed to update remote configuration: {detail}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            }
            RemoteError::BranchDelete { name, detail } => CliError::fatal(format!(
                "failed to prune remote-tracking branch '{name}': {detail}"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            RemoteError::ObjectFormatMismatch { remote, local } => {
                let mut err = CliError::fatal(format!(
                    "remote object format '{remote}' does not match local '{local}'"
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid);
                if remote == "blake3" || local == "blake3" {
                    err = err.with_hint(
                        "BLAKE3 object format is a Libra extension; standard Git does not support blake3",
                    );
                }
                err
            }
            RemoteError::RemoteTrackingBranchNotFound { remote, branch } => {
                CliError::fatal(format!("no such remote-tracking branch '{remote}/{branch}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("fetch the remote first, or run 'libra remote -v' to inspect remotes")
            }
            RemoteError::Discovery { remote, source } => {
                let is_typed_ssh_discovery_error = matches!(
                    &source,
                    fetch::FetchError::Discovery {
                        source: git_internal::errors::GitError::IOError(error),
                        ..
                    } if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(error)
                        || crate::internal::protocol::ssh_client::is_ssh_connection_failed(error)
                );
                if is_typed_ssh_discovery_error {
                    CliError::from(source)
                } else {
                    CliError::fatal(format!("failed to query remote '{remote}': {source}"))
                        .with_stable_code(StableErrorCode::NetworkUnavailable)
                        .with_hint(format!(
                            "ensure the remote is reachable, or run 'libra remote show --no-query {remote}' to show cached data"
                        ))
                }
            }
            RemoteError::NoRemoteHead { remote } => {
                CliError::fatal(format!(
                    "could not determine the default branch for remote '{remote}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("the remote advertised no branches; specify a branch explicitly with 'libra remote set-head <name> <branch>'")
            }
            RemoteError::MirrorWithMaster => CliError::fatal(
                "specifying a master branch makes no sense with --mirror",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments),
            RemoteError::MirrorWithTrack => CliError::fatal(
                "specifying branches to track makes sense only with fetch mirrors",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments),
            RemoteError::Fetch(source) => CliError::from(source),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemoteListEntry {
    pub name: String,
    pub fetch_urls: Vec<String>,
    pub push_urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemotePruneEntry {
    pub remote_ref: String,
    pub branch: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemoteBranchStatus {
    pub branch: String,
    pub status: String,
    pub local_oid: Option<String>,
    pub remote_oid: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemotePullConfig {
    pub local_branch: String,
    pub remote_branch: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SetHeadMode {
    Set,
    Delete,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum RemoteOutput {
    Add {
        name: String,
        url: String,
    },
    Remove {
        name: String,
    },
    Rename {
        old_name: String,
        new_name: String,
    },
    List {
        verbose: bool,
        remotes: Vec<RemoteListEntry>,
    },
    Urls {
        name: String,
        push: bool,
        all: bool,
        urls: Vec<String>,
    },
    SetUrl {
        name: String,
        role: UrlRole,
        mode: SetUrlMode,
        urls: Vec<String>,
        removed: usize,
    },
    Prune {
        name: String,
        dry_run: bool,
        stale_branches: Vec<RemotePruneEntry>,
    },
    Update {
        remotes: Vec<String>,
        /// Stale remote-tracking branches pruned by `update -p`. Serialized
        /// only when non-empty so a plain `remote update` (no `-p`) keeps its
        /// original `{action, remotes}` JSON shape; `#[serde(default)]` keeps
        /// deserialization of the old shape working.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pruned: Vec<RemotePruneEntry>,
    },
    Show {
        name: String,
        fetch_urls: Vec<String>,
        push_urls: Vec<String>,
        head_branch: Option<String>,
        remote_branches: Vec<RemoteBranchStatus>,
        pull_config: Vec<RemotePullConfig>,
        push_config: Vec<String>,
        queried: bool,
    },
    SetBranches {
        name: String,
        added: bool,
        fetch_refspecs: Vec<String>,
    },
    SetHead {
        name: String,
        mode: SetHeadMode,
        target: Option<String>,
    },
}

/// Census predicate aligned with [`run_remote`]'s variant dispatch.
///
/// `show` is read-only with or without `--no-query` (the query path reads
/// config, local tracking refs, and the network; it does not write local
/// state). `prune --dry-run` only prints the deletion plan. Every other
/// variant mutates config or refs.
pub(crate) fn remote_is_read_only_query(cmd: &RemoteCmds) -> bool {
    match cmd {
        RemoteCmds::List | RemoteCmds::Show { .. } | RemoteCmds::GetUrl { .. } => true,
        RemoteCmds::Prune { dry_run, .. } => *dry_run,
        RemoteCmds::Add { .. }
        | RemoteCmds::Remove { .. }
        | RemoteCmds::Rename { .. }
        | RemoteCmds::SetUrl { .. }
        | RemoteCmds::Update { .. }
        | RemoteCmds::SetBranches { .. }
        | RemoteCmds::SetHead { .. } => false,
    }
}

pub async fn execute(command: RemoteCmds) {
    if let Err(error) = execute_safe(command, &OutputConfig::default()).await {
        error.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
pub async fn execute_safe(command: RemoteCmds, output: &OutputConfig) -> CliResult<()> {
    // Runtime usage validation for the new subcommands (parameter errors map to
    // `command_usage` / 129, not a `RemoteError`).
    validate_remote_usage(&command)?;
    let result = run_remote(command, output).await.map_err(CliError::from)?;
    render_remote_output(&result, output)
}

/// Reject usage errors (e.g. invalid tracking-branch names) before any work
/// runs, mapping them to `command_usage` (exit 129).
fn validate_remote_usage(command: &RemoteCmds) -> CliResult<()> {
    match command {
        RemoteCmds::SetBranches { branches, .. } => {
            for branch in branches {
                validate_tracking_branch_name(branch)?;
            }
        }
        RemoteCmds::SetHead {
            branch: Some(branch),
            ..
        } => {
            validate_tracking_branch_name(branch)?;
        }
        // `remote add -t <branch>` / `-m <branch>` interpolate the branch name
        // into a fetch refspec / the remote-HEAD ref, so they are validated with
        // the same rules as set-branches/set-head before anything is persisted.
        RemoteCmds::Add { track, master, .. } => {
            for branch in track {
                validate_tracking_branch_name(branch)?;
            }
            if let Some(branch) = master {
                validate_tracking_branch_name(branch)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validate a user-supplied short branch name before it is interpolated into a
/// refspec or a `refs/remotes/<name>/<branch>` ref.
fn validate_tracking_branch_name(name: &str) -> CliResult<()> {
    let invalid = name.is_empty()
        || name.len() > 255
        || name.starts_with('/')
        || name.ends_with('/')
        || name.starts_with("refs/")
        || name.contains("..")
        || name.contains("//")
        || name.chars().any(|c| c.is_control() || c == ' ');
    if invalid {
        return Err(
            CliError::command_usage(format!("invalid branch name '{name}'"))
                .with_hint("use a plain branch name such as 'main'"),
        );
    }
    Ok(())
}

async fn run_remote(
    command: RemoteCmds,
    output: &OutputConfig,
) -> Result<RemoteOutput, RemoteError> {
    match command {
        RemoteCmds::Add {
            name,
            url,
            fetch,
            track,
            master,
            tags,
            no_tags,
            mirror,
        } => {
            run_add_remote(
                AddRemoteArgs {
                    name,
                    url,
                    fetch,
                    track,
                    master,
                    tags,
                    no_tags,
                    mirror,
                },
                output,
            )
            .await
        }
        RemoteCmds::Remove { name } => run_remove_remote(name).await,
        RemoteCmds::Rename { old, new } => run_rename_remote(old, new).await,
        RemoteCmds::List => run_list_remotes(true).await,
        RemoteCmds::Show {
            name,
            no_query,
            verbose: _,
        } => match name {
            Some(name) => run_show_remote(name, no_query).await,
            None => run_list_remotes(false).await,
        },
        RemoteCmds::GetUrl { push, all, name } => run_get_url(name, push, all).await,
        RemoteCmds::SetUrl {
            add,
            delete,
            push,
            all,
            name,
            value,
        } => run_set_url(name, value, push, add, delete, all).await,
        RemoteCmds::Prune { name, dry_run } => run_prune_remote(name, dry_run).await,
        RemoteCmds::Update { groups, prune } => run_remote_update(groups, prune, output).await,
        RemoteCmds::SetBranches {
            add,
            name,
            branches,
        } => run_set_branches(name, branches, add).await,
        RemoteCmds::SetHead {
            auto,
            delete,
            name,
            branch,
        } => run_set_head(name, auto, delete, branch).await,
    }
}

/// Arguments for `remote add`, including its cold-configuration flags.
struct AddRemoteArgs {
    name: String,
    url: String,
    fetch: bool,
    track: Vec<String>,
    master: Option<String>,
    tags: bool,
    no_tags: bool,
    mirror: Option<Option<RemoteMirrorMode>>,
}

async fn run_add_remote(
    args: AddRemoteArgs,
    output: &OutputConfig,
) -> Result<RemoteOutput, RemoteError> {
    let AddRemoteArgs {
        name,
        url,
        fetch,
        track,
        master,
        tags,
        no_tags,
        mirror,
    } = args;

    if remote_exists(&name).await? {
        return Err(RemoteError::AlreadyExists { name });
    }

    let write_err = |error: anyhow::Error| RemoteError::ConfigWrite {
        detail: error.to_string(),
    };

    ConfigKv::set(&format!("remote.{name}.url"), &url, false)
        .await
        .map_err(write_err)?;

    // Determine the mirror mode. The outer `Option` is `Some` only when
    // `--mirror` was given; the inner `Option` carries the explicit mode
    // (`None` means the bare `--mirror` form).
    #[derive(Clone, Copy)]
    enum MirrorKind {
        Bare,
        Fetch,
        Push,
    }
    let mirror_kind = match mirror {
        None => None,
        Some(None) => Some(MirrorKind::Bare),
        Some(Some(RemoteMirrorMode::Fetch)) => Some(MirrorKind::Fetch),
        Some(Some(RemoteMirrorMode::Push)) => Some(MirrorKind::Push),
    };

    // Git parity: every `--mirror` rejects `-m`/`--master`; `-t`/`--track` is
    // rejected only for push mirrors (bare and fetch mirrors allow it). Git
    // emits the deprecation warning for the bare form before validating, and
    // both combination failures are hard runtime errors (exit 128), not usage
    // errors.
    if let Some(kind) = mirror_kind {
        if master.is_some() {
            return Err(RemoteError::MirrorWithMaster);
        }
        if matches!(kind, MirrorKind::Push) && !track.is_empty() {
            return Err(RemoteError::MirrorWithTrack);
        }
        if matches!(kind, MirrorKind::Bare) {
            emit_warning(
                "`--mirror` is dangerous and deprecated; please use `--mirror=fetch` or `--mirror=push` instead",
            );
        }
    }

    // Write the fetch mapping.
    //
    //   * Non-mirror, no `-t`: the default `+refs/heads/*:refs/remotes/<name>/*`
    //     (Git parity; previously Libra left it implicit).
    //   * Non-mirror, `-t`: a specific refspec per branch.
    //   * Fetch/bare mirror, no `-t`: the mirror `+refs/*:refs/*`.
    //   * Fetch/bare mirror, `-t`: a `+refs/<branch>:refs/<branch>` spec per
    //     branch (mirror refs mirror their source namespace).
    //   * Push mirror: no fetch refspec, only the `mirror=true` marker below.
    match mirror_kind {
        Some(MirrorKind::Bare) | Some(MirrorKind::Fetch) => {
            if track.is_empty() {
                ConfigKv::set(&format!("remote.{name}.fetch"), "+refs/*:refs/*", false)
                    .await
                    .map_err(write_err)?;
            } else {
                for branch in &track {
                    let spec = format!("+refs/{branch}:refs/{branch}");
                    ConfigKv::add(&format!("remote.{name}.fetch"), &spec, false)
                        .await
                        .map_err(write_err)?;
                }
            }
            // The bare form additionally records the informational marker
            // (Git's `--mirror=fetch` does not persist `mirror=true`).
            if matches!(mirror_kind, Some(MirrorKind::Bare)) {
                ConfigKv::set(&format!("remote.{name}.mirror"), "true", false)
                    .await
                    .map_err(write_err)?;
            }
        }
        Some(MirrorKind::Push) => {
            ConfigKv::set(&format!("remote.{name}.mirror"), "true", false)
                .await
                .map_err(write_err)?;
        }
        None => {
            if track.is_empty() {
                let spec = format!("+refs/heads/*:refs/remotes/{name}/*");
                ConfigKv::set(&format!("remote.{name}.fetch"), &spec, false)
                    .await
                    .map_err(write_err)?;
            } else {
                for branch in &track {
                    let spec = format!("+refs/heads/{branch}:refs/remotes/{name}/{branch}");
                    ConfigKv::add(&format!("remote.{name}.fetch"), &spec, false)
                        .await
                        .map_err(write_err)?;
                }
            }
        }
    }

    // `--tags`/`--no-tags`: record the tag-fetch preference as `remote.<name>.tagOpt`
    // — the exact key `libra fetch`/`clone` read (config keys are case-sensitive).
    if tags || no_tags {
        let tagopt = if tags { "--tags" } else { "--no-tags" };
        ConfigKv::set(&format!("remote.{name}.tagOpt"), tagopt, false)
            .await
            .map_err(write_err)?;
    }

    // `-m <branch>`: point the remote's HEAD at the given branch. Unlike
    // `remote set-head`, this is written unconditionally at add time (the
    // tracking ref does not exist yet, matching Git's `remote add -m`).
    if let Some(branch) = &master {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
            RemoteError::ConfigWrite {
                detail: e.to_string(),
            }
        })? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|e| RemoteError::ConfigWrite {
                        detail: e.to_string(),
                    })?;
                Head::update_for_scope_result_with_store(
                    &*store,
                    Head::Branch(branch.clone()),
                    Some(&name),
                    &crate::internal::worktree_scope::WorktreeScope::Main,
                )
                .await
                .map_err(|e| RemoteError::ConfigWrite {
                    detail: e.to_string(),
                })?;
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let txn_name = name.clone();
                let txn_branch = branch.clone();
                write_transaction::<_, _, (), DbErr>(&db, move |txn| {
                    Box::pin(async move {
                        Head::update_result_with_conn(
                            txn,
                            Head::Branch(txn_branch),
                            Some(&txn_name),
                        )
                        .await
                        .map_err(|e| DbErr::Custom(e.to_string()))?;
                        Ok(())
                    })
                })
                .await
                .map_err(|e| RemoteError::ConfigWrite {
                    detail: e.to_string(),
                })?;
            }
        }
    }

    // `-f`/`--fetch`: pull from the new remote right after registering it. The
    // remote stays registered even if the fetch fails.
    if fetch {
        fetch_remote_by_name(&name, output).await?;
    }

    Ok(RemoteOutput::Add { name, url })
}

async fn run_remove_remote(name: String) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;
    ConfigKv::remove_remote(&name)
        .await
        .map_err(|error| RemoteError::ConfigWrite {
            detail: error.to_string(),
        })?;
    Ok(RemoteOutput::Remove { name })
}

async fn run_rename_remote(old: String, new: String) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&old).await?;
    if remote_exists(&new).await? {
        return Err(RemoteError::AlreadyExists { name: new });
    }
    if ssh_key_namespace_exists(&new).await? {
        return Err(RemoteError::SshKeyNamespaceExists { name: new });
    }

    // Capture whether the repo-local `pushDefault` references the old remote
    // BEFORE the transaction rewrites it: Git decides whether to warn based on
    // the scope of the matching value prior to rewriting (a local value that
    // names the old remote is rewritten and shadows any dangling global value).
    let local_push_default_was_old = ConfigKv::get_var_case_insensitive("remote.", "pushDefault")
        .await
        .map_err(|e| RemoteError::ConfigRead {
            detail: e.to_string(),
        })?
        .map(|e| e.value == old)
        .unwrap_or(false);

    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        RemoteError::ConfigRead {
            detail: error.to_string(),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefKey, ReflogWrite};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| RemoteError::ConfigWrite {
                    detail: error.to_string(),
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| RemoteError::ConfigWrite {
                    detail: error.to_string(),
                })?;

            let all_refs =
                git_store
                    .list_refs(None)
                    .await
                    .map_err(|error| RemoteError::ConfigRead {
                        detail: error.to_string(),
                    })?;
            let generic_refs =
                git_store
                    .list_generic_refs()
                    .await
                    .map_err(|error| RemoteError::ConfigRead {
                        detail: error.to_string(),
                    })?;
            let new_tracking_prefix = format!("refs/remotes/{new}/");
            let new_short_prefix = format!("{new}/");
            let namespace_conflict = all_refs.iter().any(|rec| match &rec.key {
                RefKey::RemoteHead { remote } => remote == &new,
                RefKey::RemoteBranch { remote, name } => {
                    remote == &new
                        || name.starts_with(&new_tracking_prefix)
                        || name.starts_with(&new_short_prefix)
                }
                RefKey::LocalBranch { name } => {
                    name.starts_with(&new_tracking_prefix) || name.starts_with(&new_short_prefix)
                }
                _ => false,
            }) || generic_refs.iter().any(|(name, _)| {
                name.starts_with(&new_tracking_prefix) || name.starts_with(&new_short_prefix)
            });
            if namespace_conflict {
                return Err(RemoteError::ConfigWrite {
                    detail: format!(
                        "tracking reference namespace for remote '{}' already exists",
                        new
                    ),
                });
            }

            ConfigKv::rename_remote_with_store(&*config_store, &old, &new)
                .await
                .map_err(|error| {
                    let detail = error.to_string();
                    if detail.contains("SSH key namespace for remote") {
                        RemoteError::SshKeyNamespaceExists { name: new.clone() }
                    } else {
                        RemoteError::ConfigWrite { detail }
                    }
                })?;

            let old_tracking_prefix = format!("refs/remotes/{old}/");
            for rec in all_refs {
                match &rec.key {
                    RefKey::RemoteHead { remote } if remote == &old => {
                        let new_key = RefKey::RemoteHead {
                            remote: new.clone(),
                        };
                        git_store
                            .update_ref_cas(&new_key, None, Some(&rec.target), &[])
                            .await
                            .map_err(|error| RemoteError::ConfigWrite {
                                detail: error.to_string(),
                            })?;
                        git_store
                            .update_ref_cas(&rec.key, Some(&rec.target), None, &[])
                            .await
                            .map_err(|error| RemoteError::ConfigWrite {
                                detail: error.to_string(),
                            })?;
                    }
                    RefKey::RemoteBranch { remote, name } if remote == &old => {
                        let new_name = name
                            .strip_prefix(&old_tracking_prefix)
                            .map(|suffix| format!("{new_tracking_prefix}{suffix}"))
                            .unwrap_or_else(|| name.clone());
                        let old_ref_name = if name.starts_with("refs/") {
                            name.clone()
                        } else {
                            format!("{old_tracking_prefix}{name}")
                        };
                        let new_ref_name =
                            old_ref_name.replacen(&old_tracking_prefix, &new_tracking_prefix, 1);
                        let existing_reflogs = git_store
                            .list_reflog(&old_ref_name, None, None)
                            .await
                            .map_err(|error| RemoteError::ConfigRead {
                                detail: error.to_string(),
                            })?;
                        let old_reflog_ids: Vec<i64> =
                            existing_reflogs.iter().map(|entry| entry.id).collect();
                        // `list_reflog` is newest-first; reverse so oldest entries are appended first.
                        let migrated_reflogs: Vec<ReflogWrite> = existing_reflogs
                            .into_iter()
                            .rev()
                            .map(|entry| ReflogWrite {
                                ref_name: new_ref_name.clone(),
                                old_oid: entry.old_oid,
                                new_oid: entry.new_oid,
                                timestamp: entry.timestamp,
                                committer_name: entry.committer_name,
                                committer_email: entry.committer_email,
                                action: entry.action,
                                message: entry.message,
                                worktree_id: None,
                            })
                            .collect();
                        let new_key = RefKey::RemoteBranch {
                            remote: new.clone(),
                            name: new_name,
                        };
                        git_store
                            .update_ref_cas(&new_key, None, Some(&rec.target), &migrated_reflogs)
                            .await
                            .map_err(|error| RemoteError::ConfigWrite {
                                detail: error.to_string(),
                            })?;
                        git_store
                            .update_ref_cas(&rec.key, Some(&rec.target), None, &[])
                            .await
                            .map_err(|error| RemoteError::ConfigWrite {
                                detail: error.to_string(),
                            })?;
                        if !old_reflog_ids.is_empty() {
                            git_store
                                .delete_reflog_entries(&old_ref_name, None, &old_reflog_ids)
                                .await
                                .map_err(|error| RemoteError::ConfigWrite {
                                    detail: error.to_string(),
                                })?;
                        }
                    }
                    _ => {}
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let old_for_txn = old.clone();
            let new_for_txn = new.clone();
            let new_for_error = new.clone();
            write_transaction::<_, _, (), anyhow::Error>(&db, move |txn| {
                Box::pin(async move {
                    let target_rows = reference::Entity::find()
                        .filter(reference::Column::Remote.eq(&new_for_txn))
                        .all(txn)
                        .await?;
                    // A refspec can create `refs/remotes/<new>/...` rows whose `remote`
                    // column still names the *source* remote, so also match by name.
                    use sea_orm::Condition;
                    let prefixed_rows = reference::Entity::find()
                        .filter(
                            Condition::any()
                                .add(
                                    reference::Column::Name
                                        .like(format!("refs/remotes/{new_for_txn}/%")),
                                )
                                .add(reference::Column::Name.like(format!("{new_for_txn}/%"))),
                        )
                        .all(txn)
                        .await?;
                    let generic_refs = Branch::list_generic_refs_result_with_conn(txn).await?;
                    let new_tracking_prefix_check = format!("refs/remotes/{new_for_txn}/");
                    let new_short_prefix_check = format!("{new_for_txn}/");
                    let has_generic_conflict = generic_refs.iter().any(|(name, _)| {
                        name.starts_with(&new_tracking_prefix_check)
                            || name.starts_with(&new_short_prefix_check)
                    });
                    if !target_rows.is_empty() || !prefixed_rows.is_empty() || has_generic_conflict
                    {
                        return Err(anyhow::anyhow!(
                            "tracking reference namespace for remote '{}' already exists",
                            new_for_txn
                        ));
                    }

                    ConfigKv::rename_remote_with_conn(txn, &old_for_txn, &new_for_txn).await?;

                    let old_tracking_prefix = format!("refs/remotes/{old_for_txn}/");
                    let new_tracking_prefix = format!("refs/remotes/{new_for_txn}/");
                    let rows = reference::Entity::find()
                        .filter(reference::Column::Remote.eq(&old_for_txn))
                        .all(txn)
                        .await?;
                    for row in rows {
                        let mut active: reference::ActiveModel = row.into();
                        active.remote = Set(Some(new_for_txn.clone()));
                        if let Some(name) = active.name.as_ref()
                            && let Some(suffix) = name.strip_prefix(&old_tracking_prefix)
                        {
                            active.name = Set(Some(format!("{new_tracking_prefix}{suffix}")));
                        }
                        active.update(txn).await?;
                    }

                    let reflog_rows = reflog::Entity::find()
                        .filter(reflog::Column::RefName.starts_with(&old_tracking_prefix))
                        .all(txn)
                        .await?;
                    for row in reflog_rows {
                        let new_ref_name =
                            row.ref_name
                                .replacen(&old_tracking_prefix, &new_tracking_prefix, 1);
                        let mut active: reflog::ActiveModel = row.into();
                        active.ref_name = Set(new_ref_name);
                        active.update(txn).await?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|error| {
                let detail = error.to_string();
                if detail.contains("SSH key namespace for remote") {
                    RemoteError::SshKeyNamespaceExists {
                        name: new_for_error,
                    }
                } else {
                    RemoteError::ConfigWrite { detail }
                }
            })?;
        }
    }

    // Git parity: a global/system-scoped `remote.pushDefault` that names the
    // renamed remote is left unchanged and warned about; only a local-scope
    // value was rewritten above. This mirrors Git `handle_push_default`.
    if !local_push_default_was_old {
        warn_if_global_push_default_dangles(&old).await?;
    }

    Ok(RemoteOutput::Rename {
        old_name: old,
        new_name: new,
    })
}

/// Warn (Git parity) when a global/system-scoped `remote.pushDefault` names a
/// just-renamed remote that no longer exists. The global value is left
/// unchanged; only the message is emitted, matching Git `handle_push_default`.
async fn warn_if_global_push_default_dangles(old: &str) -> Result<(), RemoteError> {
    let global_pd =
        match ScopedConfig::get_var_case_insensitive(ConfigScope::Global, "remote.", "pushDefault")
            .await
        {
            Ok(entry) => entry,
            // No global configuration database (or it is unreadable): nothing
            // to warn about.
            Err(err)
                if err.starts_with("NOT_FOUND:")
                    || err.starts_with("UNREADABLE:")
                    || err.starts_with("Could not determine config path")
                    || err.starts_with("Failed to connect") =>
            {
                return Ok(());
            }
            Err(detail) => return Err(RemoteError::ConfigRead { detail }),
        };
    if global_pd.as_ref().map(|e| e.value.as_str()) == Some(old) {
        emit_warning(format!(
            "the global configuration remote.pushDefault now names the non-existent remote '{old}'"
        ));
    }
    Ok(())
}

async fn run_list_remotes(verbose: bool) -> Result<RemoteOutput, RemoteError> {
    let remote_names = list_remote_names().await?;

    let mut entries = Vec::with_capacity(remote_names.len());
    for name in remote_names {
        entries.push(load_remote_entry(&name).await?);
    }

    Ok(RemoteOutput::List {
        verbose,
        remotes: entries,
    })
}

/// Discover all remote names by scanning `remote.<name>.*` config keys.
/// Unlike `ConfigKv::all_remote_configs()` (which only recognises remotes with
/// a `.url` entry), this finds any remote that has *any* configuration key.
async fn list_remote_names() -> Result<Vec<String>, RemoteError> {
    let entries =
        ConfigKv::get_by_prefix("remote.")
            .await
            .map_err(|error| RemoteError::ConfigRead {
                detail: error.to_string(),
            })?;
    let mut names = HashSet::new();
    for entry in entries {
        // key format: "remote.<name>.<subkey>" — use `rsplit_once` so that
        // dotted remote names (e.g. "remote.corp.prod.url") are parsed as
        // name="corp.prod", matching `ConfigKv::all_remote_configs`.
        if let Some(rest) = entry.key.strip_prefix("remote.")
            && let Some((name, _subkey)) = rest.rsplit_once('.')
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    Ok(names)
}

async fn run_get_url(name: String, push: bool, all: bool) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;
    let fetch_urls = load_config_urls(&name, "url").await?;
    let configured_push_urls = load_config_urls(&name, "pushurl").await?;
    let push_urls = effective_push_urls(&fetch_urls, &configured_push_urls);

    let source = if push { &push_urls } else { &fetch_urls };
    let urls: Vec<String> = if all {
        source.clone()
    } else {
        source.iter().take(1).cloned().collect()
    };

    if urls.is_empty() {
        return Err(RemoteError::NoUrlConfigured { name });
    }

    Ok(RemoteOutput::Urls {
        name,
        push,
        all,
        urls,
    })
}

async fn run_set_url(
    name: String,
    value: String,
    push: bool,
    add: bool,
    delete: bool,
    // `--all` and default replace both perform unset-all-then-set, so the
    // behavior is identical today.  We accept the flag for CLI compatibility
    // with Git but do not branch on it.
    #[allow(unused_variables)] all: bool,
) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;

    let key = if push { "pushurl" } else { "url" };
    let role = if push { UrlRole::Push } else { UrlRole::Fetch };
    let full_key = format!("remote.{name}.{key}");

    let mode = if add {
        ConfigKv::add(&full_key, &value, false)
            .await
            .map_err(|error| RemoteError::ConfigWrite {
                detail: error.to_string(),
            })?;
        SetUrlMode::Add
    } else if delete {
        let entries =
            ConfigKv::get_all(&full_key)
                .await
                .map_err(|error| RemoteError::ConfigRead {
                    detail: error.to_string(),
                })?;
        let removed = entries
            .iter()
            .filter(|entry| entry.value.contains(&value))
            .count();
        if removed == 0 {
            return Err(RemoteError::UrlPatternNotMatched {
                name,
                role,
                pattern: value,
            });
        }

        ConfigKv::unset_all(&full_key)
            .await
            .map_err(|error| RemoteError::ConfigWrite {
                detail: error.to_string(),
            })?;
        for entry in entries
            .into_iter()
            .filter(|entry| !entry.value.contains(&value))
        {
            ConfigKv::add(&full_key, &entry.value, entry.encrypted)
                .await
                .map_err(|error| RemoteError::ConfigWrite {
                    detail: error.to_string(),
                })?;
        }

        let urls = load_config_urls(&name, key).await?;
        return Ok(RemoteOutput::SetUrl {
            name,
            role,
            mode: SetUrlMode::Delete,
            urls,
            removed,
        });
    } else {
        ConfigKv::unset_all(&full_key)
            .await
            .map_err(|error| RemoteError::ConfigWrite {
                detail: error.to_string(),
            })?;
        ConfigKv::set(&full_key, &value, false)
            .await
            .map_err(|error| RemoteError::ConfigWrite {
                detail: error.to_string(),
            })?;
        SetUrlMode::Set
    };

    let urls = load_config_urls(&name, key).await?;
    Ok(RemoteOutput::SetUrl {
        name,
        role,
        mode,
        urls,
        removed: 0,
    })
}

/// Resolve the set of remotes for `remote update`: with no arguments, use
/// `remotes.default` when non-empty and otherwise every configured remote;
/// each explicit argument is either a
/// `remotes.<group>` config (expanded to its space-separated members) or a
/// single remote name. The result preserves first-seen order and de-duplicates.
async fn resolve_update_remotes(groups: Vec<String>) -> Result<Vec<String>, RemoteError> {
    let groups = if groups.is_empty() {
        let defaults = ConfigKv::get_all("remotes.default")
            .await
            .map_err(|error| RemoteError::ConfigRead {
                detail: error.to_string(),
            })?;
        let mut default_entries = Vec::new();
        let mut seen = HashSet::new();
        for entry in defaults {
            for name in entry.value.split_whitespace().map(String::from) {
                if seen.insert(name.clone()) {
                    default_entries.push(name);
                }
            }
        }
        if default_entries.is_empty() {
            return list_remote_names().await;
        }
        default_entries
    } else {
        groups
    };
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    for entry in groups {
        let names: Vec<String> =
            match ConfigKv::get(&format!("remotes.{entry}"))
                .await
                .map_err(|error| RemoteError::ConfigRead {
                    detail: error.to_string(),
                })? {
                Some(cfg) => cfg.value.split_whitespace().map(String::from).collect(),
                None => vec![entry],
            };
        for name in names {
            if seen.insert(name.clone()) {
                resolved.push(name);
            }
        }
    }
    Ok(resolved)
}

/// `remote update [-p|--prune] [<group>|<remote>...]`: fetch from each resolved
/// remote, then optionally prune. An unknown remote name is an error; a fetch
/// failure aborts the run before any pruning happens.
async fn run_remote_update(
    groups: Vec<String>,
    prune: bool,
    output: &OutputConfig,
) -> Result<RemoteOutput, RemoteError> {
    let remotes = resolve_update_remotes(groups).await?;
    // Validate the full batch before the first remote is contacted. A typo in
    // remotes.default or an invalid remote.<name>.fetch refspec must not leave
    // an earlier remote updated behind a deterministic configuration error.
    for name in &remotes {
        ensure_remote_exists(name).await?;
        fetch::validate_configured_fetch_refspecs(name).await?;
    }
    // First pass: fetch every resolved remote. A fetch failure aborts the run
    // HERE, before any tracking ref is deleted, so `-p` can never delete refs
    // for an early remote and then strand that destructive side effect behind
    // an error raised while fetching a later remote.
    let mut updated = Vec::new();
    for name in &remotes {
        fetch_remote_by_name(name, output).await?;
        updated.push(name.clone());
    }
    // Second pass: `-p`/`--prune` drops local remote-tracking branches that no
    // longer exist on the remote (reuses `run_prune_remote`). Reached only once
    // every fetch above succeeded.
    let mut pruned = Vec::new();
    if prune {
        for name in &updated {
            if let RemoteOutput::Prune { stale_branches, .. } =
                run_prune_remote(name.clone(), false).await?
            {
                pruned.extend(stale_branches);
            }
        }
    }
    Ok(RemoteOutput::Update {
        remotes: updated,
        pruned,
    })
}

/// Fetch from a configured remote by name. Shared by `remote update` and
/// `remote add -f`.
async fn fetch_remote_by_name(name: &str, output: &OutputConfig) -> Result<(), RemoteError> {
    let remote_config = ConfigKv::remote_config(name)
        .await
        .map_err(|error| RemoteError::ConfigRead {
            detail: error.to_string(),
        })?
        .ok_or_else(|| RemoteError::NoUrlConfigured {
            name: name.to_string(),
        })?;
    fetch::fetch_repository_safe(remote_config, None, false, None, None, output).await?;
    Ok(())
}

/// Classify which locally-stored remote-tracking branches under
/// `refs/remotes/<name>/*` are stale — i.e. the remote no longer advertises a
/// matching `refs/heads/<branch>` (or `refs/mr/<x>`). The cached
/// `refs/remotes/<name>/HEAD` is never reported. Pure (no deletion); shared by
/// `remote prune` and `fetch --prune` so both classify staleness identically.
pub(crate) fn classify_stale_tracking_branches(
    name: &str,
    remote_branch_names: &HashSet<String>,
    local_remote_branches: &[Branch],
) -> Vec<RemotePruneEntry> {
    let head_ref = format!("refs/remotes/{name}/HEAD");
    let prefix = format!("refs/remotes/{name}/");
    let mut stale_branches = Vec::new();
    for local_branch in local_remote_branches {
        if local_branch.name == "HEAD" || local_branch.name == head_ref {
            continue;
        }
        let branch_name = if let Some(stripped) = local_branch.name.strip_prefix(&prefix) {
            stripped
        } else if !local_branch.name.starts_with("refs/") {
            local_branch.name.as_str()
        } else {
            continue;
        };
        if branch_name == "HEAD" || remote_branch_names.contains(branch_name) {
            continue;
        }
        stale_branches.push(RemotePruneEntry {
            remote_ref: format!("{prefix}{branch_name}"),
            branch: format!("{name}/{branch_name}"),
        });
    }
    stale_branches
}

async fn run_prune_remote(name: String, dry_run: bool) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;
    let remote_config = ConfigKv::remote_config(&name)
        .await
        .map_err(|error| RemoteError::ConfigRead {
            detail: error.to_string(),
        })?
        .ok_or_else(|| RemoteError::NoUrlConfigured { name: name.clone() })?;

    let (_remote_client, discovery) =
        fetch::discover_remote_with_name(&remote_config.url, Some(&remote_config.name)).await?;

    let local_kind = git_internal::hash::get_hash_kind();
    if discovery.hash_kind != local_kind {
        return Err(RemoteError::ObjectFormatMismatch {
            remote: discovery.hash_kind.to_string(),
            local: local_kind.to_string(),
        });
    }

    set_wire_hash_kind(discovery.hash_kind);

    let remote_branch_names =
        fetch::configured_remote_tracking_branch_names(&name, &discovery.refs).await?;

    let local_remote_branches =
        Branch::list_branches_result(Some(&name))
            .await
            .map_err(|error| match error {
                BranchStoreError::Query(detail) => RemoteError::BranchList { detail },
                BranchStoreError::Corrupt { name, detail } => {
                    RemoteError::BranchCorrupt { name, detail }
                }
                other => RemoteError::BranchList {
                    detail: other.to_string(),
                },
            })?;

    let _ = collect_local_tracking_refs(&name, &local_remote_branches)?;

    let stale_branches =
        classify_stale_tracking_branches(&name, &remote_branch_names, &local_remote_branches);

    if !dry_run {
        for entry in &stale_branches {
            Branch::delete_branch_result(&entry.remote_ref, Some(&name))
                .await
                .map_err(|error| match error {
                    BranchStoreError::Delete { name, detail } => {
                        RemoteError::BranchDelete { name, detail }
                    }
                    BranchStoreError::Corrupt { name, detail } => {
                        RemoteError::BranchCorrupt { name, detail }
                    }
                    BranchStoreError::Query(detail) if branch_delete_write_failure(&detail) => {
                        RemoteError::BranchDelete {
                            name: entry.remote_ref.clone(),
                            detail,
                        }
                    }
                    BranchStoreError::Query(detail) => RemoteError::BranchList { detail },
                    other => RemoteError::ConfigWrite {
                        detail: other.to_string(),
                    },
                })?;
        }
    }

    Ok(RemoteOutput::Prune {
        name,
        dry_run,
        stale_branches,
    })
}

fn branch_delete_write_failure(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("readonly")
        || detail.contains("read-only")
        || detail.contains("permission denied")
        || detail.contains("database is locked")
}

/// A remote is considered to exist if **any** `remote.<name>.*` key is
/// present, not only `remote.<name>.url`.  This handles the edge case where
/// `set-url --delete` removed the last fetch URL but other keys (e.g.
/// `pushurl`, vault SSH keys) still remain.
///
/// Uses `rsplit_once('.')` name extraction to avoid prefix collisions with
/// dotted remote names (e.g. querying "corp" must not match a key belonging
/// to remote "corp.prod").
async fn remote_exists(name: &str) -> Result<bool, RemoteError> {
    let prefix = format!("remote.{name}.");
    let entries =
        ConfigKv::get_by_prefix(&prefix)
            .await
            .map_err(|error| RemoteError::ConfigRead {
                detail: error.to_string(),
            })?;
    // Verify that at least one entry actually parses as belonging to this
    // exact remote name, not a longer dotted name that shares the prefix.
    Ok(entries.iter().any(|e| {
        e.key
            .strip_prefix("remote.")
            .and_then(|rest| rest.rsplit_once('.'))
            .is_some_and(|(parsed_name, _)| parsed_name == name)
    }))
}

async fn ssh_key_namespace_exists(name: &str) -> Result<bool, RemoteError> {
    let prefix = format!("vault.ssh.{name}.");
    ConfigKv::get_by_prefix(&prefix)
        .await
        .map(|entries| {
            entries.iter().any(|entry| {
                entry
                    .key
                    .strip_prefix("vault.ssh.")
                    .and_then(|rest| rest.rsplit_once('.'))
                    .is_some_and(|(parsed_name, _)| parsed_name == name)
            })
        })
        .map_err(|error| RemoteError::ConfigRead {
            detail: error.to_string(),
        })
}

async fn ensure_remote_exists(name: &str) -> Result<(), RemoteError> {
    if remote_exists(name).await? {
        Ok(())
    } else {
        Err(RemoteError::NotFound {
            name: name.to_string(),
        })
    }
}

/// Load a remote's URL configuration.  Tolerates missing fetch URLs so that
/// remotes that only have `pushurl` (e.g. after `set-url --delete` removed the
/// last fetch URL) are still visible in listings and accessible to `get-url
/// --push`.
async fn load_remote_entry(name: &str) -> Result<RemoteListEntry, RemoteError> {
    ensure_remote_exists(name).await?;
    let fetch_urls = load_config_urls(name, "url").await?;
    let configured_push_urls = load_config_urls(name, "pushurl").await?;
    let push_urls = effective_push_urls(&fetch_urls, &configured_push_urls);

    Ok(RemoteListEntry {
        name: name.to_string(),
        fetch_urls,
        push_urls,
    })
}

async fn load_config_urls(name: &str, key: &str) -> Result<Vec<String>, RemoteError> {
    ConfigKv::get_all(&format!("remote.{name}.{key}"))
        .await
        .map_err(|error| RemoteError::ConfigRead {
            detail: error.to_string(),
        })
        .map(|entries| entries.into_iter().map(|entry| entry.value).collect())
}

fn effective_push_urls(fetch_urls: &[String], push_urls: &[String]) -> Vec<String> {
    if push_urls.is_empty() {
        fetch_urls.to_vec()
    } else {
        push_urls.to_vec()
    }
}

/// Contact the remote and return its advertised branch heads, capability
/// strings, and HEAD ref — the inputs to `fetch::resolve_remote_default_branch`
/// and to online `remote show` classification.
async fn discover_remote_refs(
    name: &str,
) -> Result<(Vec<DiscRef>, Vec<String>, Option<DiscRef>), RemoteError> {
    let entry = load_remote_entry(name).await?;
    let url = entry
        .fetch_urls
        .first()
        .ok_or_else(|| RemoteError::NoUrlConfigured {
            name: name.to_string(),
        })?;
    let (_, discovery) = fetch::discover_remote_with_name(url, Some(name))
        .await
        .map_err(|error| RemoteError::Discovery {
            remote: name.to_string(),
            source: error,
        })?;
    let ref_heads = discovery
        .refs
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect();
    let remote_head = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == "HEAD")
        .cloned();
    Ok((ref_heads, discovery.capabilities, remote_head))
}

/// Detailed `remote show <name>`. By default it contacts the remote (like
/// `git remote show`) to report the live remote HEAD and classify branches as
/// `tracked` / `new` / `stale` against the local remote-tracking refs. With
/// `--no-query` it stays fully offline: the cached remote HEAD
/// (`refs/remotes/<name>/HEAD`) and the cached tracking branches (status
/// `cached`). Both modes also report the configured fetch/push URLs and the
/// local `branch.<b>.remote`/`.merge` pull configuration.
async fn run_show_remote(name: String, no_query: bool) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;
    let entry = load_remote_entry(&name).await?;
    let local_tracking = load_local_tracking_refs(&name).await?;
    let pull_config = load_pull_config(&name).await?;
    let push_config = load_config_urls(&name, "pushurl").await?;

    let (head_branch, remote_branches, queried) = if no_query {
        (
            load_cached_remote_head(&name).await?,
            classify_cached_remote_branches(&local_tracking),
            false,
        )
    } else {
        let (ref_heads, capabilities, remote_head) = discover_remote_refs(&name).await?;
        let head_branch =
            fetch::resolve_remote_default_branch(&capabilities, &ref_heads, remote_head.as_ref());
        let remote_branches = classify_remote_branches_online(&ref_heads, &local_tracking);
        (head_branch, remote_branches, true)
    };

    Ok(RemoteOutput::Show {
        name,
        fetch_urls: entry.fetch_urls,
        push_urls: entry.push_urls,
        head_branch,
        remote_branches,
        pull_config,
        push_config,
        queried,
    })
}

/// Read the cached remote HEAD branch from `refs/remotes/<name>/HEAD` (a `Head`
/// row). A detached or absent remote HEAD yields `None`.
async fn load_cached_remote_head(name: &str) -> Result<Option<String>, RemoteError> {
    let head = match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        RemoteError::BranchList {
            detail: error.to_string(),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| RemoteError::BranchList {
                    detail: error.to_string(),
                })?;
            Head::remote_current_result_with_store(&*store, name)
                .await
                .map_err(|error| RemoteError::BranchList {
                    detail: error.to_string(),
                })?
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            Head::remote_current_result_with_conn(&db, name)
                .await
                .map_err(|error| RemoteError::BranchList {
                    detail: error.to_string(),
                })?
        }
    };
    Ok(match head {
        Some(Head::Branch(branch)) => Some(branch),
        Some(Head::Detached(_)) | None => None,
    })
}

/// Normalize locally-stored remote-tracking [`Branch`] entries for `<name>`
/// into `short branch name -> commit OID`, skipping the synthetic `HEAD` ref
/// and failing closed with [`RemoteError::BranchCorrupt`] when duplicate short
/// and full (`refs/remotes/<name>/<branch>`) entries exist for the same branch.
fn collect_local_tracking_refs(
    name: &str,
    branches: &[Branch],
) -> Result<HashMap<String, String>, RemoteError> {
    let prefix = format!("refs/remotes/{name}/");
    let head_ref = format!("{prefix}HEAD");
    let mut refs = HashMap::new();
    for branch in branches {
        if branch.name == "HEAD" || branch.name == head_ref {
            continue;
        }
        let short = if let Some(stripped) = branch.name.strip_prefix(&prefix) {
            stripped
        } else if !branch.name.starts_with("refs/") {
            branch.name.as_str()
        } else {
            continue;
        };
        if short == "HEAD" {
            continue;
        }
        if refs
            .insert(short.to_string(), branch.commit.to_string())
            .is_some()
        {
            return Err(RemoteError::BranchCorrupt {
                name: format!("{prefix}{short}"),
                detail: format!(
                    "corrupt reference store: duplicate short and full remote-tracking branch entries for '{prefix}{short}'"
                ),
            });
        }
    }
    Ok(refs)
}

/// Collect the cached remote-tracking branch OIDs for `<name>` as
/// `short branch name -> commit OID`, skipping the synthetic `HEAD` ref.
async fn load_local_tracking_refs(name: &str) -> Result<HashMap<String, String>, RemoteError> {
    let branches = Branch::list_branches_result(Some(name))
        .await
        .map_err(|error| match error {
            BranchStoreError::Query(detail) => RemoteError::BranchList { detail },
            BranchStoreError::Corrupt { name, detail } => {
                RemoteError::BranchCorrupt { name, detail }
            }
            other => RemoteError::BranchList {
                detail: other.to_string(),
            },
        })?;
    collect_local_tracking_refs(name, &branches)
}

/// Classify branches online by comparing the remote's advertised heads against
/// the local remote-tracking refs:
/// - `tracked`: advertised by the remote and already tracked locally (carries
///   both the remote and local OIDs),
/// - `new`: advertised by the remote but not yet tracked locally (a later
///   `fetch` will create it) — remote OID only,
/// - `stale`: tracked locally but no longer advertised by the remote (a `remote
///   prune` would drop it) — local OID only.
///
/// Output is sorted by branch name for deterministic rendering.
fn classify_remote_branches_online(
    ref_heads: &[DiscRef],
    local_tracking: &HashMap<String, String>,
) -> Vec<RemoteBranchStatus> {
    let mut out = Vec::new();
    let mut remote_names = HashSet::new();
    for reference in ref_heads {
        let Some(branch) = reference.name().strip_prefix("refs/heads/") else {
            continue;
        };
        remote_names.insert(branch.to_string());
        let local_oid = local_tracking.get(branch).cloned();
        let status = if local_oid.is_some() {
            "tracked"
        } else {
            "new"
        };
        out.push(RemoteBranchStatus {
            branch: branch.to_string(),
            status: status.to_string(),
            local_oid,
            remote_oid: Some(reference.hash().to_string()),
        });
    }
    for (branch, local_oid) in local_tracking {
        if !remote_names.contains(branch) {
            out.push(RemoteBranchStatus {
                branch: branch.clone(),
                status: "stale".to_string(),
                local_oid: Some(local_oid.clone()),
                remote_oid: None,
            });
        }
    }
    out.sort_by(|a, b| a.branch.cmp(&b.branch));
    out
}

/// Classify cached remote-tracking branches (offline). Every cached branch is
/// reported with the `cached` status and its local OID.
fn classify_cached_remote_branches(
    local_tracking: &HashMap<String, String>,
) -> Vec<RemoteBranchStatus> {
    let mut names = local_tracking.keys().cloned().collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|branch| {
            let local_oid = local_tracking.get(&branch).cloned();
            RemoteBranchStatus {
                branch,
                status: "cached".to_string(),
                local_oid,
                remote_oid: None,
            }
        })
        .collect()
}

/// Read the `branch.<b>.remote` / `branch.<b>.merge` pull configuration that
/// points at this remote, in a single config scan (avoids N+1 queries).
async fn load_pull_config(name: &str) -> Result<Vec<RemotePullConfig>, RemoteError> {
    let entries =
        ConfigKv::get_by_prefix("branch.")
            .await
            .map_err(|error| RemoteError::ConfigRead {
                detail: error.to_string(),
            })?;
    let mut branch_remotes = HashMap::new();
    let mut branch_merges = HashMap::new();
    for entry in entries {
        let Some(rest) = entry.key.strip_prefix("branch.") else {
            continue;
        };
        let Some((branch, suffix)) = rest.rsplit_once('.') else {
            continue;
        };
        match suffix {
            "remote" => {
                branch_remotes.insert(branch.to_string(), entry.value);
            }
            "merge" => {
                branch_merges.insert(
                    branch.to_string(),
                    entry
                        .value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(&entry.value)
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    let mut configs = branch_remotes
        .into_iter()
        .filter_map(|(local_branch, remote)| {
            if remote != name {
                return None;
            }
            branch_merges
                .get(&local_branch)
                .map(|remote_branch| RemotePullConfig {
                    local_branch,
                    remote_branch: remote_branch.clone(),
                })
        })
        .collect::<Vec<_>>();
    configs.sort_by(|left, right| left.local_branch.cmp(&right.local_branch));
    Ok(configs)
}

/// `remote set-branches [--add] <name> <branch>...` — rewrite (or append to)
/// `remote.<name>.fetch` as `+refs/heads/<b>:refs/remotes/<name>/<b>` in a single
/// `ConfigKv` transaction.
async fn run_set_branches(
    name: String,
    branches: Vec<String>,
    add: bool,
) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;

    let refspecs: Vec<String> = branches
        .iter()
        .map(|branch| format!("+refs/heads/{branch}:refs/remotes/{name}/{branch}"))
        .collect();

    let key = format!("remote.{name}.fetch");
    match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        RemoteError::ConfigWrite {
            detail: e.to_string(),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| RemoteError::ConfigWrite {
                    detail: e.to_string(),
                })?;
            if !add {
                ConfigKv::unset_all_with_store(&*store, &key)
                    .await
                    .map_err(|e| RemoteError::ConfigWrite {
                        detail: e.to_string(),
                    })?;
            }
            for spec in &refspecs {
                ConfigKv::add_with_store(&*store, &key, spec, false)
                    .await
                    .map_err(|e| RemoteError::ConfigWrite {
                        detail: e.to_string(),
                    })?;
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let txn_key = key.clone();
            let txn_refspecs = refspecs.clone();
            write_transaction::<_, _, (), DbErr>(&db, move |txn| {
                Box::pin(async move {
                    if !add {
                        ConfigKv::unset_all_with_conn(txn, &txn_key)
                            .await
                            .map_err(|e| DbErr::Custom(e.to_string()))?;
                    }
                    for spec in &txn_refspecs {
                        ConfigKv::add_with_conn(txn, &txn_key, spec, false)
                            .await
                            .map_err(|e| DbErr::Custom(e.to_string()))?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|e| RemoteError::ConfigWrite {
                detail: e.to_string(),
            })?;
        }
    }

    Ok(RemoteOutput::SetBranches {
        name,
        added: add,
        fetch_refspecs: refspecs,
    })
}

/// `remote set-head <name> (<branch> | -d/--delete)` — write or delete the remote
/// HEAD ref `refs/remotes/<name>/HEAD` (a `Head` row, not a `Branch` row). The
/// explicit-branch mode requires the tracking branch to already exist. `--auto`
/// is rejected earlier in `validate_remote_usage`.
async fn run_set_head(
    name: String,
    auto: bool,
    delete: bool,
    branch: Option<String>,
) -> Result<RemoteOutput, RemoteError> {
    ensure_remote_exists(&name).await?;
    let backend = crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        RemoteError::ConfigWrite {
            detail: e.to_string(),
        }
    })?;

    if delete {
        match backend {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|e| RemoteError::ConfigWrite {
                        detail: e.to_string(),
                    })?;
                let key = crate::storage::git_store::RefKey::RemoteHead {
                    remote: name.clone(),
                };
                if let Some(existing) =
                    store
                        .get_ref(&key)
                        .await
                        .map_err(|e| RemoteError::ConfigWrite {
                            detail: e.to_string(),
                        })?
                {
                    let _ = store
                        .update_ref_cas(&key, Some(&existing), None, &[])
                        .await
                        .map_err(|e| RemoteError::ConfigWrite {
                            detail: e.to_string(),
                        })?;
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let txn_name = name.clone();
                db.transaction::<_, (), DbErr>(move |txn| {
                    Box::pin(async move {
                        // Remote HEAD is a `Head` row (refs/remotes/<name>/HEAD), not a
                        // `Branch` row — delete it directly. Absent row is a no-op.
                        reference::Entity::delete_many()
                            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                            .filter(reference::Column::Remote.eq(txn_name))
                            .exec(txn)
                            .await?;
                        Ok(())
                    })
                })
                .await
                .map_err(|e| RemoteError::ConfigWrite {
                    detail: e.to_string(),
                })?;
            }
        }
        return Ok(RemoteOutput::SetHead {
            name,
            mode: SetHeadMode::Delete,
            target: None,
        });
    }

    // Resolve the target branch: `--auto` queries the remote for its HEAD
    // (symref capability, else OID match, else main/master/first); otherwise the
    // explicit `<branch>` argument is required.
    let branch = if auto {
        let (ref_heads, capabilities, remote_head) = discover_remote_refs(&name).await?;
        fetch::resolve_remote_default_branch(&capabilities, &ref_heads, remote_head.as_ref())
            .ok_or_else(|| RemoteError::NoRemoteHead {
                remote: name.clone(),
            })?
    } else {
        branch.ok_or_else(|| RemoteError::RemoteTrackingBranchNotFound {
            remote: name.clone(),
            branch: String::new(),
        })?
    };

    // The tracking branch must already exist locally. It is stored under the
    // full ref `refs/remotes/<name>/<branch>` with the `remote` column = name.
    let full_ref = format!("refs/remotes/{name}/{branch}");
    let exists = Branch::find_branch_result(&full_ref, Some(&name))
        .await
        .map_err(|e| RemoteError::BranchList {
            detail: e.to_string(),
        })?
        .is_some();
    if !exists {
        return Err(RemoteError::RemoteTrackingBranchNotFound {
            remote: name,
            branch,
        });
    }

    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| RemoteError::ConfigWrite {
                    detail: e.to_string(),
                })?;
            Head::update_for_scope_result_with_store(
                &*store,
                Head::Branch(branch.clone()),
                Some(&name),
                &crate::internal::worktree_scope::WorktreeScope::Main,
            )
            .await
            .map_err(|e| RemoteError::ConfigWrite {
                detail: e.to_string(),
            })?;
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let txn_name = name.clone();
            let txn_branch = branch.clone();
            write_transaction::<_, _, (), DbErr>(&db, move |txn| {
                Box::pin(async move {
                    Head::update_result_with_conn(txn, Head::Branch(txn_branch), Some(&txn_name))
                        .await
                        .map_err(|e| DbErr::Custom(e.to_string()))?;
                    Ok(())
                })
            })
            .await
            .map_err(|e| RemoteError::ConfigWrite {
                detail: e.to_string(),
            })?;
        }
    }

    Ok(RemoteOutput::SetHead {
        name,
        mode: SetHeadMode::Set,
        target: Some(branch),
    })
}

fn redact_url_list(urls: &[String]) -> Vec<String> {
    urls.iter()
        .map(|url| fetch::redact_url_credentials(url))
        .collect()
}

/// Return a copy of the output with every URL credential redacted, so the JSON
/// envelope never leaks userinfo. Variants without URLs are cloned unchanged.
fn redacted_remote_output(result: &RemoteOutput) -> RemoteOutput {
    match result {
        RemoteOutput::Add { name, url } => RemoteOutput::Add {
            name: name.clone(),
            url: fetch::redact_url_credentials(url),
        },
        RemoteOutput::List { verbose, remotes } => RemoteOutput::List {
            verbose: *verbose,
            remotes: remotes
                .iter()
                .map(|remote| RemoteListEntry {
                    name: remote.name.clone(),
                    fetch_urls: redact_url_list(&remote.fetch_urls),
                    push_urls: redact_url_list(&remote.push_urls),
                })
                .collect(),
        },
        RemoteOutput::Urls {
            name,
            push,
            all,
            urls,
        } => RemoteOutput::Urls {
            name: name.clone(),
            push: *push,
            all: *all,
            urls: redact_url_list(urls),
        },
        RemoteOutput::SetUrl {
            name,
            role,
            mode,
            urls,
            removed,
        } => RemoteOutput::SetUrl {
            name: name.clone(),
            role: *role,
            mode: *mode,
            urls: redact_url_list(urls),
            removed: *removed,
        },
        RemoteOutput::Show {
            name,
            fetch_urls,
            push_urls,
            head_branch,
            remote_branches,
            pull_config,
            push_config,
            queried,
        } => RemoteOutput::Show {
            name: name.clone(),
            fetch_urls: redact_url_list(fetch_urls),
            push_urls: redact_url_list(push_urls),
            head_branch: head_branch.clone(),
            remote_branches: remote_branches.clone(),
            pull_config: pull_config.clone(),
            push_config: redact_url_list(push_config),
            queried: *queried,
        },
        RemoteOutput::Remove { .. }
        | RemoteOutput::Rename { .. }
        | RemoteOutput::Prune { .. }
        | RemoteOutput::Update { .. }
        | RemoteOutput::SetBranches { .. }
        | RemoteOutput::SetHead { .. } => result.clone(),
    }
}

fn render_remote_output(result: &RemoteOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        let redacted = redacted_remote_output(result);
        return emit_json_data("remote", &redacted, output);
    }

    if output.quiet {
        return Ok(());
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let write_err =
        |error: io::Error| CliError::io(format!("failed to write remote output: {error}"));

    match result {
        RemoteOutput::Add { name, url } => writeln!(
            writer,
            "Added remote '{name}' -> {}",
            fetch::redact_url_credentials(url)
        )
        .map_err(write_err),
        RemoteOutput::Remove { name } => {
            writeln!(writer, "Removed remote '{name}'").map_err(write_err)
        }
        RemoteOutput::Rename { old_name, new_name } => {
            writeln!(writer, "Renamed remote '{old_name}' to '{new_name}'").map_err(write_err)
        }
        RemoteOutput::List { verbose, remotes } => {
            if *verbose {
                for remote in remotes {
                    for url in &remote.fetch_urls {
                        writeln!(
                            writer,
                            "{}\t{} (fetch)",
                            remote.name,
                            fetch::redact_url_credentials(url)
                        )
                        .map_err(write_err)?;
                    }
                    for url in &remote.push_urls {
                        writeln!(
                            writer,
                            "{}\t{} (push)",
                            remote.name,
                            fetch::redact_url_credentials(url)
                        )
                        .map_err(write_err)?;
                    }
                }
            } else {
                for remote in remotes {
                    writeln!(writer, "{}", remote.name).map_err(write_err)?;
                }
            }
            Ok(())
        }
        RemoteOutput::Urls { urls, .. } => {
            for url in urls {
                writeln!(writer, "{}", fetch::redact_url_credentials(url)).map_err(write_err)?;
            }
            Ok(())
        }
        RemoteOutput::SetUrl {
            name,
            role,
            mode,
            urls,
            removed,
        } => match mode {
            SetUrlMode::Add => writeln!(
                writer,
                "Added {role} URL for remote '{name}': {}",
                fetch::redact_url_credentials(&urls.last().cloned().unwrap_or_default())
            )
            .map_err(write_err),
            SetUrlMode::Delete => writeln!(
                writer,
                "Removed {removed} {role} URL(s) from remote '{name}'"
            )
            .map_err(write_err),
            SetUrlMode::Set => writeln!(
                writer,
                "Set {role} URL for remote '{name}' to {}",
                fetch::redact_url_credentials(&urls.first().cloned().unwrap_or_default())
            )
            .map_err(write_err),
        },
        RemoteOutput::Prune {
            name: _,
            dry_run,
            stale_branches,
        } => {
            for entry in stale_branches {
                if *dry_run {
                    writeln!(writer, " * [would prune] {}", entry.branch).map_err(write_err)?;
                } else {
                    writeln!(writer, " * [pruned] {}", entry.branch).map_err(write_err)?;
                }
            }

            if stale_branches.is_empty() {
                writeln!(writer, "Everything up-to-date").map_err(write_err)?;
            } else if *dry_run {
                writeln!(
                    writer,
                    "\nWould prune {} stale remote-tracking branch(es).",
                    stale_branches.len()
                )
                .map_err(write_err)?;
            } else {
                writeln!(
                    writer,
                    "\nPruned {} stale remote-tracking branch(es).",
                    stale_branches.len()
                )
                .map_err(write_err)?;
            }
            Ok(())
        }
        RemoteOutput::Update { remotes, pruned } => {
            // The per-remote fetch already streamed its own progress; emit a
            // short confirmation line per updated remote (or a notice when
            // there were none to update).
            if remotes.is_empty() {
                writeln!(writer, "No remotes to update").map_err(write_err)?;
            } else {
                for name in remotes {
                    writeln!(writer, "Updated {name}").map_err(write_err)?;
                }
            }
            // `-p`/`--prune`: report any stale remote-tracking branches removed.
            for entry in pruned {
                writeln!(writer, " * [pruned] {}", entry.branch).map_err(write_err)?;
            }
            Ok(())
        }
        RemoteOutput::Show {
            name,
            fetch_urls,
            push_urls,
            head_branch,
            remote_branches,
            pull_config,
            push_config,
            queried,
        } => {
            writeln!(writer, "* remote {name}").map_err(write_err)?;
            for url in fetch_urls {
                writeln!(
                    writer,
                    "  Fetch URL: {}",
                    fetch::redact_url_credentials(url)
                )
                .map_err(write_err)?;
            }
            for url in push_urls {
                writeln!(writer, "  Push URL: {}", fetch::redact_url_credentials(url))
                    .map_err(write_err)?;
            }
            writeln!(
                writer,
                "  HEAD branch: {}",
                head_branch.as_deref().unwrap_or("(unknown)")
            )
            .map_err(write_err)?;
            if !queried {
                writeln!(writer, "  Remote branch data: cached").map_err(write_err)?;
            }
            writeln!(writer, "  Remote branches:").map_err(write_err)?;
            if remote_branches.is_empty() {
                writeln!(writer, "    (none)").map_err(write_err)?;
            } else {
                for branch in remote_branches {
                    let suffix = match branch.status.as_str() {
                        "new" => {
                            format!(" (next fetch will store in remotes/{name})")
                        }
                        "stale" => " (use 'libra remote prune' to remove)".to_string(),
                        _ => String::new(),
                    };
                    writeln!(writer, "    {} {}{}", branch.branch, branch.status, suffix)
                        .map_err(write_err)?;
                }
            }
            writeln!(writer, "  Local branches configured for 'git pull':").map_err(write_err)?;
            if pull_config.is_empty() {
                writeln!(writer, "    (none)").map_err(write_err)?;
            } else {
                for config in pull_config {
                    writeln!(
                        writer,
                        "    {} merges with remote {}",
                        config.local_branch, config.remote_branch
                    )
                    .map_err(write_err)?;
                }
            }
            writeln!(writer, "  Local refs configured for 'git push':").map_err(write_err)?;
            if push_config.is_empty() {
                writeln!(writer, "    (none)").map_err(write_err)?;
            } else {
                for refspec in push_config {
                    writeln!(writer, "    {}", fetch::redact_url_credentials(refspec))
                        .map_err(write_err)?;
                }
            }
            Ok(())
        }
        RemoteOutput::SetBranches {
            name,
            added,
            fetch_refspecs,
        } => {
            let verb = if *added {
                "Now tracking"
            } else {
                "Set to track"
            };
            writeln!(
                writer,
                "{verb} {} branch(es) for remote '{name}'.",
                fetch_refspecs.len()
            )
            .map_err(write_err)?;
            Ok(())
        }
        RemoteOutput::SetHead { name, mode, target } => {
            match (mode, target) {
                (SetHeadMode::Delete, _) => {
                    writeln!(writer, "Deleted remote HEAD for '{name}'.").map_err(write_err)?;
                }
                (SetHeadMode::Set, Some(branch)) => {
                    writeln!(writer, "{name}/HEAD set to {branch}.").map_err(write_err)?;
                }
                (SetHeadMode::Set, None) => {}
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// Pin the `Display` format for [`RemoteError`] variants whose
    /// pattern is fully owned by this enum (i.e., the `#[error(...)]`
    /// attribute is fully formed with `{field}` interpolations rather
    /// than `{0}` source forwarding to upstream Display).
    ///
    /// The `#[error(transparent)] Fetch` variant forwards to
    /// `fetch::FetchError` which has its own pin test
    /// (`fetch_error_display_pins_static_message_variants`), so it's
    /// intentionally skipped here.
    #[test]
    fn remote_error_display_pins_each_owned_variant() {
        assert_eq!(
            RemoteError::AlreadyExists {
                name: "origin".to_string(),
            }
            .to_string(),
            "remote 'origin' already exists",
        );
        assert_eq!(
            RemoteError::SshKeyNamespaceExists {
                name: "upstream".to_string(),
            }
            .to_string(),
            "SSH key namespace for remote 'upstream' already exists",
        );
        assert_eq!(
            RemoteError::NotFound {
                name: "upstream".to_string(),
            }
            .to_string(),
            "no such remote: upstream",
        );
        assert_eq!(
            RemoteError::NoUrlConfigured {
                name: "origin".to_string(),
            }
            .to_string(),
            "no URL configured for remote 'origin'",
        );
        assert_eq!(
            RemoteError::UrlPatternNotMatched {
                name: "origin".to_string(),
                role: UrlRole::Push,
                pattern: "https://*".to_string(),
            }
            .to_string(),
            "no matching push URL found for remote 'origin': https://*",
        );
        assert_eq!(
            RemoteError::ConfigRead {
                detail: "db locked".to_string(),
            }
            .to_string(),
            "failed to read remote configuration: db locked",
        );
        assert_eq!(
            RemoteError::ConfigWrite {
                detail: "disk full".to_string(),
            }
            .to_string(),
            "failed to update remote configuration: disk full",
        );
        assert_eq!(
            RemoteError::BranchList {
                detail: "query failed".to_string(),
            }
            .to_string(),
            "failed to list remote-tracking branches: query failed",
        );
        assert_eq!(
            RemoteError::BranchCorrupt {
                name: "refs/remotes/origin/main".to_string(),
                detail: "invalid hash".to_string(),
            }
            .to_string(),
            "corrupt remote-tracking branch 'refs/remotes/origin/main': invalid hash",
        );
        assert_eq!(
            RemoteError::BranchDelete {
                name: "refs/remotes/origin/stale".to_string(),
                detail: "row locked".to_string(),
            }
            .to_string(),
            "failed to prune remote-tracking branch 'refs/remotes/origin/stale': row locked",
        );
        assert_eq!(
            RemoteError::ObjectFormatMismatch {
                remote: "sha1".to_string(),
                local: "sha256".to_string(),
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'sha256'",
        );
        assert_eq!(
            RemoteError::ObjectFormatMismatch {
                remote: "sha1".to_string(),
                local: "blake3".to_string(),
            }
            .to_string(),
            "remote object format 'sha1' does not match local 'blake3'",
        );
        assert_eq!(
            RemoteError::RemoteTrackingBranchNotFound {
                remote: "origin".to_string(),
                branch: "dev".to_string(),
            }
            .to_string(),
            "no such remote-tracking branch 'origin/dev'",
        );
    }

    /// G51: every `RemoteCmds` variant, including `show` with a network query
    /// and `prune --dry-run`.
    #[test]
    fn remote_read_only_classification_table() {
        #[derive(clap::Parser)]
        #[command(name = "remote")]
        struct RemoteInvoke {
            #[command(subcommand)]
            cmd: RemoteCmds,
        }

        let cases: &[(&[&str], bool)] = &[
            (&["remote", "-v"], true),
            (&["remote", "show"], true),
            (&["remote", "show", "origin"], true),
            (&["remote", "show", "--no-query", "origin"], true),
            (&["remote", "show", "-n", "--verbose", "origin"], true),
            (&["remote", "get-url", "origin"], true),
            (&["remote", "get-url", "--push", "origin"], true),
            (&["remote", "get-url", "--all", "origin"], true),
            (&["remote", "prune", "--dry-run", "origin"], true),
            (
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/repo.git",
                ],
                false,
            ),
            (&["remote", "remove", "origin"], false),
            (&["remote", "rename", "origin", "upstream"], false),
            (
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://example.invalid/other.git",
                ],
                false,
            ),
            (
                &[
                    "remote",
                    "set-url",
                    "--add",
                    "origin",
                    "https://example.invalid/other.git",
                ],
                false,
            ),
            (
                &[
                    "remote",
                    "set-url",
                    "--delete",
                    "origin",
                    "https://example.invalid/repo.git",
                ],
                false,
            ),
            (&["remote", "prune", "origin"], false),
            (&["remote", "update"], false),
            (&["remote", "update", "-p", "origin"], false),
            (&["remote", "set-branches", "origin", "main"], false),
            (&["remote", "set-branches", "--add", "origin", "dev"], false),
            (&["remote", "set-head", "origin", "main"], false),
            (&["remote", "set-head", "origin", "--auto"], false),
            (&["remote", "set-head", "origin", "-d"], false),
        ];

        for (argv, expected) in cases {
            let parsed = RemoteInvoke::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            assert_eq!(
                remote_is_read_only_query(&parsed.cmd),
                *expected,
                "{argv:?}"
            );
        }
    }

    #[test]
    fn remote_discovery_preserves_ssh_connection_failure() {
        use crate::internal::protocol::ssh_client::SshConnectionFailureKind;

        let failure = libra_protocol::root_internal::ssh_connection_failed_new(
            SshConnectionFailureKind::TimedOut,
        );
        let cli_err = CliError::from(RemoteError::Discovery {
            remote: "origin".to_string(),
            source: fetch::FetchError::Discovery {
                remote: "git@github.com:libra-tools/libra.git/".to_string(),
                source: git_internal::errors::GitError::IOError(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    failure,
                )),
            },
        });
        assert_eq!(cli_err.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(
            cli_err.message(),
            libra_protocol::root_internal::ssh_connection_failed_message(failure)
        );
        assert_eq!(
            cli_err
                .hints()
                .iter()
                .map(|hint| hint.as_str())
                .collect::<Vec<_>>(),
            [libra_protocol::root_internal::ssh_connection_failed_hint(
                failure
            )]
        );
    }

    #[test]
    fn collect_local_tracking_refs_rejects_duplicate_short_and_full_entries() {
        use git_internal::{hash::ObjectHash, internal::object::types::ObjectType};

        let oid_short = ObjectHash::from_type_and_data(ObjectType::Commit, b"commit-short");
        let oid_full = ObjectHash::from_type_and_data(ObjectType::Commit, b"commit-full");
        let oid_main = ObjectHash::from_type_and_data(ObjectType::Commit, b"commit-main");

        let make_branch = |name: &str, commit: ObjectHash| Branch {
            name: name.to_string(),
            commit,
            remote: Some("origin".to_string()),
        };

        // 1. Duplicate short (`side`) + legacy full (`refs/remotes/origin/side`)
        //    entries must fail closed with `RemoteError::BranchCorrupt` instead
        //    of silently overwriting each other.
        let dup_short_first = vec![
            make_branch("side", oid_short),
            make_branch("refs/remotes/origin/side", oid_full),
        ];
        let err = collect_local_tracking_refs("origin", &dup_short_first)
            .expect_err("duplicate short + full tracking entries must return BranchCorrupt");
        match &err {
            RemoteError::BranchCorrupt { name, detail } => {
                assert_eq!(name, "refs/remotes/origin/side");
                assert!(
                    detail.contains("duplicate short and full remote-tracking branch entries"),
                    "unexpected detail: {detail}"
                );
            }
            other => panic!("expected RemoteError::BranchCorrupt, got {other:?}"),
        }
        assert_eq!(
            CliError::from(err).stable_code(),
            StableErrorCode::RepoCorrupt
        );

        // 2. Reversed order (full first, then short) and nested branch names
        //    also fail closed with `RemoteError::BranchCorrupt`.
        let dup_full_first = vec![
            make_branch("refs/remotes/origin/feature/side", oid_full),
            make_branch("feature/side", oid_short),
        ];
        let err_rev = collect_local_tracking_refs("origin", &dup_full_first)
            .expect_err("duplicate full + short nested entries must return BranchCorrupt");
        assert!(matches!(
            err_rev,
            RemoteError::BranchCorrupt { ref name, .. } if name == "refs/remotes/origin/feature/side"
        ));

        // 3. Distinct short + full branches and synthetic HEAD refs normalize cleanly.
        let distinct = vec![
            make_branch("HEAD", oid_main),
            make_branch("refs/remotes/origin/HEAD", oid_main),
            make_branch("main", oid_main),
            make_branch("refs/remotes/origin/side", oid_full),
            make_branch("refs/remotes/other/side", oid_short),
        ];
        let normalized = collect_local_tracking_refs("origin", &distinct)
            .expect("distinct tracking refs must normalize cleanly");
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized.get("main"), Some(&oid_main.to_string()));
        assert_eq!(normalized.get("side"), Some(&oid_full.to_string()));
    }
}
