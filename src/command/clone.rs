//! Supports cloning repositories by parsing URLs, fetching objects via protocol
//! clients, checking out the working tree, and writing initial refs/config.
//!
//! The execution layer (`execute_clone`) produces a structured [`CloneOutput`]
//! and the rendering layer (`execute_safe`) converts it to human / JSON /
//! machine output according to the global [`OutputConfig`].

use std::{
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{errors::GitError, hash::ObjectHash};
use sea_orm::DatabaseTransaction;
use serde::Serialize;

use super::fetch::{self, RemoteSpecErrorKind};
#[cfg(all(test, feature = "storage-sqlite"))]
use crate::internal::db::get_db_conn_instance;
use crate::{
    command::{
        self,
        init::InitError,
        restore::{RestoreArgs, RestoreError},
    },
    git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
    internal::{
        branch::{self, Branch},
        config::{ConfigKeyIdentity, ConfigKv, LocalIdentityTarget, RemoteConfig},
        db,
        head::Head,
        protocol::{DiscoveryResult, ObjectFilter},
        reflog::{ReflogAction, ReflogContext},
        shallow::{ShallowError, ShallowSet},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        ignore as ignore_utils,
        output::{OutputConfig, ProgressMode, emit_json_data},
        path, util,
    },
};

const ISSUE_URL: &str = "https://github.com/libra-tools/libra/issues";

/// Clone a repository into a new directory.
//
// The user-visible examples block is rendered by clap via the
// `after_help = "EXAMPLES:\n    …"` attribute below — not by this
// rustdoc. Keeping the rustdoc to one summary line stops clap from
// echoing a markdown `# Examples` heading and triple-backtick fences
// verbatim into `--help` output (those don't render outside cargo doc).
#[derive(Parser, Debug, Clone)]
#[clap(after_help = "EXAMPLES:\n    \
    libra clone git@github.com:user/repo.git             Clone via SSH\n    \
    libra clone https://github.com/user/repo.git          Clone via HTTPS\n    \
    libra clone git@github.com:user/repo.git my-dir       Clone to specific directory\n    \
    libra clone --bare git@github.com:user/repo.git       Create bare clone\n    \
    libra clone -b develop git@github.com:user/repo.git   Clone specific branch\n    \
    libra clone --single-branch -b main <url>             Clone only one branch\n    \
    libra clone --no-checkout <url>                       Set up the repo without checking out files\n    \
    libra clone --progress <url>                          Emit a completion progress line on redirected stderr\n    \
    libra clone -o upstream <url>                         Name the remote 'upstream' instead of 'origin'\n    \
    libra clone --depth 1 <url>                           Shallow clone (latest commit only)\n    \
    libra clone --deps-of scene.usd <local-libra>         Scope the view to a file's dependency closure (lore.md 3.2)")]
pub struct CloneArgs {
    /// The remote repository location to clone from, usually a URL with HTTPS or SSH
    pub remote_repo: String,

    /// The local path to clone the repository to
    pub local_path: Option<String>,

    #[cfg_attr(doc, doc = " Checkout `<BRANCH>` instead of the remote's HEAD")]
    #[cfg_attr(not(doc), doc = " Checkout <BRANCH> instead of the remote's HEAD")]
    #[clap(short = 'b', long, required = false)]
    pub branch: Option<String>,

    /// Clone only this revision (for example `refs/heads/main` or
    /// `refs/tags/v1`), checking it out as a detached HEAD. No local branches,
    /// tags or remote-tracking refs are created and `remote.<name>.fetch` is
    /// not written. Conflicts with `--branch` and `--mirror`.
    #[clap(
        long = "revision",
        value_name = "REV",
        conflicts_with_all = ["branch", "mirror"]
    )]
    pub revision: Option<String>,

    /// Clone only one branch, HEAD or --branch. Also implied by `--depth`,
    /// `--shallow-since`, and `--shallow-exclude` unless `--no-single-branch`
    /// (or `--mirror`) is given, matching `git clone`.
    #[clap(long, overrides_with = "no_single_branch")]
    pub single_branch: bool,

    /// Clone the branch histories of all branches (the default), countermanding
    /// an earlier `--single-branch` (last one on the command line wins),
    /// matching `git clone --no-single-branch`. Clone fetches all branches by
    /// default, so on its own this is a no-op.
    #[clap(long = "no-single-branch", overrides_with = "single_branch")]
    pub no_single_branch: bool,

    /// Create a bare repository without checking out a working tree
    #[clap(long)]
    pub bare: bool,

    /// Store the repository metadata in `<DIR>` instead of `<workdir>/.libra`,
    /// leaving a `gitdir:` pointer file at `<workdir>/.libra` (matching
    /// `git clone --separate-git-dir`). Cannot be combined with `--bare` or
    /// `--mirror`.
    #[clap(long = "separate-git-dir", value_name = "DIR")]
    pub separate_git_dir: Option<String>,

    /// Create a shallow clone with history truncated to N commits (must be > 0).
    /// Implies `--single-branch` unless `--no-single-branch` is given.
    #[clap(long, value_name = "N", value_parser = validate_depth)]
    pub depth: Option<usize>,

    /// Fetch all tags (the default). Accepted for Git compatibility and to
    /// override an earlier `--no-tags`.
    #[clap(long, overrides_with = "no_tags")]
    pub tags: bool,

    /// Do not clone any tags, and set `remote.<name>.tagOpt=--no-tags` (the
    /// remote name is `origin` by default, or the `-o`/`--origin` value) so future
    /// fetches also skip tags (matches `git clone --no-tags`).
    #[clap(long = "no-tags", overrides_with = "tags")]
    pub no_tags: bool,

    /// Do not show the fetch progress meter (the "Receiving objects" spinner)
    /// during the clone, matching `git clone --no-progress`.
    #[clap(long = "no-progress")]
    pub no_progress: bool,

    /// Do not check out HEAD into the working tree after cloning (objects, refs
    /// and HEAD are still set up), matching `git clone --no-checkout`.
    #[clap(short = 'n', long = "no-checkout")]
    pub no_checkout: bool,

    /// Use NAME for the remote (and its `refs/remotes/<NAME>/*` tracking refs)
    /// instead of the default `origin`, matching `git clone -o`.
    #[clap(short = 'o', long = "origin", value_name = "NAME")]
    pub origin: Option<String>,

    /// Set a configuration value in the new repository (repeatable), matching
    /// `git clone -c <key>=<value>`. An empty key is refused with
    /// `LBR-CLI-002`.
    #[clap(short = 'c', long = "config", value_name = "KEY=VALUE")]
    pub config: Vec<String>,

    /// Request local-clone semantics for a filesystem source (Git's `-l`/`--local`).
    /// Libra still copies objects (it never hardlinks). A complete plain local
    /// Git source ignores `--depth` / `--shallow-*` / `--filter` with Git's
    /// warnings; an already shallow Git source uses transport and honors
    /// `--depth`. Last one wins with `--no-local`.
    #[clap(short = 'l', long, overrides_with = "no_local")]
    pub local: bool,

    /// Use the regular transport even for a local filesystem source (Git's
    /// `--no-local`). A plain local Git path then honors `--depth` the same way
    /// `file://` does. Last one wins with `-l`/`--local`.
    #[clap(long = "no-local", overrides_with = "local")]
    pub no_local: bool,

    /// Force copying local objects instead of hard-linking them, matching
    /// `git clone --no-hardlinks`.
    #[clap(long = "no-hardlinks")]
    pub no_hardlinks: bool,

    /// Fail if the source repository is shallow (matching
    /// `git clone --reject-shallow`). A local Git shallow source is inspected
    /// before the destination is created. A network source is checked after
    /// fetch unless `--depth` is supplied, which skips that post-fetch check.
    /// Local Libra sources do not advertise shallow boundaries (D20), so
    /// `--depth` fails closed before this check.
    #[clap(long = "reject-shallow", overrides_with = "no_reject_shallow")]
    pub reject_shallow: bool,

    /// Do not fail when the source repository is shallow (the default).
    /// Countermands an earlier `--reject-shallow`; the last of the two wins,
    /// matching `git clone --no-reject-shallow`.
    #[clap(long = "no-reject-shallow", overrides_with = "reject_shallow")]
    pub no_reject_shallow: bool,

    /// Borrow objects from an existing local repository to reduce transfer
    /// (Git's `--reference <repo>`, which sets up `objects/info/alternates`).
    /// Accepted for compatibility but the named reference is not used during
    /// fetch; a warning explains that its copy avoidance is unavailable. This
    /// does not affect `--shared`, which can register a local Libra source as
    /// an alternate. May be given multiple times.
    #[clap(long = "reference", value_name = "repo")]
    pub reference: Vec<String>,

    /// Like `--reference`, but silently ignore a reference that cannot be used
    /// (Git's `--reference-if-able`). Reference-based copy avoidance is not
    /// implemented, so the named repository is silently ignored. May be given
    /// multiple times.
    #[clap(long = "reference-if-able", value_name = "repo")]
    pub reference_if_able: Vec<String>,

    /// Share objects with a local source via alternates (Git's `--shared`/`-s`,
    /// lore.md 2.11). For a LOCAL Libra source, registers the source's object
    /// store as an alternate of the clone (borrowed reads + base gc/evict
    /// protection). NOTE: v1 still COPIES every object — the register only adds
    /// the borrow link and base protection; disk copy-avoidance is deferred.
    /// A no-op (warning) for a remote or local-Git source. Can also default via
    /// `clone.shared` config; override with `--no-shared`.
    #[clap(long = "shared", short = 's')]
    pub shared: bool,

    /// Countermand `--shared` / a `clone.shared=true` default: do NOT register
    /// the source as an alternate (lore.md 2.11). Last one wins with `--shared`.
    #[clap(long = "no-shared", overrides_with = "shared")]
    pub no_shared: bool,

    /// Keep the clone independent of an alternate (Git's `--dissociate`).
    /// Overrides `--shared` and `clone.shared=true`, so a local Libra clone
    /// does not register its source as an alternate. Objects are still copied.
    #[clap(long = "dissociate")]
    pub dissociate: bool,

    /// Set up a mirror of the source repository (Git's `--mirror`). Implies
    /// `--bare`; maps advertised `refs/*` verbatim (no `refs/remotes/*` tracking
    /// refs), and records `remote.<name>.mirror=true` plus
    /// `remote.<name>.fetch=+refs/*:refs/*`.
    #[clap(long = "mirror")]
    pub mirror: bool,

    /// Partial-clone object filter (Git's `--filter <spec>`, e.g. `blob:none`).
    /// Accepted for compatibility but a no-op with a warning: Libra has no
    /// partial-clone/promisor support, so the filter is ignored (no objects are
    /// excluded) and a complete clone is performed (subject only to `--depth` if
    /// also given) — mirroring Git's own behavior when a server does not advertise
    /// filtering.
    #[clap(long = "filter", value_name = "spec", action = clap::ArgAction::Append)]
    pub filter: Vec<String>,

    /// Reference storage format metadata for the new repository (`files`,
    /// `reftable`, `sqlite`, or `redb`).
    #[clap(long = "ref-storage-format", value_name = "format")]
    pub ref_storage_format: Option<String>,

    /// Copy hook and exclude templates from `template-directory` instead of
    /// using the built-in defaults (empty `--template=` skips default templates).
    #[clap(long = "template", value_name = "TEMPLATE-DIRECTORY")]
    pub template: Option<String>,

    /// Initialise a cone-mode sparse checkout: only the top-level files are
    /// materialised and every deeper entry stays in the index with the
    /// skip-worktree bit set (Git's `clone --sparse`).
    #[clap(long = "sparse")]
    pub sparse: bool,

    /// Deepen history to commits more recent than a date (Git's
    /// `--shallow-since <date>`). Accepted for compatibility but a no-op with a
    /// warning: Libra bounds shallow history only by `--depth`, so the date bound
    /// is not applied (history is limited only by `--depth` if also given).
    #[clap(long = "shallow-since", value_name = "date")]
    pub shallow_since: Option<String>,

    /// Deepen history, excluding commits reachable from a ref (Git's
    /// `--shallow-exclude <rev>`). Accepted for compatibility but a no-op with a
    /// warning: Libra bounds shallow history only by `--depth`, so the exclusion
    /// is not applied (history is limited only by `--depth` if also given). May be
    /// given multiple times.
    #[clap(long = "shallow-exclude", value_name = "rev")]
    pub shallow_exclude: Vec<String>,

    /// lore.md 3.2 — dependency-filtered clone: after the (full) checkout, scope
    /// the working-tree VIEW to the forward dependency closure of these root
    /// path(s) (repeatable). Implies `--notes` (the dependency graph must be
    /// fetched to compute the closure). intentionally-different (Git has no
    /// file-dependency concept); it is NOT partial-clone/`--filter` (objects are
    /// never wire-filtered) and is independent of `--sparse` (which narrows the working tree in cone mode).
    /// The whole tree is
    /// still downloaded and checked out — only the sparse VIEW is narrowed (disk
    /// narrowing is deferred, D18). Only a local Libra source can travel the graph
    /// in v1 (D17). Conflicts with `--no-checkout`/`--bare`/`--mirror` (they skip
    /// the checkout that keeps the repository commit-safe).
    #[clap(
        long = "deps-of",
        value_name = "path",
        conflicts_with_all = ["no_checkout", "bare", "mirror"]
    )]
    pub deps_of: Vec<String>,

    /// Bound the `--deps-of` dependency closure depth (`1` = direct dependencies
    /// only; unbounded by default). Requires `--deps-of`.
    #[clap(long = "deps-depth-limit", value_name = "N", requires = "deps_of")]
    pub deps_depth_limit: Option<usize>,

    /// Fetch a bundle from `<URI>` (local path or `file://` URI) before fetching
    /// from the remote, matching `git clone --bundle-uri`. Repeatable (last one
    /// wins); cancelled by a later `--no-bundle-uri`. Empty value is accepted as
    /// a no-op (still incompatible with `--depth`/`--shallow-*`). Cannot be
    /// combined with `--depth`, `--shallow-since`, or `--shallow-exclude`.
    #[clap(
        long = "bundle-uri",
        value_name = "URI",
        action = clap::ArgAction::Set,
        overrides_with_all = ["bundle_uri", "no_bundle_uri"]
    )]
    pub bundle_uri: Option<String>,

    /// Cancel an earlier `--bundle-uri` option, matching `git clone --no-bundle-uri`.
    #[clap(long = "no-bundle-uri", overrides_with_all = ["bundle_uri", "no_bundle_uri"])]
    pub no_bundle_uri: bool,

    /// Initialize and clone submodules after creating the superproject,
    /// optionally restricted to `<pathspec>`.
    #[clap(
        long = "recurse-submodules",
        alias = "recursive",
        value_name = "pathspec",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Set,
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    pub recurse_submodules: Option<String>,

    /// Do not initialize or clone submodules; cancels an earlier
    /// `--recurse-submodules` or `--recursive`.
    #[clap(
        long = "no-recurse-submodules",
        alias = "no-recursive",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    pub no_recurse_submodules: bool,

    /// Clone submodules with a shallow history of depth 1.
    #[clap(long = "shallow-submodules", overrides_with = "no_shallow_submodules")]
    pub shallow_submodules: bool,

    /// Disable forced depth-1 shallow cloning for submodules.
    #[clap(long = "no-shallow-submodules", overrides_with = "shallow_submodules")]
    pub no_shallow_submodules: bool,

    /// Use each submodule's configured remote tracking branch instead of the
    /// superproject's recorded gitlink commit.
    #[clap(long = "remote-submodules")]
    pub remote_submodules: bool,

    /// Apply any partial-clone object filter to cloned submodules as well.
    #[clap(
        long = "also-filter-submodules",
        overrides_with = "no_also_filter_submodules"
    )]
    pub also_filter_submodules: bool,

    /// Do not propagate object filters to cloned submodules.
    #[clap(
        long = "no-also-filter-submodules",
        overrides_with = "also_filter_submodules"
    )]
    pub no_also_filter_submodules: bool,

    /// Number of submodule clones to run concurrently.
    #[clap(short = 'j', long = "jobs", value_name = "N")]
    pub jobs: Option<usize>,

    /// Path to `git-upload-pack` on the remote side (Git's `-u`/`--upload-pack`).
    /// Persists `remote.<name>.uploadpack` in the cloned repository config.
    #[clap(short = 'u', long = "upload-pack", value_name = "upload-pack")]
    pub upload_pack: Option<String>,
}

/// `--reject-shallow`: refuse a clone that ended up shallow without the user
/// asking for it. A shallow result is fine when the user passed `--depth`;
/// otherwise it means the source repository was shallow, which Git rejects.
///
/// NARROWING vs Git: Git rejects a shallow SOURCE regardless of `--depth`, but
/// Libra has no protocol signal distinguishing a shallow source from
/// `--depth`-induced shallowness (both only leave a `.libra/shallow` marker), so
/// when `--depth` is given Libra does NOT reject after fetch. Local Libra
/// sources are rejected earlier by fetch when `--depth` is present because they
/// cannot advertise shallow boundaries (accepted end state, D20). The common cases still match Git:
/// `--reject-shallow` alone rejects a shallow result, and a full clone of a
/// non-shallow source is allowed.
/// `--reference`, `--reference-if-able`, `--shared`, and `--dissociate` are
/// honored directly by clone's alternate registration and fetch negotiation
/// (`CFP-14`), so no stale no-op warning is emitted here.
fn object_alternates_warning(_args: &CloneArgs) -> Option<String> {
    None
}

/// Resolve a `--reference` / `--reference-if-able` path (worktree directory,
/// bare repository, or `.libra`/`.git` `gitdir:` pointer file) to its canonical
/// `<gitdir>/objects` directory.
fn resolve_reference_objects_dir(path: &Path) -> Option<PathBuf> {
    let gitdir = util::resolve_repo_gitdir(path)?;
    let objects = gitdir.join("objects");
    if objects.is_dir() {
        Some(util::normalize_canonical_path(
            fs::canonicalize(&objects).unwrap_or(objects),
        ))
    } else {
        None
    }
}

/// Resolve and deduplicate all `--reference` (required) and
/// `--reference-if-able` (optional) object directories in insertion order.
fn resolve_clone_reference_objects(
    args: &CloneArgs,
    original_dir: &Path,
) -> Result<Vec<PathBuf>, CloneError> {
    let resolve_raw = |raw: &str| -> PathBuf {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            original_dir.join(p)
        }
    };
    let mut resolved = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for raw in &args.reference {
        let candidate = resolve_raw(raw);
        let Some(objects_dir) = resolve_reference_objects_dir(&candidate) else {
            return Err(CloneError::SetupFailed {
                message: format!("reference repository '{raw}' is not a local repository"),
            });
        };
        if seen.insert(objects_dir.clone()) {
            resolved.push(objects_dir);
        }
    }

    for raw in &args.reference_if_able {
        let candidate = resolve_raw(raw);
        if let Some(objects_dir) = resolve_reference_objects_dir(&candidate)
            && seen.insert(objects_dir.clone())
        {
            resolved.push(objects_dir);
        }
    }

    Ok(resolved)
}

#[cfg(feature = "test-bridge-hooks")]
tokio::task_local! {
    static CLONE_TEST_FAILPOINT: String;
}

/// Test-only keyed failures are set per child CLI process by the integration
/// suite. `LIBRA_TEST` is required so ordinary production environments cannot
// activate them accidentally. In-process tests use a task-local scope instead
// of mutating process-global environment state.
#[cfg(feature = "test-bridge-hooks")]
fn clone_test_failpoint(name: &str) -> Option<anyhow::Error> {
    if CLONE_TEST_FAILPOINT
        .try_with(|active| active == name)
        .unwrap_or(false)
    {
        return Some(anyhow::anyhow!("injected clone failpoint: {name}"));
    }
    (std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_TEST_CLONE_FAILPOINT").ok().as_deref() == Some(name))
    .then(|| anyhow::anyhow!("injected clone failpoint: {name}"))
}

#[cfg(not(feature = "test-bridge-hooks"))]
fn clone_test_failpoint(_name: &str) -> Option<anyhow::Error> {
    None
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn with_clone_failpoint_for_test<F>(
    name: &str,
    future: F,
) -> <F as std::future::Future>::Output
where
    F: std::future::Future,
{
    CLONE_TEST_FAILPOINT.scope(name.to_string(), future).await
}

/// Resolve and acquire the current repository's SQLite connection without the
/// panicking convenience wrapper. The operation is included in the error chain
/// so clone's ordinary failure cleanup can report the required write or read.
async fn clone_sqlite_conn(operation: &str) -> anyhow::Result<sea_orm::DatabaseConnection> {
    let db_path = util::try_get_storage_path(None)
        .map_err(|error| {
            anyhow::Error::new(error).context(format!(
                "failed to resolve repository storage while attempting to {operation}"
            ))
        })?
        .join(util::DATABASE);
    db::get_db_conn_instance_for_path(&db_path)
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context(format!(
                "failed to acquire SQLite connection '{}' while attempting to {operation}",
                db_path.display()
            ))
        })
}

/// Preserve the full `anyhow` cause chain when an acquisition becomes a
/// string-backed [`CloneError`]. Ordinary `Display` keeps only the outer context.
fn clone_chain_setup_error(error: &impl std::fmt::Display) -> CloneError {
    CloneError::SetupFailed {
        message: format!("{error:#}"),
    }
}

fn clone_context_setup_error(
    context: impl std::fmt::Display,
    error: &impl std::fmt::Display,
) -> CloneError {
    CloneError::SetupFailed {
        message: format!("{context}: {error:#}"),
    }
}

async fn clone_acquire_sqlite(operation: &str) -> Result<sea_orm::DatabaseConnection, CloneError> {
    clone_sqlite_conn(operation)
        .await
        .map_err(|error| clone_chain_setup_error(&error))
}

// Backend-aware command helpers keep every SQLite SeaORM acquisition inside
// the managed worker scope while retaining the existing Redb implementations.
async fn clone_config_set(key: &str, value: &str, encrypted: bool) -> anyhow::Result<()> {
    if let Some(error) = clone_test_failpoint(&format!("config:{key}")) {
        return Err(error);
    }
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?
    {
        crate::storage::StorageBackendKind::Redb => ConfigKv::set(key, value, encrypted).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("write clone configuration").await?;
            ConfigKv::set_with_conn(&db::managed_conn(&db), key, value, encrypted).await
        }
    }
}

async fn clone_config_add(key: &str, value: &str, encrypted: bool) -> anyhow::Result<()> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?
    {
        crate::storage::StorageBackendKind::Redb => ConfigKv::add(key, value, encrypted).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("add clone configuration").await?;
            ConfigKv::add_with_conn(&db::managed_conn(&db), key, value, encrypted).await
        }
    }
}

fn clone_partial_clone_config_ops(
    remote_name: &str,
    filter_spec: &str,
) -> Vec<crate::storage::ConfigBatchOp> {
    vec![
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
        crate::storage::ConfigBatchOp::Set {
            key: "extensions.partialClone".to_string(),
            value: remote_name.to_string(),
            encrypted: false,
        },
    ]
}

/// Persist the three interdependent partial-clone settings in one storage
/// transaction. The store's SQLite implementation uses
/// `db::begin_write_transaction`; Redb uses its corresponding write transaction.
async fn clone_set_partial_clone_config(
    remote_name: &str,
    filter_spec: &str,
) -> Result<(), CloneError> {
    let ops = clone_partial_clone_config_ops(remote_name, filter_spec);
    for op in &ops {
        let crate::storage::ConfigBatchOp::Set { key, .. } = op else {
            continue;
        };
        if let Some(error) = clone_test_failpoint(&format!("config:{key}")) {
            return Err(clone_context_setup_error(
                format!("failed to write partial-clone config '{key}'"),
                &error,
            ));
        }
    }
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CloneError::SetupFailed {
            message: format!("failed to persist partial-clone configuration atomically: {error:#}"),
        }
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!(
                        "failed to persist partial-clone configuration atomically: {error:#}"
                    ),
                })?;
            crate::storage::ConfigStore::apply_batch(store.as_ref(), &ops)
                .await
                .map(|_| ())
                .map_err(|error| CloneError::SetupFailed {
                    message: format!(
                        "failed to persist partial-clone configuration atomically: {error:#}"
                    ),
                })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db = clone_sqlite_conn("persist partial-clone configuration")
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to persist partial-clone configuration atomically: {error:#}"
                        ),
                    })?;
                let store = crate::storage::sqlite::SqliteConfigStore::from_connection(
                    db,
                    crate::internal::db::schema::DatabaseRole::Repository,
                    false,
                )
                .map_err(|error| CloneError::SetupFailed {
                    message: format!(
                        "failed to persist partial-clone configuration atomically: {error:#}"
                    ),
                })?;
                crate::storage::ConfigStore::apply_batch(&store, &ops)
                    .await
                    .map(|_| ())
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to persist partial-clone configuration atomically: {error:#}"
                        ),
                    })
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = ops;
                Err(CloneError::SetupFailed {
                    message: "failed to persist partial-clone configuration atomically: SQLite storage backend is disabled in this build".to_string(),
                })
            }
        }
    }
}

async fn clone_config_unset(key: &str) -> anyhow::Result<usize> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?
    {
        crate::storage::StorageBackendKind::Redb => ConfigKv::unset(key).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("unset clone configuration").await?;
            ConfigKv::unset_with_conn(&db::managed_conn(&db), key).await
        }
    }
}

async fn clone_config_set_required(key: &str, value: &str) -> Result<(), CloneError> {
    clone_config_set(key, value, false).await.map_err(|error| {
        clone_context_setup_error(format!("failed to write config '{key}'"), &error)
    })
}

fn clone_branch_backend_error(error: impl std::fmt::Display) -> branch::BranchStoreError {
    branch::BranchStoreError::Query(format!("{error:#}"))
}

async fn clone_list_branches(
    remote: Option<&str>,
) -> Result<Vec<Branch>, branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Branch::list_branches_result(remote).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("list clone branches")
                .await
                .map_err(clone_branch_backend_error)?;
            Branch::list_branches_result_with_conn(&db::managed_conn(&db), remote).await
        }
    }
}

async fn clone_list_all_remote_branches() -> Result<Vec<Branch>, branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Branch::list_all_remote_branches_result().await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("list remote clone branches")
                .await
                .map_err(clone_branch_backend_error)?;
            Branch::list_all_remote_branches_result_with_conn(&db::managed_conn(&db)).await
        }
    }
}

async fn clone_list_generic_refs() -> Result<Vec<(String, ObjectHash)>, branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Branch::list_generic_refs_result().await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("list generic clone refs")
                .await
                .map_err(clone_branch_backend_error)?;
            Branch::list_generic_refs_result_with_conn(&db::managed_conn(&db)).await
        }
    }
}

async fn clone_delete_branch_sqlite(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    let txn = db::begin_write_transaction(db).await.map_err(|error| {
        branch::BranchStoreError::Delete {
            name: name.to_string(),
            detail: error.to_string(),
        }
    })?;
    Branch::delete_branch_result_with_conn(&txn, name, remote).await?;
    if let Some(error) = clone_test_failpoint("branch-delete-before-commit") {
        return Err(branch::BranchStoreError::Delete {
            name: name.to_string(),
            detail: error.to_string(),
        });
    }
    txn.commit()
        .await
        .map_err(|error| branch::BranchStoreError::Delete {
            name: name.to_string(),
            detail: error.to_string(),
        })
}

async fn clone_delete_branch(
    name: &str,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => {
            Branch::delete_branch_result(name, remote).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("delete a clone branch")
                .await
                .map_err(clone_branch_backend_error)?;
            clone_delete_branch_sqlite(&db, name, remote).await
        }
    }
}

async fn clone_list_all_remote_heads() -> Result<Vec<(String, Head)>, branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Head::list_all_remote_heads_result().await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("list remote clone HEADs")
                .await
                .map_err(clone_branch_backend_error)?;
            Head::list_all_remote_heads_result_with_conn(&db::managed_conn(&db)).await
        }
    }
}

async fn clone_current_commit_result() -> Result<Option<ObjectHash>, branch::BranchStoreError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Head::current_commit_result().await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("read the current clone commit")
                .await
                .map_err(|error| clone_branch_backend_error(format!("{error:#}")))?;
            Head::current_commit_result_with_conn(&db::managed_conn(&db)).await
        }
    }
}

async fn clone_update_head_sqlite(
    db: &sea_orm::DatabaseConnection,
    head: Head,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    let txn = db::begin_write_transaction(db)
        .await
        .map_err(|error| branch::BranchStoreError::Query(error.to_string()))?;
    Head::update_result_with_conn(&txn, head, remote).await?;
    if let Some(error) = clone_test_failpoint("head-update-before-commit") {
        return Err(branch::BranchStoreError::Query(error.to_string()));
    }
    txn.commit()
        .await
        .map_err(|error| branch::BranchStoreError::Query(error.to_string()))
}

async fn clone_update_head(
    head: Head,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    if let Some(error) = clone_test_failpoint("head-update") {
        return Err(branch::BranchStoreError::Query(error.to_string()));
    }
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(clone_branch_backend_error)?
    {
        crate::storage::StorageBackendKind::Redb => Head::update_result(head, remote).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("update clone HEAD")
                .await
                .map_err(clone_branch_backend_error)?;
            clone_update_head_sqlite(&db, head, remote).await
        }
    }
}

async fn clone_find_tag_ref(
    name: &str,
) -> Result<Option<crate::internal::tag::TagReference>, sea_orm::DbErr> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?
    {
        crate::storage::StorageBackendKind::Redb => crate::internal::tag::find_tag_ref(name).await,
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("find a clone tag")
                .await
                .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;
            crate::internal::tag::find_tag_ref_with_conn(&db::managed_conn(&db), name).await
        }
    }
}

fn decode_clone_raw_tag(name: String, raw_target: String) -> anyhow::Result<(String, ObjectHash)> {
    let oid = crate::internal::object_format::parse_repo_oid(&raw_target).map_err(|error| {
        anyhow::anyhow!("tag '{name}' points to invalid object id '{raw_target}': {error}")
    })?;
    let short = name.strip_prefix("refs/tags/").unwrap_or(name.as_str());
    Ok((format!("refs/tags/{short}"), oid))
}

async fn clone_list_raw_tag_refs_sqlite(
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<Vec<(String, ObjectHash)>> {
    let rows = db::list_clone_tag_refs(db).await?;
    let mut tags = Vec::with_capacity(rows.len());
    for row in rows {
        if row.remote.is_some() || row.worktree_id.is_some() {
            return Err(anyhow::anyhow!(
                "corrupt tag row carrying remote or worktree scope"
            ));
        }
        let name = row
            .name
            .ok_or_else(|| anyhow::anyhow!("corrupt tag row missing name"))?;
        let raw_target = row
            .commit
            .filter(|target| !target.is_empty())
            .ok_or_else(|| anyhow::anyhow!("corrupt tag row '{name}' missing commit OID"))?;
        tags.push(decode_clone_raw_tag(name, raw_target)?);
    }
    Ok(tags)
}

/// Backend-aware raw tag enumeration for `--dissociate`. Unlike the show-ref
/// compatibility helper, the SQLite route performs its query through the
/// managed adapter before any error stringification.
async fn clone_list_raw_tag_refs() -> anyhow::Result<Vec<(String, ObjectHash)>> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let records = store.list_refs(Some("refs/tags/")).await?;
            let mut tags = Vec::new();
            for record in records {
                let crate::storage::RefKey::Tag { name } = record.key else {
                    continue;
                };
                let raw_target = match record.target {
                    crate::storage::RefTarget::Direct(target)
                    | crate::storage::RefTarget::Symbolic(target) => target,
                };
                tags.push(decode_clone_raw_tag(name, raw_target)?);
            }
            Ok(tags)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("enumerate raw clone tag refs").await?;
            clone_list_raw_tag_refs_sqlite(&db).await
        }
    }
}

/// Canonical reflog ref for a tag row.
///
/// `refs/tags/<short>` and a legacy unprefixed `<short>` are accepted.
/// `HEAD`, `*_HEAD`, any other `refs/...` namespace, and invalid ref
/// components fail closed so cleanup cannot delete an unrelated reflog.
fn clone_validated_tag_reflog_ref(name: &str) -> Result<String, &'static str> {
    if name.is_empty() {
        return Err("missing or empty name");
    }
    let invalid = "invalid tag name";
    if name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
        || name.contains('\\')
        || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid);
    }
    let short = if let Some(rest) = name.strip_prefix("refs/tags/") {
        if rest.is_empty() {
            return Err(invalid);
        }
        rest
    } else if name.starts_with("refs/") || name == "HEAD" || name.ends_with("_HEAD") {
        return Err(invalid);
    } else {
        name
    };
    for component in short.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.ends_with(".lock")
        {
            return Err(invalid);
        }
    }
    let canonical = format!("refs/tags/{short}");
    if !util::is_valid_refname(&canonical) {
        return Err(invalid);
    }
    Ok(canonical)
}

async fn clone_clear_tags_sqlite(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

    use crate::internal::model::{reference, reflog};
    let txn = db::begin_write_transaction(db).await?;
    let tags = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
        .order_by_asc(reference::Column::Id)
        .all(&txn)
        .await?;
    for tag in tags {
        if tag.remote.is_some() || tag.worktree_id.is_some() {
            return Err(anyhow::anyhow!(
                "corrupt tag row {} carries remote or worktree scope; clone tag cleanup rolled back",
                tag.id
            ));
        }
        let Some(name) = tag.name.filter(|name| !name.is_empty()) else {
            return Err(anyhow::anyhow!(
                "corrupt tag row {} has a missing or empty name; clone tag cleanup rolled back",
                tag.id
            ));
        };
        let canonical_ref = clone_validated_tag_reflog_ref(&name).map_err(|reason| {
            anyhow::anyhow!(
                "corrupt tag row {} has {reason} '{name}'; clone tag cleanup rolled back",
                tag.id
            )
        })?;
        let deleted = reference::Entity::delete_by_id(tag.id).exec(&txn).await?;
        if deleted.rows_affected != 1 {
            return Err(anyhow::anyhow!(
                "expected to delete exactly one tag reference '{name}', deleted {}",
                deleted.rows_affected
            ));
        }
        if let Some(error) = clone_test_failpoint(&format!("tag-reflog:{name}")) {
            return Err(error);
        }
        reflog::Entity::delete_many()
            .filter(reflog::Column::RefName.eq(&canonical_ref))
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;
    Ok(())
}

async fn clone_clear_tags() -> anyhow::Result<()> {
    if let Some(error) = clone_test_failpoint("clear-tags") {
        return Err(error);
    }
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| anyhow::anyhow!("{error:#}"))?
    {
        crate::storage::StorageBackendKind::Redb => {
            for tag in crate::internal::tag::list().await? {
                crate::internal::tag::delete(&tag.name).await?;
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_sqlite_conn("clear clone tags").await?;
            clone_clear_tags_sqlite(&db).await?;
        }
    }
    Ok(())
}

fn clone_detached_tag_cleanup_error(error: &anyhow::Error) -> CloneError {
    clone_context_setup_error("failed to clear tags for detached clone", error)
}

async fn clone_clear_detached_tags() -> Result<(), CloneError> {
    clone_clear_tags()
        .await
        .map_err(|error| clone_detached_tag_cleanup_error(&error))
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_update_head_sqlite_for_test(
    db: &sea_orm::DatabaseConnection,
    head: Head,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    clone_update_head_sqlite(db, head, remote).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_delete_branch_sqlite_for_test(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    remote: Option<&str>,
) -> Result<(), branch::BranchStoreError> {
    clone_delete_branch_sqlite(db, name, remote).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_clear_tags_sqlite_for_test(
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<()> {
    clone_clear_tags_sqlite(db).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_list_raw_tag_refs_for_test() -> anyhow::Result<Vec<(String, ObjectHash)>> {
    clone_list_raw_tag_refs().await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_list_raw_tag_refs_sqlite_for_test(
    db: &sea_orm::DatabaseConnection,
) -> anyhow::Result<Vec<(String, ObjectHash)>> {
    clone_list_raw_tag_refs_sqlite(db).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub fn clone_partial_clone_config_ops_for_test(
    remote_name: &str,
    filter_spec: &str,
) -> Vec<crate::storage::ConfigBatchOp> {
    clone_partial_clone_config_ops(remote_name, filter_spec)
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_set_partial_clone_config_for_test(
    remote_name: &str,
    filter_spec: &str,
) -> Result<(), CloneError> {
    clone_set_partial_clone_config(remote_name, filter_spec).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_write_required_config_for_test(
    key: &str,
    value: &str,
) -> Result<(), CloneError> {
    clone_config_set_required(key, value).await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn clone_clear_detached_tags_for_test() -> Result<(), CloneError> {
    clone_clear_detached_tags().await
}

#[cfg(all(feature = "test-bridge-hooks", feature = "storage-sqlite"))]
#[doc(hidden)]
pub async fn clone_bare_setup_reflog_for_test() -> Result<(), CloneError> {
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    clone_with_reflog_sqlite(
        ReflogContext {
            old_oid: zero.clone(),
            new_oid: zero,
            action: ReflogAction::Clone {
                from: "r18-bare-setup".to_string(),
            },
        },
        |_txn: &DatabaseTransaction| Box::pin(async { Ok(()) }),
        false,
        "configure the bare clone repository",
    )
    .await
}

#[cfg(all(feature = "test-bridge-hooks", feature = "storage-sqlite"))]
#[doc(hidden)]
pub async fn clone_ordinary_setup_reflog_for_test() -> Result<(), CloneError> {
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    clone_with_reflog_sqlite(
        ReflogContext {
            old_oid: zero.clone(),
            new_oid: zero,
            action: ReflogAction::Clone {
                from: "r18-ordinary-setup".to_string(),
            },
        },
        |_txn: &DatabaseTransaction| Box::pin(async { Ok(()) }),
        true,
        "configure the ordinary clone repository",
    )
    .await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub fn clone_context_setup_error_for_test(
    context: &str,
    error: &impl std::fmt::Display,
) -> CloneError {
    clone_context_setup_error(context, error)
}

#[cfg(all(feature = "test-bridge-hooks", feature = "storage-sqlite"))]
#[doc(hidden)]
pub async fn clone_acquire_sqlite_for_test(operation: &str) -> Result<(), CloneError> {
    clone_acquire_sqlite(operation).await.map(|_| ())
}

#[cfg(all(feature = "test-bridge-hooks", feature = "storage-sqlite"))]
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum CloneReflogFixture {
    Marker,
    MarkerThenSql(&'static str),
    MarkerThenFail,
}

#[cfg(all(feature = "test-bridge-hooks", feature = "storage-sqlite"))]
#[doc(hidden)]
pub async fn clone_with_reflog_sqlite_for_test(
    insert_ref: bool,
    op_label: &str,
    fixture: CloneReflogFixture,
) -> Result<(), CloneError> {
    use sea_orm::ConnectionTrait;

    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    clone_with_reflog_sqlite(
        ReflogContext {
            old_oid: zero.clone(),
            new_oid: zero,
            action: ReflogAction::Clone {
                from: "r19-reflog-insert".to_string(),
            },
        },
        move |txn: &DatabaseTransaction| {
            Box::pin(async move {
                ConfigKv::set_with_conn(txn, "r19.business", "mutated", false)
                    .await
                    .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;
                match fixture {
                    CloneReflogFixture::Marker => {}
                    CloneReflogFixture::MarkerThenSql(sql) => {
                        txn.execute_unprepared(sql).await?;
                    }
                    CloneReflogFixture::MarkerThenFail => {
                        return Err(sea_orm::DbErr::Custom(
                            "r19 operation failed before reflog insert".to_string(),
                        ));
                    }
                }
                Ok(())
            })
        },
        insert_ref,
        op_label,
    )
    .await
}

#[cfg(feature = "test-bridge-hooks")]
#[doc(hidden)]
pub async fn apply_sparse_cone_clone_for_test() -> Result<(), CloneError> {
    apply_sparse_cone_clone().await
}

/// Materialize every object reachable from the cloned repository that currently
/// resides only in registered `objects/info/alternates` into the clone's own
/// local object store (`dest_objects`), then remove `objects/info/alternates`
/// so `clone --reference ... --dissociate` borrows during fetch while leaving a
/// 100% self-contained repository (`CFP-14`).
async fn dissociate_reference_alternates(
    dest_objects: &Path,
    extra_roots: &[git_internal::hash::ObjectHash],
    hash_kind: git_internal::hash::HashKind,
    allow_partial_missing: bool,
) -> Result<(), CloneError> {
    let mut roots: Vec<git_internal::hash::ObjectHash> = extra_roots.to_vec();

    let local_branches = clone_list_branches(None).await.map_err(|error| {
        clone_context_setup_error("failed to list local branches during --dissociate", &error)
    })?;
    roots.extend(local_branches.into_iter().map(|b| b.commit));

    let remote_branches = clone_list_all_remote_branches().await.map_err(|error| {
        clone_context_setup_error("failed to list remote branches during --dissociate", &error)
    })?;
    roots.extend(remote_branches.into_iter().map(|b| b.commit));

    let remote_heads = clone_list_all_remote_heads().await.map_err(|error| {
        clone_context_setup_error("failed to list remote HEADs during --dissociate", &error)
    })?;
    for (_, head) in remote_heads {
        if let Head::Detached(oid) = head {
            roots.push(oid);
        }
    }

    if let Some(head_oid) = clone_current_commit_result().await.map_err(|error| {
        clone_context_setup_error("failed to read HEAD during --dissociate", &error)
    })? {
        roots.push(head_oid);
    }

    let raw_tags = clone_list_raw_tag_refs().await.map_err(|error| {
        clone_context_setup_error("failed to list tags during --dissociate", &error)
    })?;
    roots.extend(raw_tags.into_iter().map(|(_, oid)| oid));

    let generic_refs = clone_list_generic_refs().await.map_err(|error| {
        clone_context_setup_error("failed to list generic refs during --dissociate", &error)
    })?;
    roots.extend(generic_refs.into_iter().map(|(_, oid)| oid));

    dissociate_reachable_objects_from_roots(dest_objects, &roots, hash_kind, allow_partial_missing)
}

fn dissociate_reachable_objects_from_roots(
    dest_objects: &Path,
    roots: &[git_internal::hash::ObjectHash],
    hash_kind: git_internal::hash::HashKind,
    allow_partial_missing: bool,
) -> Result<(), CloneError> {
    use std::collections::{HashSet, VecDeque};

    use git_internal::internal::object::{
        ObjectTrait,
        commit::Commit,
        tag::Tag,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    };

    // Collect shallow boundaries so we never walk beyond shallow grafts.
    let mut shallow_boundaries: HashSet<git_internal::hash::ObjectHash> = HashSet::new();
    if let Some(storage_root) = dest_objects.parent()
        && let Ok(shallow_contents) = fs::read_to_string(storage_root.join("shallow"))
    {
        for line in shallow_contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, trimmed)
            {
                shallow_boundaries.insert(oid);
            }
        }
    }

    const MAX_DISSOCIATE_STRUCTURAL_BYTES: u64 = 64 * 1024 * 1024;
    let combined_local = crate::utils::storage::local::LocalStorage::open_no_create_with_alternates(
        dest_objects.to_path_buf(),
    );
    let local_storage =
        crate::utils::client_storage::ClientStorage::try_init_local(dest_objects.to_path_buf())
            .map_err(|error| CloneError::SetupFailed {
                message: format!(
                    "could not open local object store '{}' for --dissociate: {error:#}",
                    dest_objects.display()
                ),
            })?;

    let mut visited: HashSet<git_internal::hash::ObjectHash> = HashSet::new();
    let mut queue: VecDeque<git_internal::hash::ObjectHash> = VecDeque::new();
    for &oid in roots {
        if visited.insert(oid) {
            queue.push_back(oid);
        }
    }

    while let Some(oid) = queue.pop_front() {
        let obj_type = match local_storage.get_object_type_bounded(&oid) {
            Ok(ObjectType::Blob) => continue,
            Ok(local_type) => local_type,
            Err(git_internal::errors::GitError::ObjectNotFound(_)) => {
                match combined_local.copy_object_from_alternates_streaming(&oid, dest_objects) {
                    Ok(ObjectType::Blob) => continue,
                    Ok(copied_type) => copied_type,
                    Err(git_internal::errors::GitError::ObjectNotFound(_))
                        if allow_partial_missing =>
                    {
                        continue;
                    }
                    Err(error) => {
                        return Err(CloneError::SetupFailed {
                            message: format!(
                                "failed to materialize borrowed object {oid} during --dissociate: {error:#}"
                            ),
                        });
                    }
                }
            }
            Err(error) => {
                return Err(CloneError::SetupFailed {
                    message: format!(
                        "failed to inspect local object {oid} during --dissociate: {error:#}"
                    ),
                });
            }
        };

        let (data, _) = local_storage
            .get_typed_bounded_sync(&oid, MAX_DISSOCIATE_STRUCTURAL_BYTES)
            .map_err(|error| CloneError::SetupFailed {
                message: format!(
                    "failed to read local {obj_type} object {oid} during --dissociate: {error:#}"
                ),
            })?;

        match obj_type {
            ObjectType::Commit => {
                let commit =
                    Commit::from_bytes(&data, oid).map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to parse commit {oid} during --dissociate: {error:#}"
                        ),
                    })?;
                if visited.insert(commit.tree_id) {
                    queue.push_back(commit.tree_id);
                }
                if !shallow_boundaries.contains(&oid) {
                    for parent in commit.parent_commit_ids {
                        if visited.insert(parent) {
                            queue.push_back(parent);
                        }
                    }
                }
            }
            ObjectType::Tree => {
                let tree =
                    Tree::from_bytes(&data, oid).map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to parse tree {oid} during --dissociate: {error:#}"
                        ),
                    })?;
                for item in tree.tree_items {
                    if item.mode == TreeItemMode::Commit {
                        continue;
                    }
                    if visited.insert(item.id) {
                        queue.push_back(item.id);
                    }
                }
            }
            ObjectType::Tag => {
                let tag = Tag::from_bytes(&data, oid).map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to parse tag {oid} during --dissociate: {error:#}"),
                })?;
                if visited.insert(tag.object_hash) {
                    queue.push_back(tag.object_hash);
                }
            }
            _ => {}
        }
    }

    let alternates_file = dest_objects.join("info").join("alternates");
    match fs::remove_file(&alternates_file) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CloneError::SetupFailed {
                message: format!(
                    "could not remove '{}' during --dissociate: {error:#}",
                    alternates_file.display()
                ),
            });
        }
    }
    Ok(())
}

/// Warnings for fetch-shaping flags Libra cannot honor (`--filter`,
/// `--shallow-since`, `--shallow-exclude`). Libra has no partial-clone/promisor
/// support and bounds shallow history only by `--depth`, so these flags are
/// accepted but ignored — the optimization is simply not applied (the clone still
/// fetches everything those flags would have trimmed, subject only to `--depth`
/// if also given). Each given flag produces its own explanatory warning so the
/// user knows it had no effect — mirroring Git, which warns and falls back to a
/// full clone when a server cannot honor `--filter`.
const LOCAL_CLONE_DEPTH_WARNING: &str = "--depth is ignored in local clones; use file:// instead.";
const LOCAL_CLONE_SHALLOW_SINCE_WARNING: &str =
    "--shallow-since is ignored in local clones; use file:// instead.";
const LOCAL_CLONE_SHALLOW_EXCLUDE_WARNING: &str =
    "--shallow-exclude is ignored in local clones; use file:// instead.";
const LOCAL_CLONE_FILTER_WARNING: &str =
    "--filter is ignored in local clones; use file:// instead.";

fn remote_spec_is_file_url(spec: &str) -> bool {
    spec.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
}

fn remote_spec_is_plain_local_path(spec: &str) -> bool {
    if remote_spec_is_file_url(spec) || spec.contains("://") {
        return false;
    }
    // scp-like `git@host:path` is a network remote, not a filesystem path.
    if let Some((user, rest)) = spec.split_once('@')
        && !user.is_empty()
        && rest.contains(':')
        && !Path::new(spec).exists()
    {
        return false;
    }
    true
}

/// Git `git_url_basename`: last path component, then drop `.git` / `.bundle`.
fn clone_url_basename(url: &str) -> Option<String> {
    let url = url.trim_end_matches(['/', '\\']);
    if url.is_empty() {
        return None;
    }
    // Accept both URL separators and native Windows path separators. A
    // backslash inside a URL is not a valid unescaped path separator, so
    // treating it like `/` cannot change standard http/ssh/file URL results,
    // while `D:\Temp\repo` and `..\repo` now infer the same basename.
    let name = url.rsplit(['/', '\\']).next().unwrap_or(url);
    if name.ends_with(':') {
        // A drive root such as `C:\` has no repository basename.
        return None;
    }
    let name = name.strip_suffix(".git").unwrap_or(name);
    let name = name.strip_suffix(".bundle").unwrap_or(name);
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(name.to_string())
}

/// Default destination when the user omitted `[LOCAL_PATH]`.
/// Bare/mirror clones append `.git` (ADR-CL-06).
fn inferred_clone_destination(url: &str, bare: bool) -> Option<String> {
    let name = clone_url_basename(url)?;
    if bare {
        Some(format!("{name}.git"))
    } else {
        Some(name)
    }
}

/// A plain filesystem Git or Libra path uses Git's local-clone rules: `--depth`,
/// `--shallow-since`, `--shallow-exclude`, and `--filter` are ignored.
/// `file://`, `--no-local`, and shallow local sources keep transport semantics
/// so shallow boundaries are preserved.
fn uses_local_clone_semantics(
    args: &CloneArgs,
    remote_client: &fetch::RemoteClient,
    discovery: &crate::internal::protocol::DiscoveryResult,
) -> bool {
    if args.upload_pack.is_some() {
        return false;
    }
    match remote_client {
        fetch::RemoteClient::Bundle(_) => {
            remote_spec_is_plain_local_path(&args.remote_repo) && !args.no_local
        }
        fetch::RemoteClient::Local(client) => {
            // A shallow local source must use the transport so its shallow
            // boundaries are copied (git `builtin/clone.c:1333-1340`).
            let source_is_shallow = if client.is_libra_source() {
                !discovery.shallow_boundaries.is_empty()
            } else {
                git_source_is_shallow(client.repo_path())
            };
            if source_is_shallow {
                return false;
            }
            remote_spec_is_plain_local_path(&args.remote_repo) && !args.no_local
        }
        _ => false,
    }
}

fn git_source_is_shallow(repo_path: &Path) -> bool {
    let Ok(hash_kind) = crate::internal::protocol::local_client::git_repo_hash_kind(repo_path)
    else {
        // Unknown/unreadable source config is rejected at discovery; treat as
        // shallow here so local-clone shortcuts stay disabled.
        return true;
    };
    ShallowSet::load_at_for_kind(&repo_path.join("shallow"), hash_kind)
        .map(|set| !set.oids().is_empty())
        .unwrap_or(true)
}

fn inspect_local_git_shallow(
    remote_client: &fetch::RemoteClient,
) -> Result<ShallowSet, ShallowError> {
    match remote_client {
        fetch::RemoteClient::Local(client) if !client.is_libra_source() => {
            let config_path = client.repo_path().join("config");
            let hash_kind =
                crate::internal::protocol::local_client::git_repo_hash_kind(client.repo_path())
                    .map_err(|error| ShallowError::Read {
                        path: config_path.clone(),
                        source: std::io::Error::other(error.to_string()),
                    })?;
            ShallowSet::load_at_for_kind(&client.repo_path().join("shallow"), hash_kind)
        }
        _ => Ok(ShallowSet::empty()),
    }
}

fn local_clone_ignored_option_warnings(args: &CloneArgs) -> Vec<String> {
    let mut warnings = Vec::new();
    if args.depth.is_some() {
        warnings.push(LOCAL_CLONE_DEPTH_WARNING.to_string());
    }
    if args.shallow_since.is_some() {
        warnings.push(LOCAL_CLONE_SHALLOW_SINCE_WARNING.to_string());
    }
    if !args.shallow_exclude.is_empty() {
        warnings.push(LOCAL_CLONE_SHALLOW_EXCLUDE_WARNING.to_string());
    }
    if !args.filter.is_empty() {
        warnings.push(LOCAL_CLONE_FILTER_WARNING.to_string());
    }
    warnings
}

/// Test seam: pretend the remote's upload-pack does not advertise `filter`.
fn upload_pack_advertises_no_filter() -> bool {
    std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var("LIBRA_TEST_UPLOAD_PACK_NO_FILTER")
            .ok()
            .as_deref()
            == Some("1")
}

/// Write the cone entries (the top-level files) into the working tree.
///
/// Only these blobs are read, so a `--sparse --filter=blob:none` clone keeps
/// everything below the root missing until a merge or read asks for it.
async fn materialize_cone_entries() -> Result<(), CloneError> {
    use git_internal::internal::{index::Index, object::blob::Blob};

    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(|source| CloneError::SetupFailed {
            message: format!("failed to resolve core.symlinks: {source:#}"),
        })?;
    let index =
        Index::load(crate::utils::path::index()).map_err(|source| CloneError::SetupFailed {
            message: format!("failed to read the sparse index: {source:#}"),
        })?;
    for entry in index.tracked_entries(0) {
        if entry.name.contains('/') {
            continue;
        }
        let path = std::path::Path::new(&entry.name);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| CloneError::SetupFailed {
                message: format!("failed to create '{}': {source:#}", parent.display()),
            })?;
        }
        let blob = crate::command::load_object::<Blob>(&entry.hash).map_err(|source| {
            CloneError::SetupFailed {
                message: format!("failed to read the blob for '{}': {source:#}", entry.name),
            }
        })?;
        // 0o120000 is a symlink, 0o100755 the executable bit.
        if entry.mode == 0o120000 {
            crate::utils::worktree_blob::materialize_worktree_link(
                path,
                &blob.data,
                symlinks_enabled,
            )
            .map_err(|source| CloneError::SetupFailed {
                message: format!(
                    "failed to materialize link entry '{}': {source:#}",
                    entry.name
                ),
            })?;
        } else {
            crate::utils::worktree_blob::write_worktree_blob(
                path,
                &blob.data,
                entry.mode == 0o100755,
            )
            .map_err(|source| CloneError::SetupFailed {
                message: format!("failed to write '{}': {source:#}", entry.name),
            })?;
        }
    }
    Ok(())
}

/// Initialise cone-mode sparse checkout in the freshly cloned repository.
///
/// Cone mode with no directories keeps exactly the top-level files; every
/// deeper entry stays in the index with the skip-worktree bit set. Cone rule
/// persistence and rule management are still deferred (`DEFER-CL-04`).
async fn apply_sparse_cone_clone() -> Result<(), CloneError> {
    use git_internal::internal::index::Index;

    let index_path = crate::utils::path::index();
    // A sparse clone skips the full checkout, so the index is built from HEAD
    // first and only then narrowed to the cone.
    let mut index = match Index::load(&index_path) {
        Ok(index) if !index.tracked_entries(0).is_empty() => index,
        _ => {
            use git_internal::internal::object::tree::{Tree, TreeItemMode};

            fn walk(
                tree_id: git_internal::hash::ObjectHash,
                prefix: &str,
                index: &mut Index,
            ) -> Result<(), CloneError> {
                let tree: Tree = crate::command::load_object(&tree_id).map_err(|source| {
                    CloneError::SetupFailed {
                        message: format!("failed to read a tree for --sparse: {source:#}"),
                    }
                })?;
                for item in &tree.tree_items {
                    let path = format!("{prefix}{}", item.name);
                    if matches!(item.mode, TreeItemMode::Tree) {
                        walk(item.id, &format!("{path}/"), index)?;
                    } else {
                        let mode = match item.mode {
                            TreeItemMode::BlobExecutable => 0o100755,
                            TreeItemMode::Link => 0o120000,
                            TreeItemMode::Commit => 0o160000,
                            _ => 0o100644,
                        };
                        let entry = git_internal::internal::index::IndexEntry {
                            ctime: git_internal::internal::index::Time::from_system_time(
                                std::time::UNIX_EPOCH,
                            ),
                            mtime: git_internal::internal::index::Time::from_system_time(
                                std::time::UNIX_EPOCH,
                            ),
                            dev: 0,
                            ino: 0,
                            mode,
                            uid: 0,
                            gid: 0,
                            size: 0,
                            hash: item.id,
                            flags: git_internal::internal::index::Flags::new(path.len() as u16),
                            name: path.clone(),
                        };
                        index.add(entry);
                    }
                }
                Ok(())
            }

            let head = match clone_current_commit_result().await {
                Ok(Some(head)) => head,
                Ok(None) => {
                    return Err(CloneError::SetupFailed {
                        message: "the sparse clone has no HEAD to build the index from".to_string(),
                    });
                }
                Err(source) => {
                    return Err(CloneError::SetupFailed {
                        message: format!("failed to resolve HEAD for --sparse: {source:#}"),
                    });
                }
            };
            let commit: git_internal::internal::object::commit::Commit =
                crate::command::load_object(&head).map_err(|source| CloneError::SetupFailed {
                    message: format!("failed to read HEAD for --sparse: {source:#}"),
                })?;
            let mut index = Index::new();
            walk(commit.tree_id, "", &mut index)?;
            index
        }
    };
    let deeper = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.name.contains('/'))
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    for path in &deeper {
        if !crate::utils::index_ext::set_skip_worktree(&mut index, path, true) {
            return Err(CloneError::SetupFailed {
                message: format!("failed to mark '{path}' skip-worktree"),
            });
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CloneError::SetupFailed {
                    message: format!(
                        "failed to remove '{path}' from the sparse checkout: {error:#}"
                    ),
                });
            }
        }
    }
    index
        .save(&index_path)
        .map_err(|source| CloneError::SetupFailed {
            message: format!("failed to save the sparse index: {source:#}"),
        })?;
    // Prune the now-empty directories so the working tree matches cone mode.
    let mut dirs = deeper
        .iter()
        .filter_map(|path| path.rsplit_once('/').map(|(dir, _)| dir.to_string()))
        .collect::<Vec<_>>();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.matches('/').count()));
    for dir in dirs {
        let _ = std::fs::remove_dir(&dir);
    }
    // Persist `.libra/info/sparse-checkout` with the initial cone-mode root rules
    // (`/*` and `!/*/`) so `sparse-checkout`, `checkout`, `switch`, `reset`,
    // `restore`, `mv`, `rm`, `add`, and `merge` share one authoritative rule file.
    let worktree_gitdir = crate::utils::util::try_get_worktree_gitdir(None).map_err(|source| {
        CloneError::SetupFailed {
            message: format!("failed to locate worktree metadata dir for --sparse: {source:#}"),
        }
    })?;
    crate::internal::sparse_checkout::write_rules_file(
        &worktree_gitdir,
        &crate::internal::sparse_checkout::SparseCheckoutRules::cone_root_only(),
    )
    .map_err(|source| CloneError::SetupFailed {
        message: format!("failed to write sparse-checkout rules for --sparse: {source:#}"),
    })?;
    Ok(())
}

/// The commit a source repository's detached HEAD points at, if it is detached.
///
/// A `symref=HEAD:` capability means HEAD is symbolic; otherwise HEAD is
/// attached when its advertised object id matches a branch tip.
fn source_detached_head_oid(discovery: &DiscoveryResult) -> Option<git_internal::hash::ObjectHash> {
    if discovery
        .capabilities
        .iter()
        .any(|capability| capability.starts_with("symref=HEAD:"))
    {
        return None;
    }
    let head = discovery.refs.iter().find(|r| r.name() == "HEAD")?;
    let attached = discovery
        .refs
        .iter()
        .any(|r| r.name().starts_with("refs/heads/") && r.hash() == head.hash());
    if attached {
        return None;
    }
    crate::internal::object_format::parse_repo_oid(head.hash()).ok()
}

/// Normalize the command-line `--filter` values into a transfer filter.
///
/// Supports `blob:none`, `blob:limit=<n>[kmg]`, `tree:<depth>`,
/// `object:type=<commit|tag|tree|blob>`, `sparse:oid=<spec>`, and arbitrary
/// `combine:<f1>+<f2>+...` combinations, deduplicating repeated identical
/// filters while preserving order (`CFP-10`).
fn normalize_clone_filter(filters: &[String]) -> Result<Option<ObjectFilter>, CloneError> {
    ObjectFilter::parse_many(filters).map_err(|error| CloneError::UnsupportedFilter {
        filter: error.filter,
        kind: error.kind,
    })
}

/// Thread-local hash-kind guard for synchronous foreign/local object store reads.
struct CloneHashKindGuard {
    previous: git_internal::hash::HashKind,
}

impl CloneHashKindGuard {
    fn switch_to(kind: git_internal::hash::HashKind) -> Self {
        let previous = git_internal::hash::get_hash_kind();
        git_internal::hash::set_hash_kind(kind);
        Self { previous }
    }
}

impl Drop for CloneHashKindGuard {
    fn drop(&mut self) {
        git_internal::hash::set_hash_kind(self.previous);
    }
}

/// Recursively validate and populate any `sparse:oid=<spec>` sub-filters
/// against a local Libra or Git source before the destination directory is
/// created (`CFP-11`). For network remotes, the `sparse:oid=<spec>` filter is
/// preserved verbatim and negotiated on the wire so the remote upload-pack
/// validates and enforces it.
fn populate_sparse_oid_filters(
    filter: &mut ObjectFilter,
    remote_client: &fetch::RemoteClient,
    discovery: &DiscoveryResult,
) -> Result<(), CloneError> {
    match filter {
        ObjectFilter::SparseOid { spec, rules } => {
            *rules = validate_sparse_oid_filter(remote_client, discovery, spec)?;
            Ok(())
        }
        ObjectFilter::Combine(parts) => {
            for part in parts {
                populate_sparse_oid_filters(part, remote_client, discovery)?;
            }
            Ok(())
        }
        ObjectFilter::BlobNone
        | ObjectFilter::BlobLimit(_)
        | ObjectFilter::TreeDepth(_)
        | ObjectFilter::ObjectType(_) => Ok(()),
    }
}

/// Validate a `sparse:oid=<spec>` filter against a local Libra or Git source.
///
/// Uses the raw OID expression `spec` (e.g. `main:no-such-name`, `main`) in
/// diagnostics so error messages match Git's exact wording (`CFP-11`).
fn validate_sparse_oid_filter(
    remote_client: &fetch::RemoteClient,
    discovery: &DiscoveryResult,
    spec: &str,
) -> Result<Vec<String>, CloneError> {
    let fetch::RemoteClient::Local(client) = remote_client else {
        // Network remotes validate and evaluate `filter sparse:oid=<spec>` on
        // the server during upload-pack negotiation (`CFP-10` / `CFP-11`).
        return Ok(Vec::new());
    };
    let _hash_guard = CloneHashKindGuard::switch_to(discovery.hash_kind);
    let objects_dir = client.object_storage_dir();
    if !objects_dir.is_dir() {
        return Err(CloneError::SparseBlobUnreadable {
            filter: spec.to_string(),
        });
    }
    let storage = crate::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        objects_dir,
    );
    let refs: Vec<(String, String)> = discovery
        .refs
        .iter()
        .map(|r| (r.hash().to_string(), r.name().to_string()))
        .collect();
    crate::internal::protocol::local_client::resolve_sparse_filter_rules(
        &storage,
        discovery.hash_kind,
        &refs,
        spec,
        None,
    )
    .map_err(|err| {
        match err {
        crate::internal::protocol::local_client::SparseFilterResolveError::MissingOrUnreadable {
            filter,
        } => CloneError::SparseBlobUnreadable { filter },
        crate::internal::protocol::local_client::SparseFilterResolveError::Invalid { filter } => {
            CloneError::SparseFilterInvalid { filter }
        }
    }
    })
}

fn clone_fetch_option_warnings(args: &CloneArgs, local_clone: bool) -> Vec<String> {
    // A plain local path copies every object even when the transport is used, so
    // its fetch-optimization options are reported as local-clone no-ops.
    let plain_local_source = remote_spec_is_plain_local_path(&args.remote_repo)
        && !args.no_local
        && args.upload_pack.is_none();
    if local_clone || plain_local_source {
        local_clone_ignored_option_warnings(args)
    } else {
        unsupported_fetch_optimization_warnings(args)
    }
}

fn unsupported_fetch_optimization_warnings(args: &CloneArgs) -> Vec<String> {
    let mut warnings = Vec::new();
    if args.shallow_since.is_some() {
        warnings.push(
            "--shallow-since is ignored: Libra bounds shallow history only by --depth, so the date \
             bound is not applied"
                .to_string(),
        );
    }
    if !args.shallow_exclude.is_empty() {
        warnings.push(
            "--shallow-exclude is ignored: Libra bounds shallow history only by --depth, so the \
             exclusion is not applied"
                .to_string(),
        );
    }
    warnings
}

impl CloneArgs {
    /// Git `builtin/clone.c:1025-1028`: `--depth` / `--shallow-since` /
    /// `--shallow-exclude` imply `--single-branch` unless `--no-single-branch`
    /// wins. `--mirror` fetches every namespace, so it never implies a single
    /// branch.
    pub(crate) fn effective_single_branch(&self) -> bool {
        if self.mirror || self.no_single_branch {
            return false;
        }
        self.single_branch
            || self.depth.is_some()
            || self.shallow_since.is_some()
            || !self.shallow_exclude.is_empty()
    }
}

/// Parse `-c <key>=<value>` entries, refusing a missing `=` or an invalid
/// `<section>[.<subsection>].<variable>` configuration key.
fn parse_clone_config(entries: &[String]) -> Result<Vec<(String, String)>, CloneError> {
    entries
        .iter()
        .map(|entry| {
            let (key, value) =
                entry
                    .split_once('=')
                    .ok_or_else(|| CloneError::InvalidConfigEntry {
                        entry: entry.clone(),
                    })?;
            if key.trim().is_empty() || ConfigKeyIdentity::parse(key).is_err() {
                return Err(CloneError::InvalidConfigEntry {
                    entry: entry.clone(),
                });
            }
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Persist mirror config entries (`remote.<name>.url`, `.mirror`), the default
/// `remote.<name>.fetch` mapping, and explicit `-c` overrides into the newly
/// initialized repository config, propagating any storage write failure
/// immediately before fetching.
async fn persist_clone_config_entries<FSet, FutSet, FAdd, FutAdd>(
    mirror_url: Option<&str>,
    remote_name: &str,
    default_fetch_spec: Option<&str>,
    config_overrides: &[(String, String)],
    mut set_config: FSet,
    mut add_config: FAdd,
) -> Result<(), CloneError>
where
    FSet: FnMut(String, String) -> FutSet,
    FutSet: std::future::Future<Output = anyhow::Result<()>>,
    FAdd: FnMut(String, String) -> FutAdd,
    FutAdd: std::future::Future<Output = anyhow::Result<()>>,
{
    let remote_fetch_key = format!("remote.{remote_name}.fetch");
    if let Some(url) = mirror_url {
        let url_key = format!("remote.{remote_name}.url");
        set_config(url_key.clone(), url.to_string())
            .await
            .map_err(|error| {
                clone_context_setup_error(format!("failed to write config '{url_key}'"), &error)
            })?;
    }
    if let Some(spec) = default_fetch_spec {
        add_config(remote_fetch_key.clone(), spec.to_string())
            .await
            .map_err(|error| {
                clone_context_setup_error(
                    format!("failed to write config '{remote_fetch_key}'"),
                    &error,
                )
            })?;
    }
    if mirror_url.is_some() {
        let mirror_key = format!("remote.{remote_name}.mirror");
        set_config(mirror_key.clone(), "true".to_string())
            .await
            .map_err(|error| {
                clone_context_setup_error(format!("failed to write config '{mirror_key}'"), &error)
            })?;
    }

    // `-c <key>=<value>`: record every entry in the new repository's config in
    // command-line order (Git writes the same values into the clone).
    for (key, value) in config_overrides {
        if key.eq_ignore_ascii_case(&remote_fetch_key) && default_fetch_spec == Some(value.as_str())
        {
            continue;
        }
        add_config(key.clone(), value.clone())
            .await
            .map_err(|error| {
                clone_context_setup_error(format!("failed to write config '{key}'"), &error)
            })?;
    }

    Ok(())
}

/// Start point selected by `-b`/`--branch` (or default remote HEAD) during
/// clone setup (ADR-CLN-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloneStartPoint {
    Default,
    Branch(String),
    Tag(String),
}

/// Resolve `-b`/`--branch <name>` against advertised remote refs: check
/// `refs/heads/<name>` first, then `refs/tags/<name>`. Full ref names such as
/// `refs/tags/two` or `refs/heads/side` are not accepted (matching Git).
fn resolve_clone_branch_arg(discovery: &DiscoveryResult, name: &str) -> Option<CloneStartPoint> {
    let branch_ref = format!("refs/heads/{name}");
    if discovery
        .refs
        .iter()
        .any(|reference| reference.name() == branch_ref)
    {
        return Some(CloneStartPoint::Branch(name.to_string()));
    }
    let tag_ref = format!("refs/tags/{name}");
    if discovery
        .refs
        .iter()
        .any(|reference| reference.name() == tag_ref)
    {
        return Some(CloneStartPoint::Tag(name.to_string()));
    }
    None
}

fn clone_fetch_branch(
    args: &CloneArgs,
    discovery: &DiscoveryResult,
    single_branch: bool,
) -> Option<String> {
    if args.mirror || args.revision.is_some() {
        return None;
    }
    if !single_branch {
        return None;
    }
    if let Some(branch) = args.branch.clone() {
        if matches!(
            resolve_clone_branch_arg(discovery, &branch),
            Some(CloneStartPoint::Tag(_))
        ) {
            return Some(format!("+refs/tags/{branch}:refs/tags/{branch}"));
        }
        return Some(branch);
    }
    let remote_head = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == "HEAD")
        .cloned();
    let ref_heads = discovery
        .refs
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect::<Vec<_>>();
    fetch::resolve_remote_default_branch(&discovery.capabilities, &ref_heads, remote_head.as_ref())
}

/// Resolve `--revision=<rev>` against advertised remote refs or a full commit
/// OID (CFP-08 / DEFER-CL-06), returning the commit OID to check out as a
/// detached HEAD.
fn resolve_clone_revision(
    revision: &str,
    remote_client: &fetch::RemoteClient,
    discovery: &DiscoveryResult,
) -> Result<git_internal::hash::ObjectHash, CloneError> {
    if let Some(reference) = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == revision && !reference.name().ends_with("^{}"))
    {
        let peeled_ref = format!("{revision}^{{}}");
        let target_hex = discovery
            .refs
            .iter()
            .find(|candidate| candidate.name() == peeled_ref)
            .map(|candidate| candidate.hash())
            .unwrap_or(reference.hash());
        let oid =
            crate::internal::object_format::parse_hex_for_kind(discovery.hash_kind, target_hex)
                .map_err(|_| CloneError::RevisionNotFound {
                    revision: revision.to_string(),
                })?;
        if reference.name().starts_with("refs/tags/")
            && let fetch::RemoteClient::Local(client) = remote_client
            && let Some(peeled) = client.resolve_commit_oid(&oid, discovery.hash_kind)
        {
            return Ok(peeled);
        }
        return Ok(oid);
    }

    if let Ok(oid) =
        crate::internal::object_format::parse_hex_for_kind(discovery.hash_kind, revision)
    {
        if let Some(reference) = discovery.refs.iter().find(|reference| {
            !reference.name().ends_with("^{}") && reference.hash().eq_ignore_ascii_case(revision)
        }) {
            let peeled_ref = format!("{}^{{}}", reference.name());
            if let Some(peeled) = discovery
                .refs
                .iter()
                .find(|candidate| candidate.name() == peeled_ref)
                .and_then(|candidate| {
                    crate::internal::object_format::parse_hex_for_kind(
                        discovery.hash_kind,
                        candidate.hash(),
                    )
                    .ok()
                })
            {
                return Ok(peeled);
            }
            if let fetch::RemoteClient::Local(client) = remote_client
                && let Some(peeled) = client.resolve_commit_oid(&oid, discovery.hash_kind)
            {
                return Ok(peeled);
            }
            return Ok(oid);
        }
        if let fetch::RemoteClient::Local(client) = remote_client {
            if let Some(commit_oid) = client.resolve_commit_oid(&oid, discovery.hash_kind) {
                return Ok(commit_oid);
            }
        } else if discovery.capabilities.iter().any(|cap| {
            matches!(
                cap.as_str(),
                "allow-tip-sha1-in-want"
                    | "allow-reachable-sha1-in-want"
                    | "allow-any-sha1-in-want"
            )
        }) {
            return Ok(oid);
        }
    }

    Err(CloneError::RevisionNotFound {
        revision: revision.to_string(),
    })
}

fn clone_should_reject_shallow(
    reject_shallow: bool,
    is_shallow: bool,
    depth: Option<usize>,
) -> bool {
    reject_shallow && is_shallow && depth.is_none()
}

const REPO_MARKERS: &[&str] = &[
    "description",
    "libra.db",
    "storage-format.json",
    "redb",
    "info/exclude",
    "objects",
];

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn has_repo_markers(dir: &Path) -> bool {
    REPO_MARKERS.iter().any(|marker| dir.join(marker).exists())
}

// ---------------------------------------------------------------------------
// CloneOutput — structured result of a successful clone
// ---------------------------------------------------------------------------

/// Structured output for a successful clone operation. Rendered as JSON
/// envelope by `emit_json_data("clone", &output, config)` in `--json` mode,
/// or as a human-readable summary otherwise.
#[derive(Debug, Clone, Serialize)]
pub struct CloneOutput {
    /// Repository absolute path (worktree root for non-bare, `.libra` dir for bare).
    pub path: String,
    pub bare: bool,
    /// Normalized, credential-redacted remote URL.
    pub remote_url: String,
    /// Name of the configured remote (`origin` by default, or the `-o`/`--origin`
    /// value for standard clones).
    pub remote_name: String,
    /// Actual checked-out branch; `None` for empty remotes.
    pub branch: Option<String>,
    /// `sha1` / `sha256` / `blake3` (from `InitOutput.object_format`).
    pub object_format: String,
    /// From `InitOutput.repo_id`.
    pub repo_id: String,
    /// From `InitOutput.vault_signing`.
    pub vault_signing: bool,
    /// From `InitOutput.ssh_key_detected`.
    pub ssh_key_detected: Option<String>,
    /// Whether `--depth` produced a shallow clone.
    pub shallow: bool,
    /// Non-fatal warnings (empty remote, init warnings, etc.).
    pub warnings: Vec<String>,
    /// Worktree-relative paths of `.libraignore` files written by converting
    /// `.gitignore` files from the source repository.  Empty for bare clones.
    pub gitignore_converted: Vec<String>,
    /// Source kind for additive clone integrations. Omitted for ordinary Git sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    /// Optional site metadata reserved for removed restore integrations. Always omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_site: Option<CloudCloneSiteOutput>,
    /// Number of objects received in the fetch pack (Git sources only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects_fetched: Option<usize>,
    /// Bytes received in the fetch pack stream (Git sources only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_received: Option<usize>,
    /// Summary of `--bundle-uri` application (omitted when not given or empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_uri: Option<CloneBundleUriOutput>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloneBundleUriOutput {
    /// Redacted bundle URI safe for human and structured outputs.
    pub uri: String,
    /// Applied bundle heads sorted by ref name.
    pub applied: Vec<CloneBundleAppliedHead>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CloneBundleAppliedHead {
    pub name: String,
    pub oid: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudCloneSiteOutput {
    pub clone_domain: String,
    pub site_id: String,
    pub slug: String,
    pub repo_id: String,
    /// Authoritative repository object-format from D1 backup metadata when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_format: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    pub revision: String,
}

// ---------------------------------------------------------------------------
// CloneError
// ---------------------------------------------------------------------------

#[derive(thiserror::Error, Debug)]
pub enum CloneError {
    #[error("please specify the destination path explicitly")]
    CannotInferDestination,
    #[error("destination path '{path}' already exists and is not an empty directory")]
    DestinationExistsNonEmpty { path: PathBuf },
    #[error("destination path '{path}' already contains a libra repository")]
    DestinationAlreadyRepo { path: PathBuf },
    #[error("could not create directory '{path}': {source}")]
    CreateDestinationFailed { path: PathBuf, source: io::Error },
    #[error("remote discovery failed")]
    DiscoverRemote { source: fetch::FetchError },
    #[error("failed to change working directory to '{path}': {source}")]
    ChangeDirectory { path: PathBuf, source: io::Error },
    #[error("failed to restore working directory to '{path}': {source}")]
    RestoreDirectory { path: PathBuf, source: io::Error },
    #[error("failed to initialize repository")]
    InitializeRepository { source: InitError },
    #[error("source repository is shallow, reject to clone.")]
    RejectShallow,
    #[error("failed to read source shallow metadata: {source}")]
    SourceShallow { source: ShallowError },
    #[error("remote branch {branch} not found in upstream {remote}")]
    RemoteBranchNotFound { branch: String, remote: String },
    #[error("failed to inspect local branch state after fetch: {source}")]
    LocalBranchState { source: branch::BranchStoreError },
    #[error("fetch failed: {source}")]
    FetchFailed { source: fetch::FetchError },
    #[error("failed to checkout working tree")]
    CheckoutFailed { source: RestoreError },
    #[error("failed to convert ignore files")]
    IgnoreFile {
        source: ignore_utils::IgnoreFileError,
    },
    #[error("failed to complete clone setup: {message}")]
    SetupFailed { message: String },
    #[error("this clone source is no longer supported")]
    RemovedPublishRestoreSource,
    #[error("options '--bare' and '--separate-git-dir' cannot be used together")]
    SeparateGitDirWithBare,
    #[error("failed to move repository metadata for --separate-git-dir: {message}")]
    SeparateGitDirFailed { message: String },
    #[error("remote revision '{revision}' not found")]
    RevisionNotFound { revision: String },
    #[error("invalid configuration entry '{entry}': expected <key>=<value>")]
    InvalidConfigEntry { entry: String },
    #[error("local object transfer failed: {message}")]
    HardlinkFailed { message: String },
    #[error("object filter '{filter}' is not supported ({kind})")]
    UnsupportedFilter { filter: String, kind: &'static str },
    #[error("unknown ref storage format '{format}'")]
    UnknownRefStorageFormat { format: String },
    #[error("unable to access sparse blob in '{filter}'")]
    SparseBlobUnreadable { filter: String },
    #[error("unable to parse sparse filter data in '{filter}'")]
    SparseFilterInvalid { filter: String },
    #[error(
        "refusing to clone a Mega2 traces locator with libra clone; traces history is not part of the code view"
    )]
    TracesLocatorRefused,
    #[error(
        "options '--bundle-uri' and '--depth/--shallow-since/--shallow-exclude' cannot be used together"
    )]
    BundleUriWithShallow,
    #[error("failed to resolve remote HEAD for '{remote}'")]
    RemoteHeadState { remote: String, corrupt: bool },
}

// ---------------------------------------------------------------------------
// CloneError → CliError — explicit StableErrorCode mapping
// ---------------------------------------------------------------------------

impl From<CloneError> for CliError {
    fn from(error: CloneError) -> Self {
        match error {
            CloneError::CannotInferDestination => {
                CliError::command_usage("please specify the destination path explicitly")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("please specify the destination path explicitly")
            }
            CloneError::DestinationExistsNonEmpty { ref path } => CliError::command_usage(format!(
                "destination path '{}' already exists and is not an empty directory",
                path.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("choose a different path or empty the directory first"),
            CloneError::DestinationAlreadyRepo { ref path } => CliError::fatal(format!(
                "destination path '{}' already contains a libra repository",
                path.display()
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("the destination already contains a libra repository"),
            CloneError::CreateDestinationFailed { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_hint("check directory permissions and disk space"),
            CloneError::DiscoverRemote { source } => map_discover_remote_error(source),
            CloneError::ChangeDirectory { .. } | CloneError::RestoreDirectory { .. } => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::InternalInvariant)
                    .with_hint(format!("please report this issue at: {ISSUE_URL}"))
            }
            CloneError::InitializeRepository { source } => {
                // Transparently reuse init's complete error mapping.
                source.into()
            }
            // `--reject-shallow` on a shallow source: mirror Git's exit 128.
            CloneError::RejectShallow => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(128)
                .with_hint("the source is shallow; clone without --reject-shallow, or deepen the source first"),
            CloneError::SourceShallow { source } => CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
                .with_hint(source.hint()),
            CloneError::RemoteBranchNotFound {
                ref branch,
                ref remote,
            } => CliError::fatal(format!(
                "remote branch '{branch}' not found in upstream {remote}"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint(
                "use `-b <branch>` to specify an existing branch, or omit to use remote HEAD",
            ),
            CloneError::LocalBranchState { source } => map_local_branch_state_error(source)
                .with_hint("run 'libra status' to verify the local repository state"),
            CloneError::FetchFailed { source } => map_fetch_error(source),
            CloneError::CheckoutFailed { source } => map_checkout_error(source),
            CloneError::IgnoreFile { source } => {
                let stable_code = if source.is_write() {
                    StableErrorCode::IoWriteFailed
                } else {
                    StableErrorCode::IoReadFailed
                };
                CliError::fatal(source.to_string())
                    .with_stable_code(stable_code)
                    .with_hint(source.recovery_hint())
            }
            CloneError::SetupFailed { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::InternalInvariant)
                .with_hint(format!("please report this issue at: {ISSUE_URL}")),
            CloneError::RemovedPublishRestoreSource => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "the Cloudflare publish site host was removed; clone a git remote or use `libra cloud` for repository backup.",
                ),
            CloneError::UnknownRefStorageFormat { ref format } => {
                CliError::fatal(format!("unknown ref storage format '{format}'"))
                    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
            }
            CloneError::SparseBlobUnreadable { ref filter } => {
                CliError::command_usage(format!("unable to access sparse blob in '{filter}'"))
                    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidTarget)
            }
            CloneError::SparseFilterInvalid { ref filter } => {
                CliError::command_usage(format!("unable to parse sparse filter data in '{filter}'"))
                    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidTarget)
            }
            CloneError::UnsupportedFilter { ref filter, kind } => {
                CliError::command_usage(format!(
                    "object filter '{filter}' is not supported ({kind})"
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::Unsupported)
                .with_hint(
                    "supported filters: blob:none, blob:limit=<n>, tree:<depth>, \
                     object:type=<type>, sparse:oid=<rev>:<path>, combine:<f1>+<f2>",
                )
            }
            CloneError::HardlinkFailed { ref message } => CliError::fatal(format!(
                "local object transfer failed: {message}"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed),
            CloneError::InvalidConfigEntry { ref entry } => CliError::command_usage(format!(
                "invalid configuration entry '{entry}': expected <key>=<value>"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
            .with_hint("pass `-c <key>=<value>`; the key must not be empty"),
            CloneError::RevisionNotFound { ref revision } => CliError::fatal(format!(
                "remote revision '{revision}' not found"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidTarget)
            .with_hint(
                "pass a ref or commit OID present in the remote (for example refs/heads/main, refs/tags/v1, or a full commit OID)",
            ),
            CloneError::SeparateGitDirWithBare => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("drop either `--bare`/`--mirror` or `--separate-git-dir`"),
            CloneError::SeparateGitDirFailed { ref message } => CliError::fatal(format!(
                "failed to move repository metadata for --separate-git-dir: {message}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
            CloneError::TracesLocatorRefused => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "clone the Mega2 code repository, then use `libra mega2 traces fetch` for an explicit traces stream",
                ),
            CloneError::BundleUriWithShallow => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            CloneError::RemoteHeadState { remote, corrupt } => {
                if corrupt {
                    CliError::fatal(format!(
                        "failed to resolve remote HEAD for '{remote}': remote HEAD entry is corrupt"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_hint(
                        "run 'libra remote set-head <remote> --auto' or verify the local repository state",
                    )
                } else {
                    CliError::fatal(format!("failed to read remote HEAD for '{remote}'"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                        .with_hint("verify repository storage permissions and try again")
                }
            }
        }
    }
}

fn map_remote_head_error(remote: &str, source: branch::BranchStoreError) -> CloneError {
    CloneError::RemoteHeadState {
        remote: remote.to_string(),
        corrupt: matches!(source, branch::BranchStoreError::Corrupt { .. }),
    }
}

/// Map a `FetchError` from the discovery phase into a `CliError`.
fn map_discover_remote_error(source: fetch::FetchError) -> CliError {
    match &source {
        fetch::FetchError::InvalidRemoteSpec { kind, .. } => match kind {
            RemoteSpecErrorKind::MissingLocalRepo | RemoteSpecErrorKind::InvalidLocalRepo => {
                CliError::fatal(source.to_string())
                    .with_stable_code(StableErrorCode::RepoNotFound)
                    .with_hint("use a valid libra repository path or a reachable remote URL")
            }
            RemoteSpecErrorKind::MalformedUrl | RemoteSpecErrorKind::UnsupportedScheme => {
                CliError::command_usage(source.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint(
                        "check the clone URL or scheme, for example `https://`, `ssh`, or a local path",
                    )
            }
        },
        fetch::FetchError::UnsupportedLocalGitSha256 => fetch::map_unsupported_local_git_sha256(),
        fetch::FetchError::GitSourceConfig(error) => fetch::map_git_source_config_error(error),
        fetch::FetchError::ConfigRead { key, message } => {
            fetch::map_fetch_config_read_error(key, message, source.to_string())
        }
        fetch::FetchError::Discovery {
            source: git_error, ..
        } => match git_error {
            GitError::IOError(io_error)
                if let Some(config_error) = io_error.get_ref().and_then(|inner| {
                    inner.downcast_ref::<crate::internal::protocol::local_client::GitSourceConfigError>()
                }) =>
            {
                fetch::map_git_source_config_error(config_error)
            }
            GitError::UnAuthorized(_) => {
                CliError::fatal(format!("remote discovery failed: {source}"))
                    .with_stable_code(StableErrorCode::AuthPermissionDenied)
                    .with_hint("check SSH key / HTTP credentials and repository access rights")
            }
            GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) => {
                CliError::fatal(format!("remote discovery failed: {source}"))
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
            }
            GitError::NetworkError(detail)
                if crate::internal::protocol::is_protocol_v2_unsupported(detail) =>
            {
                CliError::fatal(format!("remote discovery failed: {source}"))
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
            GitError::IOError(error) if fetch::is_pkt_line_io_error(error) => {
                CliError::fatal(format!("remote discovery failed: {source}"))
                    .with_stable_code(StableErrorCode::NetworkProtocol)
                    .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
            }
            GitError::NetworkError(detail)
                if detail.starts_with(crate::internal::protocol::ssh_client::SSH_HOST_KEY_CHANGED_SIGNAL) =>
            {
                CliError::fatal("SSH host identity has changed")
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint(crate::internal::protocol::ssh_client::SSH_HOST_KEY_CHANGED_GUIDANCE)
            }
            GitError::NetworkError(detail)
                if detail.starts_with(crate::internal::protocol::ssh_client::SSH_HOST_KEY_UNCONFIRMED_SIGNAL) =>
            {
                CliError::fatal("SSH host key could not be verified")
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint(crate::internal::protocol::ssh_client::SSH_HOST_KEY_GUIDANCE)
            }
            GitError::NetworkError(_) => {
                CliError::fatal(format!("remote discovery failed: {source}"))
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint("check the remote host, DNS, VPN/proxy, and network connectivity")
            }
            GitError::IOError(_) => CliError::fatal(format!("remote discovery failed: {source}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check filesystem permissions and repository integrity"),
            _ => CliError::fatal(format!("remote discovery failed: {source}"))
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint(
                    "the remote did not complete discovery successfully; retry and inspect server/protocol settings",
                ),
        },
        _ => CliError::fatal(format!("remote discovery failed: {source}"))
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint(
                "the remote did not complete discovery successfully; retry and inspect server/protocol settings",
            ),
    }
}

/// Map a `FetchError` from the fetch phase into a `CliError`.
fn map_fetch_error(source: fetch::FetchError) -> CliError {
    match &source {
        fetch::FetchError::ObjectFormatMismatch { remote, local } => {
            let mut err = CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("the remote and local repository use different object formats");
            if matches!(local, git_internal::hash::HashKind::Blake3)
                || matches!(remote, git_internal::hash::HashKind::Blake3)
            {
                err = err.with_hint(
                    "BLAKE3 object format is a Libra extension; standard Git does not support blake3",
                );
            }
            err
        }
        fetch::FetchError::FetchObjects { source: error, .. }
            if crate::internal::protocol::is_missing_shallow_capability(error) =>
        {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("use a Git server that advertises shallow support")
        }
        fetch::FetchError::FetchObjects { source: error, .. }
            if crate::internal::protocol::is_shallow_advertisement_changed(error) =>
        {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry after the remote repository stops changing")
        }
        fetch::FetchError::FetchObjects { source: error, .. }
            if let Some(failure) =
                crate::internal::protocol::ssh_client::ssh_connection_failed(error) =>
        {
            CliError::fatal(failure.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint(failure.hint())
        }
        fetch::FetchError::FetchObjects { source: error, .. }
        | fetch::FetchError::PacketRead { source: error }
            if fetch::is_pkt_line_io_error(error) =>
        {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
        }
        fetch::FetchError::FetchObjects { .. } | fetch::FetchError::PacketRead { .. } => {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("network error during transfer; check connectivity and retry")
        }
        fetch::FetchError::RemoteSideband { .. } | fetch::FetchError::ChecksumMismatch => {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("the remote transfer failed or returned corrupted data; retry the clone")
        }
        fetch::FetchError::ShallowAdvertisementChanged { .. } => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("retry after the remote repository stops changing"),
        fetch::FetchError::InvalidShallowResponse { .. } => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("fix or deepen the remote shallow repository and retry"),
        fetch::FetchError::InvalidAdvertisedShallowBoundary { .. } =>
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("reduce advertised refs or fix and deepen the remote shallow repository"),
        fetch::FetchError::IncompleteFetchedHistory { .. } => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("retry the clone or use a Git server with consistent shallow history"),
        fetch::FetchError::UnsupportedShallowLocalLibra | fetch::FetchError::LocalState { .. } => {
            CliError::fatal(source.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(
                    "omit --depth for local Libra sources, or use a Git remote that negotiates \
                     shallow boundaries",
                )
        }
        fetch::FetchError::UnsupportedLocalGitSha256 => fetch::map_unsupported_local_git_sha256(),
        fetch::FetchError::GitSourceConfig(error) => fetch::map_git_source_config_error(error),
        fetch::FetchError::ConfigRead { key, message } => {
            fetch::map_fetch_config_read_error(key, message, source.to_string())
        }
        fetch::FetchError::RemoteBranchNotFound { .. } => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("the specified branch does not exist on the remote"),
        fetch::FetchError::TagObjectProbe { .. }
        | fetch::FetchError::StorageConfig { .. } => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::IoReadFailed),
        fetch::FetchError::LazyObjectProbe { source: probe, .. } => {
            fetch::map_lazy_object_probe_error(&source, probe)
        }
        fetch::FetchError::PartialCloneRollbackFailed {
            remote,
            written_keys,
            ..
        } => fetch::map_partial_clone_rollback_error(&source, remote, written_keys),
        _ => CliError::fatal(source.to_string())
            .with_stable_code(StableErrorCode::NetworkUnavailable)
            .with_hint("network error during transfer; check connectivity and retry"),
    }
}

/// Map a `RestoreError` from the checkout phase into a `CliError`.
fn map_checkout_error(source: RestoreError) -> CliError {
    match source {
        RestoreError::ResolveSource | RestoreError::ReferenceNotCommit => {
            CliError::fatal("working tree checkout target could not be resolved")
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("check that the fetched branch or commit exists on the remote and retry")
        }
        RestoreError::PathspecNotMatched(_) => {
            CliError::fatal("working tree checkout referenced a path that was not present")
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(
                    "the fetched tree is inconsistent; retry the clone or inspect the remote",
                )
        }
        RestoreError::ReadIndex
        | RestoreError::ReadObject
        | RestoreError::ReadWorktree
        | RestoreError::InvalidPathEncoding => {
            CliError::fatal("failed to read repository state while checking out the working tree")
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("verify repository permissions and integrity, then retry the clone")
        }
        RestoreError::WriteWorktree(detail) => {
            let message = if detail.is_empty() {
                "working tree checkout did not complete because files could not be written"
                    .to_string()
            } else {
                format!(
                    "working tree checkout did not complete because files could not be written: {detail}"
                )
            };
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_hint(
                    "check directory permissions, available disk space, and open-file limits, then retry",
                )
        }
        RestoreError::NonEmptyWorktreeDirectory(path) => CliError::fatal(format!(
            "working tree checkout refused to replace non-empty directory '{path}'"
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint("move or remove nested files before retrying the checkout"),
        RestoreError::SubmodulePathNotOwned(path) => CliError::fatal(format!(
            "working tree checkout refused to replace '{path}': Libra does not manage submodule content there"
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint("move that path aside before retrying the checkout"),
        RestoreError::LfsDownload => {
            CliError::fatal("checkout required downloading LFS content, but the transfer failed")
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity and LFS server credentials, then retry")
        }
        RestoreError::SymlinkUnsupported(path) => CliError::fatal(format!(
            "working tree checkout requires a symlink at '{path}', but this platform does not support it"
        ))
        .with_stable_code(StableErrorCode::Unsupported)
        .with_hint("retry on a platform with symlink support or disable checkout and inspect the tree"),
        // `clone` never resolves user revisions, so the locked-source guard
        // in `restore::run_restore` is unreachable here. Surface a fatal
        // diagnostic rather than panicking on the unreachable branch — keeps
        // the match exhaustive without burying the case.
        RestoreError::LockedSource(name) => CliError::fatal(format!(
            "internal error: clone checkout attempted to restore from locked branch '{name}'"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        RestoreError::LockedCurrentBranch(name) => CliError::fatal(format!(
            "internal error: clone checkout attempted to write worktree while on locked branch '{name}'"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        // `clone` builds its own RestoreArgs and never sets --pathspec-from-file,
        // so this is unreachable; surface it rather than panicking.
        RestoreError::PathspecFileRead(detail) => CliError::fatal(format!(
            "internal error: clone checkout reported a pathspec-file read failure: {detail}"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        // `clone` never restores conflict stages (it checks out a freshly fetched
        // tree with no unmerged index), so these are unreachable; surface rather
        // than panic.
        RestoreError::PathUnmerged(path) => CliError::fatal(format!(
            "internal error: clone checkout reported an unmerged path '{path}'"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        RestoreError::MissingStageVersion { path, stage } => CliError::fatal(format!(
            "internal error: clone checkout reported a missing conflict stage {stage} for '{path}'"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        // `clone` never passes `--merge`/`--conflict`, so this is unreachable;
        // surface rather than panic.
        RestoreError::UnsupportedConflictStyle(style) => CliError::fatal(format!(
            "internal error: clone checkout reported an unsupported conflict style '{style}'"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        RestoreError::InvalidPathspec(detail) => CliError::fatal(format!(
            "internal error: clone checkout reported an invalid pathspec: {detail}"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid),
        RestoreError::Storage(detail) => CliError::fatal(format!(
            "working tree checkout could not open object storage: {detail}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_hint("check permissions on the repository objects directory and retry"),
    }
}

fn map_local_branch_state_error(source: branch::BranchStoreError) -> CliError {
    match source {
        branch::BranchStoreError::AlreadyExists(name) => {
            CliError::fatal(format!("branch '{name}' already exists"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        branch::BranchStoreError::Query(detail) => {
            CliError::fatal(format!(
                "failed to inspect local branch state after fetch: {detail}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        }
        branch::BranchStoreError::Corrupt { .. } => {
            CliError::fatal(format!(
                "failed to inspect local branch state after fetch: {source}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        }
        branch::BranchStoreError::NotFound(name) => {
            CliError::fatal(format!(
                "failed to inspect local branch state after fetch: branch '{name}' not found"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
        }
        branch::BranchStoreError::Delete { name, detail } => CliError::fatal(format!(
            "failed to inspect local branch state after fetch: failed to delete branch '{name}': {detail}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed),
        // §C.13 LBR-CONFLICT-002.
        branch::BranchStoreError::CheckedOutElsewhere { .. } => CliError::fatal(format!(
            "failed to inspect local branch state after fetch: {source}"
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint(
            "the other worktree must switch away first; `libra worktree list` shows which one \
             holds it",
        ),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Whether the test-only hard-link fault seam is active (`LIBRA_TEST=1` plus
/// `LIBRA_TEST_CLONE_HARDLINK_FAIL=first`).
fn clone_hardlink_fault_injected() -> bool {
    std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var("LIBRA_TEST_CLONE_HARDLINK_FAIL")
            .map(|value| value == "first")
            .unwrap_or(false)
}

/// Replace the clone's object store with the local Libra source's store.
///
/// Git's local clone copies (or hard-links) the source object store verbatim
/// instead of re-packing it, so every source object file keeps its layout and,
/// on the same filesystem, its inode. `explicit_local` mirrors Git: with
/// `--local` a hard-link failure is fatal while the default local path falls
/// back to copying after the first failure. Symlinks anywhere in the source
/// object store are refused rather than followed.
fn adopt_local_objects(
    source_objects: &Path,
    dest_objects: &Path,
    explicit_local: bool,
    hardlink: bool,
) -> Result<(), String> {
    let mut files = Vec::new();
    collect_object_files(source_objects, source_objects, &mut files)?;
    if dest_objects.is_dir() {
        for entry in fs::read_dir(dest_objects)
            .map_err(|error| format!("could not read '{}': {error}", dest_objects.display()))?
        {
            let entry = entry
                .map_err(|error| format!("could not read '{}': {error}", dest_objects.display()))?;
            if entry.file_name() == "info" {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path)
                    .map_err(|error| format!("could not clear '{}': {error}", path.display()))?;
            } else {
                fs::remove_file(&path)
                    .map_err(|error| format!("could not clear '{}': {error}", path.display()))?;
            }
        }
    }
    let mut pending_fault = clone_hardlink_fault_injected();
    let mut fallback = !hardlink;
    for relative in files {
        let source_file = source_objects.join(&relative);
        let dest_file = dest_objects.join(&relative);
        if let Some(parent) = dest_file.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create '{}': {error}", parent.display()))?;
        }
        if fallback {
            fs::copy(&source_file, &dest_file)
                .map_err(|error| format!("could not copy '{}': {error}", source_file.display()))?;
            continue;
        }
        let link_result = if pending_fault {
            pending_fault = false;
            Err(io::Error::other("LIBRA_TEST_CLONE_HARDLINK_FAIL=first"))
        } else {
            fs::hard_link(&source_file, &dest_file)
        };
        match link_result {
            Ok(()) => {}
            Err(error) if explicit_local => {
                return Err(format!(
                    "could not hard-link '{}' to '{}': {error}",
                    dest_file.display(),
                    source_file.display()
                ));
            }
            Err(_) => {
                fallback = true;
                fs::copy(&source_file, &dest_file).map_err(|error| {
                    format!("could not copy '{}': {error}", source_file.display())
                })?;
            }
        }
    }
    Ok(())
}

fn collect_object_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("could not read '{}': {error}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("could not read '{}': {error}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect '{}': {error}", path.display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "refusing to follow a symlink in the source object store: {}",
                path.display()
            ));
        }
        if file_type.is_dir() {
            collect_object_files(root, &path, out)?;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| format!("unexpected object path '{}'", path.display()))?;
        if relative == Path::new("info").join("alternates") {
            continue;
        }
        out.push(relative.to_path_buf());
    }
    Ok(())
}

/// Rewrite relative `objects/info/alternates` entries to absolute paths, like
/// Git's `copy_alternates` (the clone must not resolve them against itself),
/// preserving and deduplicating any entries already registered in `dest_objects`.
fn rewrite_alternates_absolute(source_objects: &Path, dest_objects: &Path) -> Result<(), String> {
    let source = source_objects.join("info").join("alternates");
    let dest = dest_objects.join("info").join("alternates");
    let Ok(contents) = fs::read_to_string(&source) else {
        return Ok(());
    };
    let mut rewritten = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(existing) = fs::read_to_string(&dest) {
        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = util::normalize_canonical_path(
                fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed)),
            );
            if seen.insert(key) {
                rewritten.push(trimmed.to_string());
            }
        }
    }
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resolved = if Path::new(trimmed).is_absolute() {
            PathBuf::from(trimmed)
        } else {
            source_objects.join(trimmed)
        };
        let absolute =
            util::normalize_canonical_path(fs::canonicalize(&resolved).unwrap_or(resolved));
        if seen.insert(absolute.clone()) {
            rewritten.push(absolute.display().to_string());
        }
    }
    let mut body = rewritten.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create '{}': {error}", parent.display()))?;
    }
    fs::write(&dest, body)
        .map_err(|error| format!("could not rewrite '{}': {error}", dest.display()))
}

fn contains_initialized_repo(metadata_root: &Path) -> bool {
    REPO_MARKERS
        .iter()
        .any(|marker| metadata_root.join(marker).exists())
}

/// Initialize the vault for a Windows `--separate-git-dir` clone after the
/// metadata directory has been relocated. libvault's expiry worker keeps
/// `vault.db` open for the rest of the process, so it must not exist until
/// after `.libra` has been renamed.
#[cfg(windows)]
async fn initialize_deferred_vault(
    worktree: &Path,
    git_dir: &Path,
    original_dir: &Path,
) -> Result<(), CloneError> {
    let canonical_git_dir = git_dir
        .canonicalize()
        .unwrap_or_else(|_| git_dir.to_path_buf());
    // Vault credential writes resolve the repository from the worktree, whose
    // `.libra` is now a `gitdir:` pointer, so run from the destination and
    // restore the caller's directory on every path.
    env::set_current_dir(worktree).map_err(|source| CloneError::ChangeDirectory {
        path: worktree.to_path_buf(),
        source,
    })?;
    let database_path = canonical_git_dir.join(util::DATABASE);
    let vault_result = command::init::init_vault_for_repo(&canonical_git_dir, &database_path).await;
    let restore_result =
        env::set_current_dir(original_dir).map_err(|source| CloneError::RestoreDirectory {
            path: original_dir.to_path_buf(),
            source,
        });
    match (vault_result, restore_result) {
        (Err(source), _) => Err(CloneError::InitializeRepository { source }),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

/// Move a freshly cloned `.libra` storage directory to `git_dir` and leave a
/// `gitdir:` pointer file in its place (`git clone --separate-git-dir`).
///
/// The clone itself always keeps the metadata inside the worktree, so the
/// initial checkout never depends on pointer discovery. `git_dir` must be
/// absent or an empty directory; on failure the metadata is put back so the
/// destination is never left half-relocated.
async fn relocate_libra_dir(worktree: &Path, git_dir: &Path) -> Result<(), String> {
    let storage = worktree.join(util::ROOT_DIR);
    if !storage.is_dir() {
        return Err(format!(
            "expected repository metadata at '{}' after cloning",
            storage.display()
        ));
    }
    ensure_disjoint_relocation_paths(&storage, git_dir).map_err(|error| error.to_string())?;
    if git_dir.exists() {
        if !git_dir.is_dir() || !util::is_empty_dir(git_dir) {
            return Err(format!(
                "separate git dir '{}' already exists and is not an empty directory",
                git_dir.display()
            ));
        }
        fs::remove_dir(git_dir).map_err(|error| {
            format!(
                "could not use '{}' as the separate git dir: {error}",
                git_dir.display()
            )
        })?;
    }
    if let Some(parent) = git_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create '{}': {error}", parent.display()))?;
    }

    db::close_cached_db_conn_instances_under_dir(&storage)
        .await
        .map_err(|error| {
            format!(
                "could not close cached database handles in '{}' before relocating metadata: {error}",
                storage.display()
            )
        })?;
    // The in-process beneath cache may pin `.libra` itself (index reads open
    // its parent directory), and that pin deliberately omits delete sharing.
    crate::utils::beneath::clear_cached_root();

    match fs::rename(&storage, git_dir) {
        Ok(()) => {}
        Err(rename_error) => {
            copy_dir_recursive(&storage, git_dir).map_err(|copy_error| {
                format!(
                    "could not move '{}' to '{}': rename failed ({rename_error}); copy failed ({copy_error})",
                    storage.display(),
                    git_dir.display()
                )
            })?;
            crate::utils::beneath::clear_cached_root();
            fs::remove_dir_all(&storage).map_err(|error| {
                format!(
                    "copied metadata to '{}' but could not remove '{}': {error}",
                    git_dir.display(),
                    storage.display()
                )
            })?;
        }
    }

    let canonical_git_dir = git_dir
        .canonicalize()
        .map(util::normalize_canonical_path)
        .unwrap_or_else(|_| git_dir.to_path_buf());
    let pointer = format!("gitdir: {}\n", canonical_git_dir.display());
    if let Err(error) = fs::write(&storage, pointer) {
        // Put the metadata back so a failed clone is not left half-relocated.
        let _ = db::close_cached_db_conn_instances_under_dir(git_dir).await;
        crate::utils::beneath::clear_cached_root();
        let _ = crate::utils::atomic_write::remove_file_allow_readonly(&storage);
        if let Err(restore_error) = fs::rename(git_dir, &storage) {
            return Err(format!(
                "could not write the '{}' pointer file: {error}; additionally could not restore metadata from '{}' to '{}': {restore_error}",
                storage.display(),
                git_dir.display(),
                storage.display()
            ));
        }
        return Err(format!(
            "could not write the '{}' pointer file: {error}",
            storage.display()
        ));
    }

    // CFP-07 (#740 / TC-2194): persist `core.worktree` in the relocated config
    // store on both SQLite and pure-Redb so commands invoked from the separate
    // gitdir or via `GIT_DIR` resolve back to the worktree cleanly.
    let canonical_worktree = worktree
        .canonicalize()
        .map(util::normalize_canonical_path)
        .unwrap_or_else(|_| worktree.to_path_buf());
    if let Err(error) = crate::internal::gitmodules::set_storage_config(
        &canonical_git_dir,
        "core.worktree",
        &canonical_worktree.to_string_lossy(),
    )
    .await
    {
        // set_storage_config may have cached a relocated SQLite pool. Close it
        // and put the metadata back so the failed clone leaves no half-moved
        // repository behind.
        let _ = db::close_cached_db_conn_instances_under_dir(git_dir).await;
        crate::utils::beneath::clear_cached_root();
        let _ = crate::utils::atomic_write::remove_file_allow_readonly(&storage);
        let restore = fs::rename(git_dir, &storage).map_err(|restore_error| {
            format!(
                "could not record core.worktree in relocated config: {error}; additionally could not restore metadata from '{}' to '{}': {restore_error}",
                git_dir.display(),
                storage.display()
            )
        });
        restore?;
        return Err(format!(
            "could not record core.worktree in relocated config: {error}"
        ));
    }
    Ok(())
}

/// Resolve a relocation path that may not exist yet by canonicalizing the
/// deepest existing ancestor (resolving symlinks) and normalizing remaining
/// components. Rejects dangling symlinks and non-directory intermediates.
fn resolve_relocation_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    #[cfg(windows)]
    let absolute = util::normalize_abs_path(&absolute);
    let mut resolved = PathBuf::new();
    let mut missing = Vec::<std::ffi::OsString>::new();
    let mut components = absolute.components().peekable();
    while let Some(component) = components.next() {
        match component {
            std::path::Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            std::path::Component::RootDir => resolved.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if missing.pop().is_none() {
                    resolved.pop();
                }
            }
            std::path::Component::Normal(name) => {
                if !missing.is_empty() {
                    missing.push(name.to_os_string());
                    continue;
                }
                let candidate = resolved.join(name);
                match fs::canonicalize(&candidate) {
                    Ok(real) => {
                        if components.peek().is_some() && !fs::metadata(&real)?.is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::NotADirectory,
                                format!(
                                    "path component '{}' is not a directory",
                                    candidate.display()
                                ),
                            ));
                        }
                        resolved = real;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match fs::symlink_metadata(&candidate) {
                            Err(missing_error)
                                if missing_error.kind() == io::ErrorKind::NotFound =>
                            {
                                missing.push(name.to_os_string());
                            }
                            Err(other) => return Err(other),
                            Ok(_) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    format!(
                                        "cannot resolve path through dangling symlink '{}'",
                                        candidate.display()
                                    ),
                                ));
                            }
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    for name in missing {
        resolved.push(name);
    }
    Ok(resolved)
}

fn ensure_disjoint_relocation_paths(src: &Path, dst: &Path) -> io::Result<()> {
    let canon_src = if src.exists() {
        fs::canonicalize(src)?
    } else {
        resolve_relocation_path(src)?
    };
    let canon_dst = resolve_relocation_path(dst)?;
    if canon_dst == canon_src {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot be the same as source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    if canon_dst.starts_with(&canon_src) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot be nested inside source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    if canon_src.starts_with(&canon_dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--separate-git-dir '{}' cannot contain source metadata directory '{}'",
                canon_dst.display(),
                canon_src.display()
            ),
        ));
    }
    Ok(())
}

/// Recursive directory copy used when the metadata cannot be renamed across
/// filesystems (symlinks, including `objects/info/alternates`, are recreated
/// without following them, and special files are rejected fail-closed).
fn copy_dir_recursive(from: &Path, to: &Path) -> io::Result<()> {
    ensure_disjoint_relocation_paths(from, to)?;
    copy_dir_recursive_inner(from, to)
}

fn copy_dir_recursive_inner(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let src_path = entry.path();
        let target = to.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let link = fs::read_link(&src_path)?;
                std::os::unix::fs::symlink(&link, &target)?;
            }
            #[cfg(not(unix))]
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "refusing to follow symlink '{}' during metadata relocation on this platform",
                        src_path.display()
                    ),
                ));
            }
        } else if file_type.is_dir() {
            copy_dir_recursive_inner(&src_path, &target)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &target)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to copy special file '{}' during metadata relocation",
                    src_path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Custom validation function, ensuring depth >= 1
fn validate_depth(s: &str) -> Result<usize, String> {
    s.parse::<usize>()
        .map_err(|_| "DEPTH must be a valid integer".to_string())
        .and_then(|val| {
            if val >= 1 {
                Ok(val)
            } else {
                Err("DEPTH must be greater than or equal to 1".to_string())
            }
        })
}

fn display_home_relative(path: &str) -> String {
    let Some(home) = crate::utils::util::home_dir() else {
        return path.to_string();
    };
    let home = home.to_string_lossy().to_string();
    if let Some(rest) = path.strip_prefix(&home) {
        return format!("~{rest}");
    }
    path.to_string()
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

/// Attempt to clean up a failed clone. Returns a warning string if cleanup
/// itself fails, so the caller can surface it via `CliError.hints`.
/// Validate a `-o`/`--origin` remote name before it is interpolated into config
/// keys and `refs/remotes/<name>/*` refs. The name must satisfy Git's
/// check-ref-format rules for the `refs/remotes/<name>/HEAD` ref it will form;
/// otherwise a usage error (exit 129) is returned.
fn validate_remote_name(name: &str) -> CliResult<()> {
    if name.is_empty() || name.len() > 255 || !is_valid_remote_ref_format(name) {
        return Err(
            CliError::command_usage(format!("invalid remote name '{name}'"))
                .with_hint("use a plain remote name such as 'origin' or 'upstream'"),
        );
    }
    Ok(())
}

/// Apply Git's `check-ref-format` rules to the ref a remote name would create
/// (`refs/remotes/<name>/HEAD`): reject empty components, leading-dot or
/// `.lock`-suffixed components, `..`/`//`/`@{`, trailing `/` or `.`, and the
/// disallowed bytes (control/whitespace and ``: \ ~ ^ ? * [``).
fn is_valid_remote_ref_format(name: &str) -> bool {
    let candidate = format!("refs/remotes/{name}/HEAD");
    let Some(short) = candidate.strip_prefix("refs/") else {
        return false;
    };
    if short.starts_with('/')
        || short.ends_with('/')
        || short.ends_with('.')
        || short.ends_with(".lock")
        || short.contains("//")
        || short.contains("..")
        || short.contains("@{")
    {
        return false;
    }
    if short.split('/').any(|component| {
        component.is_empty() || component.starts_with('.') || component.ends_with(".lock")
    }) {
        return false;
    }
    !short.chars().any(|c| {
        c.is_ascii_control()
            || c.is_whitespace()
            || matches!(c, ':' | '\\' | '~' | '^' | '?' | '*' | '[')
    })
}

async fn cleanup_failed_clone(local_path: &Path, created_by_clone: bool) -> Option<String> {
    let close_error = db::close_cached_db_conn_instances_under_dir(local_path)
        .await
        .err();
    #[cfg(windows)]
    crate::internal::vault::close_vault_backends_under_dir(local_path).await;
    crate::utils::beneath::clear_cached_root();
    #[cfg(windows)]
    crate::command::status_io_worker::shutdown_idle_helpers();
    let cleanup_result = if created_by_clone {
        fs::remove_dir_all(local_path)
    } else {
        clear_directory_contents(local_path)
    };

    match (cleanup_result, close_error) {
        (Ok(()), None) => None,
        (Ok(()), Some(close_error)) => {
            let warning = format!(
                "warning: cached SQLite handles beneath '{}' could not be closed during clone cleanup: {}",
                local_path.display(),
                close_error
            );
            tracing::error!("{}", warning);
            Some(warning)
        }
        (Err(error), close_error) => {
            let close_detail = close_error
                .map(|close_error| {
                    format!("; cached SQLite handles could not be closed: {close_error}")
                })
                .unwrap_or_default();
            let warning = format!(
                "warning: failed to clean up '{}': {}{}",
                local_path.display(),
                error,
                close_detail
            );
            tracing::error!("{}", warning);
            Some(warning)
        }
    }
}

fn clear_directory_contents(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Context propagated from a superproject `clone --recurse-submodules` down
/// into nested `clone::execute_safe` invocations made by
/// `command::submodule::run_clone_recurse_submodules`.
#[derive(Debug, Clone)]
struct CloneSubmodulePropagation {
    super_workdir: PathBuf,
    filter_specs: Vec<String>,
    force_no_local: bool,
    reference_roots: Vec<PathBuf>,
    dissociate: bool,
}

tokio::task_local! {
    static CLONE_SUBMODULE_PROPAGATION: CloneSubmodulePropagation;
}

fn parse_git_bool_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

fn apply_submodule_clone_propagation(args: &mut CloneArgs, original_dir: &Path) {
    let _ = CLONE_SUBMODULE_PROPAGATION.try_with(|prop| {
        if !prop.filter_specs.is_empty() && args.filter.is_empty() {
            args.filter = prop.filter_specs.clone();
            if prop.force_no_local {
                args.no_local = true;
            }
        }
        if prop.dissociate {
            args.dissociate = true;
        }
        if !prop.reference_roots.is_empty()
            && args.reference.is_empty()
            && args.reference_if_able.is_empty()
            && let Some(raw_dest) = args.local_path.as_deref()
        {
            let dest_path = {
                let p = PathBuf::from(raw_dest);
                if p.is_absolute() {
                    p
                } else {
                    original_dir.join(p)
                }
            };
            let rel_path = dest_path
                .strip_prefix(&prop.super_workdir)
                .ok()
                .map(Path::to_path_buf)
                .or_else(|| {
                    let canon_super = fs::canonicalize(&prop.super_workdir).ok()?;
                    let parent = dest_path.parent()?;
                    let file_name = dest_path.file_name()?;
                    let canon_parent = fs::canonicalize(parent).ok()?;
                    canon_parent
                        .join(file_name)
                        .strip_prefix(&canon_super)
                        .ok()
                        .map(Path::to_path_buf)
                });
            if let Some(rel_sub) = rel_path {
                for ref_root in &prop.reference_roots {
                    let direct_candidate = ref_root.join(&rel_sub);
                    if resolve_reference_objects_dir(&direct_candidate).is_some() {
                        args.reference_if_able
                            .push(direct_candidate.to_string_lossy().into_owned());
                        continue;
                    }
                    if let Some(ref_gitdir) = util::resolve_repo_gitdir(ref_root) {
                        let modules_candidate = ref_gitdir.join("modules").join(&rel_sub);
                        if resolve_reference_objects_dir(&modules_candidate).is_some() {
                            args.reference_if_able
                                .push(modules_candidate.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

pub async fn execute(args: CloneArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Creates the destination repository layout and object storage.
/// - Fetches objects from the remote URL and writes refs/config.
/// - Checks out the working tree for non-bare clones.
/// - Restores the original process working directory after success or failure.
/// - May remove the partially created destination when clone cleanup is needed.
///
/// # Errors
/// Returns [`CliError`] when destination validation fails, remote negotiation or
/// object transfer fails, refs/config cannot be written, checkout fails, cleanup
/// fails, or the original working directory cannot be restored.
///
/// This is the **rendering layer**: it calls `execute_clone()` to get a
/// `CloneOutput` and then renders it according to the `OutputConfig`.
pub async fn execute_safe(mut args: CloneArgs, output: &OutputConfig) -> CliResult<()> {
    Box::pin(async move {
        // `-o`/`--origin` becomes a config key and a `refs/remotes/<name>/*` ref
        // component, so reject invalid names up front (before touching the
        // filesystem) rather than writing a malformed key/ref.
        if let Some(name) = &args.origin {
            validate_remote_name(name)?;
        }

        // `--mirror` implies `--bare`: the mirror is a bare repository whose refs
        // mirror the source. Set it before dispatch so every bare-aware code path
        // (layout, no checkout, cloud rejection) treats a mirror as bare.
        if args.mirror {
            args.bare = true;
        }

        let original_dir = util::cur_dir();
        apply_submodule_clone_propagation(&mut args, &original_dir);
        // §C.4.2: same as `init` — the target repository does not exist yet, and
        // clone creates it, enters it and checks out INSIDE it. A pin from an
        // enclosing repository would send the checkout's index write there.
        let scope = crate::internal::worktree_scope::WorktreeScope::unpinned();
        let (result, cleanup_warning) = execute_clone(&args, &original_dir, output).await;
        drop(scope);

        // Always restore the working directory.
        if env::current_dir().ok().as_ref() != Some(&original_dir) {
            #[cfg(test)]
            let _cwd_lock = crate::utils::test::cwd_lock_guard();
            env::set_current_dir(&original_dir).map_err(|source| {
                CliError::from(CloneError::RestoreDirectory {
                    path: original_dir.clone(),
                    source,
                })
            })?;
        }

        match result {
            Ok(clone_output) => render_clone_result(&clone_output, output),
            Err(error) => {
                let mut cli_error = CliError::from(error);
                if let Some(warning) = cleanup_warning {
                    cli_error = cli_error.with_priority_hint(warning);
                }
                Err(cli_error)
            }
        }
    })
    .await
}

/// Render the successful clone result to stdout / stderr.
fn render_clone_result(result: &CloneOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("clone", result, output);
    }
    // Git still prints local-clone ignore warnings under `--quiet`.
    for w in &result.warnings {
        eprintln!("warning: {w}");
    }
    if output.quiet {
        return Ok(());
    }

    // Human-readable success summary on stdout.
    if result.bare {
        println!("Cloned into bare repository '{}'", result.path);
    } else {
        // Show just the directory name, not the full path.
        let display_path = Path::new(&result.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&result.path);
        println!("Cloned into '{display_path}'");
    }
    println!("  remote: {} → {}", result.remote_name, result.remote_url);
    if let Some(branch) = &result.branch {
        println!("  branch: {branch}");
    }
    println!(
        "  signing: {}",
        if result.vault_signing {
            "enabled"
        } else {
            "disabled"
        }
    );

    // SSH key tip.
    if let Some(key_path) = &result.ssh_key_detected {
        println!();
        println!(
            "Tip: using existing SSH key at {}",
            display_home_relative(key_path)
        );
    }

    // .gitignore → .libraignore conversion tip.
    if !result.gitignore_converted.is_empty() {
        println!();
        let n = result.gitignore_converted.len();
        let plural = if n == 1 { "" } else { "s" };
        println!(
            "Tip: {n} .gitignore file{plural} converted to .libraignore — \
             run 'libra add .libraignore' (or 'libra add -A') to track them, \
             then 'libra commit' to record the change."
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Execution layer — produces CloneOutput, no rendering
// ---------------------------------------------------------------------------

/// Returns `(result, cleanup_warning)`. The cleanup warning is `Some` only
/// when the clone fails **and** the subsequent directory cleanup also fails.
async fn execute_clone(
    args: &CloneArgs,
    original_dir: &Path,
    output: &OutputConfig,
) -> (Result<CloneOutput, CloneError>, Option<String>) {
    match crate::internal::protocol::packet_trace::with_trace_context(
        "clone",
        original_dir,
        execute_clone_inner(args, original_dir, output),
    )
    .await
    {
        Ok(clone_output) => (Ok(clone_output), None),
        Err((error, cleanup_warning)) => (Err(error), cleanup_warning),
    }
}

/// Inner implementation that returns an error tuple containing the clone error
/// and an optional cleanup warning.
#[allow(clippy::result_large_err)]
async fn execute_clone_inner(
    args: &CloneArgs,
    original_dir: &Path,
    output: &OutputConfig,
) -> Result<CloneOutput, (CloneError, Option<String>)> {
    if args.also_filter_submodules && !args.no_also_filter_submodules {
        if args.filter.is_empty() {
            return Err((
                CloneError::SetupFailed {
                    message: "the option '--also-filter-submodules' requires '--filter'"
                        .to_string(),
                },
                None,
            ));
        }
        if args.recurse_submodules.is_none() || args.no_recurse_submodules {
            return Err((
                CloneError::SetupFailed {
                    message:
                        "the option '--also-filter-submodules' requires '--recurse-submodules'"
                            .to_string(),
                },
                None,
            ));
        }
    }

    if args.bundle_uri.is_some()
        && (args.depth.is_some()
            || args.shallow_since.is_some()
            || !args.shallow_exclude.is_empty())
    {
        return Err((CloneError::BundleUriWithShallow, None));
    }

    if is_removed_publish_restore_source(&args.remote_repo) {
        return Err((CloneError::RemovedPublishRestoreSource, None));
    }

    // `--separate-git-dir` relocates the metadata after the initial checkout and
    // leaves a `gitdir:` pointer behind, so a bare or mirror clone (which has no
    // working tree) is refused up front, before anything is created.
    if args.separate_git_dir.is_some() && (args.bare || args.mirror) {
        return Err((CloneError::SeparateGitDirWithBare, None));
    }

    // CFP-13 (#750): accept `files`, `reftable`, `sqlite`, and `redb`; reject
    // unknown formats before creating the destination directory (`TC-0639`).
    if let Some(format) = args.ref_storage_format.as_deref()
        && crate::internal::ref_storage_format::RefStorageFormat::parse(
            format,
            crate::internal::ref_storage_format::RefStorageFormatSource::CloneCli,
        )
        .is_err()
    {
        return Err((
            CloneError::UnknownRefStorageFormat {
                format: format.to_string(),
            },
            None,
        ));
    }

    let mut object_filter = match normalize_clone_filter(&args.filter) {
        Ok(filter) => filter,
        Err(error) => return Err((error, None)),
    };

    let resolved_reference_objects = match resolve_clone_reference_objects(args, original_dir) {
        Ok(objects) => objects,
        Err(error) => return Err((error, None)),
    };

    let mut remote_repo = args.remote_repo.clone();
    if !remote_repo.ends_with('/') {
        remote_repo.push('/');
    }

    // --- Step 1: Resolve local path ---
    let local_path = match &args.local_path {
        Some(path) => path.clone(),
        None => {
            let repo_name = inferred_clone_destination(&args.remote_repo, args.bare)
                .ok_or((CloneError::CannotInferDestination, None))?;
            original_dir.join(repo_name).to_string_lossy().into_owned()
        }
    };

    let local_path = PathBuf::from(&local_path);
    let local_path = if local_path.is_absolute() {
        local_path
    } else {
        original_dir.join(&local_path)
    };
    let metadata_root = if args.bare {
        local_path.clone()
    } else {
        local_path.join(util::ROOT_DIR)
    };

    if let Some(raw_git_dir) = args.separate_git_dir.as_deref() {
        let candidate_git_dir = {
            let path = PathBuf::from(raw_git_dir);
            if path.is_absolute() {
                path
            } else {
                original_dir.join(path)
            }
        };
        if let Err(error) = ensure_disjoint_relocation_paths(&metadata_root, &candidate_git_dir) {
            return Err((
                CloneError::SeparateGitDirFailed {
                    message: error.to_string(),
                },
                None,
            ));
        }
    }

    if crate::internal::protocol::mega2_traces::is_traces_locator_url(&args.remote_repo) {
        return Err((CloneError::TracesLocatorRefused, None));
    }

    // --- Step 2: Remote discovery ---
    if !output.quiet && !output.is_json() {
        eprintln!(
            "Connecting to {} ...",
            crate::utils::redact::redact_url_credentials(&args.remote_repo)
        );
    }

    if let Some(raw_up) = args.upload_pack.as_deref()
        && raw_up.trim().is_empty()
    {
        return Err((
            CloneError::SetupFailed {
                message: "upload-pack command cannot be empty".to_string(),
            },
            None,
        ));
    }

    let host_key_confirmation =
        crate::internal::protocol::ssh_client::host_key_confirmation_for_output(output);
    let (remote_client, discovery) =
        fetch::discover_remote_with_name_and_confirmation_and_upload_pack(
            &remote_repo,
            None,
            host_key_confirmation,
            args.upload_pack.as_deref(),
        )
        .await
        .map_err(|source| (CloneError::DiscoverRemote { source }, None))?;

    // `--filter=sparse:oid=<rev>:<path>` (standalone or inside `combine:`) is
    // validated against local Libra and Git sources before the destination
    // exists, like Git's `list-objects-filter` setup (`CFP-11`).
    if let Some(filter) = object_filter.as_mut()
        && let Err(error) = populate_sparse_oid_filters(filter, &remote_client, &discovery)
    {
        return Err((error, None));
    }

    // Inspect a local Git/Libra source's shallow metadata before creating the
    // dest so `--reject-shallow` and corrupt metadata leave no partial clone behind.
    if !discovery.shallow_boundaries.is_empty() && args.reject_shallow {
        return Err((CloneError::RejectShallow, None));
    }
    match inspect_local_git_shallow(&remote_client) {
        Ok(set) if !set.oids().is_empty() && args.reject_shallow => {
            return Err((CloneError::RejectShallow, None));
        }
        Err(source) => return Err((CloneError::SourceShallow { source }, None)),
        _ => {}
    }

    // Validate `--revision=<ref-or-oid>` before creating the destination
    // directory so a missing revision fails cleanly with no leftover directory.
    let resolved_revision_oid = match args.revision.as_deref() {
        Some(revision) => match resolve_clone_revision(revision, &remote_client, &discovery) {
            Ok(oid) => Some(oid),
            Err(error) => return Err((error, None)),
        },
        None => None,
    };

    // --- Step 3: Destination pre-checks ---
    if metadata_root.exists() && contains_initialized_repo(&metadata_root) {
        return Err((
            CloneError::DestinationAlreadyRepo {
                path: local_path.clone(),
            },
            None,
        ));
    }
    if local_path.exists() && !util::is_empty_dir(&local_path) {
        return Err((
            CloneError::DestinationExistsNonEmpty {
                path: local_path.clone(),
            },
            None,
        ));
    }

    let created_by_clone = if local_path.exists() {
        false
    } else {
        fs::create_dir_all(&local_path).map_err(|source| {
            (
                CloneError::CreateDestinationFailed {
                    path: local_path.clone(),
                    source,
                },
                None,
            )
        })?;
        true
    };

    // --- Pre-check: specified branch or tag exists on remote (ADR-CLN-02) ---
    if let Some(branch) = &args.branch {
        let found = if args.mirror {
            fetch::remote_has_branch(&discovery.refs, branch)
        } else {
            resolve_clone_branch_arg(&discovery, branch).is_some()
        };
        if !found {
            if env::current_dir().ok().as_deref() != Some(original_dir) {
                #[cfg(test)]
                let _cwd_lock = crate::utils::test::cwd_lock_guard();
                let _ = env::set_current_dir(original_dir);
            }
            let cleanup_warning = cleanup_failed_clone(&local_path, created_by_clone).await;
            return Err((
                CloneError::RemoteBranchNotFound {
                    branch: branch.clone(),
                    remote: args.origin.clone().unwrap_or_else(|| "origin".to_string()),
                },
                cleanup_warning,
            ));
        }
    }

    // --- Step 4–7: clone into destination ---
    let remote_url = fetch::normalize_remote_url(&remote_repo, &remote_client);

    match clone_into_destination(
        args,
        &remote_url,
        &remote_client,
        &discovery,
        &local_path,
        original_dir,
        output,
        object_filter,
        resolved_revision_oid,
        &resolved_reference_objects,
    )
    .await
    {
        Ok(clone_output) => {
            crate::storage::capture_witness::observe_async(&local_path, None, "clone-finalized")
                .await
                .map_err(|source| {
                    (
                        CloneError::InitializeRepository {
                            source: command::init::InitError::Io(source),
                        },
                        None,
                    )
                })?;
            Ok(clone_output)
        }
        Err(error) => {
            if env::current_dir().ok().as_deref() != Some(original_dir) {
                #[cfg(test)]
                let _cwd_lock = crate::utils::test::cwd_lock_guard();
                let _ = env::set_current_dir(original_dir);
            }
            let cleanup_warning = cleanup_failed_clone(&local_path, created_by_clone).await;
            Err((error, cleanup_warning))
        }
    }
}

fn clone_config_local_target() -> LocalIdentityTarget<'static> {
    if util::try_get_storage_path(None).is_ok() {
        LocalIdentityTarget::CurrentRepo
    } else {
        LocalIdentityTarget::None
    }
}

fn is_removed_publish_restore_source(input: &str) -> bool {
    // Split the retired scheme so the RC-34 zero-hit guard does not match a
    // contiguous token in this file.
    let scheme = concat!("libra", "+", "cloud");
    input
        .split_once("://")
        .is_some_and(|(found, _)| found.eq_ignore_ascii_case(scheme))
}

fn sparse_include_pattern(path: &str) -> String {
    let mut pattern = String::with_capacity(path.len() + 1);
    pattern.push('/');
    for ch in path.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern
}

/// Apply `clone --deps-of` (lore.md 3.2): after the full, commit-safe checkout,
/// scope the repo's sparse VIEW to the forward dependency closure of the
/// requested roots and persist the `remote.<name>.fetchNotesDeps` opt-in so later
/// pulls keep the graph fresh. Returns human-readable warnings and NEVER fails
/// the clone (the working tree is already fully materialized). Assumes the cwd is
/// the freshly-cloned repo.
async fn apply_deps_of_view(
    args: &CloneArgs,
    remote_name: &str,
    remote_client: &fetch::RemoteClient,
) -> Vec<String> {
    if args.deps_of.is_empty() {
        return Vec::new();
    }
    let mut warnings = Vec::new();

    // Honest: objects are never wire-filtered and the whole tree is on disk.
    warnings.push(
        "--deps-of narrows the checkout VIEW only; the full object set was still downloaded \
         (Libra has no partial-clone) and the whole tree remains on disk (disk narrowing is \
         deferred — see _compatibility.md D18)"
            .to_string(),
    );

    // A network or foreign-Git remote cannot travel the dependency graph in v1
    // (D17) — the fetch already warned. Refuse to set a misleadingly-narrow view
    // and keep the full clone.
    let remote_can_travel = matches!(
        remote_client,
        fetch::RemoteClient::Local(c) if c.is_libra_source()
    );
    if !remote_can_travel {
        warnings.push(
            "--deps-of: this remote cannot travel the dependency graph yet (only a local Libra \
             source can — see _compatibility.md D17); performed a full clone WITHOUT dependency \
             scoping"
                .to_string(),
        );
        return warnings;
    }

    // Normalize the roots; a bad root is warned + skipped, never fatal.
    let mut roots: Vec<String> = Vec::new();
    for raw in &args.deps_of {
        match crate::internal::deps::normalize_edge_path(raw) {
            Ok(p) => roots.push(p),
            Err(e) => warnings.push(format!("--deps-of: ignoring invalid root '{raw}': {e}")),
        }
    }
    if roots.is_empty() {
        warnings.push(
            "--deps-of: no valid root paths; left the working tree fully checked out with no \
             dependency scoping"
                .to_string(),
        );
        return warnings;
    }

    // Optional --deps-of resume hint: this function's contract keeps the
    // already-complete full checkout successful when only this hint fails.
    let _ = clone_config_set(
        &format!("remote.{remote_name}.fetchNotesDeps"),
        "true",
        false,
    )
    .await;

    // Compute the forward transitive closure at the just-checked-out HEAD.
    let closure = match crate::internal::deps::DependencyStore::transitive_closure(
        "HEAD",
        &roots,
        crate::internal::deps::Direction::Forward,
        args.deps_depth_limit,
    )
    .await
    {
        Ok(closure) => closure,
        Err(e) => {
            warnings.push(format!(
                "--deps-of: could not compute the dependency closure (left full checkout): {e}"
            ));
            return warnings;
        }
    };

    if closure.reachable.len() == roots.len() {
        warnings.push(
            "--deps-of: no dependency edges were declared for the given root(s) at HEAD; scoped \
             the view to the root(s) only"
                .to_string(),
        );
    }

    // Persist the closure as the sparse VIEW (anchored + glob-escaped patterns so
    // ls-files/status/diff scope EXACTLY to the closure files).
    let patterns: Vec<String> = closure
        .reachable
        .iter()
        .map(|p| sparse_include_pattern(p))
        .collect();
    // A fresh clone has exactly one (main) worktree — the deps-of view
    // belongs to the main scope by construction (W1 §C.4.1.1).
    if let Err(e) = crate::internal::sparse::SparseViewStore::replace(
        &crate::internal::worktree_scope::WorktreeScope::Main,
        &patterns,
    )
    .await
    {
        warnings.push(format!(
            "--deps-of: computed the dependency closure but could not set the sparse view: {e}"
        ));
    }

    warnings
}

// Clone setup mirrors Git's option surface; the parameters are already grouped
// by the caller.
#[allow(clippy::too_many_arguments)]
async fn clone_into_destination(
    args: &CloneArgs,
    remote_url: &str,
    remote_client: &fetch::RemoteClient,
    discovery: &DiscoveryResult,
    local_path: &Path,
    original_dir: &Path,
    output: &OutputConfig,
    object_filter: Option<ObjectFilter>,
    resolved_revision_oid: Option<git_internal::hash::ObjectHash>,
    resolved_reference_objects: &[PathBuf],
) -> Result<CloneOutput, CloneError> {
    // `--separate-git-dir` is resolved against the caller's directory; the
    // metadata move itself happens after the initial checkout below.
    let separate_git_dir = args.separate_git_dir.as_deref().map(|dir| {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            path
        } else {
            original_dir.join(path)
        }
    });

    // libvault's lease-expiry worker keeps its SQLite pool open until process
    // exit. Windows cannot rename a directory that contains an open handle, so
    // a `--separate-git-dir` clone defers vault initialization until after the
    // metadata directory has been moved into place.
    #[cfg(windows)]
    let defer_vault = separate_git_dir.is_some();
    #[cfg(not(windows))]
    let defer_vault = false;

    // lore.md 2.11: resolve the effective `--shared`, `clone.filterSubmodules`,
    // and `transfer.bundleURI` decisions BEFORE cwd changes into the new (empty)
    // clone — a per-repo or global config in the caller context should count.
    let config_shared = crate::internal::config::read_cascaded_config_value(
        clone_config_local_target(),
        "clone.shared",
    )
    .await
    .ok()
    .flatten()
    .and_then(|v| parse_git_bool_value(&v))
    .unwrap_or(false);
    let effective_shared = !args.dissociate && !args.no_shared && (args.shared || config_shared);
    let cascaded_filter_submodules = crate::internal::config::read_cascaded_config_value(
        clone_config_local_target(),
        "clone.filterSubmodules",
    )
    .await
    .ok()
    .flatten()
    .and_then(|v| parse_git_bool_value(&v))
    .unwrap_or(false);
    let cascaded_transfer_bundle_uri = crate::internal::config::read_cascaded_config_value(
        clone_config_local_target(),
        "transfer.bundleURI",
    )
    .await
    .ok()
    .flatten()
    .and_then(|v| parse_git_bool_value(&v))
    .unwrap_or(false);

    #[cfg(test)]
    let _cwd_lock = crate::utils::test::cwd_lock_guard();
    env::set_current_dir(local_path).map_err(|source| CloneError::ChangeDirectory {
        path: local_path.to_path_buf(),
        source,
    })?;

    let object_format = crate::internal::object_format::as_str(discovery.hash_kind).to_string();

    // --- Step 4: Initialize repository ---
    if !output.quiet && !output.is_json() {
        eprintln!("Initializing repository ...");
    }

    // GIC-13 (#942 / TC-3565): resolve relative `--template` against caller's
    // original cwd before `init` runs inside `local_path`, preserving empty
    // `--template=` so `init` skips built-in default templates.
    let resolved_template = args.template.as_deref().map(|raw| {
        if raw.is_empty() {
            String::new()
        } else {
            let p = Path::new(raw);
            if p.is_absolute() {
                raw.to_string()
            } else {
                original_dir.join(p).to_string_lossy().into_owned()
            }
        }
    });

    let init_output = command::init::run_init(
        command::init::InitArgs {
            bare: args.bare,
            template: resolved_template,
            initial_branch: args.branch.clone(),
            repo_directory: local_path.to_string_lossy().into_owned(),
            quiet: true,
            shared: None,
            object_format: Some(object_format.clone()),
            ref_format: None,
            separate_git_dir: None,
            separate_libra_dir: None,
            recurse_submodules: false,
            from_git_repository: None,
            vault: !defer_vault,
        }
        .with_ref_storage_format(args.ref_storage_format.clone()),
    )
    .await
    .map_err(|source| CloneError::InitializeRepository { source })?;
    if defer_vault {
        // `init --vault false` records `vault.signing=false`; a clone leaves
        // the key unset so signing stays opt-in, matching `vault: true`.
        clone_config_unset("vault.signing")
            .await
            .map_err(|source| {
                clone_context_setup_error("failed to clear clone vault signing default", &source)
            })?;
    }

    // Resolve remote name and default fetch refspec BEFORE applying `-c`
    // overrides so `-c remote.<name>.fetch=<refspec>` appends onto the clone's
    // default fetch mapping and takes effect during the initial clone fetch
    // (Git `builtin/clone.c` ordering, CFP-15).
    let config_overrides = parse_clone_config(&args.config)?;
    let effective_filter_submodules = if args.also_filter_submodules {
        true
    } else if args.no_also_filter_submodules {
        false
    } else if let Some(val) = config_overrides.iter().rev().find_map(|(k, v)| {
        k.eq_ignore_ascii_case("clone.filterSubmodules")
            .then(|| parse_git_bool_value(v))
            .flatten()
    }) {
        val
    } else {
        cascaded_filter_submodules
    };
    let effective_transfer_bundle_uri = config_overrides
        .iter()
        .rev()
        .find_map(|(k, v)| {
            k.eq_ignore_ascii_case("transfer.bundleURI")
                .then(|| parse_git_bool_value(v))
                .flatten()
        })
        .unwrap_or(cascaded_transfer_bundle_uri);
    // `--origin` wins over `-c clone.defaultRemoteName`, which wins over the
    // global default and finally `origin` (Git's `clone.defaultRemoteName`).
    let remote_name = if let Some(origin) = args.origin.clone() {
        origin
    } else if let Some(name) = config_overrides
        .iter()
        .find_map(|(key, value)| (key == "clone.defaultRemoteName").then(|| value.clone()))
    {
        name
    } else {
        crate::internal::config::read_cascaded_config_value(
            clone_config_local_target(),
            "clone.defaultRemoteName",
        )
        .await
        .ok()
        .flatten()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "origin".to_string())
    };
    let remote_config = RemoteConfig {
        name: remote_name.clone(),
        url: remote_url.to_string(),
    };
    // `--depth` / `--shallow-*` imply `--single-branch` unless
    // `--no-single-branch` (git `builtin/clone.c:1025-1028`). Resolve HEAD's
    // branch so a flag-less `--single-branch` still writes one refspec.
    let single_branch = args.effective_single_branch() || args.revision.is_some();
    let detached_head_oid =
        if !args.mirror && args.single_branch && args.branch.is_none() && args.revision.is_none() {
            source_detached_head_oid(discovery)
        } else {
            None
        };
    let detached_source = detached_head_oid.is_some();
    let fetch_branch = clone_fetch_branch(args, discovery, single_branch);

    let default_fetch_spec: Option<String> = if args.mirror {
        Some(crate::internal::protocol::mega2_traces::mirror_fetch_refspec(remote_url).to_string())
    } else if args.bare || args.revision.is_some() || detached_source {
        None
    } else if !single_branch {
        Some(format!("+refs/heads/*:refs/remotes/{remote_name}/*"))
    } else if let Some(branch) = args.branch.as_deref() {
        match resolve_clone_branch_arg(discovery, branch) {
            Some(CloneStartPoint::Tag(tag_name)) => {
                Some(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}"))
            }
            Some(CloneStartPoint::Branch(branch_name)) => Some(format!(
                "+refs/heads/{branch_name}:refs/remotes/{remote_name}/{branch_name}"
            )),
            _ => None,
        }
    } else {
        fetch_branch.as_deref().map(|branch_name| {
            format!("+refs/heads/{branch_name}:refs/remotes/{remote_name}/{branch_name}")
        })
    };
    persist_clone_config_entries(
        args.mirror.then_some(remote_config.url.as_str()),
        &remote_name,
        default_fetch_spec.as_deref(),
        &config_overrides,
        |key, value| async move { clone_config_set(&key, &value, false).await },
        |key, value| async move { clone_config_add(&key, &value, false).await },
    )
    .await?;
    if let Some(upload_pack) = args
        .upload_pack
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let uploadpack_key = format!("remote.{remote_name}.uploadpack");
        clone_config_set_required(&uploadpack_key, upload_pack).await?;
    }

    // `--bundle-uri=<uri>` (CLN-05..07 / CFP-01 DEFER-CLN-01..07): apply
    // explicit local/file:// or http(s):// bundle/list, or server-advertised
    // protocol v2 `bundle-uri` list when `transfer.bundleURI=true`. All
    // failures degrade to redacted warnings; verified heads persist under
    // `refs/bundles/*`, creationToken lists persist `fetch.bundleURI` and
    // `fetch.bundleCreationToken`, and objects participate in fetch negotiation.
    let mut bundle_warnings = Vec::new();
    let applied_bundle_uri = match args.bundle_uri.as_deref() {
        Some(raw_uri) if !raw_uri.is_empty() => {
            Some(crate::command::bundle::bundle_uri::apply_bundle_uri(raw_uri, original_dir).await)
        }
        None if !args.no_bundle_uri
            && effective_transfer_bundle_uri
            && args.depth.is_none()
            && args.shallow_since.is_none()
            && args.shallow_exclude.is_empty()
            && discovery.version == crate::internal::protocol::ProtocolVersion::V2
            && discovery
                .capabilities
                .iter()
                .any(|cap| cap == "bundle-uri" || cap.starts_with("bundle-uri=")) =>
        {
            match remote_client.fetch_bundle_uri_list().await {
                Ok(pairs) if !pairs.is_empty() => Some(
                    crate::command::bundle::bundle_uri::apply_server_bundle_list(
                        &pairs, remote_url,
                    )
                    .await,
                ),
                Ok(_) => None,
                Err(error) => {
                    bundle_warnings.push(crate::utils::redact::redact_url_credentials(&format!(
                        "failed to fetch server bundle-uri list from '{}': {error}",
                        remote_url
                    )));
                    None
                }
            }
        }
        _ => None,
    };
    let (bundle_uri_output, bundle_verification) = match applied_bundle_uri {
        Some(applied) => {
            if applied.uses_creation_token_heuristic
                && let Some(max_token) = applied.max_creation_token
            {
                // Bundle acquisition is explicitly best-effort: verified objects
                // remain usable when these optional resume hints cannot persist.
                let _ = clone_config_set("fetch.bundleURI", &applied.uri, false).await;
                let _ =
                    clone_config_set("fetch.bundleCreationToken", &max_token.to_string(), false)
                        .await;
            }
            bundle_warnings.extend(applied.warnings);
            let verification = (!applied.verification.heads.is_empty()
                || !applied.verification.objects.is_empty())
            .then_some(applied.verification);
            let output = Some(CloneBundleUriOutput {
                uri: applied.uri,
                applied: applied
                    .applied
                    .into_iter()
                    .map(|(name, oid)| CloneBundleAppliedHead { name, oid })
                    .collect(),
            });
            (output, verification)
        }
        None => (None, None),
    };

    // `--reference <R>` / `--reference-if-able <R>` (`CFP-14`): register ALL
    // resolved, deduplicated reference object stores as alternates of the fresh
    // clone BEFORE fetching, regardless of `--no-local` or `--dissociate`
    // (matching Git: `--no-local` prevents hardlinking from the source, NOT
    // borrowing from `--reference`; `--dissociate` still borrows during fetch
    // and then copies borrowed objects locally and removes `alternates`).
    let dest_objects = if args.bare {
        local_path.join("objects")
    } else {
        local_path.join(util::ROOT_DIR).join("objects")
    };
    if !resolved_reference_objects.is_empty() {
        let info = dest_objects.join("info");
        fs::create_dir_all(&info).map_err(|error| CloneError::SetupFailed {
            message: format!("could not create '{}': {error:#}", info.display()),
        })?;
        let mut body = String::new();
        for objects_dir in resolved_reference_objects {
            body.push_str(&objects_dir.display().to_string());
            body.push('\n');
        }
        fs::write(info.join("alternates"), body).map_err(|error| CloneError::SetupFailed {
            message: format!("could not register the reference alternates: {error:#}"),
        })?;
    }

    // --- Step 5: Fetch objects ---
    if !output.quiet && !output.is_json() {
        eprintln!("Fetching objects ...");
    }

    // `--no-progress` suppresses the fetch's "Receiving objects" meter during
    // the clone, matching `git clone --no-progress`.
    let child_output = output.child_output_config();
    let child_output =
        fetch::apply_no_progress(&child_output, args.no_progress).unwrap_or(child_output);
    // A plain local Git or Libra path ignores `--depth` (git local-clone).
    // `file://`, `--no-local`, and shallow sources keep transport depth.
    let local_clone = uses_local_clone_semantics(args, remote_client, discovery);
    // `git clone` fetches ALL tags by default; `--no-tags` skips them and records
    // `remote.<name>.tagOpt=--no-tags` so later fetches also skip tags.
    // Single-branch transport clones follow only tags pointing into the fetched
    // history (ADR-CLN-03), whereas local-clone semantics and non-single-branch
    // clones keep all tags.
    if args.no_tags {
        let tag_opt_key = format!("remote.{remote_name}.tagOpt");
        clone_config_set_required(&tag_opt_key, "--no-tags").await?;
    }
    let clone_tag_mode = if args.revision.is_some() || args.no_tags {
        fetch::TagFetchMode::NoTags
    } else if single_branch && !local_clone {
        fetch::TagFetchMode::AutoFollow
    } else {
        fetch::TagFetchMode::All
    };
    let fetch_depth = if local_clone { None } else { args.depth };
    // A plain local path copies every object, so an object filter cannot apply;
    // the local-clone warning already reports that, and no promisor rows are
    // written (Git warns and clones in full here too).
    let plain_local_source = remote_spec_is_plain_local_path(&args.remote_repo)
        && !args.no_local
        && args.upload_pack.is_none();
    let mut filter_warnings: Vec<String> = Vec::new();
    // A remote that does not advertise the `filter` capability cannot be
    // partially cloned: warn and fall back to a full clone instead of promising
    // a promisor remote that cannot serve missing objects (`CFP-10`).
    let object_filter = if plain_local_source {
        None
    } else if let Some(filter) = object_filter {
        let server_supports_filter = !upload_pack_advertises_no_filter()
            && match remote_client {
                fetch::RemoteClient::Local(client) if !client.uses_custom_upload_pack() => true,
                fetch::RemoteClient::Local(_)
                | fetch::RemoteClient::Http(_)
                | fetch::RemoteClient::Ssh(_)
                | fetch::RemoteClient::Git(_) => {
                    crate::internal::protocol::server_advertises_filter(
                        &discovery.capabilities,
                        discovery.version,
                    )
                }
                fetch::RemoteClient::Bundle(_) => false,
            };
        if server_supports_filter {
            Some(filter)
        } else {
            filter_warnings
                .push(crate::internal::protocol::FILTER_NOT_RECOGNIZED_WARNING.to_string());
            None
        }
    } else {
        None
    };
    let wire_filter_spec = object_filter.as_ref().map(ObjectFilter::config_value);
    let is_partial_clone = wire_filter_spec.is_some();
    if let Some(spec) = wire_filter_spec.as_deref() {
        clone_set_partial_clone_config(&remote_name, spec).await?;
    }
    let fetch_result =
        crate::internal::protocol::with_active_network_filter(wire_filter_spec, async {
            if let Some(revision_oid) = resolved_revision_oid {
                fetch::fetch_revision_oid_for_clone(
                    remote_config.clone(),
                    revision_oid.to_string(),
                    fetch_depth,
                    !args.deps_of.is_empty(),
                    &child_output,
                    object_filter.clone(),
                    bundle_verification.as_ref(),
                )
                .await
                .map_err(|source| CloneError::FetchFailed { source })
            } else if detached_source {
                // Fetch only the source's detached HEAD without creating any
                // `refs/remotes/<name>/*` tracking refs (CFP-16).
                fetch::fetch_repository_with_result(
                    remote_config.clone(),
                    None,
                    false,
                    fetch_depth,
                    false,
                    Some(clone_tag_mode),
                    false,
                    false,
                    false,
                    !args.deps_of.is_empty(),
                    &child_output,
                    false,
                    Some(""),
                    &[],
                    false,
                    object_filter.clone(),
                    bundle_verification.as_ref(),
                )
                .await
                .map_err(|source| CloneError::FetchFailed { source })
            } else if args.bare && !args.mirror {
                // `DEFER-CLN-08`: a bare clone maps remote `refs/heads/*`
                // directly into local `refs/heads/*` without creating
                // `refs/remotes/<name>/*` or persisting `remote.<name>.fetch`.
                let mut bare_refspecs = Vec::new();
                if !single_branch {
                    bare_refspecs.push("+refs/heads/*:refs/heads/*".to_string());
                    if let Some(branch) = args.branch.as_deref()
                        && let Some(CloneStartPoint::Tag(tag_name)) =
                            resolve_clone_branch_arg(discovery, branch)
                    {
                        bare_refspecs.push(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}"));
                    }
                } else if let Some(branch) = args.branch.as_deref() {
                    match resolve_clone_branch_arg(discovery, branch) {
                        Some(CloneStartPoint::Tag(tag_name)) => {
                            bare_refspecs
                                .push(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}"));
                        }
                        Some(CloneStartPoint::Branch(branch_name)) => {
                            bare_refspecs.push(format!(
                                "+refs/heads/{branch_name}:refs/heads/{branch_name}"
                            ));
                        }
                        _ => {
                            bare_refspecs.push("+refs/heads/*:refs/heads/*".to_string());
                        }
                    }
                } else if let Some(branch_name) = fetch_branch.as_deref() {
                    bare_refspecs.push(format!(
                        "+refs/heads/{branch_name}:refs/heads/{branch_name}"
                    ));
                } else {
                    bare_refspecs.push("+refs/heads/*:refs/heads/*".to_string());
                }
                let explicit_fetch_key = format!("remote.{remote_name}.fetch");
                for (key, value) in &config_overrides {
                    if key.eq_ignore_ascii_case(&explicit_fetch_key) && !value.trim().is_empty() {
                        bare_refspecs.push(value.clone());
                    }
                }
                fetch::fetch_refspecs_for_clone(
                    remote_config.clone(),
                    bare_refspecs,
                    fetch_depth,
                    clone_tag_mode,
                    !args.deps_of.is_empty(),
                    &child_output,
                    object_filter.clone(),
                    bundle_verification.as_ref(),
                )
                .await
                .map_err(|source| CloneError::FetchFailed { source })
            } else {
                // `remote.<name>.fetch` already contains the clone's default mapping
                // (including `+refs/*:refs/*` for `--mirror` or the single-branch spec
                // for `--single-branch`) followed by any `-c remote.<name>.fetch=...`
                // overrides, so passing `branch = None, single_branch = false` expands
                // all configured refspecs in one fetch (CFP-12 / CFP-15).
                let mut primary = fetch::fetch_repository_with_result(
                    remote_config.clone(),
                    None,
                    false,
                    fetch_depth,
                    false,
                    Some(clone_tag_mode),
                    false,
                    // A fresh clone has no remote-tracking refs to prune.
                    false,
                    // A fresh clone has no tags to prune.
                    false,
                    // `--deps-of` needs the dependency graph to compute the closure, so it
                    // implies `--notes`; a plain clone never fetches notes (Git parity).
                    !args.deps_of.is_empty(),
                    &child_output,
                    false,
                    None,
                    &[],
                    false,
                    object_filter.clone(),
                    bundle_verification.as_ref(),
                )
                .await
                .map_err(|source| CloneError::FetchFailed { source })?;

                // When cloning `-b <tag>` without `--single-branch` (e.g. combined with
                // `--no-tags` or when the primary branch fetch did not pull the tag),
                // explicitly fetch the selected tag ref so checkout never fails with
                // RemoteBranchNotFound while keeping non-single-branch branch fetching
                // and `--no-tags` intact for all other tags.
                if !args.mirror
                    && !single_branch
                    && let Some(branch) = args.branch.as_deref()
                    && let Some(CloneStartPoint::Tag(tag_name)) =
                        resolve_clone_branch_arg(discovery, branch)
                {
                    let already_fetched = clone_find_tag_ref(&tag_name)
                        .await
                        .map_err(|error| CloneError::SetupFailed {
                            message: format!(
                                "failed to inspect fetched tag '{tag_name}': {error:#}"
                            ),
                        })?
                        .is_some();
                    if !already_fetched {
                        let tag_fetch = fetch::fetch_repository_with_result(
                            remote_config.clone(),
                            Some(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}")),
                            true,
                            fetch_depth,
                            false,
                            Some(fetch::TagFetchMode::NoTags),
                            false,
                            false,
                            false,
                            false,
                            &child_output,
                            false,
                            None,
                            &[],
                            false,
                            object_filter,
                            bundle_verification.as_ref(),
                        )
                        .await
                        .map_err(|source| CloneError::FetchFailed { source })?;
                        primary.objects_fetched = primary
                            .objects_fetched
                            .saturating_add(tag_fetch.objects_fetched);
                        primary.bytes_received = primary
                            .bytes_received
                            .saturating_add(tag_fetch.bytes_received);
                        tag_fetch.release_pack_pin();
                    }
                }
                Ok(primary)
            }
        })
        .await?;
    // Clone owns this fresh repository exclusively; the fetch's ref updates
    // landed inside — release the pack's `.keep` pin now.
    fetch_result.release_pack_pin();

    let detached_target: Option<(git_internal::hash::ObjectHash, Option<String>)> =
        if let Some(oid) = resolved_revision_oid {
            Some((oid, args.revision.clone()))
        } else if detached_source {
            detached_head_oid.map(|oid| (oid, None))
        } else {
            None
        };

    // `--reference` + `--dissociate` (`CFP-14`): fetch already borrowed objects
    // from the reference alternates above; now materialize every reachable
    // borrowed object into the clone's local object store and remove
    // `objects/info/alternates` before checkout / early returns.
    if args.dissociate && !resolved_reference_objects.is_empty() {
        let mut extra_roots = Vec::new();
        if let Some((oid, _)) = detached_target {
            extra_roots.push(oid);
        }
        for upd in &fetch_result.refs_updated {
            if let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(
                discovery.hash_kind,
                &upd.new_oid,
            ) {
                extra_roots.push(oid);
            }
        }
        dissociate_reference_alternates(
            &dest_objects,
            &extra_roots,
            discovery.hash_kind,
            is_partial_clone,
        )
        .await?;
    }

    // `--revision` (and the detached-source form): check out exactly that
    // commit as a detached HEAD. No local branch, tag or remote-tracking ref is
    // created, and `remote.<name>.fetch` is never written (CFP-08 / CFP-16).
    if let Some((oid, revision_label)) = detached_target {
        let oid = match revision_label.as_deref() {
            Some(label) => peel_tag_to_commit_oid(&oid.to_string(), label)?,
            None => oid,
        };
        // Record the remote URL so a later `libra fetch` still finds it; no
        // `remote.<name>.fetch` refspec is written for a detached or revision clone.
        let url_key = format!("remote.{remote_name}.url");
        clone_config_set_required(&url_key, remote_url).await?;
        clone_update_head(Head::Detached(oid), None)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to set detached HEAD to {oid}: {error:#}"),
            })?;
        if !args.bare && !args.no_checkout {
            crate::command::switch::restore_to_commit(oid, output)
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: match &revision_label {
                        Some(revision) => {
                            format!("failed to check out revision '{revision}': {error:#}")
                        }
                        None => format!("failed to check out the source HEAD {oid}: {error:#}"),
                    },
                })?;
        }
        let tracking = clone_list_branches(Some(&remote_name))
            .await
            .map_err(|source| CloneError::LocalBranchState { source })?;
        for branch in tracking {
            clone_delete_branch(&branch.name, Some(&remote_name))
                .await
                .map_err(|source| CloneError::LocalBranchState { source })?;
        }
        clone_clear_detached_tags().await?;
        env::set_current_dir(original_dir).map_err(|source| CloneError::RestoreDirectory {
            path: original_dir.to_path_buf(),
            source,
        })?;
        let mut warnings = init_output.warnings.clone();
        warnings.extend(bundle_warnings);
        warnings.extend(filter_warnings);
        return Ok(CloneOutput {
            path: local_path.to_string_lossy().into_owned(),
            bare: args.bare,
            remote_url: crate::utils::redact::redact_url_credentials(remote_url),
            remote_name: remote_name.clone(),
            branch: None,
            object_format,
            repo_id: init_output.repo_id,
            vault_signing: init_output.vault_signing,
            ssh_key_detected: init_output.ssh_key_detected,
            shallow: fetch_depth.is_some(),
            warnings,
            gitignore_converted: Vec::new(),
            source_kind: None,
            cloud_site: None,
            objects_fetched: Some(fetch_result.objects_fetched),
            bytes_received: Some(fetch_result.bytes_received),
            bundle_uri: bundle_uri_output,
        });
    }

    // Explicit `--progress` must remain observable when stderr is redirected;
    // the indicatif spinner is TTY-only, so emit the completion line directly.
    // On a TTY the spinner already rendered it, and `--no-progress` /
    // `--progress=none` must stay byte-clean of `%`.
    if !args.no_progress
        && !output.quiet
        && !output.is_json()
        && matches!(output.progress, ProgressMode::Text)
        && !io::stderr().is_terminal()
    {
        eprintln!("Receiving objects: 100%");
    }

    // --- Step 6–7: Configure repository + checkout ---
    if !output.quiet && !output.is_json() {
        eprintln!("Configuring repository ...");
    }

    if !args.bare && !args.no_checkout && !output.quiet && !output.is_json() {
        eprintln!("Checking out working copy ...");
    }

    let advertised_head = discovery
        .refs
        .iter()
        .any(|reference| reference.name() == "HEAD");
    let start_point = if let Some(branch) = &args.branch {
        resolve_clone_branch_arg(discovery, branch)
            .unwrap_or_else(|| CloneStartPoint::Branch(branch.clone()))
    } else if let Some(branch) = fetch_branch {
        CloneStartPoint::Branch(branch)
    } else {
        CloneStartPoint::Default
    };
    let setup_result = if args.mirror {
        setup_mirror_repository(&remote_config, discovery, args.branch.as_deref()).await?
    } else if args.bare {
        setup_bare_repository(&remote_config, discovery, start_point).await?
    } else {
        setup_repository(
            remote_config.clone(),
            start_point,
            // A sparse clone narrows the index BEFORE materialising anything,
            // so only the cone entries are ever written (and only their blobs
            // are fetched).
            !args.bare && !args.no_checkout && !args.sparse,
            single_branch,
            advertised_head,
            detached_source,
        )
        .await?
    };

    if args.sparse && !args.bare && !args.no_checkout {
        apply_sparse_cone_clone().await?;
        materialize_cone_entries().await?;
        clone_config_set("core.sparseCheckout", "true", false)
            .await
            .map_err(|source| {
                clone_context_setup_error("failed to set core.sparseCheckout=true", &source)
            })?;
        clone_config_set("core.sparseCheckoutCone", "true", false)
            .await
            .map_err(|source| {
                clone_context_setup_error("failed to set core.sparseCheckoutCone=true", &source)
            })?;
    }

    // lore.md 2.11: auto-register the source as an object alternate for a LOCAL
    // LIBRA source (a Git source's `git gc` does not consult Libra's borrowers
    // file, so it is never safe). NON-FATAL: any failure (a guard refusal OR an
    // io write, e.g. a read-only source) warns and continues — the clone
    // already copied everything and must not fail over a shared-store link.
    let mut shared_warnings: Vec<String> = Vec::new();
    if effective_shared {
        if let fetch::RemoteClient::Local(client) = remote_client {
            if client.is_libra_source() {
                let base_objects = client.repo_path().join("objects");
                let clone_objects = path::objects();
                match command::alternates::guarded_add(
                    &clone_objects,
                    &base_objects,
                    &object_format,
                )
                .await
                {
                    Ok(()) if !output.quiet => shared_warnings.push(format!(
                        "shared: registered {} as an object alternate (reads borrow from it; \
                         v1 still copied every object)",
                        base_objects.display()
                    )),
                    Ok(()) => {}
                    Err(e) => shared_warnings.push(format!(
                        "--shared: could not register the source as an alternate (continuing \
                         — the clone is self-contained): {e}"
                    )),
                }
            } else if args.shared {
                shared_warnings.push(
                    "--shared has no effect: the source is a local Git repo, not a Libra repo"
                        .to_string(),
                );
            }
        } else if args.shared {
            shared_warnings.push(
                "--shared has no effect: sharing an object store is only possible for a LOCAL \
                 Libra source"
                    .to_string(),
            );
        }
    }

    // `--reject-shallow`: if the fetch left a shallow boundary that the user did
    // not request via `--depth`, the source repository was shallow — refuse it
    // (matching `git clone --reject-shallow`). Local Libra sources with
    // `--depth` fail earlier in fetch because they cannot produce this shallow
    // metadata. The cwd is still the new repo here, so the shallow marker lives
    // at the current `.libra/shallow`.
    let is_shallow = std::fs::read_to_string(util::storage_path().join("shallow"))
        .map(|contents| !contents.trim().is_empty())
        .unwrap_or(false);
    if clone_should_reject_shallow(args.reject_shallow, is_shallow, fetch_depth) {
        // Restore the cwd before returning so the caller's cleanup can remove
        // the partially-created destination.
        let _ = env::set_current_dir(original_dir);
        return Err(CloneError::RejectShallow);
    }

    let mut warnings = init_output.warnings.clone();
    warnings.extend(bundle_warnings);
    warnings.extend(filter_warnings);
    warnings.extend(shared_warnings);
    warnings.extend(object_alternates_warning(args));
    warnings.extend(clone_fetch_option_warnings(args, local_clone));
    // lore.md 3.2: `--deps-of` — scope the fresh clone's sparse VIEW to the
    // forward dependency closure of the requested roots (the graph was imported
    // by the implied `--notes` fetch above). The working tree stays fully checked
    // out (commit-safe); only the VIEW is narrowed. cwd is still the new repo.
    warnings.extend(apply_deps_of_view(args, &remote_name, remote_client).await);
    let mut gitignore_converted = Vec::new();
    if !args.bare {
        let summary = ignore_utils::convert_gitignore_files_to_libraignore(local_path, local_path)
            .map_err(|source| CloneError::IgnoreFile { source })?;
        warnings.extend(summary.warnings);
        gitignore_converted = summary
            .converted
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
    }

    // A plain local path (and an explicit `--local`) hands the local Libra
    // source's object store to the clone; `file://`, `--no-local`, `--reference`
    // (when borrowing), and `--dissociate` on a source with inherited alternates
    // keep the transport pack intact and never hardlink or copy alternates.
    if !args.no_local
        && args.upload_pack.is_none()
        && fetch_depth.is_none()
        && resolved_reference_objects.is_empty()
        && remote_spec_is_plain_local_path(&args.remote_repo)
        && let fetch::RemoteClient::Local(client) = remote_client
        && client.is_libra_source()
    {
        let source_objects = client.repo_path().join("objects");
        let dest_objects = if args.bare {
            local_path.join("objects")
        } else {
            local_path.join(util::ROOT_DIR).join("objects")
        };
        let source_has_alternates = source_objects.join("info").join("alternates").exists();
        if !args.dissociate || !source_has_alternates {
            adopt_local_objects(
                &source_objects,
                &dest_objects,
                args.local,
                !args.no_hardlinks,
            )
            .map_err(|message| CloneError::HardlinkFailed { message })?;
        }
        if !args.dissociate {
            rewrite_alternates_absolute(&source_objects, &dest_objects)
                .map_err(|message| CloneError::HardlinkFailed { message })?;
        }
    }

    // GAW-04 (#552): preserve `0o160000` gitlink entries from HEAD into the
    // cloned index (and create empty mount directories), and when
    // `--recurse-submodules` was requested, recursively initialize and populate
    // submodules before restoring cwd or relocating `--separate-git-dir`.
    if !args.bare && !args.no_checkout {
        let clone_storage = local_path.join(util::ROOT_DIR);
        command::submodule::ensure_head_gitlinks_in_index_and_worktree(local_path, &clone_storage)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to register gitlink entries after clone: {error:#}"),
            })?;
        if let Some(sub_spec) = args.recurse_submodules.as_deref()
            && !args.no_recurse_submodules
        {
            let pathspecs = if sub_spec.is_empty() {
                Vec::new()
            } else {
                vec![sub_spec.to_string()]
            };
            let sub_opts = command::submodule::CloneSubmoduleOptions {
                pathspecs,
                shallow_submodules: args.shallow_submodules && !args.no_shallow_submodules,
                remote_submodules: args.remote_submodules,
                jobs: args.jobs,
                quiet: output.quiet,
            };
            let resolve_ref_root = |raw: &str| -> PathBuf {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    p
                } else {
                    original_dir.join(p)
                }
            };
            let mut reference_roots = Vec::new();
            for raw in &args.reference {
                reference_roots.push(resolve_ref_root(raw));
            }
            for raw in &args.reference_if_able {
                reference_roots.push(resolve_ref_root(raw));
            }
            let propagation = CloneSubmodulePropagation {
                super_workdir: local_path.to_path_buf(),
                filter_specs: if effective_filter_submodules && !args.filter.is_empty() {
                    args.filter.clone()
                } else {
                    Vec::new()
                },
                force_no_local: args.no_local
                    || !remote_spec_is_plain_local_path(&args.remote_repo),
                reference_roots,
                dissociate: args.dissociate,
            };
            CLONE_SUBMODULE_PROPAGATION
                .scope(
                    propagation,
                    command::submodule::run_clone_recurse_submodules(
                        local_path,
                        &clone_storage,
                        &sub_opts,
                        output,
                    ),
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to populate submodules during clone: {error:#}"),
                })?;
        }
    }

    // Restore original directory before returning.
    env::set_current_dir(original_dir).map_err(|source| CloneError::RestoreDirectory {
        path: original_dir.to_path_buf(),
        source,
    })?;

    // `--separate-git-dir`: the clone ran with the metadata inside the worktree;
    // move it to the requested directory now that the checkout is complete and
    // leave the `gitdir:` pointer file in its place.
    if let Some(git_dir) = &separate_git_dir
        && let Err(message) = relocate_libra_dir(local_path, git_dir).await
    {
        return Err(CloneError::SeparateGitDirFailed { message });
    }

    #[cfg(windows)]
    if defer_vault && let Some(git_dir) = &separate_git_dir {
        initialize_deferred_vault(local_path, git_dir, original_dir).await?;
    }

    // Build CloneOutput.
    if setup_result.branch_name.is_none() && !setup_result.detached_head {
        warnings.push("You appear to have cloned an empty repository.".to_string());
    }

    Ok(CloneOutput {
        path: local_path.to_string_lossy().into_owned(),
        bare: args.bare,
        remote_url: crate::utils::redact::redact_url_credentials(remote_url),
        remote_name: remote_name.clone(),
        branch: setup_result.branch_name,
        object_format,
        repo_id: init_output.repo_id,
        vault_signing: init_output.vault_signing,
        ssh_key_detected: init_output.ssh_key_detected,
        shallow: fetch_depth.is_some(),
        warnings,
        gitignore_converted,
        source_kind: None,
        cloud_site: None,
        objects_fetched: Some(fetch_result.objects_fetched),
        bytes_received: Some(fetch_result.bytes_received),
        bundle_uri: bundle_uri_output,
    })
}

// ---------------------------------------------------------------------------
// Setup — configures remote, branch, HEAD, reflog, and checkout
// ---------------------------------------------------------------------------

/// Result of `setup_repository`, carrying the branch that was checked out
/// (if any) and whether HEAD was intentionally left detached (for example,
/// when `-b` targeted a tag).
pub(crate) struct SetupResult {
    pub branch_name: Option<String>,
    pub detached_head: bool,
}

/// Configure HEAD after a `--mirror` fetch that already wrote refs verbatim.
async fn setup_mirror_repository(
    remote_config: &RemoteConfig,
    discovery: &DiscoveryResult,
    requested_branch: Option<&str>,
) -> Result<SetupResult, CloneError> {
    if let Some(error) = clone_test_failpoint("mirror-config") {
        return Err(clone_context_setup_error(
            "failed to write mirror configuration",
            &error,
        ));
    }
    let url_key = format!("remote.{}.url", remote_config.name);
    clone_config_set(&url_key, &remote_config.url, false)
        .await
        .map_err(|error| {
            clone_context_setup_error(format!("failed to write mirror config '{url_key}'"), &error)
        })?;

    let remote_head = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == "HEAD")
        .cloned();
    let ref_heads = discovery
        .refs
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect::<Vec<_>>();
    let default_branch = fetch::resolve_remote_default_branch(
        &discovery.capabilities,
        &ref_heads,
        remote_head.as_ref(),
    );

    let head = if let Some(branch) = requested_branch {
        Head::Branch(branch.to_string())
    } else {
        match (remote_head.as_ref(), default_branch) {
            (Some(advertised), Some(name))
                if ref_heads.iter().any(|reference| {
                    reference.name() == format!("refs/heads/{name}")
                        && reference.hash() == advertised.hash()
                }) =>
            {
                Head::Branch(name)
            }
            (Some(advertised), _) => {
                let oid = crate::internal::object_format::parse_repo_oid(advertised.hash())
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "mirror HEAD '{}' is not a valid object id: {error:#}",
                            advertised.hash()
                        ),
                    })?;
                Head::Detached(oid)
            }
            _ => {
                return Ok(SetupResult {
                    branch_name: None,
                    detached_head: false,
                });
            }
        }
    };
    let detached_head = matches!(head, Head::Detached(_));
    let branch_name = match &head {
        Head::Branch(name) => Some(name.clone()),
        Head::Detached(_) => None,
    };
    clone_update_head(head, None)
        .await
        .map_err(|error| CloneError::SetupFailed {
            message: format!("failed to set mirror HEAD: {error:#}"),
        })?;
    Ok(SetupResult {
        branch_name,
        detached_head,
    })
}

/// Configure a `--bare` (non-`--mirror`) repository after fetching remote
/// `refs/heads/*` directly into local `refs/heads/*` (`DEFER-CLN-08`).
///
/// Matches Git's `git clone --bare`:
/// - Writes `remote.<name>.url` only (no `remote.<name>.fetch` and no
///   `branch.<name>.{remote,merge}` tracking config).
/// - Leaves zero `refs/remotes/<name>/*` refs.
/// - Points bare `HEAD` at the selected/default branch (or detached commit for
///   `-b <tag>` or a detached source `HEAD`), recording the initial clone
///   reflog entry on both SQLite and Redb.
async fn setup_bare_repository(
    remote_config: &RemoteConfig,
    discovery: &DiscoveryResult,
    start_point: CloneStartPoint,
) -> Result<SetupResult, CloneError> {
    // The remote configuration keeps the real URL for transport/auth; reflog
    // entries are user-visible durable history and must never store credentials.
    let reflog_from = crate::utils::redact::redact_url_credentials(&remote_config.url);
    let backend = crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CloneError::SetupFailed {
            message: format!("failed to detect repository backend: {error:#}"),
        }
    })?;

    let remote_head = discovery
        .refs
        .iter()
        .find(|reference| reference.name() == "HEAD")
        .cloned();
    let ref_heads = discovery
        .refs
        .iter()
        .filter(|reference| reference.name().starts_with("refs/heads/"))
        .cloned()
        .collect::<Vec<_>>();
    let default_branch = fetch::resolve_remote_default_branch(
        &discovery.capabilities,
        &ref_heads,
        remote_head.as_ref(),
    );

    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to open repository git store: {error:#}"),
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to open repository config store: {error:#}"),
                })?;

            ConfigKv::set_with_store(
                &*config_store,
                &format!("remote.{}.url", remote_config.name),
                &remote_config.url,
                false,
            )
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!(
                    "failed to persist remote.{}.url: {error:#}",
                    remote_config.name
                ),
            })?;

            let (head_target, new_oid, setup_result) = match start_point {
                CloneStartPoint::Tag(tag_name) => {
                    let tag_ref =
                        crate::internal::tag::find_tag_ref_with_store(&*git_store, &tag_name)
                            .await
                            .map_err(|error| CloneError::SetupFailed {
                                message: format!("failed to look up tag '{tag_name}': {error:#}"),
                            })?
                            .ok_or_else(|| CloneError::RemoteBranchNotFound {
                                branch: tag_name.clone(),
                                remote: remote_config.name.clone(),
                            })?;
                    let target_oid_str = tag_ref.target.ok_or_else(|| CloneError::SetupFailed {
                        message: format!("tag '{tag_name}' has no target object id"),
                    })?;
                    let commit_oid = peel_tag_to_commit_oid(&target_oid_str, &tag_name)?;
                    (
                        Some(crate::storage::git_store::RefTarget::Direct(
                            commit_oid.to_string(),
                        )),
                        Some(commit_oid.to_string()),
                        SetupResult {
                            branch_name: None,
                            detached_head: true,
                        },
                    )
                }
                CloneStartPoint::Branch(branch_name) => {
                    let local_branch =
                        Branch::find_branch_result_with_store(&*git_store, &branch_name, None)
                            .await
                            .map_err(|source| CloneError::LocalBranchState { source })?
                            .ok_or_else(|| CloneError::RemoteBranchNotFound {
                                branch: branch_name.clone(),
                                remote: remote_config.name.clone(),
                            })?;
                    (
                        Some(crate::storage::git_store::RefTarget::Symbolic(
                            branch_name.clone(),
                        )),
                        Some(local_branch.commit.to_string()),
                        SetupResult {
                            branch_name: Some(branch_name),
                            detached_head: false,
                        },
                    )
                }
                CloneStartPoint::Default => {
                    let resolved_branch = if let Some(name) = default_branch {
                        Branch::find_branch_result_with_store(&*git_store, &name, None)
                            .await
                            .map_err(|source| CloneError::LocalBranchState { source })?
                            .map(|branch| (name, branch.commit.to_string()))
                    } else {
                        None
                    };
                    if let Some((name, commit_hex)) = resolved_branch {
                        (
                            Some(crate::storage::git_store::RefTarget::Symbolic(name.clone())),
                            Some(commit_hex),
                            SetupResult {
                                branch_name: Some(name),
                                detached_head: false,
                            },
                        )
                    } else if let Some(advertised) = remote_head.as_ref() {
                        let oid = crate::internal::object_format::parse_repo_oid(advertised.hash())
                            .map_err(|error| CloneError::SetupFailed {
                                message: format!(
                                    "bare HEAD '{}' is not a valid object id: {error:#}",
                                    advertised.hash()
                                ),
                            })?;
                        (
                            Some(crate::storage::git_store::RefTarget::Direct(
                                oid.to_string(),
                            )),
                            Some(oid.to_string()),
                            SetupResult {
                                branch_name: None,
                                detached_head: true,
                            },
                        )
                    } else {
                        (
                            None,
                            None,
                            SetupResult {
                                branch_name: None,
                                detached_head: false,
                            },
                        )
                    }
                }
            };

            if let (Some(target), Some(new_oid)) = (head_target, new_oid) {
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid,
                    action: ReflogAction::Clone {
                        from: reflog_from.clone(),
                    },
                };
                let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                    &*config_store,
                    &context,
                    crate::internal::reflog::HEAD,
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("{error:#}"),
                })?;
                let head_key = crate::storage::git_store::RefKey::LocalHead {
                    worktree_id: crate::utils::util::current_worktree_id(),
                };
                let existing_head = git_store.get_ref(&head_key).await.map_err(|error| {
                    CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    }
                })?;
                match git_store
                    .update_ref_cas(
                        &head_key,
                        existing_head.as_ref(),
                        Some(&target),
                        &[head_reflog],
                    )
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    })? {
                    crate::storage::git_store::RefCasOutcome::Applied { .. } => {}
                    crate::storage::git_store::RefCasOutcome::CasConflict { .. } => {
                        return Err(CloneError::SetupFailed {
                            message: "concurrent modification detected while setting bare HEAD"
                                .to_string(),
                        });
                    }
                }
            }
            Ok(setup_result)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_acquire_sqlite("set up the bare clone database").await?;
            let managed = db::managed_conn(&db);
            let (head_update, new_oid, setup_result) = match start_point {
                CloneStartPoint::Tag(tag_name) => {
                    let tag_ref = crate::internal::tag::find_tag_ref_with_conn(&managed, &tag_name)
                        .await
                        .map_err(|error| CloneError::SetupFailed {
                            message: format!("failed to look up tag '{tag_name}': {error:#}"),
                        })?
                        .ok_or_else(|| CloneError::RemoteBranchNotFound {
                            branch: tag_name.clone(),
                            remote: remote_config.name.clone(),
                        })?;
                    let target_oid_str = tag_ref.target.ok_or_else(|| CloneError::SetupFailed {
                        message: format!("tag '{tag_name}' has no target object id"),
                    })?;
                    let commit_oid = peel_tag_to_commit_oid(&target_oid_str, &tag_name)?;
                    (
                        Some(Head::Detached(commit_oid)),
                        Some(commit_oid.to_string()),
                        SetupResult {
                            branch_name: None,
                            detached_head: true,
                        },
                    )
                }
                CloneStartPoint::Branch(branch_name) => {
                    let local_branch =
                        Branch::find_branch_result_with_conn(&managed, &branch_name, None)
                            .await
                            .map_err(|source| CloneError::LocalBranchState { source })?
                            .ok_or_else(|| CloneError::RemoteBranchNotFound {
                                branch: branch_name.clone(),
                                remote: remote_config.name.clone(),
                            })?;
                    (
                        Some(Head::Branch(branch_name.clone())),
                        Some(local_branch.commit.to_string()),
                        SetupResult {
                            branch_name: Some(branch_name),
                            detached_head: false,
                        },
                    )
                }
                CloneStartPoint::Default => {
                    let resolved_branch = if let Some(name) = default_branch {
                        Branch::find_branch_result_with_conn(&managed, &name, None)
                            .await
                            .map_err(|source| CloneError::LocalBranchState { source })?
                            .map(|branch| (name, branch.commit.to_string()))
                    } else {
                        None
                    };
                    if let Some((name, commit_hex)) = resolved_branch {
                        (
                            Some(Head::Branch(name.clone())),
                            Some(commit_hex),
                            SetupResult {
                                branch_name: Some(name),
                                detached_head: false,
                            },
                        )
                    } else if let Some(advertised) = remote_head.as_ref() {
                        let oid = crate::internal::object_format::parse_repo_oid(advertised.hash())
                            .map_err(|error| CloneError::SetupFailed {
                                message: format!(
                                    "bare HEAD '{}' is not a valid object id: {error:#}",
                                    advertised.hash()
                                ),
                            })?;
                        (
                            Some(Head::Detached(oid)),
                            Some(oid.to_string()),
                            SetupResult {
                                branch_name: None,
                                detached_head: true,
                            },
                        )
                    } else {
                        (
                            None,
                            None,
                            SetupResult {
                                branch_name: None,
                                detached_head: false,
                            },
                        )
                    }
                }
            };

            let remote_name_owned = remote_config.name.clone();
            let remote_url_owned = remote_config.url.clone();
            if let (Some(head), Some(new_oid)) = (head_update, new_oid) {
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid,
                    action: ReflogAction::Clone {
                        from: reflog_from.clone(),
                    },
                };
                clone_with_reflog_sqlite(
                    context,
                    move |txn: &DatabaseTransaction| {
                        Box::pin(async move {
                            Head::update_result_with_conn(txn, head, None)
                                .await
                                .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;
                            ConfigKv::set_with_conn(
                                txn,
                                &format!("remote.{remote_name_owned}.url"),
                                &remote_url_owned,
                                false,
                            )
                            .await
                            .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;
                            Ok(())
                        })
                    },
                    false,
                    "configure the bare clone repository",
                )
                .await?;
            } else {
                ConfigKv::set_with_conn(
                    &managed,
                    &format!("remote.{remote_name_owned}.url"),
                    &remote_url_owned,
                    false,
                )
                .await
                .map_err(|error| {
                    clone_context_setup_error(
                        format!("failed to persist remote.{remote_name_owned}.url"),
                        &error,
                    )
                })?;
            }
            Ok(setup_result)
        }
    }
}

#[cfg(feature = "storage-sqlite")]
const CLONE_SQLITE_BUSY_MAX_RETRIES: usize = 15;
#[cfg(feature = "storage-sqlite")]
const CLONE_SQLITE_BUSY_RETRY_BASE_MS: u64 = 100;

#[cfg(feature = "storage-sqlite")]
fn clone_sqlite_ddl_busy(error: &sea_orm::DbErr) -> bool {
    let message = error.to_string();
    message.contains("database is locked") || message.contains("database schema is locked")
}

/// Test-only scripted DDL outcomes. Production builds omit the seam.
/// `cfg(test)` covers unit tests; `test-bridge-hooks` covers `command_test`,
/// because that integration binary does not compile this crate with `cfg(test)`.
#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub enum CloneDdlStep {
    Busy,
    SchemaBusy,
    Error(&'static str),
    Execute,
}

#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
#[doc(hidden)]
pub struct CloneDdlScript {
    steps: std::sync::Mutex<std::collections::VecDeque<CloneDdlStep>>,
    attempts: std::sync::atomic::AtomicUsize,
}

#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
impl CloneDdlScript {
    #[doc(hidden)]
    pub fn new(steps: Vec<CloneDdlStep>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            steps: std::sync::Mutex::new(std::collections::VecDeque::from(steps)),
            attempts: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    #[doc(hidden)]
    pub fn attempts(&self) -> usize {
        self.attempts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
tokio::task_local! {
    static CLONE_DDL_SCRIPT: std::sync::Arc<CloneDdlScript>;
}

#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
#[doc(hidden)]
pub async fn with_clone_ddl_script_for_test<F>(
    script: std::sync::Arc<CloneDdlScript>,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    CLONE_DDL_SCRIPT.scope(script, future).await
}

#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
fn clone_ddl_hook_active() -> bool {
    CLONE_DDL_SCRIPT.try_with(|_| ()).is_ok()
}

#[cfg(all(
    feature = "storage-sqlite",
    not(any(test, feature = "test-bridge-hooks"))
))]
fn clone_ddl_hook_active() -> bool {
    false
}

/// `Some` replaces this attempt. `None` executes the real statement.
#[cfg(all(feature = "storage-sqlite", any(test, feature = "test-bridge-hooks")))]
fn clone_ddl_hook_error() -> Option<sea_orm::DbErr> {
    let script = CLONE_DDL_SCRIPT.try_with(std::sync::Arc::clone).ok()?;
    let mut steps = match script.steps.lock() {
        Ok(steps) => steps,
        Err(_) => {
            return Some(sea_orm::DbErr::Custom(
                "clone DDL script lock poisoned".to_string(),
            ));
        }
    };
    script
        .attempts
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    match steps.pop_front() {
        Some(CloneDdlStep::Busy) => Some(sea_orm::DbErr::Custom("database is locked".to_string())),
        Some(CloneDdlStep::SchemaBusy) => Some(sea_orm::DbErr::Custom(
            "database schema is locked".to_string(),
        )),
        Some(CloneDdlStep::Error(message)) => Some(sea_orm::DbErr::Custom(message.to_string())),
        Some(CloneDdlStep::Execute) => None,
        None => Some(sea_orm::DbErr::Custom(
            "clone DDL script exhausted".to_string(),
        )),
    }
}

#[cfg(all(
    feature = "storage-sqlite",
    not(any(test, feature = "test-bridge-hooks"))
))]
fn clone_ddl_hook_error() -> Option<sea_orm::DbErr> {
    None
}

#[cfg(feature = "storage-sqlite")]
async fn clone_ddl_backoff(attempt: usize) {
    if clone_ddl_hook_active() {
        return;
    }
    tokio::time::sleep(std::time::Duration::from_millis(
        CLONE_SQLITE_BUSY_RETRY_BASE_MS * (attempt as u64 + 1),
    ))
    .await;
}

#[cfg(feature = "storage-sqlite")]
async fn clone_run_ddl(txn: &DatabaseTransaction, sql: &str) -> Result<(), sea_orm::DbErr> {
    use sea_orm::ConnectionTrait;

    if let Some(error) = clone_ddl_hook_error() {
        return Err(error);
    }
    txn.execute_unprepared(sql).await.map(|_| ())
}

/// Bounded contention retry for fallback reflog DDL. Matches `reflog.rs`:
/// `database is locked` / `database schema is locked` retry up to 15 times
/// with `100ms * (attempt + 1)` backoff. Any other error returns on attempt 1.
#[cfg(feature = "storage-sqlite")]
async fn clone_exec_ddl_with_busy_retry(
    txn: &DatabaseTransaction,
    sql: &str,
    context: &str,
) -> Result<(), CloneError> {
    for attempt in 0..=CLONE_SQLITE_BUSY_MAX_RETRIES {
        match clone_run_ddl(txn, sql).await {
            Ok(()) => break,
            Err(error)
                if clone_sqlite_ddl_busy(&error) && attempt < CLONE_SQLITE_BUSY_MAX_RETRIES =>
            {
                clone_ddl_backoff(attempt).await;
            }
            Err(error) => return Err(clone_context_setup_error(context, &error)),
        }
    }
    Ok(())
}

/// Ensure canonical `reflog` storage inside the caller's transaction.
///
/// A missing table is created in init-schema column order, including nullable
/// `worktree_id`. An existing table is not assumed complete: every required
/// column must already be present. Existing `idx_ref_name_timestamp` and
/// `idx_reflog_worktree` indexes must already have the canonical column
/// order; a same-name index with the wrong table, order, uniqueness, or
/// partial predicate is rejected. Missing indexes are created.
#[cfg(feature = "storage-sqlite")]
async fn clone_ensure_reflog_schema(
    txn: &DatabaseTransaction,
    op_label: &str,
) -> Result<(), CloneError> {
    use sea_orm::ConnectionTrait;

    let probe = sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Sqlite,
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='reflog' LIMIT 1".to_string(),
    );
    let existing = txn.query_one_raw(probe).await.map_err(|error| {
        clone_context_setup_error(
            format!("failed to {op_label}: failed to inspect the reflog table"),
            &error,
        )
    })?;
    if existing.is_none() {
        clone_exec_ddl_with_busy_retry(
            txn,
            "CREATE TABLE IF NOT EXISTS `reflog` (
            `id` INTEGER PRIMARY KEY AUTOINCREMENT,
            `ref_name` TEXT NOT NULL,
            `old_oid` TEXT NOT NULL,
            `new_oid` TEXT NOT NULL,
            `committer_name` TEXT NOT NULL,
            `committer_email` TEXT NOT NULL,
            `timestamp` INTEGER NOT NULL,
            `action` TEXT NOT NULL,
            `message` TEXT NOT NULL,
            `worktree_id` TEXT
        )",
            &format!("failed to {op_label}: failed to create the reflog table"),
        )
        .await?;
    } else {
        let info = txn
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA table_info('reflog')".to_string(),
            ))
            .await
            .map_err(|error| {
                clone_context_setup_error(
                    format!("failed to {op_label}: failed to inspect reflog columns"),
                    &error,
                )
            })?;
        let mut present = Vec::with_capacity(info.len());
        for row in info {
            present.push(row.try_get_by_index::<String>(1).map_err(|error| {
                clone_context_setup_error(
                    format!("failed to {op_label}: failed to read reflog column metadata"),
                    &error,
                )
            })?);
        }
        const REQUIRED: [&str; 10] = [
            "id",
            "ref_name",
            "old_oid",
            "new_oid",
            "committer_name",
            "committer_email",
            "timestamp",
            "action",
            "message",
            "worktree_id",
        ];
        let missing: Vec<&str> = REQUIRED
            .into_iter()
            .filter(|column| !present.iter().any(|name| name == column))
            .collect();
        if !missing.is_empty() {
            return Err(CloneError::SetupFailed {
                message: format!(
                    "failed to {op_label}: incompatible reflog table is missing required column(s): {}",
                    missing.join(", ")
                ),
            });
        }
    }
    clone_require_reflog_index(
        txn,
        op_label,
        "idx_ref_name_timestamp",
        &["ref_name", "timestamp"],
        "CREATE INDEX IF NOT EXISTS idx_ref_name_timestamp ON `reflog`(`ref_name`, `timestamp`)",
    )
    .await?;
    clone_require_reflog_index(
        txn,
        op_label,
        "idx_reflog_worktree",
        &["ref_name", "worktree_id", "timestamp"],
        "CREATE INDEX IF NOT EXISTS idx_reflog_worktree
    ON `reflog`(`ref_name`, `worktree_id`, `timestamp`);",
    )
    .await?;
    Ok(())
}

/// Accept a canonical reflog index or create it. SQLite folds index
/// identifiers without case, while `sqlite_master.name` keeps the original
/// spelling. An existing case-variant is validated, never skipped. Creation
/// is also re-checked before the schema is accepted.
#[cfg(feature = "storage-sqlite")]
async fn clone_require_reflog_index(
    txn: &DatabaseTransaction,
    op_label: &str,
    name: &str,
    expected: &[&str],
    create_sql: &str,
) -> Result<(), CloneError> {
    let mut matches = clone_matching_reflog_indexes(txn, op_label, name).await?;
    if matches.len() > 1 {
        return Err(CloneError::SetupFailed {
            message: format!(
                "failed to {op_label}: reflog index {name} matches {} case-variant sqlite_master entries",
                matches.len()
            ),
        });
    }
    if matches.is_empty() {
        clone_exec_ddl_with_busy_retry(
            txn,
            create_sql,
            &format!("failed to {op_label}: failed to create reflog index {name}"),
        )
        .await?;
        matches = clone_matching_reflog_indexes(txn, op_label, name).await?;
        if matches.len() != 1 {
            return Err(CloneError::SetupFailed {
                message: format!(
                    "failed to {op_label}: reflog index {name} was not created with a single definition"
                ),
            });
        }
    }
    let (actual_name, table, sql) = matches.remove(0);
    clone_validate_reflog_index(
        txn,
        op_label,
        name,
        &actual_name,
        &table,
        sql.as_deref(),
        expected,
    )
    .await
}

#[cfg(feature = "storage-sqlite")]
async fn clone_matching_reflog_indexes(
    txn: &DatabaseTransaction,
    op_label: &str,
    name: &str,
) -> Result<Vec<(String, String, Option<String>)>, CloneError> {
    use sea_orm::ConnectionTrait;

    let rows = txn
        .query_all_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'index' AND LOWER(name) = LOWER(?)",
            [name.into()],
        ))
        .await
        .map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to inspect reflog index {name}"),
                &error,
            )
        })?;
    let mut matched = Vec::with_capacity(rows.len());
    for row in rows {
        let index_name = row.try_get_by_index::<String>(0).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read the name of reflog index {name}"),
                &error,
            )
        })?;
        let table = row.try_get_by_index::<String>(1).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read the table of reflog index {name}"),
                &error,
            )
        })?;
        let sql = row.try_get_by_index::<Option<String>>(2).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read the SQL of reflog index {name}"),
                &error,
            )
        })?;
        matched.push((index_name, table, sql));
    }
    Ok(matched)
}

#[cfg(feature = "storage-sqlite")]
async fn clone_validate_reflog_index(
    txn: &DatabaseTransaction,
    op_label: &str,
    name: &str,
    actual_name: &str,
    table: &str,
    sql: Option<&str>,
    expected: &[&str],
) -> Result<(), CloneError> {
    use sea_orm::ConnectionTrait;

    let label = if actual_name.eq_ignore_ascii_case(name) && actual_name != name {
        format!("{name} ({actual_name})")
    } else {
        name.to_string()
    };
    if table != "reflog" {
        return Err(CloneError::SetupFailed {
            message: format!(
                "failed to {op_label}: reflog index {label} belongs to table '{table}' instead of reflog"
            ),
        });
    }
    if !clone_reflog_index_ident(actual_name) {
        return Err(CloneError::SetupFailed {
            message: format!("failed to {op_label}: reflog index {label} has an unsafe identifier"),
        });
    }
    let sql_is_partial = match sql {
        Some(sql) => sql
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("where")),
        None => true,
    };
    let listed = txn
        .query_all_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "PRAGMA index_list('reflog')".to_string(),
        ))
        .await
        .map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to list reflog indexes"),
                &error,
            )
        })?;
    let mut unique = None;
    let mut partial = None;
    for row in listed {
        let index_name = row.try_get_by_index::<String>(1).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read a reflog index name"),
                &error,
            )
        })?;
        if !index_name.eq_ignore_ascii_case(actual_name) {
            continue;
        }
        unique = Some(row.try_get_by_index::<i64>(2).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read uniqueness of reflog index {label}"),
                &error,
            )
        })?);
        partial = Some(row.try_get_by_index::<i64>(4).map_err(|error| {
            clone_context_setup_error(
                format!(
                    "failed to {op_label}: failed to read partial flag of reflog index {label}"
                ),
                &error,
            )
        })?);
        break;
    }
    let Some(unique) = unique else {
        return Err(CloneError::SetupFailed {
            message: format!("failed to {op_label}: reflog index {label} is not listed on reflog"),
        });
    };
    let Some(partial) = partial else {
        return Err(CloneError::SetupFailed {
            message: format!("failed to {op_label}: reflog index {label} has no partial flag"),
        });
    };
    if unique != 0 || partial != 0 || sql_is_partial {
        return Err(CloneError::SetupFailed {
            message: format!(
                "failed to {op_label}: reflog index {label} must be a non-unique, non-partial index"
            ),
        });
    }
    let info = txn
        .query_all_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            format!("PRAGMA index_info('{actual_name}')"),
        ))
        .await
        .map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to inspect columns of reflog index {label}"),
                &error,
            )
        })?;
    let mut ordered = Vec::with_capacity(info.len());
    for row in info {
        let seqno = row.try_get_by_index::<i64>(0).map_err(|error| {
            clone_context_setup_error(
                format!(
                    "failed to {op_label}: failed to read column order of reflog index {label}"
                ),
                &error,
            )
        })?;
        let column = row.try_get_by_index::<String>(2).map_err(|error| {
            clone_context_setup_error(
                format!("failed to {op_label}: failed to read a column of reflog index {label}"),
                &error,
            )
        })?;
        ordered.push((seqno, column));
    }
    ordered.sort_by_key(|(seqno, _)| *seqno);
    let actual: Vec<&str> = ordered.iter().map(|(_, column)| column.as_str()).collect();
    if actual != expected {
        return Err(CloneError::SetupFailed {
            message: format!(
                "failed to {op_label}: reflog index {label} has columns [{}]; expected [{}]",
                actual.join(", "),
                expected.join(", ")
            ),
        });
    }
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
fn clone_reflog_index_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Insert the clone reflog on the caller's transaction without reading `HEAD`
/// unless a branch entry is required. Failures stay inside the transaction so
/// the caller can roll the preceding mutations back.
#[cfg(feature = "storage-sqlite")]
async fn clone_insert_reflog_sqlite(
    txn: &DatabaseTransaction,
    context: &ReflogContext,
    insert_ref: bool,
    op_label: &str,
) -> Result<(), CloneError> {
    clone_ensure_reflog_schema(txn, op_label).await?;
    let branch_ref = if insert_ref {
        match Head::current_result_with_conn(txn).await {
            Ok(Head::Branch(branch_name)) => Some(format!("refs/heads/{branch_name}")),
            Ok(Head::Detached(_)) => None,
            Err(error) => {
                return Err(CloneError::SetupFailed {
                    message: format!("failed to {op_label}: {error:#}"),
                });
            }
        }
    } else {
        None
    };
    crate::internal::reflog::Reflog::insert_single_entry(
        txn,
        context,
        crate::internal::reflog::HEAD,
    )
    .await
    .map_err(|error| CloneError::SetupFailed {
        message: format!("failed to {op_label}: {error:#}"),
    })?;
    if let Some(error) = clone_test_failpoint("reflog-insert") {
        return Err(CloneError::SetupFailed {
            message: format!("failed to {op_label}: {error:#}"),
        });
    }
    if let Some(branch_ref) = branch_ref.as_deref() {
        crate::internal::reflog::Reflog::insert_single_entry(txn, context, branch_ref)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to {op_label}: {error:#}"),
            })?;
    }
    Ok(())
}

/// SQLite setup reflog transaction on a fallibly acquired connection.
///
/// The writer lock is taken on that same connection. The mutation and reflog
/// insert commit together, or the transaction rolls back. This does not
/// re-enter the worktree-scoped convenience connection.
#[cfg(feature = "storage-sqlite")]
async fn clone_with_reflog_sqlite<F>(
    context: ReflogContext,
    operation: F,
    insert_ref: bool,
    op_label: &str,
) -> Result<(), CloneError>
where
    for<'b> F: FnOnce(
        &'b DatabaseTransaction,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), sea_orm::DbErr>> + Send + 'b>,
    >,
    F: Send + 'static,
{
    let db = clone_sqlite_conn(op_label)
        .await
        .map_err(|error| CloneError::SetupFailed {
            message: format!("failed to {op_label}: {error:#}"),
        })?;
    let txn = db::begin_write_transaction(&db)
        .await
        .map_err(|error| CloneError::SetupFailed {
            message: format!("failed to {op_label}: {error:#}"),
        })?;
    let result = async {
        operation(&txn)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to {op_label}: {error:#}"),
            })?;
        clone_insert_reflog_sqlite(&txn, &context, insert_ref, op_label).await?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => txn.commit().await.map_err(|error| CloneError::SetupFailed {
            message: format!("failed to {op_label}: {error:#}"),
        }),
        Err(error) => {
            let _ = txn.rollback().await;
            Err(error)
        }
    }
}

#[cfg(not(feature = "storage-sqlite"))]
async fn clone_with_reflog_sqlite<F>(
    context: ReflogContext,
    operation: F,
    insert_ref: bool,
    op_label: &str,
) -> Result<(), CloneError>
where
    for<'b> F: FnOnce(
        &'b DatabaseTransaction,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), sea_orm::DbErr>> + Send + 'b>,
    >,
    F: Send + 'static,
{
    let _ = (context, insert_ref);
    let _ = std::future::ready(operation).await;
    Err(CloneError::SetupFailed {
        message: format!("failed to {op_label}: SQLite storage backend is disabled in this build"),
    })
}

/// Legacy promote-from-tracking helper retained for unit coverage of the
/// pre-CL-12 layout transform (production `--mirror` uses
/// [`setup_mirror_repository`] after a `+refs/*:refs/*` fetch).
#[cfg(all(test, feature = "storage-sqlite"))]
async fn normalize_mirror_refs(remote_name: &str) -> Result<(), CloneError> {
    let db = get_db_conn_instance().await;
    let managed = db::managed_conn(&db);
    let tracking = Branch::list_branches_result_with_conn(&managed, Some(remote_name))
        .await
        .map_err(|source| CloneError::LocalBranchState { source })?;

    let tracking_prefix = format!("refs/remotes/{remote_name}/");
    for branch in &tracking {
        // Tracking branches are stored under their full `refs/remotes/<remote>/`
        // path; strip it to get the short name for the local `refs/heads/` ref.
        let short_name = branch
            .name
            .strip_prefix(&tracking_prefix)
            .unwrap_or(&branch.name);
        // Promote every fetched tracking ref to a verbatim local branch
        // (idempotent: the default branch already exists from setup_repository
        // and is simply re-affirmed). We promote ALL tracking rows rather than
        // trying to filter by namespace: Libra's fetch collapses both real
        // branches (`refs/heads/mr/*`) and merge-request refs (`refs/mr/*`) into
        // the same `refs/remotes/<remote>/mr/*` tracking namespace, so the
        // provenance needed to filter is gone — skipping would silently drop real
        // branches. Such refs are therefore mirrored as `refs/heads/mr/*`.
        Branch::update_branch_with_conn(&managed, short_name, &branch.commit.to_string(), None)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to create mirror branch '{short_name}': {error:#}"),
            })?;
        // A mirror keeps no remote-tracking refs.
        Branch::delete_branch_result_with_conn(&managed, &branch.name, Some(remote_name))
            .await
            .map_err(|source| CloneError::LocalBranchState { source })?;
    }

    // The fetch also caches the remote's HEAD as a `Head` row
    // (`refs/remotes/<remote>/HEAD`), which is a tracking ref a mirror must not
    // keep. It is not a `Branch` row, so delete it directly.
    {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

        use crate::internal::model::reference;

        reference::Entity::delete_many()
            .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
            .filter(reference::Column::Remote.eq(remote_name))
            .exec(&managed)
            .await
            .map_err(|error| CloneError::SetupFailed {
                message: format!("failed to drop mirror remote HEAD: {error:#}"),
            })?;
    }

    // Record the mirror marker (matching Git's `remote.<name>.mirror=true`). We
    // deliberately do NOT write a `+refs/*:refs/*` fetch refspec: Libra's fetch
    // does not honor it, so recording it would falsely imply mirror-aware
    // refreshes.
    let _ = ConfigKv::set_with_conn(
        &managed,
        &format!("remote.{remote_name}.mirror"),
        "true",
        false,
    )
    .await;
    Ok(())
}

/// Peel a tag target object ID (lightweight or annotated, including nested
/// annotated tags) to its underlying commit ID for detached-HEAD checkout.
fn peel_tag_to_commit_oid(target_oid_str: &str, tag_name: &str) -> Result<ObjectHash, CloneError> {
    let mut current =
        crate::internal::object_format::parse_repo_oid(target_oid_str).map_err(|error| {
            clone_context_setup_error(
                format!("invalid object id '{target_oid_str}' for tag '{tag_name}'"),
                &error,
            )
        })?;
    let storage = crate::utils::client_storage::ClientStorage::try_init(path::objects()).map_err(
        |error| CloneError::SetupFailed {
            message: format!(
                "failed to open object store while resolving tag '{tag_name}': {error:#}"
            ),
        },
    )?;
    let mut visited = std::collections::HashSet::new();
    loop {
        if !visited.insert(current) {
            return Err(CloneError::SetupFailed {
                message: format!("tag '{tag_name}' contains a cyclic tag object reference"),
            });
        }
        let obj_type =
            storage
                .get_object_type(&current)
                .map_err(|error| CloneError::SetupFailed {
                    message: format!(
                        "failed to inspect object '{current}' for tag '{tag_name}': {error:#}"
                    ),
                })?;
        match obj_type {
            git_internal::internal::object::types::ObjectType::Commit => return Ok(current),
            git_internal::internal::object::types::ObjectType::Tag => {
                let tag_obj: git_internal::internal::object::tag::Tag =
                    crate::command::load_object(&current).map_err(|error| {
                        CloneError::SetupFailed {
                            message: format!(
                                "failed to load tag object '{current}' for tag '{tag_name}': {error:#}"
                            ),
                        }
                    })?;
                current = tag_obj.object_hash;
            }
            other => {
                return Err(CloneError::SetupFailed {
                    message: format!(
                        "tag '{tag_name}' points to {other:?} '{current}', expected a commit"
                    ),
                });
            }
        }
    }
}

/// Sets up the local repository after a clone by configuring the remote,
/// setting up the initial branch (or detached HEAD for a tag start point),
/// and creating the first reflog entry.
/// Skips checking out the worktree when `checkout_worktree` is `false` (bare clone).
/// This function is `pub(crate)` to allow reuse by the `convert` module for
/// importing existing Git repositories during `libra init --from-git-repository`.
pub(crate) async fn setup_repository(
    remote_config: RemoteConfig,
    start_point: CloneStartPoint,
    checkout_worktree: bool,
    single_branch: bool,
    advertised_head: bool,
    detached_source: bool,
) -> Result<SetupResult, CloneError> {
    // The remote configuration keeps the real URL for transport/auth; reflog
    // entries are user-visible durable history and must never store credentials.
    let reflog_from = crate::utils::redact::redact_url_credentials(&remote_config.url);
    let backend = crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CloneError::SetupFailed {
            message: format!("failed to detect repository backend: {error:#}"),
        }
    })?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to open repository git store: {error:#}"),
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("failed to open repository config store: {error:#}"),
                })?;
            if let CloneStartPoint::Tag(tag_name) = start_point {
                let tag_ref = crate::internal::tag::find_tag_ref_with_store(&*git_store, &tag_name)
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("failed to look up tag '{tag_name}': {error:#}"),
                    })?
                    .ok_or_else(|| CloneError::RemoteBranchNotFound {
                        branch: tag_name.clone(),
                        remote: remote_config.name.clone(),
                    })?;
                let target_oid_str = tag_ref.target.ok_or_else(|| CloneError::SetupFailed {
                    message: format!("tag '{tag_name}' has no target object id"),
                })?;
                let commit_oid = peel_tag_to_commit_oid(&target_oid_str, &tag_name)?;
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid: commit_oid.to_string(),
                    action: ReflogAction::Clone {
                        from: reflog_from.clone(),
                    },
                };
                let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                    &*config_store,
                    &context,
                    crate::internal::reflog::HEAD,
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("{error:#}"),
                })?;
                let head_key = crate::storage::git_store::RefKey::LocalHead {
                    worktree_id: crate::utils::util::current_worktree_id(),
                };
                let existing_head = git_store.get_ref(&head_key).await.map_err(|error| {
                    CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    }
                })?;
                match git_store
                    .update_ref_cas(
                        &head_key,
                        existing_head.as_ref(),
                        Some(&crate::storage::git_store::RefTarget::Direct(
                            commit_oid.to_string(),
                        )),
                        &[head_reflog],
                    )
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    })? {
                    crate::storage::git_store::RefCasOutcome::Applied { .. } => {}
                    crate::storage::git_store::RefCasOutcome::CasConflict { .. } => {
                        return Err(CloneError::SetupFailed {
                            message: format!(
                                "concurrent modification detected while updating HEAD for tag '{tag_name}'"
                            ),
                        });
                    }
                }
                ConfigKv::set_with_store(
                    &*config_store,
                    &format!("remote.{}.url", remote_config.name),
                    &remote_config.url,
                    false,
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!(
                        "failed to persist remote.{}.url: {error:#}",
                        remote_config.name
                    ),
                })?;
                let spec = if single_branch && !detached_source {
                    Some(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}"))
                } else if !single_branch && !detached_source {
                    Some(format!(
                        "+refs/heads/*:refs/remotes/{}/*",
                        remote_config.name
                    ))
                } else {
                    None
                };
                if let Some(spec) = spec {
                    let fetch_key = format!("remote.{}.fetch", remote_config.name);
                    let existing = ConfigKv::get_all_with_store(&*config_store, &fetch_key)
                        .await
                        .map_err(|error| CloneError::SetupFailed {
                            message: format!("failed to inspect {fetch_key}: {error:#}"),
                        })?;
                    if !existing.iter().any(|entry| entry.value == spec) {
                        ConfigKv::add_with_store(&*config_store, &fetch_key, &spec, false)
                            .await
                            .map_err(|error| CloneError::SetupFailed {
                                message: format!("failed to persist {fetch_key}: {error:#}"),
                            })?;
                    }
                }
                drop(git_store);
                drop(config_store);

                if checkout_worktree {
                    command::restore::execute_checked_typed(RestoreArgs {
                        overlay: false,
                        no_overlay: false,
                        ours: false,
                        theirs: false,
                        ignore_unmerged: false,
                        merge: false,
                        conflict: None,
                        worktree: true,
                        staged: true,
                        source: Some(commit_oid.to_string()),
                        pathspec: vec![util::working_dir_string()],
                        pathspec_from_file: None,
                        pathspec_file_nul: false,
                        no_progress: false,
                    })
                    .await
                    .map_err(|source| CloneError::CheckoutFailed { source })?;
                }
                return Ok(SetupResult {
                    branch_name: None,
                    detached_head: true,
                });
            }

            let remote_head =
                Head::remote_current_result_with_store(&*git_store, &remote_config.name)
                    .await
                    .map_err(|source| map_remote_head_error(&remote_config.name, source))?;
            let branch_to_checkout = match start_point {
                CloneStartPoint::Branch(branch_name) => Some(branch_name),
                CloneStartPoint::Default if advertised_head => match remote_head {
                    Some(Head::Branch(name)) => Some(name),
                    _ => {
                        default_tracked_branch_with_store(&*git_store, &remote_config.name).await?
                    }
                },
                CloneStartPoint::Default => {
                    default_tracked_branch_with_store(&*git_store, &remote_config.name).await?
                }
                CloneStartPoint::Tag(_) => None,
            };
            if let Some(branch_name) = branch_to_checkout {
                let remote_tracking_ref =
                    format!("refs/remotes/{}/{}", remote_config.name, branch_name);
                let origin_branch = Branch::find_branch_result_with_store(
                    &*git_store,
                    &remote_tracking_ref,
                    Some(&remote_config.name),
                )
                .await
                .map_err(|source| CloneError::LocalBranchState { source })?
                .ok_or_else(|| CloneError::RemoteBranchNotFound {
                    branch: branch_name.clone(),
                    remote: remote_config.name.clone(),
                })?;

                let action = ReflogAction::Clone {
                    from: reflog_from.clone(),
                };
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid: origin_branch.commit.to_string(),
                    action,
                };
                let branch_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                    &*config_store,
                    &context,
                    &format!("refs/heads/{branch_name}"),
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("{error:#}"),
                })?;
                let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                    &*config_store,
                    &context,
                    crate::internal::reflog::HEAD,
                )
                .await
                .map_err(|error| CloneError::SetupFailed {
                    message: format!("{error:#}"),
                })?;
                let branch_key = crate::storage::git_store::RefKey::LocalBranch {
                    name: branch_name.clone(),
                };
                let existing_branch = git_store.get_ref(&branch_key).await.map_err(|error| {
                    CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    }
                })?;
                let _ = git_store
                    .update_ref_cas(
                        &branch_key,
                        existing_branch.as_ref(),
                        Some(&crate::storage::git_store::RefTarget::Direct(
                            origin_branch.commit.to_string(),
                        )),
                        &[branch_reflog],
                    )
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    })?;
                let head_key = crate::storage::git_store::RefKey::LocalHead {
                    worktree_id: crate::utils::util::current_worktree_id(),
                };
                let existing_head = git_store.get_ref(&head_key).await.map_err(|error| {
                    CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    }
                })?;
                let _ = git_store
                    .update_ref_cas(
                        &head_key,
                        existing_head.as_ref(),
                        Some(&crate::storage::git_store::RefTarget::Symbolic(
                            branch_name.clone(),
                        )),
                        &[head_reflog],
                    )
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("{error:#}"),
                    })?;

                if let Some(error) = clone_test_failpoint("tracking-config") {
                    return Err(clone_context_setup_error(
                        "failed to write tracking configuration",
                        &error,
                    ));
                }
                let merge_ref = format!("refs/heads/{}", branch_name);
                let merge_key = format!("branch.{}.merge", branch_name);
                ConfigKv::set_with_store(&*config_store, &merge_key, &merge_ref, false)
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to write tracking config '{merge_key}': {error:#}"
                        ),
                    })?;
                let remote_key = format!("branch.{}.remote", branch_name);
                ConfigKv::set_with_store(&*config_store, &remote_key, &remote_config.name, false)
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!(
                            "failed to write tracking config '{remote_key}': {error:#}"
                        ),
                    })?;
                let url_key = format!("remote.{}.url", remote_config.name);
                ConfigKv::set_with_store(&*config_store, &url_key, &remote_config.url, false)
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("failed to write tracking config '{url_key}': {error:#}"),
                    })?;
                let spec = if single_branch && !detached_source {
                    Some(format!(
                        "+refs/heads/{branch_name}:refs/remotes/{}/{branch_name}",
                        remote_config.name
                    ))
                } else if !single_branch && !detached_source {
                    Some(format!(
                        "+refs/heads/*:refs/remotes/{}/*",
                        remote_config.name
                    ))
                } else {
                    None
                };
                if let Some(spec) = spec {
                    let fetch_key = format!("remote.{}.fetch", remote_config.name);
                    let already_present = ConfigKv::get_all_with_store(&*config_store, &fetch_key)
                        .await
                        .map_err(|error| CloneError::SetupFailed {
                            message: format!(
                                "failed to inspect tracking config '{fetch_key}': {error:#}"
                            ),
                        })?
                        .iter()
                        .any(|entry| entry.value == spec);
                    if !already_present {
                        ConfigKv::add_with_store(&*config_store, &fetch_key, &spec, false)
                            .await
                            .map_err(|error| CloneError::SetupFailed {
                                message: format!(
                                    "failed to write tracking config '{fetch_key}': {error:#}"
                                ),
                            })?;
                    }
                }
                drop(git_store);
                drop(config_store);

                if checkout_worktree {
                    command::restore::execute_checked_typed(RestoreArgs {
                        overlay: false,
                        no_overlay: false,
                        ours: false,
                        theirs: false,
                        ignore_unmerged: false,
                        merge: false,
                        conflict: None,
                        worktree: true,
                        staged: true,
                        source: None,
                        pathspec: vec![util::working_dir_string()],
                        pathspec_from_file: None,
                        pathspec_file_nul: false,
                        no_progress: false,
                    })
                    .await
                    .map_err(|source| CloneError::CheckoutFailed { source })?;
                }
                Ok(SetupResult {
                    branch_name: Some(branch_name),
                    detached_head: false,
                })
            } else {
                let url_key = format!("remote.{}.url", remote_config.name);
                ConfigKv::set_with_store(&*config_store, &url_key, &remote_config.url, false)
                    .await
                    .map_err(|error| {
                        clone_context_setup_error(
                            format!("failed to write remote config '{url_key}'"),
                            &error,
                        )
                    })?;
                Ok(SetupResult {
                    branch_name: None,
                    detached_head: false,
                })
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = clone_acquire_sqlite("set up the clone database").await?;
            let managed = db::managed_conn(&db);
            if let CloneStartPoint::Tag(tag_name) = start_point {
                let tag_ref = crate::internal::tag::find_tag_ref_with_conn(&managed, &tag_name)
                    .await
                    .map_err(|error| CloneError::SetupFailed {
                        message: format!("failed to look up tag '{tag_name}': {error:#}"),
                    })?
                    .ok_or_else(|| CloneError::RemoteBranchNotFound {
                        branch: tag_name.clone(),
                        remote: remote_config.name.clone(),
                    })?;
                let target_oid_str = tag_ref.target.ok_or_else(|| CloneError::SetupFailed {
                    message: format!("tag '{tag_name}' has no target object id"),
                })?;
                let commit_oid = peel_tag_to_commit_oid(&target_oid_str, &tag_name)?;
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid: commit_oid.to_string(),
                    action: ReflogAction::Clone {
                        from: reflog_from.clone(),
                    },
                };
                clone_with_reflog_sqlite(
                    context,
                    move |txn: &DatabaseTransaction| {
                        Box::pin(async move {
                            Head::update_result_with_conn(txn, Head::Detached(commit_oid), None)
                                .await
                                .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;

                            ConfigKv::set_with_conn(
                                txn,
                                &format!("remote.{}.url", remote_config.name),
                                &remote_config.url,
                                false,
                            )
                            .await
                            .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;
                            let spec = if single_branch && !detached_source {
                                Some(format!("+refs/tags/{tag_name}:refs/tags/{tag_name}"))
                            } else if !single_branch && !detached_source {
                                Some(format!(
                                    "+refs/heads/*:refs/remotes/{}/*",
                                    remote_config.name
                                ))
                            } else {
                                None
                            };
                            if let Some(spec) = spec {
                                let fetch_key = format!("remote.{}.fetch", remote_config.name);
                                let existing =
                                    ConfigKv::get_all_with_conn(txn, &fetch_key).await.map_err(
                                        |error| sea_orm::DbErr::Custom(format!("{error:#}")),
                                    )?;
                                if !existing.iter().any(|entry| entry.value == spec) {
                                    ConfigKv::add_with_conn(txn, &fetch_key, &spec, false)
                                        .await
                                        .map_err(|error| {
                                            sea_orm::DbErr::Custom(format!("{error:#}"))
                                        })?;
                                }
                            }
                            Ok(())
                        })
                    },
                    false,
                    "configure the ordinary tag clone repository",
                )
                .await?;

                if checkout_worktree {
                    command::restore::execute_checked_typed(RestoreArgs {
                        overlay: false,
                        no_overlay: false,
                        ours: false,
                        theirs: false,
                        ignore_unmerged: false,
                        merge: false,
                        conflict: None,
                        worktree: true,
                        staged: true,
                        source: Some(commit_oid.to_string()),
                        pathspec: vec![util::working_dir_string()],
                        pathspec_from_file: None,
                        pathspec_file_nul: false,
                        no_progress: false,
                    })
                    .await
                    .map_err(|source| CloneError::CheckoutFailed { source })?;
                }
                return Ok(SetupResult {
                    branch_name: None,
                    detached_head: true,
                });
            }

            let remote_head = Head::remote_current_result_with_conn(&managed, &remote_config.name)
                .await
                .map_err(|source| map_remote_head_error(&remote_config.name, source))?;

            let branch_to_checkout = match start_point {
                CloneStartPoint::Branch(branch_name) => Some(branch_name),
                CloneStartPoint::Default if advertised_head => match remote_head {
                    Some(Head::Branch(name)) => Some(name),
                    _ => default_tracked_branch(&managed, &remote_config.name).await?,
                },
                CloneStartPoint::Default => {
                    default_tracked_branch(&managed, &remote_config.name).await?
                }
                CloneStartPoint::Tag(_) => None,
            };

            if let Some(branch_name) = branch_to_checkout {
                let remote_tracking_ref =
                    format!("refs/remotes/{}/{}", remote_config.name, branch_name);
                let origin_branch = Branch::find_branch_result_with_conn(
                    &managed,
                    &remote_tracking_ref,
                    Some(&remote_config.name),
                )
                .await
                .map_err(|source| CloneError::LocalBranchState { source })?
                .ok_or_else(|| CloneError::RemoteBranchNotFound {
                    branch: branch_name.clone(),
                    remote: remote_config.name.clone(),
                })?;

                let action = ReflogAction::Clone {
                    from: reflog_from.clone(),
                };
                let context = ReflogContext {
                    old_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                    new_oid: origin_branch.commit.to_string(),
                    action,
                };

                // Clone the branch name before moving it into the closure.
                let branch_name_for_result = branch_name.clone();
                clone_with_reflog_sqlite(
                    context,
                    move |txn: &DatabaseTransaction| {
                        Box::pin(async move {
                            Branch::update_branch_with_conn(
                                txn,
                                &branch_name,
                                &origin_branch.commit.to_string(),
                                None,
                            )
                            .await?;
                            Head::update_result_with_conn(
                                txn,
                                Head::Branch(branch_name.to_owned()),
                                None,
                            )
                            .await
                            .map_err(|error| sea_orm::DbErr::Custom(format!("{error:#}")))?;

                            if let Some(error) = clone_test_failpoint("tracking-config") {
                                return Err(sea_orm::DbErr::Custom(format!(
                                    "failed to write tracking configuration: {error:#}"
                                )));
                            }
                            let merge_ref = format!("refs/heads/{}", branch_name);
                            let merge_key = format!("branch.{}.merge", branch_name);
                            ConfigKv::set_with_conn(txn, &merge_key, &merge_ref, false)
                                .await
                                .map_err(|error| {
                                    sea_orm::DbErr::Custom(format!(
                                        "failed to write tracking config '{merge_key}': {error:#}"
                                    ))
                                })?;
                            let remote_key = format!("branch.{}.remote", branch_name);
                            ConfigKv::set_with_conn(txn, &remote_key, &remote_config.name, false)
                                .await
                                .map_err(|error| {
                                    sea_orm::DbErr::Custom(format!(
                                        "failed to write tracking config '{remote_key}': {error:#}"
                                    ))
                                })?;
                            let url_key = format!("remote.{}.url", remote_config.name);
                            ConfigKv::set_with_conn(txn, &url_key, &remote_config.url, false)
                                .await
                                .map_err(|error| {
                                    sea_orm::DbErr::Custom(format!(
                                        "failed to write tracking config '{url_key}': {error:#}"
                                    ))
                                })?;
                            // Every non-mirror, non-revision clone records a fetch
                            // refspec: single-branch narrows it to the checked-out
                            // branch, a plain clone records the standard wildcard
                            // (#876 — without it, appending a refspec later would make
                            // `fetch --prune` trim fields it never owned).
                            let spec = if single_branch && !detached_source {
                                Some(format!(
                                    "+refs/heads/{branch_name}:refs/remotes/{}/{branch_name}",
                                    remote_config.name
                                ))
                            } else if !single_branch && !detached_source {
                                Some(format!(
                                    "+refs/heads/*:refs/remotes/{}/*",
                                    remote_config.name
                                ))
                            } else {
                                None
                            };
                            if let Some(spec) = spec {
                                let fetch_key = format!("remote.{}.fetch", remote_config.name);
                                let already_present = ConfigKv::get_all_with_conn(txn, &fetch_key)
                                    .await
                                    .map_err(|error| {
                                        sea_orm::DbErr::Custom(format!(
                                            "failed to inspect tracking config '{fetch_key}': {error:#}"
                                        ))
                                    })?
                                    .iter()
                                    .any(|entry| entry.value == spec);
                                if !already_present {
                                    ConfigKv::add_with_conn(txn, &fetch_key, &spec, false)
                                        .await
                                        .map_err(|error| {
                                            sea_orm::DbErr::Custom(format!(
                                                "failed to write tracking config '{fetch_key}': {error:#}"
                                            ))
                                        })?;
                                }
                            }
                            Ok(())
                        })
                    },
                    true,
                    "configure the ordinary clone repository",
                )
                .await?;

                if checkout_worktree {
                    command::restore::execute_checked_typed(RestoreArgs {
                        overlay: false,
                        no_overlay: false,
                        ours: false,
                        theirs: false,
                        ignore_unmerged: false,
                        merge: false,
                        conflict: None,
                        worktree: true,
                        staged: true,
                        source: None,
                        pathspec: vec![util::working_dir_string()],
                        pathspec_from_file: None,
                        pathspec_file_nul: false,
                        no_progress: false,
                    })
                    .await
                    .map_err(|source| CloneError::CheckoutFailed { source })?;
                }

                Ok(SetupResult {
                    branch_name: Some(branch_name_for_result),
                    detached_head: false,
                })
            } else {
                let url_key = format!("remote.{}.url", remote_config.name);
                ConfigKv::set_with_conn(&managed, &url_key, &remote_config.url, false)
                    .await
                    .map_err(|error| {
                        clone_context_setup_error(
                            format!("failed to write remote config '{url_key}'"),
                            &error,
                        )
                    })?;

                Ok(SetupResult {
                    branch_name: None,
                    detached_head: false,
                })
            }
        }
    }
}

async fn setup_repository_default_impl(
    remote_config: RemoteConfig,
    checkout_worktree: bool,
    single_branch: bool,
    advertised_head: bool,
) -> Result<Option<String>, CloneError> {
    setup_repository(
        remote_config,
        CloneStartPoint::Default,
        checkout_worktree,
        single_branch,
        advertised_head,
        false,
    )
    .await
    .map(|result| result.branch_name)
}

/// Integration-test entry point into [`setup_repository`] with
/// [`CloneStartPoint::Default`] (used by `urm05_corrupt_remote_head_error` to
/// exercise corrupt/symbolic/missing remote HEAD handling directly).
#[doc(hidden)]
pub async fn setup_repository_default_for_test(
    remote_config: RemoteConfig,
    checkout_worktree: bool,
    single_branch: bool,
    advertised_head: bool,
) -> CliResult<Option<String>> {
    setup_repository_default_impl(
        remote_config,
        checkout_worktree,
        single_branch,
        advertised_head,
    )
    .await
    .map_err(CliError::from)
}

/// Same entry as [`setup_repository_default_for_test`] without wrapping the
/// `SetupFailed` chain in `CliError`, so integration tests can read the nested
/// configuration cause directly.
#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[doc(hidden)]
pub async fn setup_repository_default_error_for_test(
    remote_config: RemoteConfig,
    checkout_worktree: bool,
    single_branch: bool,
    advertised_head: bool,
) -> Result<Option<String>, CloneError> {
    setup_repository_default_impl(
        remote_config,
        checkout_worktree,
        single_branch,
        advertised_head,
    )
    .await
}

/// Same entry as [`setup_repository`] for a tag start point, without wrapping
/// `SetupFailed` in `CliError`, so integration tests can read the tag-target
/// parser diagnostic preserved by `peel_tag_to_commit_oid`.
#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[doc(hidden)]
pub async fn setup_repository_tag_error_for_test(
    remote_config: RemoteConfig,
    tag_name: &str,
) -> Result<(), CloneError> {
    setup_repository(
        remote_config,
        CloneStartPoint::Tag(tag_name.to_string()),
        false,
        false,
        false,
        false,
    )
    .await
    .map(|_| ())
}

async fn default_tracked_branch_with_store(
    store: &dyn crate::storage::git_store::GitStore,
    remote: &str,
) -> Result<Option<String>, CloneError> {
    for name in ["main", "master"] {
        let tracking = format!("refs/remotes/{remote}/{name}");
        if Branch::find_branch_result_with_store(store, &tracking, Some(remote))
            .await
            .map_err(|source| CloneError::LocalBranchState { source })?
            .is_some()
        {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// When the remote advertised no HEAD, check out `main`/`master` only if that
/// tracking ref exists (M-BUNDLE U3). Otherwise leave the clone without a
/// local branch (U4).
async fn default_tracked_branch<C: sea_orm::ConnectionTrait>(
    db: &C,
    remote: &str,
) -> Result<Option<String>, CloneError> {
    for name in ["main", "master"] {
        let tracking = format!("refs/remotes/{remote}/{name}");
        if Branch::find_branch_result_with_conn(db, &tracking, Some(remote))
            .await
            .map_err(|source| CloneError::LocalBranchState { source })?
            .is_some()
        {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// Unit tests for the clone module
/// Unit tests for the clone module
#[cfg(test)]
mod tests {
    #[cfg(feature = "storage-sqlite")]
    use serial_test::serial;
    #[cfg(feature = "storage-sqlite")]
    use tempfile::tempdir;

    use super::*;
    #[cfg(feature = "storage-sqlite")]
    use crate::utils::test::{ChangeDirGuard, ScopedEnvVar};

    #[test]
    fn inferred_clone_destination_follows_git_url_basename() {
        assert_eq!(
            inferred_clone_destination("/tmp/gdeep", false).as_deref(),
            Some("gdeep")
        );
        assert_eq!(
            inferred_clone_destination("/tmp/gdeep", true).as_deref(),
            Some("gdeep.git")
        );
        assert_eq!(
            inferred_clone_destination("/tmp/gdeep.git/", true).as_deref(),
            Some("gdeep.git")
        );
        assert_eq!(
            inferred_clone_destination("/tmp/b1.bundle", false).as_deref(),
            Some("b1")
        );
        assert_eq!(
            inferred_clone_destination("/tmp/b1.bundle", true).as_deref(),
            Some("b1.git")
        );
        assert_eq!(inferred_clone_destination("/tmp/..", false), None);
        assert_eq!(inferred_clone_destination("/tmp/.git", true), None);
        assert_eq!(
            inferred_clone_destination(r"D:\Temp\src-repo", false).as_deref(),
            Some("src-repo")
        );
        assert_eq!(
            inferred_clone_destination(r"D:\Temp\src-repo\", true).as_deref(),
            Some("src-repo.git")
        );
        assert_eq!(
            inferred_clone_destination(r"..\src-repo", false).as_deref(),
            Some("src-repo")
        );
        assert_eq!(
            inferred_clone_destination(r"D:\Temp\src-repo.git", false).as_deref(),
            Some("src-repo")
        );
        assert_eq!(
            inferred_clone_destination(r"D:\Temp\src-repo.bundle", true).as_deref(),
            Some("src-repo.git")
        );
        assert_eq!(
            inferred_clone_destination("git@host:org/repo.git", false).as_deref(),
            Some("repo")
        );
        assert_eq!(
            inferred_clone_destination("file:///D:/Temp/src-repo.git/", false).as_deref(),
            Some("src-repo")
        );
        assert_eq!(inferred_clone_destination(r"C:\", false), None);
        assert_eq!(inferred_clone_destination(r"D:\Temp\..", false), None);
    }

    #[test]
    fn discover_remote_unauthorized_maps_to_auth_permission_denied() {
        let cli = map_discover_remote_error(fetch::FetchError::Discovery {
            remote: "ssh://example.com/repo.git".to_string(),
            source: GitError::UnAuthorized("permission denied".to_string()),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::AuthPermissionDenied);
        assert_eq!(cli.exit_code(), 128);
        assert_eq!(
            cli.hints()[0].as_str(),
            "check SSH key / HTTP credentials and repository access rights"
        );
    }

    #[test]
    fn discover_remote_unsupported_scheme_maps_to_cli_invalid_target() {
        let cli = map_discover_remote_error(fetch::FetchError::InvalidRemoteSpec {
            spec: "ftp://example.com/repo.git".to_string(),
            kind: RemoteSpecErrorKind::UnsupportedScheme,
            reason: "unsupported remote scheme 'ftp'".to_string(),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::CliInvalidTarget);
        assert_eq!(cli.exit_code(), 129);
        assert_eq!(
            cli.hints()[0].as_str(),
            "check the clone URL or scheme, for example `https://`, `ssh`, or a local path"
        );
    }

    #[test]
    fn discover_remote_network_error_maps_to_network_unavailable() {
        let cli = map_discover_remote_error(fetch::FetchError::Discovery {
            remote: "https://example.com/repo.git".to_string(),
            source: GitError::NetworkError("timed out".to_string()),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(cli.exit_code(), 128);
        assert_eq!(
            cli.hints()[0].as_str(),
            "check the remote host, DNS, VPN/proxy, and network connectivity"
        );
    }

    #[test]
    fn discover_remote_host_key_error_maps_to_host_key_hint() {
        let cli = map_discover_remote_error(fetch::FetchError::Discovery {
            remote: "git@example.com/repo.git".to_string(),
            source: GitError::NetworkError(format!(
                "{}fixture private detail",
                crate::internal::protocol::ssh_client::SSH_HOST_KEY_UNCONFIRMED_SIGNAL
            )),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(cli.exit_code(), 128);
        let hint = cli.hints()[0].as_str();
        assert!(
            hint.contains("~/.ssh/known_hosts")
                && hint.contains("trusted")
                && !hint.contains("ssh-keyscan"),
            "host key failure should surface a targeted hint, got: {hint}"
        );
    }

    #[test]
    fn discover_remote_io_error_maps_to_io_read_failed() {
        let cli = map_discover_remote_error(fetch::FetchError::Discovery {
            remote: "/local/repo".to_string(),
            source: GitError::IOError(std::io::Error::other("permission denied")),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(cli.exit_code(), 128);
        assert_eq!(
            cli.hints()[0].as_str(),
            "check filesystem permissions and repository integrity"
        );
    }

    #[test]
    fn changed_http_shallow_boundary_maps_to_network_protocol() {
        let cli = map_fetch_error(fetch::FetchError::ShallowAdvertisementChanged {
            remote: "https://example.test/repo.git".to_string(),
        });
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
        assert_eq!(
            cli.hints()[0].as_str(),
            "retry after the remote repository stops changing"
        );
    }

    #[test]
    fn object_format_mismatch_maps_to_repo_state_invalid_with_blake3_hint() {
        let cli = map_fetch_error(fetch::FetchError::ObjectFormatMismatch {
            remote: git_internal::hash::HashKind::Sha1,
            local: git_internal::hash::HashKind::Blake3,
        });
        assert_eq!(cli.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(cli.stable_code().as_str(), "LBR-REPO-003");
        assert_eq!(cli.exit_code(), 128);
        assert!(
            cli.hints()
                .iter()
                .any(|hint| hint.as_str().contains("blake3")),
            "clone map_fetch_error must surface blake3 extension hint: {:?}",
            cli.hints()
        );
    }

    #[test]
    fn shallow_fetch_protocol_errors_map_to_network_protocol() {
        use crate::internal::protocol::{ChangedShallowAdvertisement, MissingShallowCapability};

        for error in [
            fetch::FetchError::InvalidShallowResponse {
                reason: "invalid object ID".to_string(),
            },
            fetch::FetchError::InvalidAdvertisedShallowBoundary {
                reason: "commit exceeds size limit".to_string(),
            },
            fetch::FetchError::IncompleteFetchedHistory {
                message: "missing parent".to_string(),
            },
            fetch::FetchError::FetchObjects {
                remote: "origin".to_string(),
                source: std::io::Error::other(MissingShallowCapability),
            },
            fetch::FetchError::FetchObjects {
                remote: "origin".to_string(),
                source: std::io::Error::other(ChangedShallowAdvertisement),
            },
        ] {
            let cli = map_fetch_error(error);
            assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
            assert!(!cli.hints().is_empty());
        }
    }

    #[test]
    fn checkout_read_index_maps_to_io_read_failed() {
        let cli = map_checkout_error(RestoreError::ReadIndex);

        assert_eq!(cli.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(cli.exit_code(), 128);
        assert!(!cli.hints().is_empty());
        assert_ne!(cli.hints()[0].as_str(), cli.message());
    }

    #[test]
    fn checkout_resolve_source_maps_to_repo_state_invalid() {
        let cli = map_checkout_error(RestoreError::ResolveSource);

        assert_eq!(cli.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(cli.exit_code(), 128);
        assert!(!cli.hints().is_empty());
        assert_ne!(cli.hints()[0].as_str(), cli.message());
    }

    #[test]
    fn checkout_write_worktree_maps_to_io_write_failed() {
        let detail = "open parent directory 'apps/web': Too many open files";
        let cli = map_checkout_error(RestoreError::WriteWorktree(detail.to_string()));

        assert_eq!(cli.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(cli.exit_code(), 128);
        assert!(cli.message().contains(detail));
        assert!(!cli.hints().is_empty());
        assert_ne!(cli.hints()[0].as_str(), cli.message());
    }

    #[test]
    fn local_branch_state_query_maps_to_io_read_failed() {
        let cli = map_local_branch_state_error(branch::BranchStoreError::Query(
            "database is locked".into(),
        ));

        assert_eq!(cli.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(cli.exit_code(), 128);
    }

    #[test]
    fn local_branch_state_corrupt_maps_to_repo_corrupt() {
        let cli = map_local_branch_state_error(branch::BranchStoreError::Corrupt {
            name: "refs/remotes/origin/main".into(),
            detail: "invalid object id".into(),
        });

        assert_eq!(cli.stable_code(), StableErrorCode::RepoCorrupt);
        assert_eq!(cli.exit_code(), 128);
    }

    #[test]
    fn depth_and_shallow_flags_imply_single_branch_unless_countermanded() {
        use clap::Parser;

        let parse = |args: &[&str]| {
            CloneArgs::try_parse_from(std::iter::once("clone").chain(args.iter().copied()))
                .expect("clone args should parse")
        };

        assert!(
            parse(&["--depth", "1", "https://example.com/r.git"]).effective_single_branch(),
            "S1: --depth implies --single-branch"
        );
        assert!(
            parse(&["--single-branch", "https://example.com/r.git"]).effective_single_branch(),
            "S2: explicit --single-branch"
        );
        assert!(
            !parse(&[
                "--depth",
                "1",
                "--no-single-branch",
                "https://example.com/r.git"
            ])
            .effective_single_branch(),
            "S3: --no-single-branch wins over --depth"
        );
        assert!(
            parse(&["--shallow-since", "yesterday", "https://example.com/r.git"])
                .effective_single_branch(),
            "--shallow-since implies --single-branch even when ignored"
        );
        assert!(
            parse(&["--shallow-exclude", "main", "https://example.com/r.git"])
                .effective_single_branch(),
            "--shallow-exclude implies --single-branch even when ignored"
        );
        assert!(
            !parse(&["--mirror", "--depth", "1", "https://example.com/r.git"])
                .effective_single_branch(),
            "--mirror fetches every namespace"
        );
        assert!(
            !parse(&["https://example.com/r.git"]).effective_single_branch(),
            "default clone fetches all branches"
        );
    }

    #[test]
    fn plain_local_path_uses_local_clone_semantics_unless_no_local_or_file_url() {
        use clap::Parser;

        let parse = |args: &[&str]| {
            CloneArgs::try_parse_from(std::iter::once("clone").chain(args.iter().copied()))
                .expect("clone args should parse")
        };

        assert!(
            remote_spec_is_plain_local_path("/tmp/src"),
            "absolute path is a local clone source"
        );
        assert!(
            remote_spec_is_plain_local_path("./src"),
            "relative path is a local clone source"
        );
        assert!(
            !remote_spec_is_plain_local_path("file:///tmp/src"),
            "file:// uses transport"
        );
        assert!(
            !remote_spec_is_plain_local_path("https://example.com/r.git"),
            "https is not a local path"
        );
        assert!(
            !remote_spec_is_plain_local_path("git@example.com:user/r.git"),
            "scp-like URL is not a local path"
        );

        let plain = parse(&["--depth", "1", "/tmp/src"]);
        assert!(
            !plain.no_local && remote_spec_is_plain_local_path(&plain.remote_repo),
            "L1: plain path + --depth selects local-clone ignore"
        );
        let no_local = parse(&["--no-local", "--depth", "2", "/tmp/src"]);
        assert!(
            no_local.no_local,
            "L3: --no-local keeps transport semantics"
        );
        let local_flag = parse(&["-l", "--depth", "1", "/tmp/src"]);
        assert!(
            !local_flag.no_local,
            "L3: -l restores local-clone semantics"
        );
        let file_url = parse(&["--depth", "1", "file:///tmp/src"]);
        assert!(
            remote_spec_is_file_url(&file_url.remote_repo),
            "file:// stays on the transport path"
        );
    }

    #[test]
    fn clone_should_reject_shallow_only_for_unrequested_shallowness() {
        // Reject only when shallow AND the user did not ask for --depth.
        assert!(clone_should_reject_shallow(true, true, None));
        // In the post-fetch check, --depth makes the shallowness expected, so it
        // is allowed. NOTE: this also (intentionally) suppresses rejection for a
        // shallow SOURCE cloned with --depth on transports that can negotiate
        // shallow boundaries — a documented narrowing vs Git, since Libra cannot
        // tell the two apart at this point. Local Libra --depth is rejected
        // earlier by fetch.
        assert!(!clone_should_reject_shallow(true, true, Some(1)));
        // A non-shallow result never triggers a rejection.
        assert!(!clone_should_reject_shallow(true, false, None));
        // Without the flag, nothing is rejected.
        assert!(!clone_should_reject_shallow(false, true, None));
    }

    #[test]
    fn removed_publish_restore_source_maps_to_cli_invalid_arguments() {
        let cli = CliError::from(CloneError::RemovedPublishRestoreSource);
        assert_eq!(cli.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(cli.exit_code(), 129);
        assert!(
            cli.hints()
                .iter()
                .any(|hint| hint.as_str().contains("`libra cloud`")
                    && hint.as_str().contains("git remote")),
            "migration hint missing: {:?}",
            cli.hints()
        );
    }

    #[test]
    fn removed_publish_restore_source_detects_retired_scheme() {
        let input = concat!("libra", "+", "cloud", "://", "example.test/site");
        assert!(is_removed_publish_restore_source(input));
        assert!(!is_removed_publish_restore_source(
            "https://example.test/repo.git"
        ));
        assert!(!is_removed_publish_restore_source("file:///tmp/repo"));
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn normalize_mirror_refs_promotes_branches_and_clears_tracking() {
        let repo = tempdir().unwrap();
        let home = tempdir().unwrap();
        let _home = ScopedEnvVar::set("HOME", home.path());
        let _test_home = ScopedEnvVar::set("LIBRA_TEST_HOME", home.path());
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());

        let db = get_db_conn_instance().await;
        let hash = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();

        // Simulate a post-fetch state: two remote-tracking branches plus the
        // cached remote HEAD (a `Head` row, not a `Branch` row).
        Branch::update_branch_with_conn(&db, "refs/remotes/origin/main", &hash, Some("origin"))
            .await
            .expect("seed tracking main");
        Branch::update_branch_with_conn(&db, "refs/remotes/origin/feature", &hash, Some("origin"))
            .await
            .expect("seed tracking feature");
        Head::update_with_conn(&db, Head::Branch("main".to_string()), Some("origin")).await;
        assert!(
            Head::remote_current_with_conn(&db, "origin")
                .await
                .is_some(),
            "sanity: remote HEAD seeded"
        );

        normalize_mirror_refs("origin")
            .await
            .expect("mirror normalization succeeds");

        // Every tracking branch is promoted to a local branch.
        let local: Vec<String> = Branch::list_branches_result_with_conn(&db, None)
            .await
            .expect("list local branches")
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert!(
            local.iter().any(|n| n == "main"),
            "main promoted: {local:?}"
        );
        assert!(
            local.iter().any(|n| n == "feature"),
            "feature promoted: {local:?}"
        );

        // No remote-tracking branches and no cached remote HEAD remain.
        let tracking = Branch::list_branches_result_with_conn(&db, Some("origin"))
            .await
            .expect("list tracking branches");
        assert!(
            tracking.is_empty(),
            "no tracking branches remain: {tracking:?}"
        );
        assert!(
            Head::remote_current_with_conn(&db, "origin")
                .await
                .is_none(),
            "remote HEAD tracking ref removed"
        );

        // The mirror marker is recorded.
        assert_eq!(
            config_value("remote.origin.mirror").await.as_deref(),
            Some("true"),
            "mirror marker recorded"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    async fn config_value(key: &str) -> Option<String> {
        ConfigKv::get(key)
            .await
            .expect("config lookup should succeed")
            .map(|entry| entry.value)
    }

    #[test]
    fn clone_error_display_pins_owned_variants() {
        assert_eq!(
            CloneError::CannotInferDestination.to_string(),
            "please specify the destination path explicitly",
        );
        assert_eq!(
            CloneError::DestinationExistsNonEmpty {
                path: PathBuf::from("/tmp/repo"),
            }
            .to_string(),
            "destination path '/tmp/repo' already exists and is not an empty directory",
        );
        assert_eq!(
            CloneError::DestinationAlreadyRepo {
                path: PathBuf::from("/tmp/repo"),
            }
            .to_string(),
            "destination path '/tmp/repo' already contains a libra repository",
        );
        assert_eq!(
            CloneError::RemoteBranchNotFound {
                branch: "feat/x".to_string(),
                remote: "upstream".to_string(),
            }
            .to_string(),
            "remote branch feat/x not found in upstream upstream",
        );
        assert_eq!(
            CloneError::SetupFailed {
                message: "vault missing".to_string(),
            }
            .to_string(),
            "failed to complete clone setup: vault missing",
        );
        assert_eq!(
            CloneError::RemovedPublishRestoreSource.to_string(),
            "this clone source is no longer supported",
        );
    }

    /// Pins the `--json` `CloneOutput` wire contract (documented in
    /// docs/development/commands/clone.md). The ordinary-Git case must carry every
    /// always-present field — including `gitignore_converted` (the
    /// `.gitignore` → `.libraignore` conversion report) — and must OMIT
    /// the optional `source_kind` / `cloud_site` (their
    /// `skip_serializing_if = Option::is_none`). A rename/drop/retype that
    /// silently breaks JSON consumers trips here.
    #[test]
    fn clone_output_json_pins_ordinary_git_contract() {
        let output = CloneOutput {
            path: "/tmp/repo".to_string(),
            bare: false,
            remote_url: "git@github.com:user/repo.git".to_string(),
            remote_name: "origin".to_string(),
            branch: Some("main".to_string()),
            object_format: "sha1".to_string(),
            repo_id: "a1b2c3d4".to_string(),
            vault_signing: true,
            ssh_key_detected: Some("/home/u/.ssh/id_ed25519".to_string()),
            shallow: false,
            warnings: Vec::new(),
            gitignore_converted: vec![".libraignore".to_string(), "sub/.libraignore".to_string()],
            source_kind: None,
            cloud_site: None,
            objects_fetched: Some(42),
            bytes_received: Some(4096),
            bundle_uri: None,
        };

        let value = serde_json::to_value(&output).expect("CloneOutput must serialize");
        let map = value
            .as_object()
            .expect("CloneOutput serializes to an object");

        // Git fetch transfer counts are present (Some) for ordinary Git sources.
        assert_eq!(map.get("objects_fetched"), Some(&serde_json::json!(42)));
        assert_eq!(map.get("bytes_received"), Some(&serde_json::json!(4096)));

        // gitignore_converted is always present (no skip) and carries the
        // converted-file list verbatim.
        assert_eq!(
            map.get("gitignore_converted"),
            Some(&serde_json::json!([".libraignore", "sub/.libraignore"])),
            "gitignore_converted must serialize the converted .libraignore paths",
        );

        // The always-present field set, pinned by name.
        for key in [
            "path",
            "bare",
            "remote_url",
            "branch",
            "object_format",
            "repo_id",
            "vault_signing",
            "ssh_key_detected",
            "shallow",
            "warnings",
            "gitignore_converted",
        ] {
            assert!(
                map.contains_key(key),
                "CloneOutput JSON must contain `{key}`"
            );
        }

        // Optional source fields are omitted for ordinary Git sources.
        assert!(
            !map.contains_key("source_kind"),
            "source_kind must be omitted when None (skip_serializing_if)",
        );
        assert!(
            !map.contains_key("cloud_site"),
            "cloud_site must be omitted when None (skip_serializing_if)",
        );
    }

    /// A bare clone reports no `.gitignore` conversions (clone.md: "Empty
    /// for bare clones"), but the key is still present as an empty array
    /// rather than dropped — JSON consumers can rely on it always existing.
    #[test]
    fn clone_output_json_gitignore_converted_empty_is_present() {
        let output = CloneOutput {
            path: "/tmp/repo.git".to_string(),
            bare: true,
            remote_url: "git@github.com:user/repo.git".to_string(),
            remote_name: "origin".to_string(),
            branch: Some("main".to_string()),
            object_format: "sha1".to_string(),
            repo_id: "a1b2c3d4".to_string(),
            vault_signing: true,
            ssh_key_detected: None,
            shallow: false,
            warnings: Vec::new(),
            gitignore_converted: Vec::new(),
            source_kind: None,
            cloud_site: None,
            objects_fetched: Some(0),
            bytes_received: Some(0),
            bundle_uri: None,
        };

        let value = serde_json::to_value(&output).expect("CloneOutput must serialize");
        assert_eq!(
            value.get("gitignore_converted"),
            Some(&serde_json::json!([])),
            "gitignore_converted must be an empty array, not absent, for bare clones",
        );
    }

    #[test]
    fn ssh_policy_config_error_mapping_clone() {
        let read_err = fetch::SshHostKeyPolicyError::ReadFailed {
            scope: fetch::SshPolicyScope::Global,
        };
        let cli_read = map_discover_remote_error(fetch::FetchError::ConfigRead {
            key: read_err.key().to_string(),
            message: read_err.to_string(),
        });
        assert_eq!(cli_read.stable_code(), StableErrorCode::IoReadFailed);
        assert_ne!(cli_read.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_read.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_read.message().contains("global config"));
        assert!(!cli_read.hints().is_empty());
        let json_read: serde_json::Value =
            serde_json::from_str(&cli_read.render_json()).expect("valid json");
        assert_eq!(json_read["error_code"], "LBR-IO-001");

        let invalid_err = fetch::SshHostKeyPolicyError::InvalidValue {
            scope: fetch::SshPolicyScope::System,
        };
        let cli_invalid = map_discover_remote_error(fetch::FetchError::ConfigRead {
            key: invalid_err.key().to_string(),
            message: invalid_err.to_string(),
        });
        assert_eq!(
            cli_invalid.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
        assert_ne!(cli_invalid.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_invalid.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_invalid.message().contains("system config"));
        assert!(!cli_invalid.hints().is_empty());
        let json_invalid: serde_json::Value =
            serde_json::from_str(&cli_invalid.render_json()).expect("valid json");
        assert_eq!(json_invalid["error_code"], "LBR-CLI-002");

        // Ordinary URL error classification must remain unchanged.
        let url_err = map_discover_remote_error(fetch::FetchError::InvalidRemoteSpec {
            spec: "ftp://example.invalid/repo".to_string(),
            kind: RemoteSpecErrorKind::UnsupportedScheme,
            reason: "unsupported remote scheme 'ftp'".to_string(),
        });
        assert_eq!(url_err.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    #[tokio::test]
    async fn persist_clone_config_entries_propagates_write_errors() {
        let overrides = vec![
            (
                "remote.origin.fetch".to_string(),
                "+refs/grab/*:refs/grab/*".to_string(),
            ),
            ("core.foo".to_string(), "bar".to_string()),
        ];

        // Failure writing the default remote.<name>.fetch mapping aborts before any -c override.
        let mut written = Vec::new();
        let err = persist_clone_config_entries(
            None,
            "origin",
            Some("+refs/heads/*:refs/remotes/origin/*"),
            &overrides,
            |_key, _value| async { Ok(()) },
            |key, value| {
                written.push((key, value));
                async { Err(anyhow::anyhow!("disk full")) }
            },
        )
        .await
        .expect_err("default fetch spec write error must propagate");
        assert_eq!(written.len(), 1);
        assert!(
            matches!(err, CloneError::SetupFailed { ref message } if message.contains("failed to write config 'remote.origin.fetch'") && message.contains("disk full")),
            "unexpected error: {err:?}"
        );

        // Failure writing mirror remote.<name>.url or remote.<name>.mirror propagates immediately.
        let err = persist_clone_config_entries(
            Some("https://example.invalid/repo.git"),
            "origin",
            Some("+refs/*:refs/*"),
            &[],
            |key, _value| async move {
                if key == "remote.origin.url" {
                    Err(anyhow::anyhow!("url write failed"))
                } else {
                    Ok(())
                }
            },
            |_key, _value| async { Ok(()) },
        )
        .await
        .expect_err("mirror url write error must propagate");
        assert!(
            matches!(err, CloneError::SetupFailed { ref message } if message.contains("failed to write config 'remote.origin.url'")),
            "unexpected error: {err:?}"
        );

        let err = persist_clone_config_entries(
            Some("https://example.invalid/repo.git"),
            "origin",
            Some("+refs/*:refs/*"),
            &[],
            |key, _value| async move {
                if key == "remote.origin.mirror" {
                    Err(anyhow::anyhow!("mirror flag write failed"))
                } else {
                    Ok(())
                }
            },
            |_key, _value| async { Ok(()) },
        )
        .await
        .expect_err("mirror flag write error must propagate");
        assert!(
            matches!(err, CloneError::SetupFailed { ref message } if message.contains("failed to write config 'remote.origin.mirror'")),
            "unexpected error: {err:?}"
        );

        // Failure writing a -c override aborts before subsequent overrides are written.
        let mut written = Vec::new();
        let err = persist_clone_config_entries(
            None,
            "origin",
            Some("+refs/heads/*:refs/remotes/origin/*"),
            &overrides,
            |_key, _value| async { Ok(()) },
            |key, value| {
                let fail = key == "remote.origin.fetch" && value == "+refs/grab/*:refs/grab/*";
                written.push((key, value));
                async move {
                    if fail {
                        Err(anyhow::anyhow!("readonly database"))
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await
        .expect_err("-c override write error must propagate");
        assert_eq!(
            written.len(),
            2,
            "must stop immediately on the failing -c entry without writing later keys"
        );
        assert!(
            matches!(err, CloneError::SetupFailed { ref message } if message.contains("failed to write config 'remote.origin.fetch'") && message.contains("readonly database")),
            "unexpected error: {err:?}"
        );

        // Duplicate default fetch spec in -c is deduplicated cleanly.
        let mut written = Vec::new();
        persist_clone_config_entries(
            None,
            "origin",
            Some("+refs/heads/*:refs/remotes/origin/*"),
            &[(
                "Remote.origin.Fetch".to_string(),
                "+refs/heads/*:refs/remotes/origin/*".to_string(),
            )],
            |_key, _value| async { Ok(()) },
            |key, value| {
                written.push((key, value));
                async { Ok(()) }
            },
        )
        .await
        .expect("deduplicated write must succeed");
        assert_eq!(written.len(), 1);
    }

    #[tokio::test]
    async fn persist_clone_config_entries_preserves_nested_anyhow_context() {
        let error = persist_clone_config_entries(
            None,
            "origin",
            Some("+refs/heads/*:refs/remotes/origin/*"),
            &[("core.foo".to_string(), "bar".to_string())],
            |_key, _value| async { Ok(()) },
            |_key, _value| async { Err(anyhow::anyhow!("disk full").context("replaced")) },
        )
        .await
        .expect_err("nested configuration failure must surface as SetupFailed");
        let rendered = error.to_string();
        assert!(
            rendered.contains("failed to write config 'remote.origin.fetch'")
                && rendered.contains("replaced")
                && rendered.contains("disk full"),
            "configuration SetupFailed dropped a nested cause: {rendered}"
        );

        let mirror = persist_clone_config_entries(
            Some("https://example.invalid/repo.git"),
            "origin",
            None,
            &[],
            |_key, _value| async { Err(anyhow::anyhow!("readonly database").context("replaced")) },
            |_key, _value| async { Ok(()) },
        )
        .await
        .expect_err("nested mirror url failure must surface as SetupFailed");
        let rendered = mirror.to_string();
        assert!(
            rendered.contains("failed to write config 'remote.origin.url'")
                && rendered.contains("replaced")
                && rendered.contains("readonly database"),
            "mirror configuration SetupFailed dropped a nested cause: {rendered}"
        );
    }

    #[test]
    fn detached_tag_cleanup_preserves_nested_anyhow_context() {
        let error = anyhow::anyhow!("disk full").context("replaced");
        let rendered = clone_detached_tag_cleanup_error(&error).to_string();
        assert!(
            rendered.contains("failed to clear tags for detached clone")
                && rendered.contains("replaced")
                && rendered.contains("disk full"),
            "detached cleanup SetupFailed dropped a nested cause: {rendered}"
        );
        let vault =
            clone_context_setup_error("failed to clear clone vault signing default", &error)
                .to_string();
        assert!(
            vault.contains("failed to clear clone vault signing default")
                && vault.contains("replaced")
                && vault.contains("disk full"),
            "vault SetupFailed dropped a nested cause: {vault}"
        );
        let sparse =
            clone_context_setup_error("failed to set core.sparseCheckout=true", &error).to_string();
        assert!(
            sparse.contains("failed to set core.sparseCheckout=true")
                && sparse.contains("replaced")
                && sparse.contains("disk full"),
            "sparse SetupFailed dropped a nested cause: {sparse}"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn clone_sqlite_ddl_busy_matches_contention_text() {
        use sea_orm::DbErr;

        assert!(clone_sqlite_ddl_busy(&DbErr::Custom(
            "database is locked".into()
        )));
        assert!(clone_sqlite_ddl_busy(&DbErr::Custom(
            "database schema is locked".into()
        )));
        assert!(!clone_sqlite_ddl_busy(&DbErr::Custom(
            "no such table: reflog".into()
        )));
        assert!(!clone_sqlite_ddl_busy(&DbErr::Custom(
            "UNIQUE constraint failed: reflog.ref_name".into()
        )));
    }

    #[test]
    fn test_normalize_clone_filter_general_dedup_and_combine() {
        assert_eq!(normalize_clone_filter(&[]).expect("empty"), None);

        let dup = normalize_clone_filter(&["blob:none".to_string(), "blob:none".to_string()])
            .expect("duplicate blob:none");
        assert_eq!(dup, Some(ObjectFilter::BlobNone));

        let combined = normalize_clone_filter(&["blob:none".to_string(), "tree:1".to_string()])
            .expect("combine blob:none + tree:1");
        assert_eq!(
            combined.as_ref().map(ObjectFilter::config_value).as_deref(),
            Some("combine:blob:none+tree:1")
        );

        let limit = normalize_clone_filter(&["blob:limit=2k".to_string()]).expect("blob:limit=2k");
        assert_eq!(limit, Some(ObjectFilter::BlobLimit(2048)));

        let obj_type =
            normalize_clone_filter(&["object:type=tree".to_string()]).expect("object:type=tree");
        assert_eq!(
            obj_type,
            Some(ObjectFilter::ObjectType(
                git_internal::internal::object::types::ObjectType::Tree
            ))
        );

        let multi = normalize_clone_filter(&[
            "blob:limit=1k".to_string(),
            "tree:2".to_string(),
            "sparse:oid=main:sp+1".to_string(),
        ])
        .expect("multi-filter combine");
        assert_eq!(
            multi.as_ref().map(ObjectFilter::config_value).as_deref(),
            Some("combine:blob:limit=1024+tree:2+sparse:oid=main:sp%2b1")
        );

        assert!(normalize_clone_filter(&["sparse:path=/tmp/x".to_string()]).is_err());
        assert!(normalize_clone_filter(&["combine:".to_string()]).is_err());
        assert!(normalize_clone_filter(&["object:type=invalid".to_string()]).is_err());
    }

    #[test]
    fn copy_dir_recursive_rejects_nested_and_overlapping_destinations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("work/.libra");
        fs::create_dir_all(&src).expect("create src");
        fs::write(src.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

        let nested = src.join("nested");
        let err = copy_dir_recursive(&src, &nested).expect_err("nested destination must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !nested.exists(),
            "nested destination must not be created on rejection"
        );

        let err_same = copy_dir_recursive(&src, &src).expect_err("same destination must fail");
        assert_eq!(err_same.kind(), io::ErrorKind::InvalidInput);

        let err_parent =
            copy_dir_recursive(&src, &tmp.path().join("work")).expect_err("ancestor dst must fail");
        assert_eq!(err_parent.kind(), io::ErrorKind::InvalidInput);

        #[cfg(unix)]
        {
            let alias = tmp.path().join("alias-to-libra");
            std::os::unix::fs::symlink(&src, &alias).expect("create symlink alias");
            let err_alias = copy_dir_recursive(&src, &alias.join("nested"))
                .expect_err("symlink-nested destination must fail");
            assert_eq!(err_alias.kind(), io::ErrorKind::InvalidInput);
            assert!(!src.join("nested").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_preserves_symlinks_and_rejects_special_files() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside-secret.txt");
        fs::write(&outside, "secret-payload\n").expect("write outside secret");

        let src = tmp.path().join("src-meta");
        let dst = tmp.path().join("dst-meta");
        fs::create_dir_all(src.join("objects/info")).expect("create src/objects/info");
        fs::write(src.join("regular.txt"), "hello\n").expect("write regular");
        std::os::unix::fs::symlink(&outside, src.join("objects/info/ext-link"))
            .expect("create ext symlink");
        std::os::unix::fs::symlink("/nonexistent/dangling-target", src.join("dangling-link"))
            .expect("create dangling symlink");

        copy_dir_recursive(&src, &dst).expect("copy with symlinks must succeed");

        assert_eq!(
            fs::read_to_string(dst.join("regular.txt")).expect("read regular copy"),
            "hello\n"
        );
        let copied_ext_meta =
            fs::symlink_metadata(dst.join("objects/info/ext-link")).expect("ext-link metadata");
        assert!(
            copied_ext_meta.file_type().is_symlink(),
            "symlink inside metadata dir must be recreated as symlink, not dereferenced"
        );
        assert_eq!(
            fs::read_link(dst.join("objects/info/ext-link")).expect("read_link ext-link"),
            outside
        );
        let copied_dangling_meta =
            fs::symlink_metadata(dst.join("dangling-link")).expect("dangling-link metadata");
        assert!(
            copied_dangling_meta.file_type().is_symlink(),
            "dangling symlink inside metadata dir must be preserved as symlink"
        );
        assert_eq!(
            fs::read_link(dst.join("dangling-link")).expect("read_link dangling-link"),
            PathBuf::from("/nonexistent/dangling-target")
        );

        let fifo_src = tmp.path().join("fifo-src");
        let fifo_dst = tmp.path().join("fifo-dst");
        fs::create_dir_all(&fifo_src).expect("create fifo_src");
        let fifo_path = fifo_src.join("pipe");
        let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).expect("fifo cstring");
        // SAFETY: `fifo_c` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let err = copy_dir_recursive(&fifo_src, &fifo_dst)
            .expect_err("FIFO special file must be rejected fail-closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn dissociate_reference_alternates_partial_missing_corrupt_and_local_probe_errors() {
        use git_internal::internal::object::{
            ObjectTrait,
            commit::Commit,
            signature::{Signature, SignatureType},
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        };

        let build_fixture = |root: &Path| {
            let alt_objects = root.join("alt-objects");
            let dest_objects = root.join("dest-objects");
            fs::create_dir_all(dest_objects.join("info")).expect("mkdir dest info");
            fs::write(
                dest_objects.join("info").join("alternates"),
                format!("{}\n", alt_objects.display()),
            )
            .expect("write alternates");

            let alt_store =
                crate::utils::client_storage::ClientStorage::try_init_local(alt_objects.clone())
                    .expect("init alt store");
            let blob_bytes = b"dissociate-blob-payload\n";
            let blob_id =
                git_internal::hash::ObjectHash::from_type_and_data(ObjectType::Blob, blob_bytes);
            let tree = Tree::from_tree_items(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob_id,
                "file.txt".to_string(),
            )])
            .expect("build tree");
            let tree_bytes = tree.to_data().expect("serialize tree");
            alt_store
                .put(&tree.id, &tree_bytes, ObjectType::Tree)
                .expect("put tree in alt");

            let author = Signature::new(
                SignatureType::Author,
                "Test".to_string(),
                "test@example.com".to_string(),
            );
            let committer = Signature::new(
                SignatureType::Committer,
                "Test".to_string(),
                "test@example.com".to_string(),
            );
            let commit = Commit::new(author, committer, tree.id, vec![], "msg\n");
            let commit_bytes = commit.to_data().expect("serialize commit");
            alt_store
                .put(&commit.id, &commit_bytes, ObjectType::Commit)
                .expect("put commit in alt");

            (alt_objects, dest_objects, commit.id, tree.id, blob_id)
        };

        // 1. Partial clone (`allow_partial_missing = true`) with genuinely missing blob (`ObjectNotFound`)
        //    succeeds, copies commit + tree locally, and removes `objects/info/alternates`.
        let missing_dir = tempfile::tempdir().expect("tempdir missing");
        let (_alt1, dest1, commit1, tree1, _blob1) = build_fixture(missing_dir.path());
        let alt_file1 = dest1.join("info").join("alternates");
        dissociate_reachable_objects_from_roots(
            &dest1,
            &[commit1],
            git_internal::hash::HashKind::Sha1,
            true,
        )
        .expect("missing promisor blob should be tolerated when allow_partial_missing=true");
        assert!(
            !alt_file1.exists(),
            "successful partial dissociation must remove objects/info/alternates"
        );
        let local1 =
            crate::utils::client_storage::ClientStorage::try_init_local(dest1).expect("local1");
        assert!(local1.exist(&commit1) && local1.exist(&tree1));

        // 2. Partial clone (`allow_partial_missing = true`) with CORRUPT alternate blob must FAIL CLOSED
        //    and retain `objects/info/alternates`.
        let corrupt_alt_dir = tempfile::tempdir().expect("tempdir corrupt alt");
        let (alt2, dest2, commit2, _tree2, blob2) = build_fixture(corrupt_alt_dir.path());
        let hex2 = blob2.to_string();
        let corrupt_alt_blob = alt2.join(&hex2[..2]).join(&hex2[2..]);
        fs::create_dir_all(corrupt_alt_blob.parent().expect("parent")).expect("mkdir fanout");
        fs::write(&corrupt_alt_blob, b"corrupt-zlib-bytes").expect("write corrupt alt blob");
        let alt_file2 = dest2.join("info").join("alternates");
        let err2 = dissociate_reachable_objects_from_roots(
            &dest2,
            &[commit2],
            git_internal::hash::HashKind::Sha1,
            true,
        )
        .expect_err("corrupt alternate object must fail closed even on partial clone");
        assert!(
            err2.to_string()
                .contains("failed to materialize borrowed object"),
            "unexpected error: {err2}"
        );
        assert!(
            alt_file2.exists(),
            "failed dissociation must retain objects/info/alternates"
        );

        // 3. Local type-probe error (corrupt local loose object) must FAIL CLOSED and retain
        //    `objects/info/alternates`.
        let corrupt_local_dir = tempfile::tempdir().expect("tempdir corrupt local");
        let (_alt3, dest3, commit3, _tree3, blob3) = build_fixture(corrupt_local_dir.path());
        let hex3 = blob3.to_string();
        let corrupt_local_blob = dest3.join(&hex3[..2]).join(&hex3[2..]);
        fs::create_dir_all(corrupt_local_blob.parent().expect("parent")).expect("mkdir fanout");
        fs::write(&corrupt_local_blob, b"corrupt-local-header").expect("write corrupt local blob");
        let alt_file3 = dest3.join("info").join("alternates");
        let err3 = dissociate_reachable_objects_from_roots(
            &dest3,
            &[commit3],
            git_internal::hash::HashKind::Sha1,
            true,
        )
        .expect_err("local type-probe error must fail closed");
        assert!(
            err3.to_string().contains("failed to inspect local object"),
            "unexpected error: {err3}"
        );
        assert!(
            alt_file3.exists(),
            "local probe failure must retain objects/info/alternates"
        );
    }
}
