//! Handles checkout-style flows to show the current branch, switch to existing branches, or create and switch to a new one using restore utilities.

use std::{collections::HashSet, path::PathBuf};
#[cfg(unix)]
use std::{io, path::Path};

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use serde::Serialize;

use crate::{
    command::{
        branch, load_object, merge,
        restore::{self, RestoreArgs},
        switch,
    },
    info_println,
    internal::{
        branch::{Branch, BranchStoreError, is_ai_managed_branch},
        head::Head,
        repo_hooks::{RepoHook, run_advisory_repo_hook},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util::{
            CommitBaseError, ambiguous_short_oid_error, get_commit_base, get_commit_base_typed,
        },
    },
};

const CHECKOUT_EXAMPLES: &str = "\
NOTE:
    libra checkout is a branch compatibility surface. New code paths
    should prefer:
      - `libra switch <branch>` / `libra switch -c <branch>` for branch
        navigation and creation
      - `libra restore <path>` to restore files from the index or HEAD

EXAMPLES:
    libra checkout                         Show the current branch
    libra checkout main                    Switch to a branch (prefer: libra switch main)
    libra checkout -                       Return to the previous checkout target
    libra checkout feature-x               Switch to another branch (prefer: libra switch feature-x)
    libra checkout -b feature-x            Create + switch to a new branch (prefer: libra switch -c feature-x)
    libra checkout --orphan fresh-start    Create an unborn orphan branch (prefer: libra switch --orphan fresh-start)
    libra checkout --detach                Detach HEAD at the current commit
    libra checkout --detach main           Detach HEAD at a branch's commit instead of switching
    libra checkout -t origin/main          --track accepted; remote checkout tracks via DWIM
    libra checkout -- file.txt             Restore a path from the index (prefer: libra restore file.txt)
    libra checkout HEAD -- file.txt        Restore a path from HEAD into index + worktree
    libra --json checkout main             Structured compatibility output
    libra checkout --quiet main            Switch without informational stdout";

/// Hidden flag injected when the user wrote an explicit `--` separator in
/// `checkout` arguments (e.g. `libra checkout <branch> --`), preserving Git's
/// branch-only disambiguation even when zero pathspecs follow `--` (`CSR2-13` /
/// `TC-0420`).
pub(crate) const CHECKOUT_DOUBLE_DASH_FLAG: &str = "__libra-checkout-double-dash";

/// Rewrite raw CLI argv for `checkout`: when an explicit `--` separator appears
/// after the `checkout` subcommand, inject `--__libra-checkout-double-dash`
/// immediately before `--` so `CheckoutArgs` can distinguish `checkout <branch> --`
/// from `checkout <branch>` even when no pathspecs follow `--` (`CSR2-13` / `TC-0420`).
pub(crate) fn rewrite_checkout_pathspec_separator_args(
    args: Vec<std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut i = 1usize;
    let mut checkout_index = None;
    while i < args.len() {
        let Some(token) = args[i].to_str() else {
            break;
        };
        if token == "--" {
            if args.get(i + 1).and_then(|s| s.to_str()) == Some("checkout") {
                checkout_index = Some(i + 1);
            }
            break;
        }
        if matches!(
            token,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--output"
                | "--attr-source"
        ) {
            i += 2;
            continue;
        }
        if token.starts_with('-') {
            i += 1;
            continue;
        }
        if token == "checkout" {
            checkout_index = Some(i);
        }
        break;
    }

    let Some(co_idx) = checkout_index else {
        return args;
    };

    let mut sep_idx = None;
    let mut j = co_idx + 1;
    while j < args.len() {
        let token = &args[j];
        if token == "--" {
            sep_idx = Some(j);
            break;
        }
        if let Some(s) = token.to_str()
            && matches!(
                s,
                "-b" | "-B"
                    | "--orphan"
                    | "--conflict"
                    | "-U"
                    | "--unified"
                    | "--inter-hunk-context"
                    | "--pathspec-from-file"
            )
        {
            j += 2;
            continue;
        }
        j += 1;
    }

    let Some(sep) = sep_idx else {
        return args;
    };

    let mut out = Vec::with_capacity(args.len() + 1);
    out.extend(args.iter().take(sep).cloned());
    out.push(std::ffi::OsString::from(format!(
        "--{CHECKOUT_DOUBLE_DASH_FLAG}"
    )));
    out.extend(args.iter().skip(sep).cloned());
    out
}

#[derive(Parser, Debug)]
#[command(after_help = CHECKOUT_EXAMPLES)]
pub struct CheckoutArgs {
    /// Target branch, commit, or tag; use `-` for the previous checkout target
    branch: Option<String>,

    /// Create and switch to a new branch with the same content as the current branch
    #[clap(short = 'b', group = "sub")]
    new_branch: Option<String>,

    /// Create or reset a branch and switch to it
    #[clap(short = 'B', group = "sub")]
    force_new_branch: Option<String>,

    /// Create an unborn orphan branch and switch to it, preserving the index/worktree
    #[clap(long = "orphan", group = "sub")]
    orphan_branch: Option<String>,

    /// Proceed even when the working tree/index differs from HEAD, discarding
    /// local modifications to tracked files. Untracked files are still preserved.
    #[clap(short = 'f', long = "force")]
    force: bool,

    /// Perform a three-way merge between the current branch, working tree
    /// contents, and the new branch, leaving conflict markers and unmerged
    /// index stages on conflict. Cannot be combined with `-f`/`--force`.
    #[clap(short = 'm', long = "merge")]
    merge: bool,

    /// Detach HEAD at the named commit even when it is a branch (rather than
    /// switching to the branch).
    #[clap(short = 'd', long = "detach")]
    detach: bool,

    /// Set up upstream tracking (`direct` by default, or `inherit` to copy the
    /// start-point's upstream) when creating a branch (`-b`/`-B` or
    /// `checkout --track <remote>/<branch>`). Mode is accepted as
    /// `--track=direct|inherit`; `-t` / `--track` alone means `direct`.
    /// Overrides `--no-track`.
    #[clap(
        short = 't',
        long = "track",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "direct",
        value_name = "MODE",
        value_parser = branch::parse_track_mode,
        overrides_with = "no_track"
    )]
    track: Option<branch::BranchTrackMode>,

    /// Do not set up upstream tracking configuration, even when
    /// `branch.autoSetupMerge` is enabled. Overrides `--track`.
    #[clap(long = "no-track", overrides_with = "track")]
    no_track: bool,

    /// Check out a branch even if it is already checked out in another worktree.
    /// Accepted for Git parity, but NOT honored against a real collision: each
    /// worktree owns its HEAD, and one branch may be checked out by at most one
    /// live worktree (ADR-0714-09), so checking out a branch held by another
    /// worktree is refused with or without this flag. It is a silent no-op in a
    /// single-worktree repository.
    #[clap(long = "ignore-other-worktrees")]
    ignore_other_worktrees: bool,

    /// Show progress status (including `Filtering content` updates during
    /// delayed `filter.<driver>.process` checkout) even when stderr is not a
    /// TTY or `--quiet` is active. Toggle pair with `--no-progress`; the last
    /// one wins.
    #[clap(
        long = "progress",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "text",
        value_name = "MODE",
        value_parser = ["json", "text", "none", "auto"],
        overrides_with = "no_progress"
    )]
    progress: Option<String>,

    /// Do not show a progress meter (suppresses `Filtering content` progress
    /// output). Toggle pair with `--progress`; the last one wins.
    #[clap(long = "no-progress", overrides_with = "progress")]
    no_progress: bool,

    /// Check out paths in overlay mode (the default): only create or update
    /// paths present in the source; tracked paths absent from the source are
    /// left alone rather than removed. Toggle pair with `--no-overlay`; the
    /// last one wins.
    #[clap(long = "overlay", overrides_with = "no_overlay")]
    overlay: bool,

    /// Do not check out paths in overlay mode: tracked paths missing from the
    /// source are removed from the working tree and index. Toggle pair with
    /// `--overlay`; the last one wins.
    #[clap(long = "no-overlay", overrides_with = "overlay")]
    no_overlay: bool,

    /// Check out stage #2 (ours) for unmerged paths
    #[clap(short = '2', long = "ours", conflicts_with = "theirs")]
    ours: bool,

    /// Check out stage #3 (theirs) for unmerged paths
    #[clap(short = '3', long = "theirs", conflicts_with = "ours")]
    theirs: bool,

    /// Interactively select hunks to check out from the index or a tree-ish
    #[clap(short = 'p', long = "patch")]
    patch: bool,

    /// Auto-advance after each hunk decision in patch mode (the default). Last
    /// one wins against `--no-auto-advance`.
    #[clap(
        long = "auto-advance",
        overrides_with_all = ["auto_advance", "no_auto_advance"]
    )]
    auto_advance: bool,

    /// Stay on the current hunk after `y`/`n` in patch mode and enable `>`/`<`
    /// file navigation. Requires `-p`/`--patch`.
    #[clap(
        long = "no-auto-advance",
        overrides_with_all = ["auto_advance", "no_auto_advance"]
    )]
    no_auto_advance: bool,

    /// Generate patch-mode hunks with `<n>` lines of context (default 3).
    /// Requires `-p`/`--patch`.
    #[clap(short = 'U', long = "unified", value_name = "N")]
    unified: Option<usize>,

    /// Show context between patch-mode hunks up to `<n>` lines, merging close
    /// hunks. Requires `-p`/`--patch`.
    #[clap(long = "inter-hunk-context", value_name = "N")]
    inter_hunk_context: Option<usize>,

    /// Read pathspec entries from `<file>` instead of command-line arguments
    /// (`-` reads from standard input). Entries are separated by newlines
    /// unless `--pathspec-file-nul` is also passed.
    #[clap(long = "pathspec-from-file", value_name = "FILE")]
    pathspec_from_file: Option<String>,

    /// Pathspec entries read via `--pathspec-from-file` are separated by NUL
    /// bytes instead of newlines. Requires `--pathspec-from-file`.
    #[clap(long = "pathspec-file-nul")]
    pathspec_file_nul: bool,

    /// Paths written WITHOUT the `--` separator (`checkout <rev> <path>`),
    /// which Git also accepts. These follow the revision-first grammar, so a
    /// lone token that names a revision keeps its branch meaning; see
    /// `disambiguate_path_argument`.
    #[clap(value_name = "pathspec")]
    trailing_paths: Vec<String>,

    /// Paths after an explicit `--` separator. These ALWAYS mean paths, even
    /// when the token also names a branch (Git's separator contract).
    #[clap(last = true, value_name = "pathspec")]
    pathspec: Vec<String>,

    /// Recursively update active submodules after checkout (toggle pair with
    /// `--no-recurse-submodules`; last one wins; falls back to `submodule.recurse`).
    #[clap(
        long = "recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    recurse_submodules: bool,

    /// Do not recursively update submodules after checkout (overrides
    /// `--recurse-submodules` and `submodule.recurse`).
    #[clap(
        long = "no-recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    no_recurse_submodules: bool,

    /// Internal sentinel set when the user typed an explicit `--` separator
    /// (`checkout <branch> --`), preventing pathspec fallback when no paths
    /// follow `--`.
    #[clap(long = CHECKOUT_DOUBLE_DASH_FLAG, hide = true)]
    has_double_dash: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CheckoutOutput {
    action: String,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
    short_commit: Option<String>,
    switched: bool,
    created: bool,
    pulled: bool,
    already_on: bool,
    detached: bool,
    tracking: Option<CheckoutTrackingOutput>,
    #[serde(skip)]
    tracking_status: Option<String>,
    restore: Option<restore::RestoreOutput>,
}

#[derive(Debug, Clone, Serialize)]
struct CheckoutTrackingOutput {
    remote: String,
    remote_branch: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckoutError {
    #[error("checking out '{0}' branch is not allowed")]
    CheckingOutBranchBlocked(String),

    #[error("creating/switching to '{0}' branch is not allowed")]
    CreatingBranchBlocked(String),

    #[error("switching to '{0}' branch is not allowed")]
    SwitchingToBranchBlocked(String),

    #[error("branch '{0}' not found")]
    BranchNotFound(String),

    #[error("path specification '{0}' did not match any files known to libra")]
    PathSpecNotMatched(String),

    #[error("unstaged changes, can't switch branch")]
    DirtyUnstaged,

    #[error("uncommitted changes, can't switch branch")]
    DirtyUncommitted,

    #[error("untracked working tree file would be overwritten by checkout: {0}")]
    UntrackedOverwrite(String),

    #[error("checkout path mode cannot be combined with {0}")]
    InvalidPathMode(String),

    #[error("failed to {context}: {detail}")]
    BranchStoreRead { context: String, detail: String },

    #[error("failed to {context}: {detail}")]
    BranchStoreCorrupt { context: String, detail: String },

    #[error("'{0}' is not a valid object name for checkout")]
    InvalidObjectName(String),

    #[error("You are on a branch yet to be born")]
    UnbornHead,

    #[error("failed to create branch '{branch}': {detail}")]
    BranchCreate { branch: String, detail: String },

    #[cfg(test)]
    #[error("checkout remote branch left HEAD without a commit")]
    RemoteHeadMissing,

    #[cfg(test)]
    #[error("failed to {stage} during remote branch checkout: {}", source.message())]
    RemoteSyncFailed {
        stage: &'static str,
        #[source]
        source: Box<CliError>,
    },

    #[error("{source}; rollback conflict: {}", rollback_conflicts.join("; "))]
    RollbackConflict {
        #[source]
        source: Box<CheckoutError>,
        rollback_conflicts: Vec<String>,
    },

    #[error(transparent)]
    DelegatedCli(#[from] CliError),
}

impl From<CheckoutError> for CliError {
    fn from(error: CheckoutError) -> Self {
        match error {
            CheckoutError::CheckingOutBranchBlocked(branch) => {
                CliError::fatal(format!("checking out '{}' branch is not allowed", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::CreatingBranchBlocked(branch) => CliError::fatal(format!(
                "creating/switching to '{}' branch is not allowed",
                branch
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget),

            CheckoutError::SwitchingToBranchBlocked(branch) => {
                CliError::fatal(format!("switching to '{}' branch is not allowed", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::BranchNotFound(branch) => {
                CliError::fatal(format!("branch '{}' not found", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::PathSpecNotMatched(spec) => CliError::fatal(format!(
                "path specification '{}' did not match any files known to libra",
                spec
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget),

            CheckoutError::DirtyUnstaged | CheckoutError::DirtyUncommitted => {
                CliError::failure("local changes would be overwritten by checkout")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }

            CheckoutError::UntrackedOverwrite(path) => CliError::failure(format!(
                "local changes would be overwritten by checkout: {path}"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),

            CheckoutError::InvalidPathMode(flag) => CliError::fatal(format!(
                "checkout path mode cannot be combined with {flag}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(
                "use 'libra restore' for file restoration, or omit '--' for branch checkout",
            ),

            CheckoutError::BranchStoreRead { context, detail } => {
                CliError::fatal(format!("failed to {context}: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            CheckoutError::BranchStoreCorrupt { context, detail } => {
                CliError::fatal(format!("failed to {context}: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
            CheckoutError::InvalidObjectName(name) => CliError::fatal(format!(
                "pathspec '{name}' did not match any files known to libra"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("check the branch name, commit hash, or tag and try again."),
            CheckoutError::BranchCreate { branch, detail } => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&detail).unwrap_or_else(
                    || {
                        CliError::fatal(format!("failed to create branch '{branch}': {detail}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    },
                )
            }
            #[cfg(test)]
            CheckoutError::RemoteHeadMissing => {
                CliError::fatal("checkout remote branch left HEAD without a commit")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            #[cfg(test)]
            CheckoutError::RemoteSyncFailed { stage, source } => {
                let inner = *source;
                let stable_code = inner.stable_code();
                let message = format!(
                    "failed to {stage} during remote branch checkout: {}",
                    inner.message()
                );
                let wrapped = match inner.kind() {
                    crate::utils::error::CliErrorKind::Fatal => CliError::fatal(message),
                    _ => CliError::failure(message),
                };
                wrapped.with_stable_code(stable_code)
            }
            CheckoutError::UnbornHead => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            CheckoutError::RollbackConflict {
                source,
                rollback_conflicts,
            } => {
                let inner = CliError::from(*source);
                let summary = rollback_conflicts.join("; ");
                let message = format!("{}; rollback conflict: {summary}", inner.message());
                let wrapped = match inner.kind() {
                    crate::utils::error::CliErrorKind::Fatal => CliError::fatal(message),
                    _ => CliError::failure(message),
                };
                wrapped
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_detail("rollback_conflicts", serde_json::json!(rollback_conflicts))
                    .with_priority_hint(
                        "inspect current HEAD and worktrees (`libra status`, `libra worktree list`) before retrying",
                    )
            }
            CheckoutError::DelegatedCli(err) => err,
        }
    }
}

pub async fn execute(args: CheckoutArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Validates target branch names and blocks the internal `intent` branch.
/// - May create a branch when `-b` is supplied.
/// - Switches HEAD/current branch and restores the working tree to the target.
/// - Emits status messages through [`OutputConfig`].
///
/// # Errors
/// Returns [`CliError`] when the target branch is invalid or missing, local
/// changes would be overwritten, branch creation fails, or checkout/restore
/// writes fail.
pub async fn execute_safe(args: CheckoutArgs, output: &OutputConfig) -> CliResult<()> {
    let recurse_submodules = resolve_checkout_recurse_submodules(&args)
        .await
        .map_err(CliError::from)?;
    let force = args.force;
    let result = run_checkout(args, output).await.map_err(CliError::from)?;
    if recurse_submodules
        && !matches!(result.action.as_str(), "show-current" | "restore-paths")
        && let Some(ref commit_hex) = result.commit
    {
        let mut visited_storages = HashSet::new();
        if let Ok(storage) = crate::utils::util::try_get_storage_path(None) {
            visited_storages.insert(std::fs::canonicalize(&storage).unwrap_or(storage));
        }
        update_submodules_after_checkout(commit_hex, force, output, 0, &mut visited_storages)
            .await?;
    }
    if !matches!(result.action.as_str(), "show-current" | "already-on") {
        let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
        let old = result
            .previous_commit
            .clone()
            .unwrap_or_else(|| zero.clone());
        let new = result.commit.clone().unwrap_or(zero);
        let branch_checkout = if result.action == "restore-paths" {
            "0"
        } else {
            "1"
        };
        run_advisory_repo_hook(
            RepoHook::PostCheckout,
            &[old, new, branch_checkout.to_string()],
            None,
            output,
        )
        .await;
    }
    render_checkout_output(&result, output)
}

const MAX_CHECKOUT_SUBMODULE_DEPTH: usize = 32;

fn checkout_submodule_cwd_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct CheckoutSubmoduleCwdGuard {
    original_dir: PathBuf,
    original_hash: git_internal::hash::HashKind,
}

impl CheckoutSubmoduleCwdGuard {
    fn capture() -> CliResult<Self> {
        let original_dir = std::env::current_dir().map_err(|err| {
            CliError::fatal(format!("failed to read current working directory: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        Ok(Self {
            original_dir,
            original_hash: git_internal::hash::get_hash_kind(),
        })
    }

    fn enter(&self, dir: &std::path::Path) -> CliResult<()> {
        std::env::set_current_dir(dir).map_err(|err| {
            CliError::fatal(format!(
                "failed to enter submodule directory '{}': {err}",
                dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })
    }
}

impl Drop for CheckoutSubmoduleCwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original_dir);
        git_internal::hash::set_hash_kind(self.original_hash);
    }
}

async fn resolve_checkout_recurse_submodules(args: &CheckoutArgs) -> Result<bool, CheckoutError> {
    if args.recurse_submodules {
        return Ok(true);
    }
    if args.no_recurse_submodules {
        return Ok(false);
    }
    // Outside a repository let `run_checkout` surface the standard repo-not-found error.
    if crate::utils::util::try_get_storage_path(None).is_err() {
        return Ok(false);
    }
    if let Some(entry) =
        crate::internal::config::current_cli_config_override_last("submodule.recurse")
    {
        let value = entry.to_config_kv_entry().value;
        return crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "bad boolean config value '{value}' for 'submodule.recurse'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            )
        });
    }
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "submodule.recurse",
    )
    .await
    {
        Ok(Some(value)) => {
            crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
                CheckoutError::DelegatedCli(
                    CliError::fatal(format!(
                        "bad boolean config value '{value}' for 'submodule.recurse'"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
                )
            })
        }
        Ok(None) => Ok(false),
        Err(error) => Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to read submodule.recurse: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )),
    }
}

fn collect_tree_gitlink_entries(
    tree_id: &ObjectHash,
    prefix: &std::path::Path,
    out: &mut Vec<(PathBuf, ObjectHash)>,
) -> CliResult<()> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    let tree: Tree = load_object(tree_id).map_err(|err| {
        CliError::fatal(format!(
            "failed to read tree '{tree_id}' while inspecting submodules: {err}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    for item in &tree.tree_items {
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(&item.name)
        } else {
            prefix.join(&item.name)
        };
        match item.mode {
            TreeItemMode::Commit => out.push((rel, item.id)),
            TreeItemMode::Tree => collect_tree_gitlink_entries(&item.id, &rel, out)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_submodule_rel_no_symlinks(
    workdir: &std::path::Path,
    rel: &std::path::Path,
) -> CliResult<PathBuf> {
    use std::path::Component;

    let mut cur = workdir.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(CliError::fatal(format!(
                            "refusing to traverse symlinked submodule path '{}'",
                            rel.display()
                        ))
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(CliError::fatal(format!(
                            "failed to inspect submodule path '{}': {e}",
                            rel.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
            }
            _ => {
                return Err(CliError::fatal(format!(
                    "invalid submodule path '{}' in tree",
                    rel.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }
    Ok(cur)
}

async fn detect_submodule_hash_kind() -> CliResult<git_internal::hash::HashKind> {
    match crate::internal::config::ConfigKv::get("extensions.objectFormat").await {
        Ok(Some(entry)) => {
            let v = entry.value.trim().to_ascii_lowercase();
            match v.as_str() {
                "sha1" => Ok(git_internal::hash::HashKind::Sha1),
                "sha256" => Ok(git_internal::hash::HashKind::Sha256),
                "blake3" => Ok(git_internal::hash::HashKind::Blake3),
                other => Err(CliError::fatal(format!(
                    "unsupported submodule objectFormat '{other}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)),
            }
        }
        Ok(None) => Ok(git_internal::hash::HashKind::Sha1),
        Err(err) => Err(CliError::fatal(format!(
            "failed to read submodule extensions.objectFormat: {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn update_submodules_after_checkout<'a>(
    commit_hex: &'a str,
    force: bool,
    output: &'a OutputConfig,
    depth: usize,
    visited_storages: &'a mut HashSet<PathBuf>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = CliResult<()>> + 'a>> {
    Box::pin(async move {
        if depth > MAX_CHECKOUT_SUBMODULE_DEPTH {
            return Err(CliError::fatal(format!(
                "submodule checkout recursion depth exceeded maximum ({MAX_CHECKOUT_SUBMODULE_DEPTH})"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid));
        }
        let target_oid =
            crate::internal::object_format::parse_repo_oid(commit_hex).map_err(|err| {
                CliError::fatal(format!(
                    "invalid target commit '{commit_hex}' for submodule checkout: {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        let commit: Commit = load_object(&target_oid).map_err(|err| {
            CliError::fatal(format!(
                "failed to load target commit '{target_oid}' for submodule checkout: {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let mut gitlinks = Vec::new();
        collect_tree_gitlink_entries(&commit.tree_id, std::path::Path::new(""), &mut gitlinks)?;
        if gitlinks.is_empty() {
            return Ok(());
        }
        gitlinks.sort_by(|a, b| a.0.cmp(&b.0));

        let workdir = crate::utils::util::try_working_dir().map_err(|err| {
            CliError::fatal(format!("failed to resolve working directory: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        for (rel_path, gitlink_oid) in gitlinks {
            let sub_dir = validate_submodule_rel_no_symlinks(&workdir, &rel_path)?;
            let meta = match std::fs::symlink_metadata(&sub_dir) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(CliError::fatal(format!(
                        "failed to inspect submodule '{}': {e}",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }

            let dot_libra = sub_dir.join(crate::utils::util::ROOT_DIR);
            let dot_git = sub_dir.join(".git");
            let has_libra = match std::fs::symlink_metadata(&dot_libra) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(CliError::fatal(format!(
                        "refusing to follow symlinked '{}' in submodule '{}'",
                        crate::utils::util::ROOT_DIR,
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                }
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(CliError::fatal(format!(
                        "failed to inspect submodule metadata at '{}': {e}",
                        dot_libra.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            };
            let has_git = !has_libra
                && match std::fs::symlink_metadata(&dot_git) {
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(CliError::fatal(format!(
                            "refusing to follow symlinked '.git' in submodule '{}'",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                    }
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(CliError::fatal(format!(
                            "failed to inspect submodule metadata at '{}': {e}",
                            dot_git.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                };

            if has_libra {
                let sub_scope =
                    crate::internal::worktree_scope::RequestScope::try_resolve(sub_dir.clone())
                        .map_err(|err| {
                            CliError::fatal(format!(
                                "failed to resolve submodule repository '{}': {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        })?
                        .ok_or_else(|| {
                            CliError::fatal(format!(
                                "submodule '{}' does not resolve to a valid Libra repository",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        })?;
                let canon_storage = std::fs::canonicalize(&sub_scope.storage)
                    .unwrap_or_else(|_| sub_scope.storage.clone());
                if !visited_storages.insert(canon_storage.clone()) {
                    return Err(CliError::fatal(format!(
                        "submodule '{}' aliases an ancestor repository storage directory",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                }

                let oid_hex = gitlink_oid.to_string();
                let child_out = output.child_output_config();
                let sub_result = {
                    let _cwd_lock = if depth == 0 {
                        Some(checkout_submodule_cwd_lock().lock().await)
                    } else {
                        None
                    };
                    let cwd_guard = CheckoutSubmoduleCwdGuard::capture()?;
                    cwd_guard.enter(&sub_dir)?;

                    let res = crate::internal::worktree_scope::with_request_scope(
                        Some(sub_scope),
                        async {
                            let sub_kind = detect_submodule_hash_kind().await?;
                            git_internal::hash::set_hash_kind(sub_kind);

                            let mut argv = vec![
                                "checkout".to_string(),
                                "--detach".to_string(),
                                "--no-recurse-submodules".to_string(),
                            ];
                            if force {
                                argv.push("--force".to_string());
                            }
                            argv.push(oid_hex.clone());
                            let sub_args = CheckoutArgs::try_parse_from(&argv).map_err(|err| {
                                CliError::fatal(format!(
                                    "failed to prepare submodule checkout for '{}': {err}",
                                    rel_path.display()
                                ))
                                .with_stable_code(StableErrorCode::CliInvalidArguments)
                            })?;
                            let sub_res = run_checkout(sub_args, &child_out)
                                .await
                                .map_err(CliError::from)?;
                            if let Some(ref sub_commit) = sub_res.commit {
                                update_submodules_after_checkout(
                                    sub_commit,
                                    force,
                                    &child_out,
                                    depth + 1,
                                    visited_storages,
                                )
                                .await?;
                            }
                            Ok::<(), CliError>(())
                        },
                    )
                    .await;
                    drop(cwd_guard);
                    res
                };
                visited_storages.remove(&canon_storage);
                sub_result.map_err(|err| {
                    CliError::fatal(format!(
                        "failed to recurse into submodule '{}': {}",
                        rel_path.display(),
                        err.message()
                    ))
                    .with_stable_code(err.stable_code())
                })?;
            } else if has_git {
                let mut cmd = std::process::Command::new("git");
                cmd.arg("-C")
                    .arg(&sub_dir)
                    .arg("checkout")
                    .arg("--detach")
                    .arg("--recurse-submodules");
                if force {
                    cmd.arg("--force");
                }
                if output.quiet {
                    cmd.arg("--quiet");
                }
                cmd.arg(gitlink_oid.to_string())
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env_remove("GIT_INDEX_FILE")
                    .env_remove("GIT_OBJECT_DIRECTORY")
                    .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt as _;
                    cmd.creation_flags(0x0800_0000);
                }
                let status = cmd.output().map_err(|err| {
                    CliError::fatal(format!(
                        "failed to invoke git for submodule '{}': {err}",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                if !status.status.success() {
                    let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
                    return Err(CliError::fatal(format!(
                        "failed to recurse into Git submodule '{}': {}",
                        rel_path.display(),
                        if stderr.is_empty() {
                            format!("git checkout exited with {}", status.status)
                        } else {
                            stderr
                        }
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                }
            } else {
                // Uninitialized submodule directory: empty placeholder is skipped;
                // non-empty unowned directory fails closed (ADR-MG-01).
                let is_non_empty = std::fs::read_dir(&sub_dir)
                    .map_err(|err| {
                        CliError::fatal(format!(
                            "failed to inspect submodule directory '{}': {err}",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
                    .next()
                    .is_some();
                if is_non_empty {
                    return Err(CliError::fatal(format!(
                        "refusing to recurse into uninitialized non-empty submodule directory '{}'",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                }
            }
        }
        Ok(())
    })
}

fn resolve_checkout_progress_mode(
    args_progress: Option<&str>,
    args_no_progress: bool,
    output: &OutputConfig,
) -> restore::RestoreProgressMode {
    if output.is_json() || args_no_progress {
        return restore::RestoreProgressMode::Suppress;
    }
    if let Some(mode) = args_progress {
        return match mode {
            "none" => restore::RestoreProgressMode::Suppress,
            "auto" => {
                if output.quiet {
                    restore::RestoreProgressMode::Suppress
                } else {
                    restore::RestoreProgressMode::Auto
                }
            }
            // Explicit `--progress` forces progress rendering even under
            // `--quiet` and non-TTY stderr (`CSR2-06` / `TC-0314`).
            _ => restore::RestoreProgressMode::Force,
        };
    }
    restore::RestoreProgressMode::from_output_and_flags(false, output)
}

async fn run_checkout(
    mut args: CheckoutArgs,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    let mut checkout_output = output.clone();
    if !checkout_output.is_json() {
        if args.no_progress || args.progress.as_deref() == Some("none") {
            checkout_output.progress_preference = crate::utils::output::ProgressPreference::None;
        } else if matches!(args.progress.as_deref(), Some("text" | "json")) {
            checkout_output.progress_preference = crate::utils::output::ProgressPreference::Text;
        }
    }
    let output = &checkout_output;
    if args.force && args.merge {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("options '-f' and '-m' cannot be used together")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.patch && args.overlay {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("options '-p' and '--overlay' cannot be used together")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.no_auto_advance && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--no-auto-advance' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.unified.is_some() && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--unified' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.inter_hunk_context.is_some() && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--inter-hunk-context' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.detach
        && (args.new_branch.is_some()
            || args.force_new_branch.is_some()
            || args.orphan_branch.is_some())
    {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("'--detach' cannot be used with '-b/-B/--orphan'")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.orphan_branch.is_some() && args.track.is_some() {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("'--orphan' cannot be used with '-t'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage(
                "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.pathspec_from_file.is_some() {
        if args.detach {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(
                    "options '--pathspec-from-file' and '--detach' cannot be used together",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.patch {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(
                    "options '--pathspec-from-file' and '--patch' cannot be used together",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.new_branch.is_some() {
            return Err(CheckoutError::InvalidPathMode("-b".to_string()));
        }
        if args.force_new_branch.is_some() {
            return Err(CheckoutError::InvalidPathMode("-B".to_string()));
        }
        if args.orphan_branch.is_some() {
            return Err(CheckoutError::InvalidPathMode("--orphan".to_string()));
        }
        if !args.pathspec.is_empty() || !args.trailing_paths.is_empty() {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(
                    "'--pathspec-from-file' and pathspec arguments cannot be used together",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
    }

    // Git accepts `checkout <path>` and `checkout <rev> <path>` without the
    // `--` separator; a lone token that names no revision but does match the
    // index is a pathspec (issue #522 scenario 3: `checkout file0` used to be
    // read as a branch and refused with "local changes would be overwritten").
    disambiguate_path_argument(&mut args, output).await?;
    // The two spellings converge here: `--`-separated paths are unconditional
    // pathspecs, while `checkout <rev> <path>` carries the same meaning.
    if args.pathspec.is_empty() && !args.trailing_paths.is_empty() {
        args.pathspec = std::mem::take(&mut args.trailing_paths);
    }

    if args.pathspec_from_file.is_some() && !args.pathspec.is_empty() {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    // Ordinary positional paths cannot be combined with branch switching or
    // creation. Keep patch, pathspec-from-file, and conflict-stage diagnostics
    // on their existing paths; this preflight covers only the Git-compatible
    // switch/path conflicts handled here.
    if !args.patch && !args.ours && !args.theirs && !args.pathspec.is_empty() {
        if args.detach {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "git checkout: --detach does not take a path argument '{}'",
                    args.pathspec[0]
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.track.is_some() {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal("'--track' cannot be used with updating paths")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if let Some(branch) = args
            .new_branch
            .as_deref()
            .or(args.force_new_branch.as_deref())
            .or(args.orphan_branch.as_deref())
        {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "Cannot update paths and switch to branch '{branch}' at the same time."
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
    }

    if args.patch || !args.pathspec.is_empty() || args.pathspec_from_file.is_some() {
        return restore_checkout_paths(args, output).await;
    }

    if args.overlay || args.no_overlay {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("'--[no]-overlay' cannot be used with switching branches")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    if args.ours || args.theirs {
        let flag = if args.ours { "--ours" } else { "--theirs" };
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage(format!("'{flag}' cannot be used with switching branches"))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    if args.branch.as_deref() == Some("-")
        && args.new_branch.is_none()
        && args.force_new_branch.is_none()
        && args.orphan_branch.is_none()
    {
        match switch::resolve_previous_checkout_target()
            .await
            .map_err(map_switch_error)?
        {
            switch::PreviousCheckoutTarget::Branch { name, .. } => {
                args.branch = Some(name);
            }
            switch::PreviousCheckoutTarget::Detached { commit } => {
                args.branch = Some(commit.to_string());
                args.detach = true;
            }
        }
    }

    // RBT-08 (#685 / TC-0391): expand `@{-N}` (and local `@{upstream}`/`@{push}`)
    // branch-name shorthands BEFORE `is_ai_managed_branch` and
    // `is_valid_git_branch_name` so `checkout -b @{-1}` resolves to the prior
    // branch name (reporting `a branch named '<prior>' already exists` if it
    // exists, or recreating it if it was deleted).
    if let Some(raw) = args.new_branch.as_deref() {
        args.new_branch = Some(resolve_checkout_new_branch_name(raw).await?);
    }
    if let Some(raw) = args.force_new_branch.as_deref() {
        args.force_new_branch = Some(resolve_checkout_new_branch_name(raw).await?);
    }
    if let Some(raw) = args.orphan_branch.as_deref() {
        args.orphan_branch = Some(resolve_checkout_new_branch_name(raw).await?);
    }

    if let Some(ref branch_name) = args.branch
        && is_ai_managed_branch(branch_name)
    {
        return Err(CheckoutError::CheckingOutBranchBlocked(branch_name.clone()));
    }
    if let Some(ref new_branch_name) = args.new_branch
        && is_ai_managed_branch(new_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            new_branch_name.clone(),
        ));
    }
    if let Some(ref force_new_branch_name) = args.force_new_branch
        && is_ai_managed_branch(force_new_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            force_new_branch_name.clone(),
        ));
    }
    if let Some(ref orphan_branch_name) = args.orphan_branch
        && is_ai_managed_branch(orphan_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            orphan_branch_name.clone(),
        ));
    }

    let previous_branch = current_branch_result().await?;
    let previous_commit = current_commit_string().await?;

    if args.detach && args.branch.is_none() {
        let Some(commit) = previous_commit.as_deref() else {
            return Err(CheckoutError::UnbornHead);
        };
        let commit_id = crate::internal::object_format::parse_repo_oid(commit).map_err(|_| {
            CheckoutError::BranchStoreCorrupt {
                context: "resolve HEAD for --detach".to_string(),
                detail: format!("invalid HEAD commit '{commit}'"),
            }
        })?;
        switch::detach_head_in_place(commit_id, switch::NavigationCommand::Checkout, None)
            .await
            .map_err(map_switch_error)?;
        return Ok(CheckoutOutput {
            action: "detach".to_string(),
            previous_branch,
            previous_commit: previous_commit.clone(),
            branch: None,
            commit: Some(commit_id.to_string()),
            short_commit: Some(short_oid(&commit_id.to_string())),
            switched: true,
            created: false,
            pulled: false,
            already_on: false,
            detached: true,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    // CSR-13 / CSR-29 / CSR-14: handle `checkout [--force] HEAD` explicitly so
    // `HEAD` never detaches the current branch.
    // - Without `--force`, `checkout HEAD` is a safe no-op (after rejecting
    //   unmerged index entries) that preserves local edits and D/F replacements
    //   (`CSR-13`).
    // - With `--force`, `checkout --force HEAD` force-restores the working tree
    //   and index to HEAD (replacing blocking regular files / leading symlinks
    //   without touching symlink targets, `CSR-29` / `CSR-14`) while keeping
    //   HEAD attached to the current branch.
    if args.branch.as_deref() == Some("HEAD")
        && !args.detach
        && !args.merge
        && args.new_branch.is_none()
        && args.force_new_branch.is_none()
        && args.orphan_branch.is_none()
    {
        let Some(commit) = previous_commit.as_deref() else {
            return Err(CheckoutError::UnbornHead);
        };
        let head_commit = crate::internal::object_format::parse_repo_oid(commit).map_err(|_| {
            CheckoutError::BranchStoreCorrupt {
                context: "resolve HEAD commit".to_string(),
                detail: format!("invalid HEAD commit '{commit}'"),
            }
        })?;
        if !args.force {
            let index = git_internal::internal::index::Index::load(crate::utils::path::index())
                .map_err(|err| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!("failed to read repository index: {err}"))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
            if (1u8..=3).any(|stage| !index.tracked_entries(stage).is_empty()) {
                return Err(CheckoutError::DelegatedCli(
                    CliError::fatal("you need to resolve your current index first")
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                        .with_hint("resolve conflicted paths or pass '--force' to discard them"),
                ));
            }
            let was_detached = previous_branch.is_none();
            return Ok(CheckoutOutput {
                action: "already-on".to_string(),
                previous_branch: previous_branch.clone(),
                previous_commit: previous_commit.clone(),
                branch: previous_branch,
                commit: previous_commit.clone(),
                short_commit: previous_commit.as_deref().map(short_oid),
                switched: false,
                created: false,
                pulled: false,
                already_on: true,
                detached: was_detached,
                tracking: None,
                tracking_status: None,
                restore: None,
            });
        }
        let empty_preserve = HashSet::new();
        map_switch_preflight(switch::ensure_no_untracked_overwrite_for_force(head_commit))?;
        switch::guard_target_tree_case(&head_commit)
            .await
            .map_err(|err| map_switch_error(switch::SwitchError::CaseCollision(err)))?;
        restore::preflight_worktree_restore_to_commit_with_options(
            &head_commit,
            true,
            &empty_preserve,
        )
        .await
        .map_err(|err| CheckoutError::DelegatedCli(CliError::from(err)))?;
        let child_output = silent_child_output(output);
        if let Err(boxed) = restore_to_commit_rollback_safe_with_options(
            head_commit,
            true,
            &empty_preserve,
            &child_output,
        )
        .await
        {
            let (err, wt_conflicts) = *boxed;
            let mut report = RollbackReport::default();
            report.conflicts.extend(wt_conflicts);
            return Err(attach_rollback_conflict(err, report));
        }
        let was_detached = previous_branch.is_none();
        return Ok(CheckoutOutput {
            action: "already-on".to_string(),
            previous_branch: previous_branch.clone(),
            previous_commit: previous_commit.clone(),
            branch: previous_branch,
            commit: Some(head_commit.to_string()),
            short_commit: Some(short_oid(&head_commit.to_string())),
            switched: false,
            created: false,
            pulled: false,
            already_on: true,
            detached: was_detached,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    // Match Git behavior: checking out the current branch is a no-op and should
    // not be blocked by unrelated local changes. `--detach` and `--force` are
    // exceptions: `--detach` detaches HEAD, and `--force` force-restores the
    // working tree and clears conflict stages (`CSR-12` AC6).
    if let Some(ref target_branch) = args.branch
        && previous_branch.as_ref() == Some(target_branch)
        && !args.detach
        && !args.force
        && !args.merge
        && args.new_branch.is_none()
        && args.force_new_branch.is_none()
        && args.orphan_branch.is_none()
    {
        return Ok(CheckoutOutput {
            action: "already-on".to_string(),
            previous_branch,
            previous_commit: previous_commit.clone(),
            branch: Some(target_branch.clone()),
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: true,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    if let Some(orphan_branch) = args.orphan_branch {
        if let Some(start_point) = args.branch {
            // CSR-15 (#716) / CSR-15a: `checkout --orphan <new-branch> <start-point>`
            // populates the index and working tree from `<start-point>` (with
            // dirty/untracked conflict protection and atomic rollback) before
            // switching HEAD to the unborn `<new-branch>`.
            return checkout_orphan_with_start_point(
                orphan_branch,
                start_point,
                previous_branch,
                previous_commit,
                args.force,
                output,
            )
            .await;
        }
        let switch_output = switch::switch_to_orphan_branch(
            orphan_branch.clone(),
            previous_branch,
            previous_commit,
            switch::NavigationCommand::Checkout,
            args.force,
            output,
        )
        .await
        .map_err(map_switch_error)?;
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch: switch_output.previous_branch,
            previous_commit: switch_output.previous_commit,
            branch: Some(orphan_branch),
            commit: None,
            short_commit: None,
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    if let Some(new_branch) = args.new_branch {
        let start_point = args.branch;
        if start_point.is_none() && previous_commit.is_none() {
            // CSR-16 (#718): `checkout -b <new>` on an unborn orphan branch
            // with no start-point simply retargets unborn HEAD to `<new>`,
            // keeping the index and working tree untouched.
            switch_unborn_head_for_checkout_create(&new_branch, false).await?;
            return Ok(CheckoutOutput {
                action: "create".to_string(),
                previous_branch,
                previous_commit,
                branch: Some(new_branch),
                short_commit: None,
                commit: None,
                switched: true,
                created: true,
                pulled: false,
                already_on: false,
                detached: false,
                tracking: None,
                tracking_status: None,
                restore: None,
            });
        }
        let target_commit =
            resolve_checkout_branch_create_startpoint(start_point.as_deref(), &new_branch).await?;
        let planned_tracking = branch::plan_checkout_branch_tracking(
            &new_branch,
            start_point.as_deref(),
            args.track,
            args.no_track,
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;
        let plan = ensure_checkout_create_clean_or_force_with_plan(
            previous_commit.as_deref(),
            args.force,
            target_commit,
            output,
        )
        .await?;

        let child_output = silent_child_output(output);
        let commit = create_and_switch_new_branch_with_options(
            &new_branch,
            target_commit,
            planned_tracking.as_ref(),
            &child_output,
            args.force,
            &plan.preserve_paths,
        )
        .await?;
        let commit = commit.to_string();
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch,
            previous_commit,
            branch: Some(new_branch),
            short_commit: Some(short_oid(&commit)),
            commit: Some(commit),
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    if let Some(new_branch) = args.force_new_branch {
        let start_point = args.branch;
        if start_point.is_none() && previous_commit.is_none() {
            switch_unborn_head_for_checkout_create(&new_branch, true).await?;
            return Ok(CheckoutOutput {
                action: "create".to_string(),
                previous_branch,
                previous_commit,
                branch: Some(new_branch),
                short_commit: None,
                commit: None,
                switched: true,
                created: true,
                pulled: false,
                already_on: false,
                detached: false,
                tracking: None,
                tracking_status: None,
                restore: None,
            });
        }
        let target_commit =
            resolve_checkout_branch_create_startpoint(start_point.as_deref(), &new_branch).await?;
        let planned_tracking = branch::plan_checkout_branch_tracking(
            &new_branch,
            start_point.as_deref(),
            args.track,
            args.no_track,
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;
        let plan = ensure_checkout_create_clean_or_force_with_plan(
            previous_commit.as_deref(),
            args.force,
            target_commit,
            output,
        )
        .await?;

        // `-B <current-branch>` is legal in Git: it re-points the checked-out
        // branch at the start point (default HEAD) and prints "Switched to a
        // new branch". Refusing it broke the extremely common
        // `git checkout -B main` reset idiom used as test setup (issue #522
        // scenario 1: "local changes would be overwritten" cascades), so the
        // same-branch case falls through to the ordinary reset+switch path.
        let child_output = silent_child_output(output);
        reset_and_switch_branch_with_options(
            &new_branch,
            target_commit,
            planned_tracking.as_ref(),
            &child_output,
            args.force,
            &plan.preserve_paths,
        )
        .await?;
        let commit = target_commit.to_string();
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch,
            previous_commit,
            branch: Some(new_branch),
            short_commit: Some(short_oid(&commit)),
            commit: Some(commit),
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    // `checkout --track <remote>/<branch>` (without `-b`/`-B`) derives the
    // local branch name from the remote-tracking ref, creates it, sets up
    // tracking, and switches to it (CSR-10a / Git parity). When the target
    // already names an existing local branch, keep the switch path so
    // `checkout --track <local-branch>` remains accepted.
    if let Some(track_mode) = args.track
        && !args.detach
        && let Some(ref target_spec) = args.branch
    {
        let is_local = Branch::find_branch_result(target_spec, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
            .is_some();
        if !is_local
            && let Some((_remote, remote_branch, target_commit)) =
                branch::resolve_remote_tracking_for_checkout(target_spec)
                    .await
                    .map_err(CheckoutError::DelegatedCli)?
        {
            if is_ai_managed_branch(&remote_branch) {
                return Err(CheckoutError::CreatingBranchBlocked(remote_branch));
            }
            let planned_tracking = branch::plan_checkout_branch_tracking(
                &remote_branch,
                Some(target_spec.as_str()),
                Some(track_mode),
                args.no_track,
            )
            .await
            .map_err(CheckoutError::DelegatedCli)?;
            let plan = map_switch_preflight_plan(
                switch::ensure_switch_clean_or_force_with_plan(args.force, target_commit, output)
                    .await,
            )?;

            let child_output = silent_child_output(output);
            let commit = create_and_switch_new_branch_with_options(
                &remote_branch,
                target_commit,
                planned_tracking.as_ref(),
                &child_output,
                args.force,
                &plan.preserve_paths,
            )
            .await?;
            let commit = commit.to_string();
            let tracking = planned_tracking
                .as_ref()
                .map(|planned| CheckoutTrackingOutput {
                    remote: planned.remote.clone(),
                    remote_branch: planned.display.clone(),
                });
            let action = if tracking.is_some() {
                "track"
            } else {
                "create"
            };
            return Ok(CheckoutOutput {
                action: action.to_string(),
                previous_branch,
                previous_commit,
                branch: Some(remote_branch),
                commit: Some(commit.clone()),
                short_commit: Some(short_oid(&commit)),
                switched: true,
                created: true,
                pulled: false,
                already_on: false,
                detached: false,
                tracking,
                tracking_status: None,
                restore: None,
            });
        }
    }

    let target_commit = if let Some(ref branch_name) = args.branch {
        // PM-21a & RBT-04 (DEFER-SY-05 / TC-0347): resolve direct local branches,
        // multi-hop `refs/heads/<name>` symbolic refs, full `refs/...` refs
        // (including non-`refs/heads/*` refs like `refs/foo`), and shorthand
        // `refs/<name>` refs without `refs/heads/` prefix.
        if let Some(branch) = Branch::find_branch_or_symref_result(branch_name, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
        {
            Some(branch.commit)
        } else {
            match get_commit_base_typed(branch_name).await {
                Ok(commit) => Some(commit),
                // Genuine short-object-name ambiguity is a revision error, not a
                // pathspec: only a revision that truly does not resolve falls
                // through to the pathspec-style `InvalidObjectName` diagnostic.
                Err(CommitBaseError::Ambiguous { name, candidates }) => {
                    return Err(CheckoutError::DelegatedCli(ambiguous_short_oid_error(
                        &name,
                        &candidates,
                    )));
                }
                Err(_) => {
                    if let Ok(oid) = crate::internal::object_format::parse_repo_oid(branch_name) {
                        Some(oid)
                    } else if branch_name.starts_with("refs/") {
                        Branch::resolve_full_ref_oid_result(branch_name)
                            .await
                            .map_err(|error| {
                                map_checkout_branch_store_error("resolve checkout target", error)
                            })?
                    } else {
                        Branch::resolve_full_ref_oid_result(&format!("refs/{branch_name}"))
                            .await
                            .map_err(|error| {
                                map_checkout_branch_store_error("resolve checkout target", error)
                            })?
                    }
                }
            }
        }
    } else {
        None
    };

    let is_existing_local_branch = match args.branch.as_deref() {
        Some(target_branch) => Branch::find_branch_result(target_branch, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
            .is_some(),
        None => false,
    };

    // CSR-19 (#724): DWIM single remote-tracking branch across all remotes
    // (honoring `checkout.defaultRemote`), creating the local tracking branch
    // directly from the local remote-tracking ref without invoking `pull`.
    if target_commit.is_none()
        && !args.detach
        && !is_existing_local_branch
        && let Some(ref branch_name) = args.branch
        && let Some(tracked_target) = switch::resolve_checkout_dwim_remote(branch_name, output)
            .await
            .map_err(map_switch_error)?
    {
        if is_ai_managed_branch(branch_name) {
            return Err(CheckoutError::CreatingBranchBlocked(branch_name.clone()));
        }
        let remote_display = format!("{}/{}", tracked_target.remote, tracked_target.remote_branch);
        let planned_tracking = branch::plan_dwim_branch_tracking(
            branch_name,
            &tracked_target.remote,
            &tracked_target.remote_branch,
            args.track,
            args.no_track,
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;
        let plan = map_switch_preflight_plan(
            switch::ensure_switch_clean_or_force_with_plan(
                args.force,
                tracked_target.commit,
                output,
            )
            .await,
        )?;
        let child_output = silent_child_output(output);
        let commit = create_and_switch_new_branch_with_options(
            branch_name,
            tracked_target.commit,
            planned_tracking.as_ref(),
            &child_output,
            args.force,
            &plan.preserve_paths,
        )
        .await?;
        let commit = commit.to_string();
        let tracking = Some(CheckoutTrackingOutput {
            remote: tracked_target.remote,
            remote_branch: remote_display,
        });
        return Ok(CheckoutOutput {
            action: "track".to_string(),
            previous_branch,
            previous_commit,
            branch: Some(branch_name.clone()),
            commit: Some(commit.clone()),
            short_commit: Some(short_oid(&commit)),
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking,
            tracking_status: None,
            restore: None,
        });
    }

    // CSR-12 (#713): `checkout -m/--merge <branch|commit>` performs a 3-way
    // merge between current HEAD, target commit, and local modifications,
    // recording conflict markers and index stages 1/2/3 on conflict.
    if args.merge
        && let Some(target_branch) = args.branch
    {
        let commit_id =
            target_commit.ok_or_else(|| CheckoutError::InvalidObjectName(target_branch.clone()))?;
        return Box::pin(checkout_merge_to_target(
            target_branch,
            commit_id,
            is_existing_local_branch && !args.detach,
            previous_branch,
            previous_commit,
            args.ignore_other_worktrees,
            output,
        ))
        .await;
    }

    let transition_plan = if args.force {
        // `-f` discards local modifications to tracked files and replaces
        // D/F-blocking entries (`CSR-14`, `CSR-29`, `CSR-30`) while still
        // refusing exact untracked file overwrites.
        let res = match target_commit {
            Some(target_commit) => switch::ensure_no_untracked_overwrite_for_force(target_commit),
            None => Ok(()),
        };
        map_switch_preflight(res)?;
        switch::SwitchTransitionPlan::default()
    } else {
        // CSR2-03 (#676): route committed AND unborn/D/F HEAD transitions
        // (`checkout <branch>`, `checkout --detach <target>`, raw OID, tag)
        // through the unified 2-way merge planner in `switch`.
        match target_commit {
            Some(target_commit) => map_switch_preflight_plan(
                switch::ensure_switch_clean_or_force_with_plan(false, target_commit, output).await,
            )?,
            None => {
                map_switch_preflight(switch::ensure_clean_status(output).await)?;
                switch::SwitchTransitionPlan::default()
            }
        }
    };

    match args.branch {
        Some(target_branch) => {
            let is_branch = is_existing_local_branch;
            match target_commit {
                // `--detach` forces the detach path even for a branch name.
                Some(commit_id) if !is_branch || args.detach => {
                    checkout_detached_with_options(
                        target_branch,
                        commit_id,
                        previous_branch,
                        previous_commit,
                        output,
                        args.force,
                        &transition_plan.preserve_paths,
                    )
                    .await
                }
                None => Err(CheckoutError::InvalidObjectName(target_branch)),
                _ => {
                    check_and_switch_branch_with_options(
                        &target_branch,
                        previous_branch,
                        previous_commit,
                        output,
                        args.ignore_other_worktrees,
                        args.force,
                        &transition_plan.preserve_paths,
                    )
                    .await
                }
            }
        }
        None => show_current_branch(previous_branch, previous_commit).await,
    }
}

/// Preflight guard for `checkout -b/-B <new> <start-point>`.
///
/// Delegates to the unified 2-way merge planner (`CSR2-03`, #676 / #719 /
/// TC-0389 / `t2015#4`) for both committed and unborn `HEAD`, allowing
/// matching index entries and non-conflicting staged-only paths to carry over
/// while failing closed (`LBR-CONFLICT-002`) on target-tree conflicts or
/// untracked overwrites without creating `<new>` or mutating `HEAD`/worktree.
async fn ensure_checkout_create_clean_or_force_with_plan(
    _previous_commit: Option<&str>,
    force: bool,
    target_commit: ObjectHash,
    output: &OutputConfig,
) -> Result<switch::SwitchTransitionPlan, CheckoutError> {
    map_switch_preflight_plan(
        switch::ensure_switch_clean_or_force_with_plan(force, target_commit, output).await,
    )
}

/// Git's `checkout <token>` disambiguation (issues/522): a token that resolves
/// to no revision but matches an index entry is a PATHSPEC, so
/// `checkout <path>` restores that path from the index instead of failing as an
/// unresolvable branch. A token that DOES resolve keeps the branch meaning
/// (Git prefers the branch and reports the dual meaning separately).
async fn disambiguate_path_argument(
    args: &mut CheckoutArgs,
    output: &OutputConfig,
) -> Result<(), CheckoutError> {
    if !args.pathspec.is_empty()
        || args.has_double_dash
        || (!args.patch && !args.trailing_paths.is_empty())
        || args.detach
        || args.new_branch.is_some()
        || args.force_new_branch.is_some()
        || args.orphan_branch.is_some()
    {
        return Ok(());
    }
    let Some(token) = args.branch.clone() else {
        return Ok(());
    };
    // `-` is the previous-checkout-target shorthand, never a path.
    if token == "-" || token.is_empty() {
        return Ok(());
    }
    if crate::utils::util::resolve_object_spec_typed(&token)
        .await
        .is_ok()
    {
        return Ok(());
    }
    if Branch::find_branch_or_symref_result(&token, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
        .is_some()
    {
        return Ok(());
    }
    let candidate_full_ref = if token.starts_with("refs/") {
        token.clone()
    } else {
        format!("refs/{token}")
    };
    if Branch::resolve_full_ref_oid_result(&candidate_full_ref)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
        .is_some()
    {
        return Ok(());
    }
    if args.patch {
        // CSR2-04 (#702 / TC-0408 / t2024#6): `checkout -p` never attempts
        // remote-tracking branch DWIM; any leading positional token that is
        // not a valid revision (and not separated by `--`) is a pathspec.
        let mut combined = vec![token];
        combined.append(&mut args.trailing_paths);
        args.branch = None;
        args.pathspec = combined;
        return Ok(());
    }
    // CSR-17 (#721) / CSR-19 (#724) / CSR2-13 (TC-0420): check remote-tracking
    // DWIM BEFORE falling back to pathspec restoration so multi-remote
    // ambiguity fails with `LBR-CONFLICT-002`, and when a unique tracking
    // branch collides with an existing local path without `--`, fail with Git's
    // disambiguation diagnostic rather than silently clobbering the file.
    if switch::resolve_checkout_dwim_remote(&token, output)
        .await
        .map_err(map_switch_error)?
        .is_some()
    {
        let local_path_exists =
            std::fs::symlink_metadata(&token).is_ok() || index_matches_path(&token).await?;
        if local_path_exists {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "'{token}' could be both a local file and a tracking branch.\n\
                     Please use -- (and optionally --no-guess) to disambiguate"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        return Ok(());
    }
    if !index_matches_path(&token).await? {
        return Ok(());
    }
    args.branch = None;
    args.pathspec = vec![token];
    Ok(())
}

/// Whether `token` names an index entry (exactly, as a directory prefix, or
/// via shared pathspec normalization such as `.` from the repo root or a
/// subdirectory), including unmerged conflict stages (1..=3).
async fn index_matches_path(token: &str) -> Result<bool, CheckoutError> {
    let index =
        git_internal::internal::index::Index::load(crate::utils::path::index()).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to read repository index: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
    let workdir = crate::utils::util::try_working_dir().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to locate repository working tree: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let current_dir = std::env::current_dir().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to read current working directory: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|err| {
            let detail = err.to_string();
            let code = if detail.starts_with("unsupported core.ignorecase") {
                StableErrorCode::CliInvalidArguments
            } else {
                StableErrorCode::IoReadFailed
            };
            CheckoutError::DelegatedCli(CliError::fatal(detail).with_stable_code(code))
        })?;
    let pathspecs = crate::utils::pathspec::PathspecSet::from_workdir_with_default_icase(
        &[token.to_string()],
        &current_dir,
        &workdir,
        ignore_case,
    )
    .map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::command_usage(err.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        )
    })?;
    if pathspecs.is_full_tree_match() {
        return Ok(true);
    }
    Ok((0..=3).any(|stage| {
        index
            .tracked_entries(stage)
            .into_iter()
            .any(|entry| pathspecs.matches_path(std::path::Path::new(&entry.name)))
    }))
}

async fn restore_checkout_paths(
    args: CheckoutArgs,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    if args.new_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("-b".to_string()));
    }
    if args.force_new_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("-B".to_string()));
    }
    if args.orphan_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("--orphan".to_string()));
    }
    if args.ours || args.theirs {
        let flag = if args.ours { "--ours" } else { "--theirs" };
        if args.patch {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!(
                    "options '{flag}' and '--patch' cannot be used together"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.branch.is_some() {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!("'{flag}' cannot be used with a tree-ish"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.detach {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!("'{flag}' cannot be used with '--detach'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
    }

    if args.patch {
        let previous_branch = current_branch_result().await?;
        let previous_commit = current_commit_string().await?;
        run_checkout_patch(
            args.branch,
            args.pathspec,
            !args.no_auto_advance,
            args.unified.unwrap_or(3),
            args.inter_hunk_context.unwrap_or(0),
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;
        let was_detached = previous_branch.is_none();
        return Ok(CheckoutOutput {
            action: "restore-paths".to_string(),
            previous_branch: previous_branch.clone(),
            previous_commit: previous_commit.clone(),
            branch: previous_branch,
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: false,
            detached: was_detached,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    let previous_branch = current_branch_result().await?;
    let previous_commit = current_commit_string().await?;
    // Pass the tree-ish source through to `restore`, which resolves branches,
    // commits, lightweight tags, and annotated tags (peeled to their target
    // commit/tree) for both overlay and `--no-overlay` path checkouts (CSR-05).
    let source = args.branch;
    let staged = source.is_some();
    let pathspec = if let Some(path_file) = args.pathspec_from_file.as_deref() {
        let specs = restore::read_restore_pathspec_file(path_file, args.pathspec_file_nul)
            .map_err(|err| CheckoutError::DelegatedCli(CliError::from(err)))?;
        if specs.is_empty() {
            let was_detached = previous_branch.is_none();
            return Ok(CheckoutOutput {
                action: "restore-paths".to_string(),
                previous_branch: previous_branch.clone(),
                previous_commit: previous_commit.clone(),
                branch: previous_branch,
                commit: previous_commit.clone(),
                short_commit: previous_commit.as_deref().map(short_oid),
                switched: false,
                created: false,
                pulled: false,
                already_on: false,
                detached: was_detached,
                tracking: None,
                tracking_status: None,
                restore: Some(restore::RestoreOutput {
                    source,
                    worktree: true,
                    staged,
                    restored_files: Vec::new(),
                    deleted_files: Vec::new(),
                }),
            });
        }
        specs
    } else {
        args.pathspec
    };
    let overlay = !args.no_overlay;
    let restore_args = RestoreArgs {
        overlay,
        no_overlay: args.no_overlay,
        ours: args.ours,
        theirs: args.theirs,
        ignore_unmerged: false,
        merge: args.merge && source.is_none(),
        conflict: None,
        worktree: true,
        staged,
        source,
        pathspec,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        no_progress: args.no_progress,
    };
    let progress_mode =
        resolve_checkout_progress_mode(args.progress.as_deref(), args.no_progress, output);
    let restore = restore::execute_to_output_with_progress(restore_args, progress_mode)
        .await
        .map_err(CheckoutError::DelegatedCli)?;
    let was_detached = previous_branch.is_none();

    Ok(CheckoutOutput {
        action: "restore-paths".to_string(),
        previous_branch: previous_branch.clone(),
        previous_commit: previous_commit.clone(),
        branch: previous_branch,
        commit: previous_commit.clone(),
        short_commit: previous_commit.as_deref().map(short_oid),
        switched: false,
        created: false,
        pulled: false,
        already_on: false,
        detached: was_detached,
        tracking: None,
        tracking_status: None,
        restore: Some(restore),
    })
}

struct CheckoutPatchCandidate {
    file: crate::internal::patch_mode::FileDiff,
    wt_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
}

fn checkout_patch_mode_bits(mode: git_internal::internal::object::tree::TreeItemMode) -> u32 {
    use git_internal::internal::object::tree::TreeItemMode;
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_checkout_patch_header(
    path: &str,
    old_hash: Option<&ObjectHash>,
    new_hash: Option<&ObjectHash>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    added: bool,
    deleted: bool,
    binary: bool,
) -> String {
    let mut header = format!("diff --git a/{path} b/{path}\n");
    if added {
        header.push_str(&format!(
            "new file mode {:06o}\n",
            new_mode.unwrap_or(0o100644)
        ));
    } else if deleted {
        header.push_str(&format!(
            "deleted file mode {:06o}\n",
            old_mode.unwrap_or(0o100644)
        ));
    } else if let (Some(om), Some(nm)) = (old_mode, new_mode)
        && om != nm
    {
        header.push_str(&format!("old mode {om:06o}\nnew mode {nm:06o}\n"));
    }
    let old_short = old_hash
        .map(|h| short_oid(&h.to_string()))
        .unwrap_or_else(|| "0000000".to_string());
    let new_short = new_hash
        .map(|h| short_oid(&h.to_string()))
        .unwrap_or_else(|| "0000000".to_string());
    if !added && !deleted && old_mode == new_mode {
        header.push_str(&format!(
            "index {old_short}..{new_short} {:06o}\n",
            new_mode.or(old_mode).unwrap_or(0o100644)
        ));
    } else {
        header.push_str(&format!("index {old_short}..{new_short}\n"));
    }
    if binary {
        header.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
        return header;
    }
    if added {
        header.push_str(&format!("--- /dev/null\n+++ b/{path}\n"));
    } else if deleted {
        header.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
    } else {
        header.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    }
    header
}

#[allow(clippy::too_many_arguments)]
fn build_checkout_patch_candidate(
    path: &str,
    diff_old_bytes: Vec<u8>,
    diff_new_bytes: Vec<u8>,
    wt_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
    diff_old_mode: Option<u32>,
    diff_new_mode: Option<u32>,
    diff_old_hash: Option<ObjectHash>,
    diff_new_hash: Option<ObjectHash>,
    added: bool,
    deleted: bool,
    context: usize,
    inter_hunk_context: usize,
) -> CliResult<Option<CheckoutPatchCandidate>> {
    use crate::{
        command::diff::{DiffAlgorithm, compute_unified_hunks_with_inter_hunk_context},
        internal::patch_mode::{FileDiff, parse_unified_diff},
    };

    let binary = diff_old_bytes.iter().take(8000).any(|&b| b == 0)
        || diff_new_bytes.iter().take(8000).any(|&b| b == 0);
    let header = build_checkout_patch_header(
        path,
        diff_old_hash.as_ref(),
        diff_new_hash.as_ref(),
        diff_old_mode,
        diff_new_mode,
        added,
        deleted,
        binary,
    );
    if binary {
        return Ok(Some(CheckoutPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode: diff_old_mode,
                new_mode: diff_new_mode,
                added,
                deleted,
                mode_change: diff_old_mode
                    .zip(diff_new_mode)
                    .is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            wt_bytes,
            index_bytes,
        }));
    }
    let old_text = String::from_utf8(diff_old_bytes).ok();
    let new_text = String::from_utf8(diff_new_bytes).ok();
    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Ok(Some(CheckoutPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode: diff_old_mode,
                new_mode: diff_new_mode,
                added,
                deleted,
                mode_change: diff_old_mode
                    .zip(diff_new_mode)
                    .is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            wt_bytes,
            index_bytes,
        }));
    };
    let hunk_body = if old_text == new_text {
        String::new()
    } else {
        compute_unified_hunks_with_inter_hunk_context(
            &old_text,
            &new_text,
            context,
            inter_hunk_context,
            &DiffAlgorithm::Myers,
        )
    };
    if hunk_body.is_empty()
        && !added
        && !deleted
        && diff_old_mode.zip(diff_new_mode).is_none_or(|(a, b)| a == b)
    {
        return Ok(None);
    }
    let mut patch = header;
    patch.push_str(&hunk_body);
    let mut files = parse_unified_diff(&patch).map_err(|source| {
        CliError::fatal(format!("failed to parse patch for '{path}': {source}"))
            .with_stable_code(StableErrorCode::InternalInvariant)
    })?;
    let Some(mut file) = files.pop() else {
        return Ok(None);
    };
    // Preserve the exact repository-relative path (including spaces) instead of
    // relying on space-delimited `diff --git a/... b/...` header tokenization.
    file.path = path.to_string();
    Ok(Some(CheckoutPatchCandidate {
        file,
        wt_bytes,
        index_bytes,
    }))
}

async fn run_checkout_patch(
    source: Option<String>,
    pathspec: Vec<String>,
    auto_advance: bool,
    context: usize,
    inter_hunk_context: usize,
) -> CliResult<()> {
    use std::{
        collections::{BTreeMap, BTreeSet},
        env, fs, io,
        path::Path,
    };

    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::{blob::Blob, tree::Tree},
    };

    use crate::{
        internal::patch_mode::{
            FileDiff, HunkUse, PatchApplyMode, PatchSessionKind, SessionOptions,
            apply_selected_hunks_to_blob, run_session_with,
        },
        utils::{
            object_ext::{BlobExt, TreeExt},
            path,
            pathspec::PathspecSet,
            util,
        },
    };

    if let Head::Branch(current_branch) = Head::current_result()
        .await
        .map_err(|error| CliError::from(map_checkout_branch_store_error("resolve HEAD", error)))?
        && is_ai_managed_branch(&current_branch)
    {
        return Err(CliError::from(CheckoutError::CheckingOutBranchBlocked(
            current_branch,
        )));
    }

    if let Some(src) = source.as_deref()
        && crate::internal::branch::is_locked_revision(src)
    {
        return Err(CliError::from(CheckoutError::CheckingOutBranchBlocked(
            src.to_string(),
        )));
    }

    let workdir = util::try_working_dir().map_err(|_| {
        CliError::fatal("failed to locate repository working tree")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let current_dir = env::current_dir().map_err(|_| {
        CliError::fatal("failed to read current working directory")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|_| {
            CliError::fatal("failed to read core.ignorecase")
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        &pathspec,
        &current_dir,
        &workdir,
        ignore_case,
    )
    .map_err(|err| {
        CliError::command_usage(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let index_path = path::index();
    let mut index = Index::load(&index_path).map_err(|_| {
        CliError::fatal("failed to read repository index")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let update_index = source.is_some();
    let is_head_source = source.as_deref() == Some("HEAD");
    let use_reverse_diff = source.is_none() || is_head_source;

    let mut target_map: BTreeMap<String, (ObjectHash, u32)> = BTreeMap::new();
    let mut names: BTreeSet<String> = BTreeSet::new();

    if let Some(src) = source.as_deref() {
        let tree_id = util::resolve_tree_ish_typed(src)
            .await
            .map_err(|_| CliError::from(CheckoutError::InvalidObjectName(src.to_string())))?;
        let tree = load_object::<Tree>(&tree_id).map_err(|_| {
            CliError::fatal(format!("failed to load tree object for '{src}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let items = tree.get_plain_items_with_mode().map_err(|_| {
            CliError::fatal(format!("failed to read tree entries for '{src}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        for (rel_path, hash, mode) in items {
            let Some(name) = crate::utils::index_path::key_from_path(&rel_path) else {
                continue;
            };
            if pathspecs.is_empty() || pathspecs.matches_path(Path::new(&name)) {
                names.insert(name.clone());
                target_map.insert(name, (hash, checkout_patch_mode_bits(mode)));
            }
        }
    } else {
        for entry in index.tracked_entries(0) {
            if pathspecs.is_empty() || pathspecs.matches_path(Path::new(&entry.name)) {
                names.insert(entry.name.clone());
                target_map.insert(entry.name.clone(), (entry.hash, entry.mode));
            }
        }
    }

    let mut candidates = Vec::new();
    for name in names {
        let Some((target_hash, target_mode_bits)) = target_map.get(&name).copied() else {
            continue;
        };
        let target_bytes = load_object::<Blob>(&target_hash)
            .map_err(|_| {
                CliError::fatal(format!("failed to read blob for '{name}'"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?
            .data;
        let abs = workdir.join(&name);
        let wt_exists = abs.exists();
        let wt_bytes = if wt_exists {
            fs::read(&abs).map_err(|_| {
                CliError::fatal(format!("failed to read working tree file '{name}'"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        } else {
            Vec::new()
        };
        let index_entry = index.get(&name, 0);
        let index_bytes = match index_entry {
            Some(entry) => {
                load_object::<Blob>(&entry.hash)
                    .map_err(|_| {
                        CliError::fatal(format!("failed to read index blob for '{name}'"))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?
                    .data
            }
            None => Vec::new(),
        };
        if wt_exists
            && wt_bytes == target_bytes
            && (!update_index
                || index_entry.is_some_and(|e| e.hash == target_hash && e.mode == target_mode_bits))
        {
            continue;
        }
        let target_mode = Some(target_mode_bits);
        let wt_mode = wt_exists.then_some(target_mode_bits);
        let wt_hash = wt_exists.then(|| Blob::from_content_bytes(wt_bytes.clone()).id);
        let candidate = if use_reverse_diff {
            build_checkout_patch_candidate(
                &name,
                target_bytes,
                wt_bytes.clone(),
                wt_bytes,
                index_bytes,
                target_mode,
                wt_mode,
                Some(target_hash),
                wt_hash,
                false,
                !wt_exists,
                context,
                inter_hunk_context,
            )?
        } else {
            build_checkout_patch_candidate(
                &name,
                wt_bytes.clone(),
                target_bytes,
                wt_bytes,
                index_bytes,
                wt_mode,
                target_mode,
                wt_hash,
                Some(target_hash),
                !wt_exists,
                false,
                context,
                inter_hunk_context,
            )?
        };
        if let Some(candidate) = candidate {
            candidates.push(candidate);
        }
    }

    let session_kind = if use_reverse_diff {
        PatchSessionKind::DiscardWorktree
    } else {
        PatchSessionKind::ApplyToWorktree
    };
    let apply_mode = if use_reverse_diff {
        PatchApplyMode::ResetHead
    } else {
        PatchApplyMode::Stage
    };

    let mut session_files: Vec<FileDiff> = candidates.iter().map(|c| c.file.clone()).collect();
    let editor = crate::command::editor::resolve_editor().await;
    let storage_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let edit_path = storage_path.join("ADD_EDIT.patch");
    let index_blobs = candidates.iter().map(|c| c.wt_bytes.clone()).collect();
    {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut stdout = io::stdout();
        run_session_with(
            &mut session_files,
            &mut input,
            &mut stdout,
            SessionOptions {
                auto_advance,
                editor,
                edit_path: Some(edit_path.clone()),
                index_blobs,
                kind: session_kind,
            },
        )
        .map_err(|source| {
            CliError::fatal(format!("failed to read patch-mode input: {source}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let _ = fs::remove_file(&edit_path);
    }

    let mut pending = Vec::new();
    for (i, file) in session_files.iter().enumerate() {
        let decided = file
            .hunks
            .iter()
            .any(|hunk| hunk.use_decision == HunkUse::Use);
        if !decided {
            continue;
        }
        let wt_applied = apply_selected_hunks_to_blob(&candidates[i].wt_bytes, file, apply_mode)
            .map_err(|source| {
                CliError::fatal(source.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
        let idx_applied = if update_index {
            Some(
                apply_selected_hunks_to_blob(&candidates[i].index_bytes, file, apply_mode)
                    .map_err(|source| {
                        CliError::fatal(source.to_string())
                            .with_stable_code(StableErrorCode::RepoStateInvalid)
                    })?,
            )
        } else {
            None
        };
        pending.push((file.path.clone(), wt_applied, idx_applied));
    }

    if pending.is_empty() {
        return Ok(());
    }

    // Preflight every destination path before mutating the index or worktree so
    // symlink ancestors/leaves or escaping components fail closed with zero writes.
    let mut validated_targets = Vec::with_capacity(pending.len());
    for (rel_path, wt_applied, idx_applied) in pending {
        let abs = validate_checkout_patch_worktree_path(&workdir, &rel_path)?;
        validated_targets.push((rel_path, abs, wt_applied, idx_applied));
    }

    for (rel_path, _abs, wt_applied, idx_applied) in validated_targets {
        let rel_key = crate::utils::index_path::key_from_path(Path::new(&rel_path))
            .unwrap_or_else(|| crate::utils::index_path::normalize(&rel_path).into_owned());
        if let Some(applied) = idx_applied {
            match &applied.bytes {
                None => {
                    index.remove(&rel_key, 0);
                }
                Some(bytes) => {
                    let blob = Blob::from_content_bytes(bytes.clone());
                    blob.try_save().map_err(|source| {
                        CliError::fatal(format!("failed to save blob for '{rel_path}': {source}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                    let mut entry =
                        IndexEntry::new_from_blob(rel_key.clone(), blob.id, blob.data.len() as u32);
                    if let Some(mode) = applied.mode {
                        entry.mode = mode;
                    }
                    crate::utils::index_ext::update_preserving_flags(&mut index, entry);
                }
            }
        }
        match &wt_applied.bytes {
            None => {
                remove_checkout_patch_file_nofollow(&workdir, &rel_path)?;
            }
            Some(bytes) => {
                write_checkout_patch_file_nofollow(&workdir, &rel_path, bytes)?;
            }
        }
    }

    if update_index {
        index.save(&index_path).map_err(|_| {
            CliError::fatal("failed to save repository index")
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    Ok(())
}

fn validate_checkout_patch_worktree_path(
    workdir: &std::path::Path,
    rel_path: &str,
) -> CliResult<std::path::PathBuf> {
    use std::{fs, io, path::Component};

    let rel = std::path::Path::new(rel_path);
    let mut current = workdir.to_path_buf();
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                if !saw_normal && part.to_string_lossy().eq_ignore_ascii_case(".libra") {
                    return Err(CliError::fatal(format!(
                        "refusing to write inside repository metadata '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                saw_normal = true;
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(CliError::fatal(format!(
                                "refusing to write through symbolic link '{rel_path}'"
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err(CliError::fatal(format!(
                            "failed to inspect working tree path '{rel_path}'"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
            }
            _ => {
                return Err(CliError::fatal(format!(
                    "refusing to write invalid worktree path '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
    }
    if !saw_normal {
        return Err(CliError::fatal(format!(
            "refusing to write invalid worktree path '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(current)
}

#[cfg(unix)]
fn open_checkout_patch_parent_fd(
    workdir: &std::path::Path,
    rel_path: &str,
    create_parents: bool,
) -> CliResult<Option<(std::os::fd::OwnedFd, std::ffi::CString)>> {
    use std::{
        ffi::CString,
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
        path::Component,
    };

    let components: Vec<CString> = std::path::Path::new(rel_path)
        .components()
        .map(|comp| match comp {
            Component::Normal(part) => CString::new(part.as_bytes()).map_err(|_| {
                CliError::fatal(format!(
                    "refusing to write invalid worktree path '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            }),
            _ => Err(CliError::fatal(format!(
                "refusing to write invalid worktree path '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        })
        .collect::<CliResult<Vec<_>>>()?;
    if components.is_empty()
        || components[0]
            .to_string_lossy()
            .eq_ignore_ascii_case(".libra")
    {
        return Err(CliError::fatal(format!(
            "refusing to write inside repository metadata '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    let workdir_c = CString::new(workdir.as_os_str().as_bytes()).map_err(|_| {
        CliError::fatal("invalid working tree path").with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    // SAFETY: `workdir_c` is a valid NUL-terminated path string; returned fd is
    // checked for >= 0 before wrapping in `OwnedFd`.
    let root_raw = unsafe {
        libc::open(
            workdir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(CliError::fatal(format!(
            "failed to open working tree directory for '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
    let (leaf, parents) = components
        .split_last()
        .ok_or_else(|| CliError::fatal(format!("invalid worktree path '{rel_path}'")))?;

    for parent in parents {
        if create_parents {
            // SAFETY: `dir_fd` is an open directory fd and `parent` is a valid CString.
            let mk = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), parent.as_ptr(), 0o777) };
            if mk != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(CliError::fatal(format!(
                        "failed to create parent directory for '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        // SAFETY: `dir_fd` is an open directory fd and `parent` is a valid CString.
        // `O_DIRECTORY | O_NOFOLLOW` refuses any symlink component atomically.
        let next_raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            if !create_parents && err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(CliError::fatal(format!(
                "refusing to traverse non-directory or symbolic link for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }

    Ok(Some((dir_fd, leaf.clone())))
}

fn remove_checkout_patch_file_nofollow(workdir: &std::path::Path, rel_path: &str) -> CliResult<()> {
    #[cfg(unix)]
    {
        use std::{io, os::fd::AsRawFd};

        let Some((parent_fd, leaf)) = open_checkout_patch_parent_fd(workdir, rel_path, false)?
        else {
            return Ok(());
        };
        // SAFETY: `parent_fd` is an open directory fd anchored to `workdir` with
        // every ancestor verified `O_DIRECTORY | O_NOFOLLOW`; `leaf` is a CString.
        let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), leaf.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            fs::OpenOptions,
            io,
            os::windows::fs::{MetadataExt, OpenOptionsExt},
        };

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let (_pinned_dirs, abs) = pin_windows_checkout_patch_ancestors(workdir, rel_path, false)?;
        let handle = match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&abs)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => {
                return Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        };
        let meta = handle.metadata().map_err(|_| {
            CliError::fatal(format!("failed to inspect '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(
                CliError::fatal(format!("refusing to remove symbolic link '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        drop(handle);
        match crate::utils::atomic_write::remove_file_allow_readonly(&abs) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (workdir, rel_path);
        Err(
            CliError::fatal("safe no-follow worktree deletion is unsupported on this platform")
                .with_stable_code(StableErrorCode::Unsupported),
        )
    }
}

#[cfg(windows)]
fn pin_windows_checkout_patch_ancestors(
    workdir: &std::path::Path,
    rel_path: &str,
    create_parents: bool,
) -> CliResult<(Vec<std::fs::File>, std::path::PathBuf)> {
    use std::{
        fs::{self, OpenOptions},
        io,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
        path::Component,
    };

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_SHARE_READ_WRITE: u32 = 0x0000_0001 | 0x0000_0002;

    let parts: Vec<&std::ffi::OsStr> = std::path::Path::new(rel_path)
        .components()
        .map(|comp| match comp {
            Component::Normal(part) => Ok(part),
            _ => Err(CliError::fatal(format!(
                "refusing to write invalid worktree path '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        })
        .collect::<CliResult<Vec<_>>>()?;
    if parts.is_empty() || parts[0].to_string_lossy().eq_ignore_ascii_case(".libra") {
        return Err(CliError::fatal(format!(
            "refusing to write inside repository metadata '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    let (leaf, parents) = parts
        .split_last()
        .ok_or_else(|| CliError::fatal(format!("invalid worktree path '{rel_path}'")))?;

    let mut pinned = Vec::with_capacity(parents.len());
    let mut cur = workdir.to_path_buf();
    for parent in parents {
        cur.push(parent);
        if create_parents {
            match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => {
                    return Err(CliError::fatal(format!(
                        "failed to create parent directory for '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        // Open without FILE_SHARE_DELETE so this verified ancestor directory
        // cannot be renamed/swapped for a junction while the handle is held.
        let dir_handle = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&cur)
            .map_err(|_| {
                CliError::fatal(format!(
                    "refusing to traverse non-directory or symbolic link for '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        let meta = dir_handle.metadata().map_err(|_| {
            CliError::fatal(format!(
                "failed to inspect parent directory for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(CliError::fatal(format!(
                "refusing to traverse non-directory or symbolic link for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        pinned.push(dir_handle);
    }
    cur.push(leaf);
    Ok((pinned, cur))
}

fn write_checkout_patch_file_nofollow(
    workdir: &std::path::Path,
    rel_path: &str,
    bytes: &[u8],
) -> CliResult<()> {
    #[cfg(unix)]
    {
        use std::{
            fs::File,
            io::Write,
            os::fd::{AsRawFd, FromRawFd},
        };

        let (parent_fd, leaf) = open_checkout_patch_parent_fd(workdir, rel_path, true)?
            .ok_or_else(|| {
                CliError::fatal(format!("failed to open parent directory for '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        // SAFETY: `parent_fd` is an open directory fd anchored to `workdir` with
        // every ancestor verified `O_DIRECTORY | O_NOFOLLOW`; `O_NOFOLLOW` on
        // the leaf refuses symlink targets atomically.
        let raw_fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666,
            )
        };
        if raw_fd < 0 {
            return Err(
                CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        let mut file = unsafe { File::from_raw_fd(raw_fd) };
        file.write_all(bytes).map_err(|_| {
            CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            fs::OpenOptions,
            io::Write,
            os::windows::fs::{MetadataExt, OpenOptionsExt},
        };

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        // Pin every ancestor handle (without FILE_SHARE_DELETE) so no parent
        // directory can be swapped for a junction while we open and write.
        let (_pinned_dirs, abs) = pin_windows_checkout_patch_ancestors(workdir, rel_path, true)?;
        // Open WITHOUT truncate first + WITH FILE_FLAG_OPEN_REPARSE_POINT so a
        // symlink/reparse point is never followed or truncated.
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&abs)
            .map_err(|_| {
                CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        let meta = file.metadata().map_err(|_| {
            CliError::fatal(format!("failed to inspect working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(CliError::fatal(format!(
                "refusing to write through symbolic link '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        file.set_len(0).map_err(|_| {
            CliError::fatal(format!("failed to truncate working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        file.write_all(bytes).map_err(|_| {
            CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (workdir, rel_path, bytes);
        Err(
            CliError::fatal("safe no-follow worktree write is unsupported on this platform")
                .with_stable_code(StableErrorCode::Unsupported),
        )
    }
}

fn map_checkout_branch_store_error(context: &str, error: BranchStoreError) -> CheckoutError {
    match error {
        BranchStoreError::Query(detail) => CheckoutError::BranchStoreRead {
            context: context.to_string(),
            detail,
        },
        other => CheckoutError::BranchStoreCorrupt {
            context: context.to_string(),
            detail: other.to_string(),
        },
    }
}

fn map_switch_preflight(result: Result<(), switch::SwitchError>) -> Result<(), CheckoutError> {
    result.map_err(map_switch_error)
}

fn map_switch_preflight_plan(
    result: Result<switch::SwitchTransitionPlan, switch::SwitchError>,
) -> Result<switch::SwitchTransitionPlan, CheckoutError> {
    result.map_err(map_switch_error)
}

fn map_switch_error(err: switch::SwitchError) -> CheckoutError {
    match err {
        switch::SwitchError::DirtyUnstaged => CheckoutError::DirtyUnstaged,
        switch::SwitchError::DirtyUncommitted => CheckoutError::DirtyUncommitted,
        switch::SwitchError::UntrackedOverwrite(path) => CheckoutError::UntrackedOverwrite(path),
        err => CheckoutError::DelegatedCli(CliError::from(err)),
    }
}

pub async fn get_current_branch() -> Option<String> {
    match current_branch_result().await {
        Ok(branch) => branch,
        Err(error) => {
            tracing::error!("failed to resolve current checkout branch: {error}");
            None
        }
    }
}

async fn current_branch_result() -> Result<Option<String>, CheckoutError> {
    match Head::current_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?
    {
        Head::Detached(_) => Ok(None),
        Head::Branch(name) => Ok(Some(name)),
    }
}

async fn current_commit_resolved() -> Result<Option<ObjectHash>, CheckoutError> {
    switch::resolve_current_head_commit_including_non_heads()
        .await
        .map_err(map_switch_error)
}

async fn current_commit_string() -> Result<Option<String>, CheckoutError> {
    current_commit_resolved()
        .await
        .map(|commit| commit.map(|hash| hash.to_string()))
}

pub async fn switch_branch(branch_name: &str) -> CliResult<()> {
    let empty_preserve = HashSet::new();
    switch_branch_with_output(
        branch_name,
        &OutputConfig::default(),
        false,
        false,
        &empty_preserve,
    )
    .await
    .map(|_| ())
    .map_err(CliError::from)
}

fn worktree_branch_conflict_error(
    branch_name: &str,
    other_worktree: &str,
    ignore_other_worktrees: bool,
) -> CheckoutError {
    let hint = if ignore_other_worktrees {
        "Libra does not honor --ignore-other-worktrees (it never allows the same branch \
         checked out in two worktrees): check out a different branch, or use --detach; \
         if the recorded owner looks stale, inspect it with `libra worktree doctor` and \
         settle the registry with `libra worktree repair --confirm`"
    } else {
        "check out a different branch, or use --detach"
    };
    CheckoutError::DelegatedCli(
        crate::utils::error::CliError::fatal(format!(
            "branch '{branch_name}' is already checked out at worktree '{other_worktree}'"
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
        .with_hint(hint),
    )
}

fn acquire_checkout_branch_attach_lock()
-> Result<crate::utils::util::BranchAttachLockGuard, CheckoutError> {
    crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
        map_switch_error(switch::SwitchError::HeadUpdate(format!(
            "cannot acquire the branch-attach lock: {error}"
        )))
    })
}

async fn ensure_branch_claimable_under_attach_lock(
    branch_name: &str,
    same_branch: bool,
    ignore_other_worktrees: bool,
    _attach_lock: &crate::utils::util::BranchAttachLockGuard,
) -> Result<(), CheckoutError> {
    if same_branch && crate::utils::util::fault_injected("branch-attach-probe") {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "cannot determine whether branch '{branch_name}' is checked out in another \
                 worktree: injected branch-attach probe fault"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt),
        ));
    }
    let checked_out = if same_branch {
        Head::branch_checked_out_elsewhere_result(branch_name).await
    } else {
        // Current worktree is confirmed not to be on `branch_name` under the
        // held attach lock, so probing every scope catches any live owner and
        // honors `LIBRA_TEST_FAULT=branch-attach-probe`.
        Head::branch_checked_out_anywhere_result(branch_name).await
    }
    .map_err(|error| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "cannot determine whether branch '{branch_name}' is checked out in another \
                 worktree: {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt),
        )
    })?;
    if let Some(other) = checked_out {
        return Err(worktree_branch_conflict_error(
            branch_name,
            &other,
            ignore_other_worktrees,
        ));
    }
    Ok(())
}

async fn ensure_branch_not_checked_out_elsewhere(
    branch_name: &str,
    ignore_other_worktrees: bool,
) -> Result<(), CheckoutError> {
    // Part C W0 (§C.11): refuse a branch already checked out in another
    // worktree (branches are SHARED, so both worktrees would move the same
    // pointer). Unlike Git, `--ignore-other-worktrees` does NOT bypass this in a
    // multi-worktree repo (intentionally-different): Libra never allows the same
    // branch checked out in two worktrees. `branch_checked_out_elsewhere` only
    // returns Some when a real collision exists, so single-worktree repos are
    // unaffected and the flag is a silent no-op there.
    let checked_out = Head::branch_checked_out_elsewhere_result(branch_name)
        .await
        .map_err(|error| {
            CheckoutError::DelegatedCli(
                crate::utils::error::CliError::fatal(format!(
                    "cannot determine whether branch '{branch_name}' is checked out in another \
                     worktree: {error}"
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt),
            )
        })?;
    if let Some(other) = checked_out {
        return Err(worktree_branch_conflict_error(
            branch_name,
            &other,
            ignore_other_worktrees,
        ));
    }
    Ok(())
}

async fn resolve_switch_branch_commit(
    branch_name: &str,
    ignore_other_worktrees: bool,
) -> Result<ObjectHash, CheckoutError> {
    if is_ai_managed_branch(branch_name) {
        return Err(CheckoutError::SwitchingToBranchBlocked(
            branch_name.to_string(),
        ));
    }
    ensure_branch_not_checked_out_elsewhere(branch_name, ignore_other_worktrees).await?;
    let target_branch = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
        .ok_or_else(|| CheckoutError::BranchNotFound(branch_name.to_string()))?;
    Ok(target_branch.commit)
}

async fn switch_branch_with_output(
    branch_name: &str,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<ObjectHash, CheckoutError> {
    let target_commit = resolve_switch_branch_commit(branch_name, ignore_other_worktrees).await?;
    let previous_head = Head::current_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?;
    let result = switch::checkout_to_branch_with_options(
        branch_name.to_string(),
        target_commit,
        output,
        ignore_other_worktrees,
        force,
        preserve_paths,
    )
    .await
    .map_err(map_switch_error);
    if let Err(err) = result {
        let rollback = rollback_head_to_previous(&previous_head, branch_name).await;
        return Err(attach_rollback_conflict(err, rollback));
    }
    result
}

fn heads_equal(left: &Head, right: &Head) -> bool {
    match (left, right) {
        (Head::Branch(a), Head::Branch(b)) => a == b,
        (Head::Detached(a), Head::Detached(b)) => a == b,
        _ => false,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RollbackReport {
    head_restored: bool,
    conflicts: Vec<String>,
}

impl RollbackReport {
    fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

fn attach_rollback_conflict(err: CheckoutError, report: RollbackReport) -> CheckoutError {
    if report.is_clean() {
        return err;
    }
    match err {
        CheckoutError::RollbackConflict {
            source,
            mut rollback_conflicts,
        } => {
            rollback_conflicts.extend(report.conflicts);
            CheckoutError::RollbackConflict {
                source,
                rollback_conflicts,
            }
        }
        other => CheckoutError::RollbackConflict {
            source: Box::new(other),
            rollback_conflicts: report.conflicts,
        },
    }
}

fn describe_head_for_rollback(head: &Head) -> String {
    match head {
        Head::Branch(name) => format!("branch '{name}'"),
        Head::Detached(oid) => format!("detached commit {}", short_oid(&oid.to_string())),
    }
}

/// Restores `HEAD` to `previous_head` while holding the repository-wide
/// branch-attach lock. Fails closed if `previous_head` is a branch that another
/// worktree has claimed or if the attachment check fails.
async fn restore_head_under_attach_lock(
    previous_head: &Head,
    target: &str,
    _attach_lock: &crate::utils::util::BranchAttachLockGuard,
) -> RollbackReport {
    let current_head = match Head::current_result().await {
        Ok(head) => {
            if heads_equal(&head, previous_head) {
                return RollbackReport {
                    head_restored: true,
                    conflicts: Vec::new(),
                };
            }
            Some(head)
        }
        Err(error) => {
            tracing::warn!(
                target,
                error = %error,
                "failed to read HEAD while rolling back failed checkout"
            );
            None
        }
    };

    if let Head::Branch(prev_branch) = previous_head {
        let probe = if current_head.is_some() {
            // Current worktree's HEAD is confirmed not to be `prev_branch`, so
            // checking every scope catches any live owner and honors probe fault injection.
            Head::branch_checked_out_anywhere_result(prev_branch).await
        } else {
            Head::branch_checked_out_elsewhere_result(prev_branch).await
        };
        match probe {
            Ok(Some(owner)) => {
                let detail = format!(
                    "cannot restore HEAD to branch '{prev_branch}' because it is now checked out at worktree '{owner}'"
                );
                tracing::warn!(
                    target,
                    previous_head = ?previous_head,
                    owner = %owner,
                    "{detail}"
                );
                return RollbackReport {
                    head_restored: false,
                    conflicts: vec![detail],
                };
            }
            Err(error) => {
                let detail = format!(
                    "cannot verify whether branch '{prev_branch}' is checked out before restoring HEAD: {error}"
                );
                tracing::warn!(
                    target,
                    previous_head = ?previous_head,
                    error = %error,
                    "{detail}"
                );
                return RollbackReport {
                    head_restored: false,
                    conflicts: vec![detail],
                };
            }
            Ok(None) => {}
        }
    }

    match Head::update_result(previous_head.clone(), None).await {
        Ok(()) => RollbackReport {
            head_restored: true,
            conflicts: Vec::new(),
        },
        Err(error) => {
            let detail = format!(
                "failed to restore HEAD to {}: {error}",
                describe_head_for_rollback(previous_head)
            );
            tracing::warn!(
                target,
                previous_head = ?previous_head,
                error = %error,
                "{detail}"
            );
            RollbackReport {
                head_restored: false,
                conflicts: vec![detail],
            }
        }
    }
}

async fn rollback_head_to_previous(previous_head: &Head, target: &str) -> RollbackReport {
    if let Ok(current_head) = Head::current_result().await
        && heads_equal(&current_head, previous_head)
    {
        return RollbackReport {
            head_restored: true,
            conflicts: Vec::new(),
        };
    }
    let attach_lock = match crate::utils::util::acquire_branch_attach_lock() {
        Ok(lock) => lock,
        Err(error) => {
            let detail = format!(
                "cannot acquire branch-attach lock to restore HEAD to {}: {error}",
                describe_head_for_rollback(previous_head)
            );
            tracing::warn!(
                target,
                previous_head = ?previous_head,
                error = %error,
                "{detail}"
            );
            return RollbackReport {
                head_restored: false,
                conflicts: vec![detail],
            };
        }
    };
    restore_head_under_attach_lock(previous_head, target, &attach_lock).await
}

struct BranchUpstreamSnapshot {
    remote: Vec<crate::internal::config::ConfigKvEntry>,
    merge: Vec<crate::internal::config::ConfigKvEntry>,
}

async fn read_persistent_branch_upstream_entries(
    branch_name: &str,
) -> Result<BranchUpstreamSnapshot, CheckoutError> {
    use crate::{
        internal::config::ConfigKv,
        storage::{StorageBackendKind, runtime},
    };

    let prefix = format!("branch.{branch_name}.");
    let entries = match runtime::detect_current_repo_backend().map_err(|error| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "failed to detect repository backend for branch '{branch_name}' config: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })? {
        StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|error| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to open configuration database for branch '{branch_name}': {error}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
            ConfigKv::get_by_prefix_with_conn(&db, &prefix).await
        }
        StorageBackendKind::Redb => {
            let store = runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to open configuration store for branch '{branch_name}': {error}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
            ConfigKv::get_by_prefix_with_store(store.as_ref(), &prefix).await
        }
    }
    .map_err(|error| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "failed to read upstream config for branch '{branch_name}': {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let mut remote = Vec::new();
    let mut merge = Vec::new();
    for entry in entries {
        if let Some(var) = entry.key.strip_prefix(&prefix) {
            if var.eq_ignore_ascii_case("remote") {
                remote.push(entry);
            } else if var.eq_ignore_ascii_case("merge") {
                merge.push(entry);
            }
        }
    }
    Ok(BranchUpstreamSnapshot { remote, merge })
}

fn config_entries_equal(
    left: &[crate::internal::config::ConfigKvEntry],
    right: &[crate::internal::config::ConfigKvEntry],
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| a.key == b.key && a.value == b.value && a.encrypted == b.encrypted)
}

async fn restore_config_key_entries_with<FSet, FutSet, FUnset, FutUnset, FAdd, FutAdd>(
    canonical_key: &str,
    current: &[crate::internal::config::ConfigKvEntry],
    prior: &[crate::internal::config::ConfigKvEntry],
    mut set_fn: FSet,
    mut unset_all_fn: FUnset,
    mut add_fn: FAdd,
) -> Vec<String>
where
    FSet: FnMut(String, String, bool) -> FutSet,
    FutSet: std::future::Future<Output = Result<(), String>>,
    FUnset: FnMut(String) -> FutUnset,
    FutUnset: std::future::Future<Output = Result<(), String>>,
    FAdd: FnMut(String, String, bool) -> FutAdd,
    FutAdd: std::future::Future<Output = Result<(), String>>,
{
    let mut conflicts = Vec::new();
    if config_entries_equal(current, prior) {
        return conflicts;
    }
    if let ([cur], [prev]) = (current, prior)
        && cur.key == prev.key
        && cur.encrypted == prev.encrypted
    {
        if let Err(error) = set_fn(prev.key.clone(), prev.value.clone(), prev.encrypted).await {
            let detail = format!(
                "failed to restore branch upstream config '{}': {error}",
                prev.key
            );
            tracing::warn!(
                key = %prev.key,
                error = %error,
                "{detail}"
            );
            conflicts.push(detail);
        }
        return conflicts;
    }
    let mut keys_to_clear: Vec<&str> = Vec::with_capacity(current.len() + 1);
    keys_to_clear.push(canonical_key);
    for entry in current {
        if !keys_to_clear.contains(&entry.key.as_str()) {
            keys_to_clear.push(entry.key.as_str());
        }
    }
    for key in keys_to_clear {
        if let Err(error) = unset_all_fn(key.to_string()).await {
            let detail = format!("failed to clear branch upstream config '{key}': {error}");
            tracing::warn!(key, error = %error, "{detail}");
            conflicts.push(detail);
        }
    }
    for entry in prior {
        if let Err(error) = add_fn(entry.key.clone(), entry.value.clone(), entry.encrypted).await {
            let detail = format!(
                "failed to re-add prior branch upstream config '{}': {error}",
                entry.key
            );
            tracing::warn!(
                key = %entry.key,
                error = %error,
                "{detail}"
            );
            conflicts.push(detail);
        }
    }
    conflicts
}

async fn restore_config_key_entries_blind_with<FUnset, FutUnset, FAdd, FutAdd>(
    canonical_key: &str,
    prior: &[crate::internal::config::ConfigKvEntry],
    mut unset_all_fn: FUnset,
    mut add_fn: FAdd,
) -> Vec<String>
where
    FUnset: FnMut(String) -> FutUnset,
    FutUnset: std::future::Future<Output = Result<(), String>>,
    FAdd: FnMut(String, String, bool) -> FutAdd,
    FutAdd: std::future::Future<Output = Result<(), String>>,
{
    let mut conflicts = Vec::new();
    let mut keys_to_clear: Vec<&str> = Vec::with_capacity(prior.len() + 1);
    keys_to_clear.push(canonical_key);
    for entry in prior {
        if !keys_to_clear.contains(&entry.key.as_str()) {
            keys_to_clear.push(entry.key.as_str());
        }
    }
    for key in keys_to_clear {
        if let Err(error) = unset_all_fn(key.to_string()).await {
            let detail = format!("failed to clear branch upstream config '{key}': {error}");
            tracing::warn!(key, error = %error, "{detail}");
            conflicts.push(detail);
        }
    }
    for entry in prior {
        if let Err(error) = add_fn(entry.key.clone(), entry.value.clone(), entry.encrypted).await {
            let detail = format!(
                "failed to re-add prior branch upstream config '{}': {error}",
                entry.key
            );
            tracing::warn!(
                key = %entry.key,
                error = %error,
                "{detail}"
            );
            conflicts.push(detail);
        }
    }
    conflicts
}

async fn restore_branch_upstream_config_with<
    FRead,
    FutRead,
    FSet,
    FutSet,
    FUnset,
    FutUnset,
    FAdd,
    FutAdd,
>(
    branch_name: &str,
    prior: &BranchUpstreamSnapshot,
    read_fn: FRead,
    mut set_fn: FSet,
    mut unset_all_fn: FUnset,
    mut add_fn: FAdd,
) -> Vec<String>
where
    FRead: FnOnce(String) -> FutRead,
    FutRead: std::future::Future<Output = Result<BranchUpstreamSnapshot, String>>,
    FSet: FnMut(String, String, bool) -> FutSet,
    FutSet: std::future::Future<Output = Result<(), String>>,
    FUnset: FnMut(String) -> FutUnset,
    FutUnset: std::future::Future<Output = Result<(), String>>,
    FAdd: FnMut(String, String, bool) -> FutAdd,
    FutAdd: std::future::Future<Output = Result<(), String>>,
{
    let remote_key = format!("branch.{branch_name}.remote");
    let merge_key = format!("branch.{branch_name}.merge");
    let mut conflicts = Vec::new();
    match read_fn(branch_name.to_string()).await {
        Ok(current) => {
            conflicts.extend(
                restore_config_key_entries_with(
                    &remote_key,
                    &current.remote,
                    &prior.remote,
                    &mut set_fn,
                    &mut unset_all_fn,
                    &mut add_fn,
                )
                .await,
            );
            conflicts.extend(
                restore_config_key_entries_with(
                    &merge_key,
                    &current.merge,
                    &prior.merge,
                    &mut set_fn,
                    &mut unset_all_fn,
                    &mut add_fn,
                )
                .await,
            );
        }
        Err(error) => {
            let detail = format!(
                "failed to read current upstream config for branch '{branch_name}': {error}"
            );
            tracing::warn!(
                branch = branch_name,
                error = %error,
                "{detail}"
            );
            conflicts.push(detail);
            // Best-effort restore of canonical + prior keys even when the
            // current-state read failed, recording every write failure too.
            conflicts.extend(
                restore_config_key_entries_blind_with(
                    &remote_key,
                    &prior.remote,
                    &mut unset_all_fn,
                    &mut add_fn,
                )
                .await,
            );
            conflicts.extend(
                restore_config_key_entries_blind_with(
                    &merge_key,
                    &prior.merge,
                    &mut unset_all_fn,
                    &mut add_fn,
                )
                .await,
            );
        }
    }
    conflicts
}

async fn restore_branch_upstream_config(
    branch_name: &str,
    prior: &BranchUpstreamSnapshot,
) -> Vec<String> {
    Box::pin(restore_branch_upstream_config_with(
        branch_name,
        prior,
        |name| async move {
            read_persistent_branch_upstream_entries(&name)
                .await
                .map_err(|err| err.to_string())
        },
        |key, value, encrypted| async move {
            crate::internal::config::ConfigKv::set(&key, &value, encrypted)
                .await
                .map_err(|err| err.to_string())
        },
        |key| async move {
            crate::internal::config::ConfigKv::unset_all(&key)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        },
        |key, value, encrypted| async move {
            crate::internal::config::ConfigKv::add(&key, &value, encrypted)
                .await
                .map_err(|err| err.to_string())
        },
    ))
    .await
}

async fn rollback_branch_mutation(
    previous_head: &Head,
    branch_name: &str,
    previous_branch_commit: Option<ObjectHash>,
    prior_upstream: Option<&BranchUpstreamSnapshot>,
    ref_mutated: bool,
) -> RollbackReport {
    Box::pin(async move {
        if !ref_mutated
            && let Ok(current_head) = Head::current_result().await
            && heads_equal(&current_head, previous_head)
        {
            let mut conflicts = Vec::new();
            if let Some(prior) = prior_upstream {
                conflicts.extend(restore_branch_upstream_config(branch_name, prior).await);
            }
            return RollbackReport {
                head_restored: true,
                conflicts,
            };
        }

        // Acquire the repository-wide branch-attach lock once and fail closed if
        // unavailable; hold it continuously across HEAD restoration AND branch ref
        // deletion/restoration so no other worktree can claim either branch in
        // between.
        let attach_lock = match crate::utils::util::acquire_branch_attach_lock() {
            Ok(lock) => lock,
            Err(error) => {
                let detail = format!(
                    "cannot acquire branch-attach lock while rolling back checkout of '{branch_name}': {error}"
                );
                tracing::warn!(
                    branch = branch_name,
                    previous_head = ?previous_head,
                    error = %error,
                    "{detail}"
                );
                return RollbackReport {
                    head_restored: false,
                    conflicts: vec![detail],
                };
            }
        };

        rollback_branch_mutation_with_attach_lock(
            previous_head,
            branch_name,
            previous_branch_commit,
            prior_upstream,
            ref_mutated,
            attach_lock,
        )
        .await
    })
    .await
}

async fn rollback_branch_mutation_with_attach_lock(
    previous_head: &Head,
    branch_name: &str,
    previous_branch_commit: Option<ObjectHash>,
    prior_upstream: Option<&BranchUpstreamSnapshot>,
    ref_mutated: bool,
    attach_lock: crate::utils::util::BranchAttachLockGuard,
) -> RollbackReport {
    Box::pin(async move {
        // Restore HEAD first so deleting a newly created branch never strands HEAD
        // on a nonexistent ref. If HEAD already matches `previous_head` (including
        // `checkout -B` on the currently checked-out branch), this is a no-op.
        let mut report =
            restore_head_under_attach_lock(previous_head, branch_name, &attach_lock).await;
        let same_branch_prior_head =
            matches!(previous_head, Head::Branch(prev) if prev == branch_name);
        let mut branch_claimed_elsewhere = false;

        if ref_mutated {
            match previous_branch_commit {
                Some(previous_commit) => {
                    let probe = if report.head_restored && !same_branch_prior_head {
                        Head::branch_checked_out_anywhere_result(branch_name).await
                    } else {
                        Head::branch_checked_out_elsewhere_result(branch_name).await
                    };
                    match probe {
                        Ok(Some(owner)) => {
                            branch_claimed_elsewhere = true;
                            let detail = format!(
                                "cannot restore branch '{branch_name}' to {} because it is now checked out at worktree '{owner}'",
                                short_oid(&previous_commit.to_string())
                            );
                            tracing::warn!(
                                branch = branch_name,
                                previous_commit = %previous_commit,
                                owner = %owner,
                                "{detail}"
                            );
                            report.conflicts.push(detail);
                        }
                        Err(error) => {
                            branch_claimed_elsewhere = true;
                            let detail = format!(
                                "cannot verify whether branch '{branch_name}' is checked out before restoring it: {error}"
                            );
                            tracing::warn!(
                                branch = branch_name,
                                previous_commit = %previous_commit,
                                error = %error,
                                "{detail}"
                            );
                            report.conflicts.push(detail);
                        }
                        Ok(None) => {
                            if let Err(error) = Branch::update_branch(
                                branch_name,
                                &previous_commit.to_string(),
                                None,
                            )
                            .await
                            {
                                let detail = format!(
                                    "failed to restore branch '{branch_name}' to {}: {error}",
                                    short_oid(&previous_commit.to_string())
                                );
                                tracing::warn!(
                                    branch = branch_name,
                                    previous_commit = %previous_commit,
                                    error = %error,
                                    "{detail}"
                                );
                                report.conflicts.push(detail);
                            }
                        }
                    }
                }
                None => {
                    if !report.head_restored {
                        let detail = format!(
                            "cannot delete newly created branch '{branch_name}' because HEAD could not be restored"
                        );
                        tracing::warn!(branch = branch_name, "{detail}");
                        report.conflicts.push(detail);
                    } else {
                        let probe = if same_branch_prior_head {
                            // Unborn same-branch `-B`: this worktree's HEAD is
                            // legitimately symbolic `branch_name`; only another
                            // worktree conflicts with deleting the ref.
                            Head::branch_checked_out_elsewhere_result(branch_name).await
                        } else {
                            // Newly created branch (`-b` or new `-B`): verify NO
                            // live worktree (including current HEAD) has it
                            // checked out before deleting it.
                            Head::branch_checked_out_anywhere_result(branch_name).await
                        };
                        match probe {
                            Ok(Some(owner)) => {
                                branch_claimed_elsewhere = true;
                                let detail = format!(
                                    "cannot delete newly created branch '{branch_name}' because it is now checked out at worktree '{owner}'"
                                );
                                tracing::warn!(
                                    branch = branch_name,
                                    owner = %owner,
                                    "{detail}"
                                );
                                report.conflicts.push(detail);
                            }
                            Err(error) => {
                                branch_claimed_elsewhere = true;
                                let detail = format!(
                                    "cannot verify whether newly created branch '{branch_name}' is checked out before deleting it: {error}"
                                );
                                tracing::warn!(
                                    branch = branch_name,
                                    error = %error,
                                    "{detail}"
                                );
                                report.conflicts.push(detail);
                            }
                            Ok(None) => {
                                if let Err(error) =
                                    Branch::delete_branch_result(branch_name, None).await
                                {
                                    let detail = format!(
                                        "failed to delete newly created branch '{branch_name}': {error}"
                                    );
                                    tracing::warn!(
                                        branch = branch_name,
                                        error = %error,
                                        "{detail}"
                                    );
                                    report.conflicts.push(detail);
                                }
                            }
                        }
                    }
                }
            }
        }

        drop(attach_lock);

        if !branch_claimed_elsewhere
            && let Some(prior) = prior_upstream
        {
            report
                .conflicts
                .extend(restore_branch_upstream_config(branch_name, prior).await);
        }

        report
    })
    .await
}

static CHECKOUT_RESTORE_BACKUP_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
static CHECKOUT_WORKTREE_TMP_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn create_private_tmp_dir(
    base_tmp: &std::path::Path,
    prefix: &str,
    seq_counter: &std::sync::atomic::AtomicU64,
) -> std::io::Result<std::path::PathBuf> {
    use std::{fs, io, sync::atomic::Ordering};

    fs::create_dir_all(base_tmp)?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = seq_counter.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = base_tmp.join(format!("{prefix}-{pid}-{seq}-{nanos}"));
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "exhausted temporary directory attempts under '{}'",
            base_tmp.display()
        ),
    ))
}

fn create_private_tmp_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(unix)]
#[derive(Debug)]
enum WalkParentError {
    NotFound,
    SymlinkAncestor,
    NotDirectory,
    InvalidPath(std::io::Error),
    Io(std::io::Error),
}

#[cfg(unix)]
fn is_symlink_open_errno(err: &std::io::Error) -> bool {
    let raw = err.raw_os_error();
    #[cfg(target_os = "freebsd")]
    {
        raw == Some(libc::ELOOP) || raw == Some(libc::EMLINK)
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        raw == Some(libc::ELOOP)
    }
}

#[cfg(unix)]
fn open_worktree_root_file(workdir: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::{
        ffi::CString,
        fs, io,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
    };

    let workdir_c = CString::new(workdir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "working tree path contains NUL",
        )
    })?;
    // SAFETY: `workdir_c` is a valid NUL-terminated path; return value >= 0 is
    // checked before transferring ownership into `fs::File`.
    let raw_fd = unsafe {
        libc::open(
            workdir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly opened directory descriptor.
    Ok(unsafe { fs::File::from_raw_fd(raw_fd) })
}

#[cfg(unix)]
fn dup_fd_cloexec(fd: std::os::fd::RawFd) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::{
        io,
        os::fd::{FromRawFd, OwnedFd},
    };

    // SAFETY: `fd` is a valid open descriptor held by the caller.
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh duplicated descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(unix)]
fn split_safe_worktree_components_unix(
    rel_path: &std::path::Path,
) -> std::io::Result<(Vec<std::ffi::CString>, std::ffi::CString)> {
    use std::{ffi::CString, io, os::unix::ffi::OsStrExt, path::Component};

    let mut components = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                let c = CString::new(part.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
                })?;
                components.push(c);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid worktree path '{}'", rel_path.display()),
                ));
            }
        }
    }
    if components.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("empty worktree path '{}'", rel_path.display()),
        ));
    }
    if components[0]
        .to_string_lossy()
        .eq_ignore_ascii_case(".libra")
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to access repository metadata '{}'",
                rel_path.display()
            ),
        ));
    }
    let leaf = components.pop().expect("non-empty components");
    Ok((components, leaf))
}

#[cfg(unix)]
fn open_worktree_parent_fd_from_root(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    create_parents: bool,
) -> Result<(std::os::fd::OwnedFd, std::ffi::CString), WalkParentError> {
    use std::{
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    let (parents, leaf) =
        split_safe_worktree_components_unix(rel_path).map_err(WalkParentError::InvalidPath)?;
    let mut dir_fd = dup_fd_cloexec(workdir_fd).map_err(WalkParentError::Io)?;
    for parent in &parents {
        if create_parents {
            // SAFETY: `dir_fd` is a pinned directory fd and `parent` is a single-component CString.
            let mk = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), parent.as_ptr(), 0o777) };
            if mk != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(WalkParentError::Io(err));
                }
            }
        }
        // SAFETY: `dir_fd` is a pinned directory fd and `parent` is a single-component CString.
        // `O_DIRECTORY | O_NOFOLLOW` atomically refuses symlinks and non-directories.
        let next_raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Err(WalkParentError::NotFound);
            }
            if is_symlink_open_errno(&err) {
                return Err(WalkParentError::SymlinkAncestor);
            }
            if err.raw_os_error() == Some(libc::ENOTDIR) {
                // On Linux, `openat(..., O_DIRECTORY | O_NOFOLLOW)` can return
                // `ENOTDIR` instead of `ELOOP` for a symlink component.
                if fstatat_nofollow(dir_fd.as_raw_fd(), parent)
                    .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFLNK)
                {
                    return Err(WalkParentError::SymlinkAncestor);
                }
                return Err(WalkParentError::NotDirectory);
            }
            return Err(WalkParentError::Io(err));
        }
        // SAFETY: `next_raw` is a newly opened directory descriptor.
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }
    Ok((dir_fd, leaf))
}

#[cfg(unix)]
fn fstatat_nofollow(
    dir_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
) -> std::io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir_fd` is a valid directory fd, `name` is a valid CStr, and
    // `st` points to writable `libc::stat` storage.
    let rc = unsafe {
        libc::fstatat(
            dir_fd,
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_mode_u32(mode: libc::mode_t) -> u32 {
    mode as u32
}

#[cfg(unix)]
fn fstat_fd(fd: std::os::fd::RawFd) -> std::io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a valid open descriptor and `st` points to writable storage.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
fn clear_fd_nonblock(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: `fd` is a valid open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK != 0 {
        // SAFETY: clearing `O_NONBLOCK` on a verified regular-file descriptor.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn readlinkat_bounded(
    dir_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let max_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let cap_limit = max_usize.saturating_add(1).min(1024 * 1024);
    let mut buf_len = 256usize.min(cap_limit).max(1);
    loop {
        let mut buf = vec![0u8; buf_len];
        // SAFETY: `dir_fd` is a pinned directory fd, `name` is a valid CStr,
        // and `buf` has writable length `buf_len`.
        let n = unsafe {
            libc::readlinkat(
                dir_fd,
                name.as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = n as usize;
        if n < buf.len() {
            if n as u64 > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("symlink target length {n} exceeds limit {max_bytes}"),
                ));
            }
            buf.truncate(n);
            return Ok(buf);
        }
        if buf_len as u64 > max_bytes || buf_len >= cap_limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("symlink target length exceeds limit {max_bytes}"),
            ));
        }
        buf_len = buf_len.saturating_mul(2).min(cap_limit);
    }
}

#[cfg(unix)]
fn open_regular_file_nofollow_at(
    dir_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
) -> std::io::Result<(std::fs::File, libc::stat)> {
    use std::{
        fs, io,
        os::fd::{AsRawFd, FromRawFd},
    };

    // SAFETY: `dir_fd` is a pinned directory fd and `name` is a single-component CStr.
    // `O_NOFOLLOW | O_NONBLOCK` prevents following symlinks or blocking on FIFOs/devices.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly opened descriptor.
    let file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let st = fstat_fd(file.as_raw_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry is not a regular file",
        ));
    }
    clear_fd_nonblock(file.as_raw_fd())?;
    Ok((file, st))
}

#[cfg(unix)]
struct CheckoutTempEntryGuard {
    dir_fd: std::os::fd::RawFd,
    name: std::ffi::CString,
    armed: bool,
}

#[cfg(unix)]
impl Drop for CheckoutTempEntryGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `dir_fd` outlives this guard and `name` is a valid CString.
            unsafe {
                libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
            }
        }
    }
}

#[cfg(unix)]
fn write_worktree_file_atomic_nofollow_reader<R: std::io::Read>(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    reader: &mut R,
    executable: bool,
    exact_mode: Option<u32>,
    modified: Option<std::time::SystemTime>,
    allow_replace_symlink_leaf: bool,
) -> CliResult<()> {
    use std::{
        ffi::CString,
        fs,
        io::{self, Write as _},
        os::fd::{AsRawFd, FromRawFd},
        sync::atomic::Ordering,
    };

    let (parent_fd, c_leaf) = open_worktree_parent_fd_from_root(workdir_fd, rel_path, true)
        .map_err(|err| match err {
            WalkParentError::SymlinkAncestor => CliError::fatal(format!(
                "refusing to write through symbolic link ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::NotDirectory => CliError::fatal(format!(
                "refusing to traverse non-directory ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::InvalidPath(io_err) => CliError::fatal(format!(
                "refusing to write invalid worktree path '{}': {io_err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::NotFound | WalkParentError::Io(_) => CliError::fatal(format!(
                "failed to create parent directory for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
        })?;

    let check_leaf = |dir_fd: std::os::fd::RawFd| -> CliResult<()> {
        match fstatat_nofollow(dir_fd, &c_leaf) {
            Ok(st) => {
                let kind = st.st_mode & libc::S_IFMT;
                if kind == libc::S_IFDIR {
                    // SAFETY: `dir_fd` is pinned and `c_leaf` is a single component.
                    let rc = unsafe { libc::unlinkat(dir_fd, c_leaf.as_ptr(), libc::AT_REMOVEDIR) };
                    if rc != 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::NotFound {
                            return Err(CliError::fatal(format!(
                                "failed to clear directory '{}' before writing file: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed));
                        }
                    }
                } else if kind == libc::S_IFLNK && !allow_replace_symlink_leaf {
                    return Err(CliError::fatal(format!(
                        "refusing to write through symbolic link '{}'",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CliError::fatal(format!(
                "failed to inspect '{}' before writing: {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)),
        }
    };
    check_leaf(parent_fd.as_raw_fd())?;

    let create_mode: libc::mode_t = if exact_mode.is_some() {
        0o600
    } else if executable {
        0o777
    } else {
        0o666
    };
    let pid = std::process::id();
    let mut created: Option<(fs::File, CString)> = None;
    for _ in 0..64 {
        let seq = CHECKOUT_WORKTREE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".libra-checkout-tmp-{pid}-{seq}");
        let c_tmp = CString::new(tmp_name).map_err(|_| {
            CliError::fatal(format!(
                "failed to construct temp filename for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        // SAFETY: `parent_fd` is a pinned directory fd beneath the worktree root,
        // `c_tmp` is a single-component CString, and `O_CREAT | O_EXCL | O_NOFOLLOW`
        // exclusively creates a fresh regular file inside `parent_fd`.
        let raw_fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                create_mode as libc::c_uint,
            )
        };
        if raw_fd >= 0 {
            // SAFETY: `raw_fd` is a newly created exclusive descriptor.
            let file = unsafe { fs::File::from_raw_fd(raw_fd) };
            created = Some((file, c_tmp));
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(CliError::fatal(format!(
                "failed to create temporary file for '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }
    let (mut tmp_file, c_tmp) = created.ok_or_else(|| {
        CliError::fatal(format!(
            "exhausted temporary filename attempts for '{}'",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let mut guard = CheckoutTempEntryGuard {
        dir_fd: parent_fd.as_raw_fd(),
        name: c_tmp,
        armed: true,
    };

    io::copy(reader, &mut tmp_file)
        .and_then(|_| tmp_file.flush())
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to write file '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    if let Some(mode) = exact_mode {
        // SAFETY: `tmp_file` is our exclusively created regular-file descriptor.
        let rc = unsafe { libc::fchmod(tmp_file.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(CliError::fatal(format!(
                "failed to set permissions on '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    if let Some(mtime) = modified {
        let _ = tmp_file.set_modified(mtime);
    }

    if crate::utils::atomic_write::sync_data_enabled() {
        tmp_file.sync_data().map_err(|err| {
            CliError::fatal(format!(
                "failed to sync file '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    drop(tmp_file);

    check_leaf(parent_fd.as_raw_fd())?;

    // SAFETY: `guard.name` and `c_leaf` are single-component CStrings inside
    // the same pinned `parent_fd`. `renameat` atomically publishes without
    // following any destination symlink.
    let rc = unsafe {
        libc::renameat(
            parent_fd.as_raw_fd(),
            guard.name.as_ptr(),
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(CliError::fatal(format!(
            "failed to publish file '{}': {err}",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    guard.armed = false;
    Ok(())
}

#[cfg(unix)]
fn write_worktree_symlink_atomic_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    target: &[u8],
) -> CliResult<()> {
    use std::{ffi::CString, io, os::fd::AsRawFd, sync::atomic::Ordering};

    let (parent_fd, c_leaf) = open_worktree_parent_fd_from_root(workdir_fd, rel_path, true)
        .map_err(|err| match err {
            WalkParentError::SymlinkAncestor => CliError::fatal(format!(
                "refusing to write symlink through symbolic link ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::NotDirectory => CliError::fatal(format!(
                "refusing to traverse non-directory ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::InvalidPath(io_err) => CliError::fatal(format!(
                "refusing to write invalid worktree path '{}': {io_err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
            WalkParentError::NotFound | WalkParentError::Io(_) => CliError::fatal(format!(
                "failed to create parent directory for symlink '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
        })?;

    match fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
            // SAFETY: `parent_fd` is pinned and `c_leaf` is a single component.
            let rc = unsafe {
                libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), libc::AT_REMOVEDIR)
            };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(CliError::fatal(format!(
                        "failed to clear directory '{}' before writing symlink: {err}",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to inspect '{}' before writing symlink: {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }

    let c_target = CString::new(target).map_err(|_| {
        CliError::fatal(format!(
            "invalid symlink target containing NUL for '{}'",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let pid = std::process::id();
    let mut created_tmp: Option<CString> = None;
    for _ in 0..64 {
        let seq = CHECKOUT_WORKTREE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".libra-checkout-sym-{pid}-{seq}");
        let c_tmp = CString::new(tmp_name).map_err(|_| {
            CliError::fatal(format!(
                "failed to construct temp symlink filename for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        // SAFETY: `parent_fd` is pinned and both CStrings are valid.
        let rc =
            unsafe { libc::symlinkat(c_target.as_ptr(), parent_fd.as_raw_fd(), c_tmp.as_ptr()) };
        if rc == 0 {
            created_tmp = Some(c_tmp);
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(CliError::fatal(format!(
                "failed to create temporary symlink for '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }
    let c_tmp = created_tmp.ok_or_else(|| {
        CliError::fatal(format!(
            "exhausted temporary symlink filename attempts for '{}'",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let mut guard = CheckoutTempEntryGuard {
        dir_fd: parent_fd.as_raw_fd(),
        name: c_tmp,
        armed: true,
    };

    // SAFETY: `guard.name` and `c_leaf` live in the same pinned `parent_fd`.
    let rc = unsafe {
        libc::renameat(
            parent_fd.as_raw_fd(),
            guard.name.as_ptr(),
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(CliError::fatal(format!(
            "failed to publish symlink '{}': {err}",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    guard.armed = false;
    Ok(())
}

#[cfg(unix)]
fn unlink_worktree_entry_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    allow_dir: bool,
) -> CliResult<()> {
    use std::{io, os::fd::AsRawFd};

    let (parent_fd, c_leaf) = match open_worktree_parent_fd_from_root(workdir_fd, rel_path, false) {
        Ok(pair) => pair,
        Err(WalkParentError::NotFound) => return Ok(()),
        Err(WalkParentError::SymlinkAncestor) => {
            return Err(CliError::fatal(format!(
                "refusing to delete through symbolic link ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Err(WalkParentError::NotDirectory) => {
            return Err(CliError::fatal(format!(
                "refusing to delete through non-directory ancestor for '{}'",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Err(WalkParentError::InvalidPath(err) | WalkParentError::Io(err)) => {
            return Err(CliError::fatal(format!(
                "failed to resolve parent directory for '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    };

    let flags = if allow_dir {
        match fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => libc::AT_REMOVEDIR,
            Ok(_) => 0,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect '{}' before removal: {err}",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    } else {
        0
    };

    // SAFETY: `parent_fd` is pinned with `O_DIRECTORY | O_NOFOLLOW` and `c_leaf` is a single component.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), flags) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(CliError::fatal(format!(
                "failed to remove '{}': {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn rmdir_worktree_empty_ancestors_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    stop_dirs: Option<&std::collections::HashSet<std::path::PathBuf>>,
) {
    use std::os::fd::AsRawFd;

    let mut cur = rel_path.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() || stop_dirs.is_some_and(|set| set.contains(dir)) {
            break;
        }
        let Ok((parent_fd, c_leaf)) = open_worktree_parent_fd_from_root(workdir_fd, dir, false)
        else {
            break;
        };
        // SAFETY: `parent_fd` is pinned and `c_leaf` is a single component.
        let rc =
            unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), libc::AT_REMOVEDIR) };
        if rc != 0 {
            break;
        }
        cur = dir.parent();
    }
}

#[cfg(unix)]
fn worktree_dir_exists_nofollow(workdir_fd: std::os::fd::RawFd, rel_dir: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;

    let Ok((parent_fd, c_leaf)) = open_worktree_parent_fd_from_root(workdir_fd, rel_dir, false)
    else {
        return false;
    };
    fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf)
        .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFDIR)
}

#[cfg(unix)]
fn restore_empty_dir_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    mode: u32,
) -> std::io::Result<()> {
    use std::{
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    let (parent_fd, c_leaf) = open_worktree_parent_fd_from_root(workdir_fd, rel_path, true)
        .map_err(|err| match err {
            WalkParentError::SymlinkAncestor => {
                io::Error::new(io::ErrorKind::PermissionDenied, "symlink ancestor refused")
            }
            WalkParentError::NotDirectory => {
                io::Error::new(io::ErrorKind::NotADirectory, "non-directory ancestor")
            }
            WalkParentError::InvalidPath(e) | WalkParentError::Io(e) => e,
            WalkParentError::NotFound => {
                io::Error::new(io::ErrorKind::NotFound, "parent directory missing")
            }
        })?;
    match fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
            if (stat_mode_u32(st.st_mode) & 0o7777) == (mode & 0o7777) {
                return Ok(());
            }
        }
        Ok(_) => {
            // SAFETY: `parent_fd` is pinned; remove non-directory leaf without following symlinks.
            let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), 0) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // SAFETY: `parent_fd` is pinned and `c_leaf` is a single component.
    let mk = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_leaf.as_ptr(), 0o777) };
    if mk != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    // SAFETY: open newly verified directory leaf with `O_DIRECTORY | O_NOFOLLOW` to `fchmod`.
    let raw_dir = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_dir < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_dir` is a valid directory fd.
    let leaf_fd = unsafe { OwnedFd::from_raw_fd(raw_dir) };
    // SAFETY: `leaf_fd` is a verified pinned directory fd.
    let rc = unsafe { libc::fchmod(leaf_fd.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
#[inline(never)]
fn worktree_entry_matches_target_nofollow(
    workdir: &std::path::Path,
    workdir_root: &std::fs::File,
    rel_path: &std::path::Path,
    target_hash: ObjectHash,
    target_mode: git_internal::internal::object::tree::TreeItemMode,
    symlinks_enabled: bool,
) -> bool {
    use std::os::fd::AsRawFd;

    use git_internal::internal::object::{blob::Blob, tree::TreeItemMode};

    let Ok((parent_fd, c_leaf)) =
        open_worktree_parent_fd_from_root(workdir_root.as_raw_fd(), rel_path, false)
    else {
        return false;
    };

    let regular_file_matches = |expected_executable: Option<bool>| {
        let Ok((mut file, st)) = open_regular_file_nofollow_at(parent_fd.as_raw_fd(), &c_leaf)
        else {
            return false;
        };
        if let Some(want_exec) = expected_executable {
            let actual_exec = (stat_mode_u32(st.st_mode) & 0o111) != 0;
            if actual_exec != want_exec {
                return false;
            }
        }
        let actual_hash = crate::command::calc_regular_file_blob_hash_from_file(
            &mut file,
            workdir,
            workdir_root,
            rel_path,
        )
        .ok()
        .flatten();
        actual_hash == Some(target_hash)
    };

    match target_mode {
        TreeItemMode::Tree => true,
        TreeItemMode::Commit => fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf)
            .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFDIR),
        TreeItemMode::Link if symlinks_enabled => {
            let Ok(st) = fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) else {
                return false;
            };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK {
                return false;
            }
            let Ok(target_bytes) = readlinkat_bounded(parent_fd.as_raw_fd(), &c_leaf, 64 * 1024)
            else {
                return false;
            };
            Blob::from_content_bytes(target_bytes).id == target_hash
        }
        // With `core.symlinks=false` (also supported on Unix), link entries are
        // materialized as regular files containing the link target bytes.
        TreeItemMode::Link => regular_file_matches(None),
        TreeItemMode::Blob => regular_file_matches(Some(false)),
        TreeItemMode::BlobExecutable => regular_file_matches(Some(true)),
    }
}

#[cfg(unix)]
#[inline(never)]
fn worktree_file_matches_backup_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    backup_file: &std::path::Path,
    expected_mode: u32,
) -> bool {
    use std::{io::Read as _, os::fd::AsRawFd};

    let Ok((parent_fd, c_leaf)) = open_worktree_parent_fd_from_root(workdir_fd, rel_path, false)
    else {
        return false;
    };
    let Ok((cur_file, st)) = open_regular_file_nofollow_at(parent_fd.as_raw_fd(), &c_leaf) else {
        return false;
    };
    if (stat_mode_u32(st.st_mode) & 0o7777) != (expected_mode & 0o7777) {
        return false;
    }
    let Ok(bak_meta) = std::fs::metadata(backup_file) else {
        return false;
    };
    let Ok(cur_len) = u64::try_from(st.st_size) else {
        return false;
    };
    if cur_len != bak_meta.len() {
        return false;
    }
    let Ok(bak_file) = std::fs::File::open(backup_file) else {
        return false;
    };
    let mut cur_reader = std::io::BufReader::new(cur_file);
    let mut bak_reader = std::io::BufReader::new(bak_file);
    let mut cur_buf = vec![0u8; 8192];
    let mut bak_buf = vec![0u8; 8192];
    loop {
        let Ok(cur_n) = cur_reader.read(&mut cur_buf) else {
            return false;
        };
        if cur_n == 0 {
            let mut trailing = [0u8; 1];
            return matches!(bak_reader.read(&mut trailing), Ok(0));
        }
        if bak_reader.read_exact(&mut bak_buf[..cur_n]).is_err() {
            return false;
        }
        if cur_buf[..cur_n] != bak_buf[..cur_n] {
            return false;
        }
    }
}

#[cfg(unix)]
fn worktree_symlink_matches_nofollow(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    expected_target: &std::path::Path,
) -> bool {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};

    let Ok((parent_fd, c_leaf)) = open_worktree_parent_fd_from_root(workdir_fd, rel_path, false)
    else {
        return false;
    };
    let Ok(st) = fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) else {
        return false;
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK {
        return false;
    }
    let Ok(bytes) = readlinkat_bounded(parent_fd.as_raw_fd(), &c_leaf, 64 * 1024) else {
        return false;
    };
    bytes.as_slice() == expected_target.as_os_str().as_bytes()
}

enum WorktreeBackupEntry {
    Absent {
        rel_path: std::path::PathBuf,
    },
    File {
        rel_path: std::path::PathBuf,
        backup_file: std::path::PathBuf,
        #[cfg(unix)]
        mode: u32,
        #[cfg(not(unix))]
        readonly: bool,
        modified: Option<std::time::SystemTime>,
    },
    Symlink {
        rel_path: std::path::PathBuf,
        target: std::path::PathBuf,
        #[cfg(windows)]
        is_dir: bool,
    },
    EmptyDir {
        rel_path: std::path::PathBuf,
        #[cfg(unix)]
        mode: u32,
    },
}

pub(crate) struct WorktreeRestoreSnapshot {
    #[cfg_attr(unix, allow(dead_code))]
    workdir: std::path::PathBuf,
    #[cfg(unix)]
    workdir_root: std::fs::File,
    index_path: std::path::PathBuf,
    orig_index_bytes: Option<Vec<u8>>,
    backup_dir: Option<std::path::PathBuf>,
    entries: Vec<WorktreeBackupEntry>,
    preexisting_dirs: std::collections::HashSet<std::path::PathBuf>,
    keep_backup_dir_on_drop: bool,
}

impl Drop for WorktreeRestoreSnapshot {
    fn drop(&mut self) {
        if !self.keep_backup_dir_on_drop
            && let Some(ref dir) = self.backup_dir
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn checkout_tree_mode_to_index_mode(
    mode: git_internal::internal::object::tree::TreeItemMode,
) -> u32 {
    use git_internal::internal::object::tree::TreeItemMode;
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

#[cfg(not(unix))]
fn checkout_blob_exec_matches(_meta: &std::fs::Metadata, _want_executable: bool) -> bool {
    true
}

#[cfg(not(unix))]
fn worktree_entry_matches_target_with_meta(
    abs: &std::path::Path,
    meta: &std::fs::Metadata,
    target_hash: ObjectHash,
    target_mode: git_internal::internal::object::tree::TreeItemMode,
    symlinks_enabled: bool,
) -> bool {
    use git_internal::internal::object::tree::TreeItemMode;
    let file_type = meta.file_type();
    let mode_matches = match target_mode {
        TreeItemMode::Link => {
            if symlinks_enabled {
                file_type.is_symlink()
            } else {
                file_type.is_file() && !file_type.is_symlink()
            }
        }
        TreeItemMode::Blob => file_type.is_file() && checkout_blob_exec_matches(meta, false),
        TreeItemMode::BlobExecutable => {
            file_type.is_file() && checkout_blob_exec_matches(meta, true)
        }
        TreeItemMode::Commit => file_type.is_dir() && !file_type.is_symlink(),
        TreeItemMode::Tree => true,
    };
    if !mode_matches {
        return false;
    }
    if matches!(target_mode, TreeItemMode::Commit) {
        return true;
    }
    crate::command::calc_file_blob_hash(abs).ok() == Some(target_hash)
}

#[cfg(not(unix))]
fn is_checkout_cross_device_link(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(17)
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

#[cfg(not(unix))]
fn copy_file_streaming(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> Result<u64, std::io::Error> {
    let mut reader = std::fs::File::open(src)?;
    let mut writer = create_private_tmp_file(dst)?;
    std::io::copy(&mut reader, &mut writer)
}

#[cfg(not(unix))]
fn worktree_file_matches_backup(abs: &std::path::Path, backup_file: &std::path::Path) -> bool {
    use std::io::Read;

    let Ok(cur_meta) = std::fs::symlink_metadata(abs) else {
        return false;
    };
    if !cur_meta.file_type().is_file() {
        return false;
    }
    let Ok(bak_meta) = std::fs::metadata(backup_file) else {
        return false;
    };
    if cur_meta.len() != bak_meta.len() {
        return false;
    }
    let (Ok(cur_file), Ok(bak_file)) = (std::fs::File::open(abs), std::fs::File::open(backup_file))
    else {
        return false;
    };
    let mut cur_reader = std::io::BufReader::new(cur_file);
    let mut bak_reader = std::io::BufReader::new(bak_file);
    let mut cur_buf = [0u8; 8192];
    let mut bak_buf = [0u8; 8192];
    loop {
        let Ok(cur_n) = cur_reader.read(&mut cur_buf) else {
            return false;
        };
        if cur_n == 0 {
            let mut trailing = [0u8; 1];
            return matches!(bak_reader.read(&mut trailing), Ok(0));
        }
        if bak_reader.read_exact(&mut bak_buf[..cur_n]).is_err() {
            return false;
        }
        if cur_buf[..cur_n] != bak_buf[..cur_n] {
            return false;
        }
    }
}

async fn load_object_async<T>(hash: &ObjectHash) -> Result<T, git_internal::errors::GitError>
where
    T: git_internal::internal::object::ObjectTrait,
{
    let resolved = libra_core::internal::replace::resolve(*hash);
    let storage = crate::utils::util::try_objects_storage()
        .map_err(git_internal::errors::GitError::IOError)?;
    let data = match storage.get(&resolved) {
        Ok(data) => data,
        Err(error) => {
            if matches!(
                crate::utils::read_policy::read_policy(),
                crate::utils::read_policy::ReadPolicy::LocalOnly
            ) {
                return Err(error);
            }
            match crate::command::fetch::lazy_fetch_object(&resolved).await {
                Ok(true) => storage.get(&resolved)?,
                _ => return Err(error),
            }
        }
    };
    T::from_bytes(&data.to_vec(), resolved)
}

impl WorktreeRestoreSnapshot {
    pub(crate) async fn capture_and_preflight_with_options(
        target_commit: ObjectHash,
        force: bool,
        preserve_paths: &HashSet<PathBuf>,
    ) -> Result<Self, CheckoutError> {
        Box::pin(async move {
        use std::{
            collections::{BTreeSet, HashMap, HashSet},
            fs, io,
            path::PathBuf,
            sync::atomic::Ordering,
        };

        use git_internal::internal::object::{
            blob::Blob,
            tree::{Tree, TreeItemMode},
        };

        use crate::utils::object_ext::TreeExt;

        let workdir = crate::utils::util::try_working_dir().map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to locate working tree: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
        let symlinks_enabled = crate::internal::config::core_symlinks()
            .await
            .map_err(CheckoutError::DelegatedCli)?;
        let storage_dir = crate::utils::util::try_get_storage_path(None)
            .map_err(|_| CheckoutError::DelegatedCli(CliError::repo_not_found()))?;
        let index_path = crate::utils::path::try_index().map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to locate index: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
        let orig_index_bytes = match fs::read(&index_path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(CheckoutError::DelegatedCli(
                    CliError::fatal(format!("failed to read index snapshot: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
        };
        let index = if orig_index_bytes.is_some() {
            git_internal::internal::index::Index::load(&index_path).map_err(|err| {
                CheckoutError::DelegatedCli(
                    CliError::fatal(format!("failed to load index: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                )
            })?
        } else {
            git_internal::internal::index::Index::new()
        };

        #[cfg(unix)]
        let workdir_root = open_worktree_root_file(&workdir).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to open working tree root: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;

        let mut snapshot = Self {
            workdir: workdir.clone(),
            #[cfg(unix)]
            workdir_root,
            index_path,
            orig_index_bytes,
            backup_dir: None,
            entries: Vec::new(),
            preexisting_dirs: HashSet::new(),
            keep_backup_dir_on_drop: false,
        };

        // Without `--force`, let `restore_to_commit` surface its own
        // `PathUnmerged` refusal before touching the working tree.
        if !force
            && (!index.tracked_entries(1).is_empty()
                || !index.tracked_entries(2).is_empty()
                || !index.tracked_entries(3).is_empty())
        {
            return Ok(snapshot);
        }

        let commit = load_object_async::<Commit>(&target_commit)
            .await
            .map_err(|_| {
                CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject))
            })?;
        let tree = load_object_async::<Tree>(&commit.tree_id)
            .await
            .map_err(|_| {
                CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject))
            })?;
        let items = tree.get_plain_items_with_mode().map_err(|err| {
            CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::Storage(
                err.to_string(),
            )))
        })?;
        let target_map: HashMap<PathBuf, (ObjectHash, TreeItemMode)> = items
            .into_iter()
            .map(|(path, hash, mode)| (path, (hash, mode)))
            .collect();

        let mut affected_paths: BTreeSet<PathBuf> = BTreeSet::new();
        affected_paths.extend(target_map.keys().cloned());
        affected_paths.extend(index.tracked_files());
        if force {
            for stage in 1u8..=3 {
                for entry in index.tracked_entries(stage) {
                    affected_paths.insert(PathBuf::from(&entry.name));
                }
            }
        }

        let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
            .await
            .map_err(|_| {
                CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadWorktree))
            })?;

        // Phase (a): pre-verify every target blob that will be materialized or
        // indexed, and check LFS client readiness for any uncached LFS pointer,
        // BEFORE mutating a single file in the working tree.
        let mut needs_lfs_download = false;
        for rel_path in &affected_paths {
            if preserve_paths.contains(rel_path) {
                continue;
            }
            let Some(&(target_hash, target_mode)) = target_map.get(rel_path) else {
                continue;
            };
            if matches!(target_mode, TreeItemMode::Commit) {
                continue;
            }
            // Out-of-cone sparse-checkout entries are written to the index
            // with `skip_worktree` without materializing or lazy-fetching
            // their blobs (CFP-17 AC1).
            if sparse_rules.as_ref().is_some_and(|rules| {
                !rules.matches_path(&crate::utils::util::path_to_string(rel_path))
            }) {
                continue;
            }
            #[cfg(unix)]
            let worktree_matches = worktree_entry_matches_target_nofollow(
                &workdir,
                &snapshot.workdir_root,
                rel_path,
                target_hash,
                target_mode,
                symlinks_enabled,
            );
            #[cfg(not(unix))]
            let worktree_matches = {
                let abs = workdir.join(rel_path);
                !has_non_dir_or_symlink_ancestor(&workdir, rel_path)
                    && fs::symlink_metadata(&abs).ok().is_some_and(|meta| {
                        worktree_entry_matches_target_with_meta(
                            &abs,
                            &meta,
                            target_hash,
                            target_mode,
                            symlinks_enabled,
                        )
                    })
            };
            let index_matches = crate::utils::index_path::key_from_path(rel_path).is_some_and(
                |path_key| {
                    index.get(&path_key, 0).is_some_and(|entry| {
                        entry.hash == target_hash
                            && entry.mode == checkout_tree_mode_to_index_mode(target_mode)
                            && !entry.flags.intent_to_add
                    })
                },
            );
            if !worktree_matches || !index_matches {
                let blob = load_object_async::<Blob>(&target_hash).await.map_err(|_| {
                    CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject))
                })?;
                if !worktree_matches
                    && !matches!(target_mode, TreeItemMode::Link)
                    && let Some((oid, _size)) = crate::utils::lfs::parse_pointer_data(&blob.data)
                    && !crate::utils::lfs::lfs_object_path(&oid).exists()
                {
                    needs_lfs_download = true;
                }
            }
        }
        if needs_lfs_download {
            crate::internal::protocol::lfs_client::LFSClient::get()
                .await
                .map_err(|_| {
                    CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::LfsDownload))
                })?;
        }

        // Phase (b): snapshot pre-existing ancestor directories and back up
        // every affected worktree path that `restore_to_commit` may create,
        // overwrite, or remove so a mid-restore failure can restore the exact
        // pre-checkout state (preserving even `-f` dirty edits).
        let mut file_idx: usize = 0;
        let _ = Ordering::Relaxed;
        for rel_path in &affected_paths {
            if preserve_paths.contains(rel_path) {
                continue;
            }
            let mut ancestor = rel_path.parent();
            while let Some(dir) = ancestor {
                if dir.as_os_str().is_empty() {
                    break;
                }
                if !snapshot.preexisting_dirs.contains(dir) {
                    #[cfg(unix)]
                    let is_real_dir = {
                        use std::os::fd::AsRawFd;
                        worktree_dir_exists_nofollow(snapshot.workdir_root.as_raw_fd(), dir)
                    };
                    #[cfg(not(unix))]
                    let is_real_dir = fs::symlink_metadata(workdir.join(dir))
                        .ok()
                        .is_some_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
                    if is_real_dir {
                        snapshot.preexisting_dirs.insert(dir.to_path_buf());
                    }
                }
                ancestor = dir.parent();
            }

            let tracked = crate::utils::index_path::key_from_path(rel_path).is_some_and(
                |path_key| {
                    index.tracked(&path_key, 0)
                        || (force
                            && (1u8..=3).any(|stage| index.tracked(&path_key, stage)))
                },
            );
            let target = target_map.get(rel_path).copied();

            #[cfg(unix)]
            {
                use std::os::{
                    fd::AsRawFd,
                    unix::ffi::OsStringExt,
                };

                let (parent_fd, c_leaf) = match open_worktree_parent_fd_from_root(
                    snapshot.workdir_root.as_raw_fd(),
                    rel_path,
                    false,
                ) {
                    Ok(pair) => pair,
                    Err(
                        WalkParentError::NotFound
                        | WalkParentError::SymlinkAncestor
                        | WalkParentError::NotDirectory,
                    ) => {
                        if target.is_some() {
                            snapshot.entries.push(WorktreeBackupEntry::Absent {
                                rel_path: rel_path.clone(),
                            });
                        }
                        continue;
                    }
                    Err(WalkParentError::InvalidPath(err) | WalkParentError::Io(err)) => {
                        return Err(CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to inspect '{}' before restore: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        ));
                    }
                };

                let st = match fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
                    Ok(st) => st,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        if target.is_some() {
                            snapshot.entries.push(WorktreeBackupEntry::Absent {
                                rel_path: rel_path.clone(),
                            });
                        }
                        continue;
                    }
                    Err(err) => {
                        return Err(CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to inspect '{}' before restore: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        ));
                    }
                };

                if let Some((target_hash, target_mode)) = target {
                    if worktree_entry_matches_target_nofollow(
                        &workdir,
                        &snapshot.workdir_root,
                        rel_path,
                        target_hash,
                        target_mode,
                        symlinks_enabled,
                    ) {
                        continue;
                    }
                } else if !tracked {
                    continue;
                }

                let file_kind = st.st_mode & libc::S_IFMT;
                if file_kind == libc::S_IFLNK {
                    let link_bytes =
                        readlinkat_bounded(parent_fd.as_raw_fd(), &c_leaf, 64 * 1024).map_err(
                            |err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to read symlink '{}' before restore: {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoReadFailed),
                                )
                            },
                        )?;
                    snapshot.entries.push(WorktreeBackupEntry::Symlink {
                        rel_path: rel_path.clone(),
                        target: PathBuf::from(std::ffi::OsString::from_vec(link_bytes)),
                    });
                } else if file_kind == libc::S_IFDIR {
                    snapshot.entries.push(WorktreeBackupEntry::EmptyDir {
                        rel_path: rel_path.clone(),
                        mode: stat_mode_u32(st.st_mode),
                    });
                } else if file_kind == libc::S_IFREG {
                    let (mut src_file, opened_st) =
                        open_regular_file_nofollow_at(parent_fd.as_raw_fd(), &c_leaf).map_err(
                            |err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to open '{}' before restore: {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoReadFailed),
                                )
                            },
                        )?;
                    let backup_dir = match snapshot.backup_dir {
                        Some(ref dir) => dir.clone(),
                        None => {
                            let dir = create_private_tmp_dir(
                                &storage_dir.join("tmp"),
                                "checkout-restore",
                                &CHECKOUT_RESTORE_BACKUP_SEQ,
                            )
                            .map_err(|err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to create checkout rollback staging dir: {err}"
                                    ))
                                    .with_stable_code(StableErrorCode::IoWriteFailed),
                                )
                            })?;
                            snapshot.backup_dir = Some(dir.clone());
                            dir
                        }
                    };
                    let backup_file = backup_dir.join(format!("{file_idx:08}.bak"));
                    file_idx += 1;
                    let mut dst_file = create_private_tmp_file(&backup_file).map_err(|err| {
                        CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to create backup file for '{}': {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed),
                        )
                    })?;
                    io::copy(&mut src_file, &mut dst_file).map_err(|err| {
                        CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to snapshot '{}' before restore: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed),
                        )
                    })?;
                    let modified = src_file.metadata().ok().and_then(|m| m.modified().ok());
                    snapshot.entries.push(WorktreeBackupEntry::File {
                        rel_path: rel_path.clone(),
                        backup_file,
                        mode: stat_mode_u32(opened_st.st_mode),
                        modified,
                    });
                } else {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to snapshot non-regular file '{}' before restore",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
            }

            #[cfg(not(unix))]
            {
                let abs = workdir.join(rel_path);
                // Never follow a symlink or trip on `ENOTDIR` when an ancestor
                // directory has been replaced by a file or symlink (`CSR-11`,
                // `CSR-14`, `CSR-29`).
                if has_non_dir_or_symlink_ancestor(&workdir, rel_path) {
                    if target.is_some() {
                        snapshot.entries.push(WorktreeBackupEntry::Absent {
                            rel_path: rel_path.clone(),
                        });
                    }
                    continue;
                }

                match fs::symlink_metadata(&abs) {
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        if target.is_some() {
                            snapshot.entries.push(WorktreeBackupEntry::Absent {
                                rel_path: rel_path.clone(),
                            });
                        }
                    }
                    Err(err) => {
                        return Err(CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to inspect '{}' before restore: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        ));
                    }
                    Ok(meta) => {
                        if let Some((target_hash, target_mode)) = target {
                            if worktree_entry_matches_target_with_meta(
                                &abs,
                                &meta,
                                target_hash,
                                target_mode,
                                symlinks_enabled,
                            ) {
                                continue;
                            }
                        } else if !tracked {
                            continue;
                        }

                        if meta.file_type().is_symlink() {
                            let link_target = fs::read_link(&abs).map_err(|err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to read symlink '{}' before restore: {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoReadFailed),
                                )
                            })?;
                            #[cfg(windows)]
                            let is_dir = {
                                use std::os::windows::fs::MetadataExt;
                                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                                (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
                            };
                            snapshot.entries.push(WorktreeBackupEntry::Symlink {
                                rel_path: rel_path.clone(),
                                target: link_target,
                                #[cfg(windows)]
                                is_dir,
                            });
                        } else if meta.file_type().is_dir() {
                            snapshot.entries.push(WorktreeBackupEntry::EmptyDir {
                                rel_path: rel_path.clone(),
                            });
                        } else if meta.file_type().is_file() {
                            let backup_dir = match snapshot.backup_dir {
                                Some(ref dir) => dir.clone(),
                                None => {
                                    let dir = create_private_tmp_dir(
                                        &storage_dir.join("tmp"),
                                        "checkout-restore",
                                        &CHECKOUT_RESTORE_BACKUP_SEQ,
                                    )
                                    .map_err(|err| {
                                        CheckoutError::DelegatedCli(
                                            CliError::fatal(format!(
                                                "failed to create checkout rollback staging dir: {err}"
                                            ))
                                            .with_stable_code(StableErrorCode::IoWriteFailed),
                                        )
                                    })?;
                                    snapshot.backup_dir = Some(dir.clone());
                                    dir
                                }
                            };
                            let backup_file = backup_dir.join(format!("{file_idx:08}.bak"));
                            file_idx += 1;
                            copy_file_streaming(&abs, &backup_file).map_err(|err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to snapshot '{}' before restore: {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoWriteFailed),
                                )
                            })?;
                            let modified = meta.modified().ok();
                            snapshot.entries.push(WorktreeBackupEntry::File {
                                rel_path: rel_path.clone(),
                                backup_file,
                                readonly: meta.permissions().readonly(),
                                modified,
                            });
                        } else {
                            return Err(CheckoutError::DelegatedCli(
                                CliError::fatal(format!(
                                    "refusing to snapshot non-regular file '{}' before restore",
                                    rel_path.display()
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed),
                            ));
                        }
                    }
                }
            }
        }

        Ok(snapshot)
        })
        .await
    }

    #[inline(never)]
    pub(crate) fn rollback(&mut self) -> Vec<String> {
        use std::{fs, io};

        let mut conflicts = Vec::new();

        // Step 1: remove any paths newly created by the failed restore (deepest
        // first) and prune newly created empty ancestor directories so file/dir
        // transitions clear cleanly before Step 2 restores original entries.
        let mut absent_paths: Vec<&std::path::PathBuf> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                WorktreeBackupEntry::Absent { rel_path } => Some(rel_path),
                _ => None,
            })
            .collect();
        absent_paths.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| b.cmp(a))
        });
        for rel_path in absent_paths {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;

                if let Err(err) =
                    unlink_worktree_entry_nofollow(self.workdir_root.as_raw_fd(), rel_path, true)
                {
                    conflicts.push(format!(
                        "failed to remove newly created path '{}' during worktree rollback: {}",
                        rel_path.display(),
                        err.message()
                    ));
                    continue;
                }
                rmdir_worktree_empty_ancestors_nofollow(
                    self.workdir_root.as_raw_fd(),
                    rel_path,
                    Some(&self.preexisting_dirs),
                );
            }
            #[cfg(not(unix))]
            {
                let abs = self.workdir.join(rel_path);
                match fs::symlink_metadata(&abs) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        conflicts.push(format!(
                            "failed to inspect newly created path '{}' during worktree rollback: {err}",
                            rel_path.display()
                        ));
                        continue;
                    }
                    Ok(_) => {
                        let remove_res = crate::utils::worktree_blob::remove_worktree_entry(&abs);
                        if let Err(err) = remove_res
                            && err.kind() != io::ErrorKind::NotFound
                        {
                            conflicts.push(format!(
                                "failed to remove newly created path '{}' during worktree rollback: {err}",
                                rel_path.display()
                            ));
                            continue;
                        }
                        let mut cur = rel_path.parent();
                        while let Some(dir) = cur {
                            if dir.as_os_str().is_empty() || self.preexisting_dirs.contains(dir) {
                                break;
                            }
                            if fs::remove_dir(self.workdir.join(dir)).is_err() {
                                break;
                            }
                            cur = dir.parent();
                        }
                    }
                }
            }
        }

        // Step 2a: restore any backed-up empty directories (shallowest first).
        let mut dir_indices: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                matches!(entry, WorktreeBackupEntry::EmptyDir { .. }).then_some(idx)
            })
            .collect();
        dir_indices.sort_by_key(|&idx| match &self.entries[idx] {
            WorktreeBackupEntry::EmptyDir { rel_path, .. } => rel_path.components().count(),
            _ => 0,
        });
        for idx in dir_indices {
            if let WorktreeBackupEntry::EmptyDir {
                rel_path,
                #[cfg(unix)]
                mode,
            } = &self.entries[idx]
            {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;

                    if let Err(err) =
                        restore_empty_dir_nofollow(self.workdir_root.as_raw_fd(), rel_path, *mode)
                    {
                        conflicts.push(format!(
                            "failed to restore directory '{}' during worktree rollback: {err}",
                            rel_path.display()
                        ));
                    }
                }
                #[cfg(not(unix))]
                {
                    let abs = self.workdir.join(rel_path);
                    let already_matches = fs::symlink_metadata(&abs)
                        .ok()
                        .is_some_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
                    if already_matches {
                        continue;
                    }
                    if let Ok(meta) = fs::symlink_metadata(&abs)
                        && !(meta.is_dir() && !meta.file_type().is_symlink())
                        && let Err(err) = crate::utils::worktree_blob::remove_worktree_entry(&abs)
                    {
                        conflicts.push(format!(
                            "failed to clear '{}' before restoring directory during worktree rollback: {err}",
                            rel_path.display()
                        ));
                        continue;
                    }
                    if let Err(err) = fs::create_dir_all(&abs) {
                        conflicts.push(format!(
                            "failed to restore directory '{}' during worktree rollback: {err}",
                            rel_path.display()
                        ));
                    }
                }
            }
        }

        // Step 2b: restore backed-up regular files and symlinks. Entries still
        // matching their pre-checkout snapshot on disk are skipped so untouched
        // files (including those inside read-only directories) are never rewritten.
        for entry in &self.entries {
            match entry {
                WorktreeBackupEntry::Absent { .. } | WorktreeBackupEntry::EmptyDir { .. } => {}
                WorktreeBackupEntry::File {
                    rel_path,
                    backup_file,
                    #[cfg(unix)]
                    mode,
                    #[cfg(not(unix))]
                    readonly,
                    modified,
                } => {
                    #[cfg(unix)]
                    {
                        use std::os::fd::AsRawFd;

                        if worktree_file_matches_backup_nofollow(
                            self.workdir_root.as_raw_fd(),
                            rel_path,
                            backup_file,
                            *mode,
                        ) {
                            continue;
                        }
                        let mut reader = match fs::File::open(backup_file) {
                            Ok(file) => file,
                            Err(err) => {
                                conflicts.push(format!(
                                    "failed to open backup for '{}' during worktree rollback: {err}",
                                    rel_path.display()
                                ));
                                continue;
                            }
                        };
                        if let Err(err) = write_worktree_file_atomic_nofollow_reader(
                            self.workdir_root.as_raw_fd(),
                            rel_path,
                            &mut reader,
                            false,
                            Some(*mode),
                            *modified,
                            true,
                        ) {
                            conflicts.push(format!(
                                "failed to restore file '{}' during worktree rollback: {}",
                                rel_path.display(),
                                err.message()
                            ));
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let abs = self.workdir.join(rel_path);
                        if worktree_file_matches_backup(&abs, backup_file) {
                            continue;
                        }
                        if let Some(parent) = abs.parent()
                            && let Err(err) = fs::create_dir_all(parent)
                        {
                            conflicts.push(format!(
                                "failed to recreate parent directory for '{}' during worktree rollback: {err}",
                                rel_path.display()
                            ));
                            continue;
                        }
                        if fs::symlink_metadata(&abs).is_ok() {
                            let clear_res =
                                crate::utils::worktree_blob::remove_worktree_entry(&abs);
                            if let Err(err) = clear_res
                                && err.kind() != io::ErrorKind::NotFound
                            {
                                conflicts.push(format!(
                                    "failed to clear '{}' before restoring file during worktree rollback: {err}",
                                    rel_path.display()
                                ));
                                continue;
                            }
                        }
                        let move_res = match fs::rename(backup_file, &abs) {
                            Ok(()) => Ok(()),
                            Err(err) if is_checkout_cross_device_link(&err) => {
                                fs::copy(backup_file, &abs).map(|_| ())
                            }
                            Err(err) => Err(err),
                        };
                        if let Err(err) = move_res {
                            conflicts.push(format!(
                                "failed to restore file '{}' during worktree rollback: {err}",
                                rel_path.display()
                            ));
                            continue;
                        }
                        if let Some(mtime) = modified
                            && let Ok(file) = fs::OpenOptions::new().write(true).open(&abs)
                        {
                            let _ = file.set_modified(*mtime);
                        }
                        match fs::metadata(&abs) {
                            Ok(metadata) => {
                                let mut permissions = metadata.permissions();
                                permissions.set_readonly(*readonly);
                                if let Err(err) = fs::set_permissions(&abs, permissions) {
                                    conflicts.push(format!(
                                        "failed to restore permissions for '{}' during worktree rollback: {err}",
                                        rel_path.display()
                                    ));
                                }
                            }
                            Err(err) => conflicts.push(format!(
                                "failed to inspect restored file '{}' during worktree rollback: {err}",
                                rel_path.display()
                            )),
                        }
                    }
                }
                WorktreeBackupEntry::Symlink {
                    rel_path,
                    target,
                    #[cfg(windows)]
                    is_dir,
                } => {
                    #[cfg(unix)]
                    {
                        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};

                        if worktree_symlink_matches_nofollow(
                            self.workdir_root.as_raw_fd(),
                            rel_path,
                            target,
                        ) {
                            continue;
                        }
                        if let Err(err) = write_worktree_symlink_atomic_nofollow(
                            self.workdir_root.as_raw_fd(),
                            rel_path,
                            target.as_os_str().as_bytes(),
                        ) {
                            conflicts.push(format!(
                                "failed to restore symlink '{}' during worktree rollback: {}",
                                rel_path.display(),
                                err.message()
                            ));
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let abs = self.workdir.join(rel_path);
                        let already_matches = fs::symlink_metadata(&abs).ok().is_some_and(|meta| {
                            meta.file_type().is_symlink()
                                && fs::read_link(&abs).ok().as_deref() == Some(target.as_path())
                        });
                        if already_matches {
                            continue;
                        }
                        if let Some(parent) = abs.parent()
                            && let Err(err) = fs::create_dir_all(parent)
                        {
                            conflicts.push(format!(
                                "failed to recreate parent directory for symlink '{}' during worktree rollback: {err}",
                                rel_path.display()
                            ));
                            continue;
                        }
                        if fs::symlink_metadata(&abs).is_ok() {
                            let clear_res =
                                crate::utils::worktree_blob::remove_worktree_entry(&abs);
                            if let Err(err) = clear_res
                                && err.kind() != io::ErrorKind::NotFound
                            {
                                conflicts.push(format!(
                                    "failed to clear '{}' before restoring symlink during worktree rollback: {err}",
                                    rel_path.display()
                                ));
                                continue;
                            }
                        }
                        #[cfg(windows)]
                        {
                            let res = if *is_dir {
                                std::os::windows::fs::symlink_dir(target, &abs)
                            } else {
                                std::os::windows::fs::symlink_file(target, &abs)
                            };
                            if let Err(err) = res {
                                conflicts.push(format!(
                                    "failed to restore symlink '{}' during worktree rollback: {err}",
                                    rel_path.display()
                                ));
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            let _ = target;
                            conflicts.push(format!(
                                "symlink rollback is unsupported on this platform for '{}'",
                                rel_path.display()
                            ));
                        }
                    }
                }
            }
        }

        // Step 3: restore the index file if it changed during the failed restore.
        let current_index = fs::read(&self.index_path).ok();
        if current_index.as_deref() != self.orig_index_bytes.as_deref() {
            let idx_res = match self.orig_index_bytes.as_deref() {
                Some(bytes) => crate::utils::atomic_write::write_atomic(
                    &self.index_path,
                    bytes,
                    crate::utils::atomic_write::sync_data_enabled(),
                ),
                None => {
                    match crate::utils::atomic_write::remove_file_allow_readonly(&self.index_path) {
                        Ok(()) => Ok(()),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(err) => Err(err),
                    }
                }
            };
            if let Err(err) = idx_res {
                conflicts.push(format!(
                    "failed to restore index during checkout rollback: {err}"
                ));
            }
        }

        if !conflicts.is_empty() {
            self.keep_backup_dir_on_drop = true;
            if let Some(ref dir) = self.backup_dir {
                conflicts.push(format!(
                    "worktree rollback backup preserved at '{}'",
                    dir.display()
                ));
            }
        }

        conflicts
    }
}

#[cfg(not(unix))]
fn has_non_dir_or_symlink_ancestor(workdir: &std::path::Path, rel_path: &std::path::Path) -> bool {
    let mut components = rel_path.components().peekable();
    let mut cursor = workdir.to_path_buf();
    while let Some(comp) = components.next() {
        if components.peek().is_none() {
            break;
        }
        match comp {
            std::path::Component::Normal(part) => {
                cursor.push(part);
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => return true,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
                    Err(_) => return true,
                }
            }
            std::path::Component::CurDir => {}
            _ => return true,
        }
    }
    false
}

async fn restore_to_commit_rollback_safe_with_options(
    target_commit: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    output: &OutputConfig,
) -> Result<(), Box<(CheckoutError, Vec<String>)>> {
    Box::pin(async move {
        let mut snapshot = WorktreeRestoreSnapshot::capture_and_preflight_with_options(
            target_commit,
            force,
            preserve_paths,
        )
        .await
        .map_err(|err| Box::new((err, Vec::new())))?;
        if let Err(err) =
            switch::restore_to_commit_with_options(target_commit, force, preserve_paths, output)
                .await
                .map_err(map_switch_error)
        {
            let wt_conflicts = snapshot.rollback();
            return Err(Box::new((err, wt_conflicts)));
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
async fn create_and_switch_new_branch(
    new_branch: &str,
    start_point: Option<String>,
    planned_tracking: Option<&branch::PlannedBranchUpstream>,
    output: &OutputConfig,
) -> Result<ObjectHash, CheckoutError> {
    let target_commit = resolve_checkout_create_startpoint(start_point.as_deref()).await?;
    let empty_preserve = HashSet::new();
    create_and_switch_new_branch_with_options(
        new_branch,
        target_commit,
        planned_tracking,
        output,
        false,
        &empty_preserve,
    )
    .await
}

async fn create_and_switch_new_branch_with_options(
    new_branch: &str,
    target_commit: ObjectHash,
    planned_tracking: Option<&branch::PlannedBranchUpstream>,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<ObjectHash, CheckoutError> {
    Box::pin(async move {
        if !branch::is_valid_git_branch_name(new_branch) {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!("'{new_branch}' is not a valid branch name"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(
                        "branch names cannot contain spaces, '..', '@{', or control characters.",
                    ),
            ));
        }

        // Hold the repository-wide branch-attach lock across the final ownership
        // check, exclusive branch creation, and HEAD publication so no concurrent
        // worktree can observe or steal the brand-new branch before HEAD attaches.
        let attach_lock = acquire_checkout_branch_attach_lock()?;
        let previous_head = Head::current_result()
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?;
        let same_branch =
            matches!(&previous_head, Head::Branch(current) if current == new_branch);

        let exists = Branch::find_branch_result(new_branch, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
            .is_some();
        if is_ai_managed_branch(new_branch) {
            return Err(CheckoutError::CreatingBranchBlocked(new_branch.to_string()));
        }
        if exists {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!("a branch named '{new_branch}' already exists"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint("delete it first or choose a different name."),
            ));
        }

        ensure_branch_claimable_under_attach_lock(new_branch, same_branch, true, &attach_lock)
            .await?;

        if let Some(conflicting) = Branch::find_df_conflict_result(new_branch, None, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("check branch namespace", error))?
        {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "cannot lock ref 'refs/heads/{new_branch}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{new_branch}'"
                ))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(128),
            ));
        }

        let nav_state = if !same_branch {
            Some(
                switch::current_checkout_navigation_state()
                    .await
                    .map_err(map_switch_error)?,
            )
        } else {
            None
        };

        // Run target-tree preflights BEFORE mutating upstream config, branch ref,
        // or HEAD so preflight failures leave repository state untouched.
        switch::guard_target_tree_case(&target_commit)
            .await
            .map_err(|err| map_switch_error(switch::SwitchError::CaseCollision(err)))?;
        restore::preflight_worktree_restore_to_commit_with_options(
            &target_commit,
            force,
            preserve_paths,
        )
        .await
        .map_err(|err| CheckoutError::DelegatedCli(CliError::from(err)))?;

        let mut prior_upstream = None;
        let mut ref_mutated = false;
        let locked_result: Result<(), CheckoutError> = async {
            // Persist planned upstream tracking before publishing the new ref and
            // HEAD so a config write failure never leaves the branch attached.
            if let Some(planned) = planned_tracking {
                prior_upstream = Some(read_persistent_branch_upstream_entries(new_branch).await?);
                branch::apply_planned_branch_upstream(new_branch, planned, output)
                    .await
                    .map_err(CheckoutError::DelegatedCli)?;
            }
            Branch::create_branch_exclusive(new_branch, &target_commit.to_string(), None, None)
                .await
                .map_err(|error| match error {
                    BranchStoreError::AlreadyExists(name) => CheckoutError::DelegatedCli(
                        CliError::fatal(format!("a branch named '{name}' already exists"))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                            .with_hint("delete it first or choose a different name."),
                    ),
                    other => CheckoutError::BranchCreate {
                        branch: new_branch.to_string(),
                        detail: other.to_string(),
                    },
                })?;
            ref_mutated = true;
            if let Some((old_oid, from_ref_name)) = nav_state {
                switch::publish_checkout_head_under_attach_lock(
                    new_branch,
                    target_commit,
                    old_oid,
                    from_ref_name,
                    &attach_lock,
                )
                .await
                .map_err(map_switch_error)?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = locked_result {
            let rollback = rollback_branch_mutation_with_attach_lock(
                &previous_head,
                new_branch,
                None,
                prior_upstream.as_ref(),
                ref_mutated,
                attach_lock,
            )
            .await;
            return Err(attach_rollback_conflict(err, rollback));
        }

        // Ref creation and HEAD attachment are now atomically coordinated; release
        // the branch-attach lock before materializing the working tree and index.
        drop(attach_lock);

        if let Err(boxed) =
            restore_to_commit_rollback_safe_with_options(target_commit, force, preserve_paths, output)
                .await
        {
            let (err, wt_rollback_conflicts) = *boxed;
            let mut rollback = rollback_branch_mutation(
                &previous_head,
                new_branch,
                None,
                prior_upstream.as_ref(),
                true,
            )
            .await;
            rollback.conflicts.extend(wt_rollback_conflicts);
            return Err(attach_rollback_conflict(err, rollback));
        }

        Ok(target_commit)
    })
    .await
}

/// Expand `@{-N}` (including a deleted prior branch) and local
/// `@{push}`/`@{upstream}` shorthands in `checkout -b`/`-B`/`--orphan` target
/// branch names BEFORE branch-name validation (`RBT-08` / `#685` / `TC-0391`).
///
/// Storage/corruption errors propagate cleanly; unresolvable `@{-99}` selectors
/// return the raw token so `is_valid_git_branch_name` reports Git's
/// `'<raw>' is not a valid branch name` diagnostic.
async fn resolve_checkout_new_branch_name(raw: &str) -> Result<String, CheckoutError> {
    if let Some(prior) = branch::resolve_prior_branch_name_even_if_deleted(raw)
        .await
        .map_err(CheckoutError::DelegatedCli)?
    {
        return Ok(prior);
    }
    match crate::utils::util::resolve_push_spec(raw).await {
        Ok(Some(full_ref)) => {
            if let Some(local) = full_ref.strip_prefix("refs/heads/") {
                return Ok(local.to_string());
            }
            return Ok(raw.to_string());
        }
        Ok(None) => {}
        Err(CommitBaseError::ReadFailure(detail)) => {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(detail).with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        Err(CommitBaseError::CorruptReference(detail)) => {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(detail).with_stable_code(StableErrorCode::RepoCorrupt),
            ));
        }
        Err(_) => return Ok(raw.to_string()),
    }
    match crate::utils::util::resolve_upstream_spec(raw).await {
        Ok(Some(crate::utils::util::UpstreamRef::Local(local))) => Ok(local),
        Ok(Some(crate::utils::util::UpstreamRef::Remote { .. })) | Ok(None) => Ok(raw.to_string()),
        Err(CommitBaseError::ReadFailure(detail)) => Err(CheckoutError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::IoReadFailed),
        )),
        Err(CommitBaseError::CorruptReference(detail)) => Err(CheckoutError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::RepoCorrupt),
        )),
        Err(_) => Ok(raw.to_string()),
    }
}

async fn resolve_checkout_branch_create_startpoint(
    start_point: Option<&str>,
    new_branch: &str,
) -> Result<ObjectHash, CheckoutError> {
    resolve_checkout_create_startpoint(start_point)
        .await
        .map_err(|error| match error {
            CheckoutError::InvalidObjectName(start_point) => CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "'{start_point}' is not a commit and a branch '{new_branch}' cannot be created from it"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
            ),
            other => other,
        })
}

async fn resolve_checkout_create_startpoint(
    start_point: Option<&str>,
) -> Result<ObjectHash, CheckoutError> {
    let commit_id = match start_point {
        Some(spec) => get_commit_base(spec)
            .await
            .ok()
            .or_else(|| crate::internal::object_format::parse_repo_oid(spec).ok())
            .ok_or_else(|| CheckoutError::InvalidObjectName(spec.to_string()))?,
        None => match current_commit_resolved().await? {
            Some(commit_id) => commit_id,
            None => {
                let current = match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(commit_hash) => commit_hash.to_string(),
                };
                return Err(CheckoutError::InvalidObjectName(current));
            }
        },
    };
    let display = start_point
        .map(str::to_string)
        .unwrap_or_else(|| commit_id.to_string());
    load_object::<Commit>(&commit_id).map_err(|_| CheckoutError::InvalidObjectName(display))?;
    Ok(commit_id)
}

#[cfg(test)]
async fn reset_and_switch_branch(
    branch_name: &str,
    target_commit: ObjectHash,
    planned_tracking: Option<&branch::PlannedBranchUpstream>,
    output: &OutputConfig,
) -> Result<ObjectHash, CheckoutError> {
    let empty_preserve = HashSet::new();
    reset_and_switch_branch_with_options(
        branch_name,
        target_commit,
        planned_tracking,
        output,
        false,
        &empty_preserve,
    )
    .await
}

async fn reset_and_switch_branch_with_options(
    branch_name: &str,
    target_commit: ObjectHash,
    planned_tracking: Option<&branch::PlannedBranchUpstream>,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<ObjectHash, CheckoutError> {
    Box::pin(async move {
        if !branch::is_valid_git_branch_name(branch_name) {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!("'{branch_name}' is not a valid branch name"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
            ));
        }
        if is_ai_managed_branch(branch_name) {
            return Err(CheckoutError::CreatingBranchBlocked(
                branch_name.to_string(),
            ));
        }

        // Hold the repository-wide branch-attach lock continuously across the
        // final worktree-ownership check, ref update, and HEAD publication so a
        // concurrent switch/worktree-add cannot race between them.
        let attach_lock = acquire_checkout_branch_attach_lock()?;
        let previous_head = Head::current_result()
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?;
        let same_branch =
            matches!(&previous_head, Head::Branch(current) if current == branch_name);
        ensure_branch_claimable_under_attach_lock(branch_name, same_branch, true, &attach_lock)
            .await?;

        let previous_branch_commit = Branch::find_branch_result(branch_name, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
            .map(|branch| branch.commit);
        if previous_branch_commit.is_none()
            && let Some(conflicting) = Branch::find_df_conflict_result(branch_name, None, None)
                .await
                .map_err(|error| map_checkout_branch_store_error("check branch namespace", error))?
        {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "cannot lock ref 'refs/heads/{branch_name}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{branch_name}'"
                ))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(128),
            ));
        }

        let nav_state = if !same_branch {
            Some(
                switch::current_checkout_navigation_state()
                    .await
                    .map_err(map_switch_error)?,
            )
        } else {
            None
        };

        // Run target-tree preflights BEFORE mutating upstream config, branch ref,
        // or HEAD so preflight refusals leave repository state untouched.
        switch::guard_target_tree_case(&target_commit)
            .await
            .map_err(|err| map_switch_error(switch::SwitchError::CaseCollision(err)))?;
        restore::preflight_worktree_restore_to_commit_with_options(
            &target_commit,
            force,
            preserve_paths,
        )
        .await
        .map_err(|err| CheckoutError::DelegatedCli(CliError::from(err)))?;

        let mut prior_upstream = None;
        let mut ref_mutated = false;
        let locked_result: Result<(), CheckoutError> = async {
            // Persist planned upstream tracking before updating the ref or switching
            // HEAD so a tracking failure never leaves a partially switched branch.
            if let Some(planned) = planned_tracking {
                prior_upstream = Some(read_persistent_branch_upstream_entries(branch_name).await?);
                branch::apply_planned_branch_upstream(branch_name, planned, output)
                    .await
                    .map_err(CheckoutError::DelegatedCli)?;
            }
            Branch::update_branch(branch_name, &target_commit.to_string(), None)
                .await
                .map_err(|error| CheckoutError::BranchCreate {
                    branch: branch_name.to_string(),
                    detail: error.to_string(),
                })?;
            ref_mutated = true;
            if let Some((old_oid, from_ref_name)) = nav_state {
                switch::publish_checkout_head_under_attach_lock(
                    branch_name,
                    target_commit,
                    old_oid,
                    from_ref_name,
                    &attach_lock,
                )
                .await
                .map_err(map_switch_error)?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = locked_result {
            let rollback = rollback_branch_mutation_with_attach_lock(
                &previous_head,
                branch_name,
                previous_branch_commit,
                prior_upstream.as_ref(),
                ref_mutated,
                attach_lock,
            )
            .await;
            return Err(attach_rollback_conflict(err, rollback));
        }

        // Ref update and HEAD attachment are now atomically coordinated; release
        // the branch-attach lock before restoring the working tree and index.
        drop(attach_lock);

        if let Err(boxed) =
            restore_to_commit_rollback_safe_with_options(target_commit, force, preserve_paths, output)
                .await
        {
            let (err, wt_rollback_conflicts) = *boxed;
            let mut rollback = rollback_branch_mutation(
                &previous_head,
                branch_name,
                previous_branch_commit,
                prior_upstream.as_ref(),
                true,
            )
            .await;
            rollback.conflicts.extend(wt_rollback_conflicts);
            return Err(attach_rollback_conflict(err, rollback));
        }

        Ok(target_commit)
    })
    .await
}

/// Retarget unborn `HEAD` to `new_branch` for `checkout -b`/`-B` when the
/// repository has no commits yet (`CSR-16`, #718), keeping the index and
/// working tree untouched and creating no branch ref.
async fn switch_unborn_head_for_checkout_create(
    new_branch: &str,
    allow_existing_check: bool,
) -> Result<(), CheckoutError> {
    if !branch::is_valid_git_branch_name(new_branch) {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!("'{new_branch}' is not a valid branch name"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "branch names cannot contain spaces, '..', '@{', or control characters.",
                ),
        ));
    }
    if is_ai_managed_branch(new_branch) {
        return Err(CheckoutError::CreatingBranchBlocked(new_branch.to_string()));
    }
    let existing = Branch::find_branch_result(new_branch, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?;
    if existing.is_some() {
        let message = if allow_existing_check {
            format!("cannot reset existing branch '{new_branch}' to an unborn HEAD")
        } else {
            format!("a branch named '{new_branch}' already exists")
        };
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(message).with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    if let Some(conflicting) = Branch::find_df_conflict_result(new_branch, None, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("check branch namespace", error))?
    {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "cannot lock ref 'refs/heads/{new_branch}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{new_branch}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
        ));
    }
    let attach_lock = acquire_checkout_branch_attach_lock()?;
    let previous_head = Head::current_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?;
    let same_branch = matches!(&previous_head, Head::Branch(current) if current == new_branch);
    ensure_branch_claimable_under_attach_lock(new_branch, same_branch, true, &attach_lock).await?;
    switch::switch_head_to_unborn_branch_under_attach_lock(
        new_branch,
        switch::NavigationCommand::Checkout,
        &attach_lock,
    )
    .await
    .map_err(map_switch_error)?;
    drop(attach_lock);
    Ok(())
}

/// `checkout --orphan <orphan_branch> <start_point>` (`CSR-15`, `CSR-15a`):
/// validates the target branch name, resolves `<start_point>`, checks for
/// dirty/untracked conflicts, materializes `<start_point>` into the working
/// tree and index with full rollback protection, and then switches `HEAD` to
/// the unborn `<orphan_branch>`.
async fn checkout_orphan_with_start_point(
    orphan_branch: String,
    start_point: String,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    force: bool,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    if !branch::is_valid_git_branch_name(&orphan_branch) {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!("'{orphan_branch}' is not a valid branch name"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "branch names cannot contain spaces, '..', '@{', or control characters.",
                ),
        ));
    }
    if is_ai_managed_branch(&orphan_branch) {
        return Err(CheckoutError::CreatingBranchBlocked(orphan_branch));
    }
    if Branch::find_branch_result(&orphan_branch, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
        .is_some()
    {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!("a branch named '{orphan_branch}' already exists"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("delete it first or choose a different name."),
        ));
    }
    if let Some(conflicting) = Branch::find_df_conflict_result(&orphan_branch, None, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("check branch namespace", error))?
    {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "cannot lock ref 'refs/heads/{orphan_branch}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{orphan_branch}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
        ));
    }
    if previous_branch.as_deref() == Some(orphan_branch.as_str()) {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "cannot create orphan from the currently checked-out branch '{orphan_branch}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    ensure_branch_not_checked_out_elsewhere(&orphan_branch, false).await?;

    let target_commit = resolve_checkout_create_startpoint(Some(&start_point)).await?;
    let plan = map_switch_preflight_plan(
        switch::ensure_switch_clean_or_force_with_plan(force, target_commit, output).await,
    )?;
    switch::guard_target_tree_case(&target_commit)
        .await
        .map_err(|err| map_switch_error(switch::SwitchError::CaseCollision(err)))?;
    restore::preflight_worktree_restore_to_commit_with_options(
        &target_commit,
        force,
        &plan.preserve_paths,
    )
    .await
    .map_err(|err| CheckoutError::DelegatedCli(CliError::from(err)))?;

    let mut snapshot = WorktreeRestoreSnapshot::capture_and_preflight_with_options(
        target_commit,
        force,
        &plan.preserve_paths,
    )
    .await?;

    let child_output = silent_child_output(output);
    if let Err(err) = switch::restore_to_commit_with_options(
        target_commit,
        force,
        &plan.preserve_paths,
        &child_output,
    )
    .await
    .map_err(map_switch_error)
    {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        return Err(attach_rollback_conflict(err, report));
    }

    // CSR-15a AC5: debug-only fault injection point immediately after the
    // index has been updated and before unborn HEAD is published.
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
        && std::env::var("LIBRA_TEST_CHECKOUT_ORPHAN_FAIL_AFTER_INDEX").is_ok_and(|v| v == "1")
    {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        let err = CheckoutError::DelegatedCli(
            CliError::fatal("injected checkout --orphan failure after index write")
                .with_stable_code(StableErrorCode::IoWriteFailed),
        );
        return Err(attach_rollback_conflict(err, report));
    }

    if let Err(err) =
        switch::switch_head_to_unborn_branch(&orphan_branch, switch::NavigationCommand::Checkout)
            .await
            .map_err(map_switch_error)
    {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        return Err(attach_rollback_conflict(err, report));
    }

    Ok(CheckoutOutput {
        action: "create".to_string(),
        previous_branch,
        previous_commit,
        branch: Some(orphan_branch),
        commit: None,
        short_commit: None,
        switched: true,
        created: true,
        pulled: false,
        already_on: false,
        detached: false,
        tracking: None,
        tracking_status: None,
        restore: None,
    })
}

const MAX_CHECKOUT_MERGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHECKOUT_MERGE_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHECKOUT_MERGE_IN_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

static CHECKOUT_MERGE_SPOOL_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct CheckoutMergeBudget {
    max_file_bytes: u64,
    max_total_bytes: u64,
    used_total_bytes: u64,
}

impl CheckoutMergeBudget {
    fn new(max_file_bytes: u64, max_total_bytes: u64) -> Self {
        Self {
            max_file_bytes,
            max_total_bytes,
            used_total_bytes: 0,
        }
    }

    fn from_defaults() -> Self {
        #[cfg(debug_assertions)]
        if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1") {
            let max_file = std::env::var("LIBRA_TEST_CHECKOUT_MERGE_MAX_FILE_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(MAX_CHECKOUT_MERGE_FILE_BYTES);
            let max_total = std::env::var("LIBRA_TEST_CHECKOUT_MERGE_MAX_TOTAL_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(MAX_CHECKOUT_MERGE_TOTAL_BYTES);
            return Self::new(max_file, max_total);
        }
        Self::new(
            MAX_CHECKOUT_MERGE_FILE_BYTES,
            MAX_CHECKOUT_MERGE_TOTAL_BYTES,
        )
    }

    fn remaining(&self) -> u64 {
        self.max_total_bytes.saturating_sub(self.used_total_bytes)
    }

    fn max_allowed_for_next(&self) -> u64 {
        self.max_file_bytes.min(self.remaining())
    }

    fn check_next(
        &self,
        bytes: u64,
        rel_path: &std::path::Path,
        label: &str,
    ) -> Result<(), CheckoutError> {
        if bytes > self.max_file_bytes {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "checkout --merge refused: {label} '{}' ({bytes} bytes) exceeds per-file limit of {} bytes",
                    rel_path.display(),
                    self.max_file_bytes
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        if self.used_total_bytes.saturating_add(bytes) > self.max_total_bytes {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "checkout --merge refused: {label} '{}' ({bytes} bytes) exceeds aggregate byte limit of {} bytes",
                    rel_path.display(),
                    self.max_total_bytes
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        Ok(())
    }

    fn reserve(
        &mut self,
        bytes: u64,
        rel_path: &std::path::Path,
        label: &str,
    ) -> Result<(), CheckoutError> {
        self.check_next(bytes, rel_path, label)?;
        self.used_total_bytes = self.used_total_bytes.saturating_add(bytes);
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.used_total_bytes = self.used_total_bytes.saturating_sub(bytes);
    }

    fn reconcile(
        &mut self,
        reserved: u64,
        actual: u64,
        rel_path: &std::path::Path,
        label: &str,
    ) -> Result<(), CheckoutError> {
        let base_used = self.used_total_bytes.saturating_sub(reserved);
        if actual > self.max_file_bytes {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "checkout --merge refused: {label} '{}' ({actual} bytes) exceeds per-file limit of {} bytes",
                    rel_path.display(),
                    self.max_file_bytes
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        if base_used.saturating_add(actual) > self.max_total_bytes {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "checkout --merge refused: {label} '{}' ({actual} bytes) exceeds aggregate byte limit of {} bytes",
                    rel_path.display(),
                    self.max_total_bytes
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        self.used_total_bytes = base_used.saturating_add(actual);
        Ok(())
    }
}

#[derive(Clone)]
enum PendingPayload {
    Inline(Vec<u8>),
    SpoolFile { path: PathBuf, len: u64 },
    BlobRef { hash: ObjectHash, expected_len: u64 },
}

impl PendingPayload {
    fn materialize_bytes(
        &self,
        storage: &crate::utils::client_storage::ClientStorage,
        rel_path: &std::path::Path,
        label: &str,
    ) -> Result<Vec<u8>, CheckoutError> {
        match self {
            Self::Inline(bytes) => Ok(bytes.clone()),
            Self::SpoolFile { path, len } => {
                use std::io::Read as _;

                let file = std::fs::File::open(path).map_err(|err| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to open spooled merge payload for '{}': {err}",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
                let mut out =
                    Vec::with_capacity(usize::try_from(*len).unwrap_or(0).min(1024 * 1024));
                file.take(len.saturating_add(1))
                    .read_to_end(&mut out)
                    .map_err(|err| {
                        CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to read spooled merge payload for '{}': {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        )
                    })?;
                if out.len() as u64 > *len {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "spooled merge payload for '{}' grew unexpectedly",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
                Ok(out)
            }
            Self::BlobRef { hash, expected_len } => {
                load_blob_bytes_with_limit(storage, hash, *expected_len, rel_path, label)
            }
        }
    }
}

struct CheckoutMergeSpool {
    storage_dir: PathBuf,
    spool_dir: Option<PathBuf>,
    next_id: usize,
    in_memory_bytes: u64,
    max_in_memory_bytes: u64,
}

impl CheckoutMergeSpool {
    fn new(storage_dir: PathBuf, max_in_memory_bytes: u64) -> Self {
        Self {
            storage_dir,
            spool_dir: None,
            next_id: 0,
            in_memory_bytes: 0,
            max_in_memory_bytes,
        }
    }

    fn from_defaults(storage_dir: PathBuf) -> Self {
        #[cfg(debug_assertions)]
        if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
            && let Some(limit) = std::env::var("LIBRA_TEST_CHECKOUT_MERGE_IN_MEMORY_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
        {
            return Self::new(storage_dir, limit);
        }
        Self::new(storage_dir, MAX_CHECKOUT_MERGE_IN_MEMORY_BYTES)
    }

    fn store(&mut self, bytes: Vec<u8>) -> Result<PendingPayload, CheckoutError> {
        use std::io::Write as _;

        let len = bytes.len() as u64;
        if self.in_memory_bytes.saturating_add(len) <= self.max_in_memory_bytes {
            self.in_memory_bytes = self.in_memory_bytes.saturating_add(len);
            return Ok(PendingPayload::Inline(bytes));
        }

        let dir = match self.spool_dir {
            Some(ref dir) => dir.clone(),
            None => {
                let dir = create_private_tmp_dir(
                    &self.storage_dir.join("tmp"),
                    "checkout-merge-spool",
                    &CHECKOUT_MERGE_SPOOL_SEQ,
                )
                .map_err(|err| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to create checkout merge spool directory: {err}"
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                    )
                })?;
                self.spool_dir = Some(dir.clone());
                dir
            }
        };

        let path = dir.join(format!("{:08}.bin", self.next_id));
        self.next_id += 1;
        let mut file = create_private_tmp_file(&path).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to create checkout merge spool file: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            )
        })?;
        file.write_all(&bytes)
            .and_then(|()| file.flush())
            .map_err(|err| {
                CheckoutError::DelegatedCli(
                    CliError::fatal(format!("failed to write checkout merge spool file: {err}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                )
            })?;
        Ok(PendingPayload::SpoolFile { path, len })
    }
}

impl Drop for CheckoutMergeSpool {
    fn drop(&mut self) {
        if let Some(ref dir) = self.spool_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn load_blob_bytes_with_limit(
    storage: &crate::utils::client_storage::ClientStorage,
    hash: &ObjectHash,
    limit: u64,
    rel_path: &std::path::Path,
    label: &str,
) -> Result<Vec<u8>, CheckoutError> {
    use git_internal::internal::object::types::ObjectType;

    let resolved = libra_core::internal::replace::resolve(*hash);
    if let Ok(Some(size)) = storage.decoded_object_size(&resolved)
        && size > limit
    {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "checkout --merge refused: {label} '{}' ({size} bytes) exceeds allowed byte limit of {limit} bytes",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        ));
    }
    let (data, obj_type) = storage
        .get_typed_with_limit(&resolved, limit)
        .map_err(|err| match err {
            git_internal::errors::GitError::InvalidObjectInfo(msg) if msg.contains("exceeds") => {
                CheckoutError::DelegatedCli(
                    CliError::fatal(format!(
                        "checkout --merge refused: {label} '{}' exceeds allowed byte limit of {limit} bytes",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                )
            }
            _ => CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject)),
        })?;
    if obj_type != ObjectType::Blob {
        return Err(CheckoutError::DelegatedCli(CliError::from(
            restore::RestoreError::ReadObject,
        )));
    }
    Ok(data)
}

fn load_blob_bytes_checked(
    storage: &crate::utils::client_storage::ClientStorage,
    hash: &ObjectHash,
    budget: &mut CheckoutMergeBudget,
    rel_path: &std::path::Path,
    label: &str,
) -> Result<Vec<u8>, CheckoutError> {
    let resolved = libra_core::internal::replace::resolve(*hash);
    let pre_reserved = match storage.decoded_object_size(&resolved) {
        Ok(Some(size)) => {
            budget.reserve(size, rel_path, label)?;
            size
        }
        Ok(None) | Err(_) => 0,
    };
    let limit = budget
        .max_file_bytes
        .min(pre_reserved.saturating_add(budget.remaining()));
    let bytes = match load_blob_bytes_with_limit(storage, hash, limit, rel_path, label) {
        Ok(bytes) => bytes,
        Err(err) => {
            budget.release(pre_reserved);
            return Err(err);
        }
    };
    let actual_len = bytes.len() as u64;
    if let Err(err) = budget.reconcile(pre_reserved, actual_len, rel_path, label) {
        budget.release(pre_reserved);
        return Err(err);
    }
    Ok(bytes)
}

#[cfg(unix)]
enum LocalWorktreeRead {
    Missing,
    Regular(Vec<u8>),
    Symlink(Vec<u8>),
}

#[cfg(unix)]
fn read_worktree_local_entry_nofollow_bounded(
    workdir_fd: std::os::fd::RawFd,
    rel_path: &std::path::Path,
    budget: &mut CheckoutMergeBudget,
    allow_symlink_leaf: bool,
) -> Result<LocalWorktreeRead, CheckoutError> {
    use std::{
        fs,
        io::{self, Read as _},
        os::fd::{AsRawFd, FromRawFd},
    };

    let (parent_fd, c_leaf) = match open_worktree_parent_fd_from_root(workdir_fd, rel_path, false) {
        Ok(pair) => pair,
        Err(WalkParentError::NotFound) => return Ok(LocalWorktreeRead::Missing),
        Err(WalkParentError::SymlinkAncestor) => {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "refusing to read local file '{}' through symbolic link ancestor for merge checkout",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        Err(WalkParentError::NotDirectory) => {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "refusing to read local file '{}' through non-directory ancestor for merge checkout",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
        Err(WalkParentError::InvalidPath(err) | WalkParentError::Io(err)) => {
            return Err(CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to inspect local file '{}' for merge checkout: {err}",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
    };

    // SAFETY: `parent_fd` is pinned with `O_DIRECTORY | O_NOFOLLOW` and `c_leaf` is a CString.
    // `O_NOFOLLOW | O_NONBLOCK` never follows a symlink and never blocks on a FIFO/device.
    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(LocalWorktreeRead::Missing);
        }
        if is_symlink_open_errno(&err) {
            if !allow_symlink_leaf {
                return Err(CheckoutError::DelegatedCli(
                    CliError::fatal(format!(
                        "refusing to read symbolic link '{}' for merge checkout",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
            let max_bytes = budget.max_allowed_for_next();
            let target = readlinkat_bounded(parent_fd.as_raw_fd(), &c_leaf, max_bytes).map_err(
                |read_err| {
                    CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to read local symlink '{}' for merge checkout: {read_err}",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                },
            )?;
            budget.reserve(target.len() as u64, rel_path, "local symlink")?;
            return Ok(LocalWorktreeRead::Symlink(target));
        }
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "failed to open local file '{}' for merge checkout: {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        ));
    }

    // SAFETY: `raw_fd` is a newly opened file descriptor.
    let mut file = unsafe { fs::File::from_raw_fd(raw_fd) };
    let st = fstat_fd(file.as_raw_fd()).map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "failed to stat local file '{}' for merge checkout: {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "refusing to read non-regular file '{}' for merge checkout",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        ));
    }

    let declared_len = u64::try_from(st.st_size).unwrap_or(u64::MAX);
    budget.check_next(declared_len, rel_path, "local file")?;
    clear_fd_nonblock(file.as_raw_fd()).map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!(
                "failed to configure local file '{}' for merge checkout: {err}",
                rel_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let max_bytes = budget.max_allowed_for_next();
    let cap = usize::try_from(declared_len)
        .unwrap_or(0)
        .min(usize::try_from(max_bytes).unwrap_or(usize::MAX))
        .min(1024 * 1024);
    let mut bytes = Vec::with_capacity(cap);
    let read_limit = max_bytes.saturating_add(1);
    (&mut file)
        .take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to read local file '{}' for merge checkout: {err}",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
    budget.reserve(bytes.len() as u64, rel_path, "local file")?;
    Ok(LocalWorktreeRead::Regular(bytes))
}

#[cfg(unix)]
fn precheck_checkout_merge_worktree_paths_unix(
    workdir_fd: std::os::fd::RawFd,
    all_paths: &std::collections::BTreeSet<PathBuf>,
    head_tree: &std::collections::HashMap<
        PathBuf,
        (
            ObjectHash,
            git_internal::internal::object::tree::TreeItemMode,
        ),
    >,
    target_tree: &std::collections::HashMap<
        PathBuf,
        (
            ObjectHash,
            git_internal::internal::object::tree::TreeItemMode,
        ),
    >,
) -> Result<(), CheckoutError> {
    use std::{
        io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    use git_internal::internal::object::tree::TreeItemMode;

    for rel_path in all_paths {
        let (parents, c_leaf) = split_safe_worktree_components_unix(rel_path).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!(
                    "refusing invalid worktree path '{}' for merge checkout: {err}",
                    rel_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed),
            )
        })?;

        let mut dir_fd = dup_fd_cloexec(workdir_fd).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to duplicate worktree fd: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
        let mut cur_rel = PathBuf::new();
        let mut skip_leaf = false;
        for parent in &parents {
            cur_rel.push(std::ffi::OsStr::from_bytes(parent.as_bytes()));
            use std::os::unix::ffi::OsStrExt;
            // SAFETY: `dir_fd` is a pinned directory fd and `parent` is a single component.
            let next_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    parent.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    skip_leaf = true;
                    break;
                }
                let is_symlink = is_symlink_open_errno(&err)
                    || (err.raw_os_error() == Some(libc::ENOTDIR)
                        && fstatat_nofollow(dir_fd.as_raw_fd(), parent)
                            .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFLNK));
                if is_symlink {
                    // Allow a tracked symlink scheduled to be removed before
                    // creating a directory in its place; refuse every other
                    // symlink ancestor fail-closed.
                    let replacing_tracked_symlink =
                        matches!(head_tree.get(&cur_rel), Some((_, TreeItemMode::Link)))
                            && !target_tree.contains_key(&cur_rel);
                    if replacing_tracked_symlink {
                        skip_leaf = true;
                        break;
                    }
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to traverse symbolic link ancestor '{}' for merge checkout",
                            cur_rel.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                    ));
                }
                if err.raw_os_error() == Some(libc::ENOTDIR) {
                    skip_leaf = true;
                    break;
                }
                return Err(CheckoutError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to inspect ancestor '{}' for merge checkout: {err}",
                        cur_rel.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
            // SAFETY: `next_raw` is a newly opened directory descriptor.
            dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        }
        if skip_leaf {
            continue;
        }
        match fstatat_nofollow(dir_fd.as_raw_fd(), &c_leaf) {
            Ok(st) => {
                let kind = st.st_mode & libc::S_IFMT;
                if kind != libc::S_IFREG && kind != libc::S_IFLNK && kind != libc::S_IFDIR {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to read non-regular file '{}' for merge checkout",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CheckoutError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to inspect local file '{}' for merge checkout: {err}",
                        rel_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn checkout_smudge_error(rel_path: &Path, error: io::Error) -> CheckoutError {
    CheckoutError::DelegatedCli(
        CliError::fatal(format!(
            "failed to convert line endings for '{}': {error}",
            rel_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed),
    )
}

#[cfg(unix)]
fn prepare_checkout_write_bytes(
    workdir: &Path,
    rel_path: &Path,
    bytes: Vec<u8>,
) -> Result<Vec<u8>, CheckoutError> {
    crate::utils::worktree_conversion::smudge_worktree_bytes(
        workdir,
        rel_path,
        bytes,
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|error| checkout_smudge_error(rel_path, error))
}

/// `checkout -m/--merge <branch|commit>` (`CSR-12`, #713): three-way merges
/// local modifications between current `HEAD` and `target_commit`, writing
/// cleanly merged results or conflict markers + index stages 1/2/3, with
/// complete rollback on failure before publishing `HEAD`.
#[allow(clippy::too_many_arguments)]
async fn checkout_merge_to_target(
    target_name: String,
    target_commit: ObjectHash,
    is_local_branch: bool,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    ignore_other_worktrees: bool,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    use std::collections::{BTreeSet, HashMap};

    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::{
            blob::Blob,
            tree::{Tree, TreeItemMode},
        },
    };

    use crate::utils::object_ext::{BlobExt, TreeExt};

    let Some(head_commit_str) = previous_commit.as_deref() else {
        return Err(CheckoutError::UnbornHead);
    };
    let head_commit =
        crate::internal::object_format::parse_repo_oid(head_commit_str).map_err(|_| {
            CheckoutError::BranchStoreCorrupt {
                context: "resolve HEAD commit".to_string(),
                detail: format!("invalid HEAD commit '{head_commit_str}'"),
            }
        })?;

    if is_local_branch {
        ensure_branch_not_checked_out_elsewhere(&target_name, ignore_other_worktrees).await?;
    }

    let index_path = crate::utils::path::try_index().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to locate index: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let current_index = Index::load(&index_path).map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to load index: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    if (1u8..=3).any(|stage| !current_index.tracked_entries(stage).is_empty()) {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("you need to resolve your current index first")
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("resolve conflicted paths or pass '--force' to discard them"),
        ));
    }

    map_switch_preflight(switch::ensure_no_untracked_overwrite(target_commit))?;
    switch::guard_target_tree_case(&target_commit)
        .await
        .map_err(|err| map_switch_error(switch::SwitchError::CaseCollision(err)))?;

    let load_tree_map = |commit_id: &ObjectHash| -> Result<HashMap<PathBuf, (ObjectHash, TreeItemMode)>, CheckoutError> {
        let commit: Commit = load_object(commit_id).map_err(|_| {
            CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject))
        })?;
        let tree: Tree = load_object(&commit.tree_id).map_err(|_| {
            CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::ReadObject))
        })?;
        let items = tree.get_plain_items_with_mode().map_err(|err| {
            CheckoutError::DelegatedCli(CliError::from(restore::RestoreError::Storage(
                err.to_string(),
            )))
        })?;
        Ok(items
            .into_iter()
            .map(|(p, h, m)| (p, (h, m)))
            .collect())
    };
    let head_tree = load_tree_map(&head_commit)?;
    let target_tree = load_tree_map(&target_commit)?;

    let workdir = crate::utils::util::try_working_dir().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to locate working tree: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(CheckoutError::DelegatedCli)?;
    let storage_dir = crate::utils::util::try_get_storage_path(None)
        .map_err(|_| CheckoutError::DelegatedCli(CliError::repo_not_found()))?;
    let storage = crate::utils::util::try_objects_storage().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to open object store: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    #[cfg(unix)]
    let workdir_root = open_worktree_root_file(&workdir).map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to open working tree root: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let mut all_paths: BTreeSet<PathBuf> = BTreeSet::new();
    all_paths.extend(head_tree.keys().cloned());
    all_paths.extend(target_tree.keys().cloned());
    all_paths.extend(current_index.tracked_files());

    // Refuse symlink ancestors and non-regular worktree files (e.g. FIFOs)
    // before invoking status hashing so `checkout -m` fails closed immediately
    // without blocking or traversing outside the worktree.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        precheck_checkout_merge_worktree_paths_unix(
            workdir_root.as_raw_fd(),
            &all_paths,
            &head_tree,
            &target_tree,
        )?;
    }

    let staged = crate::command::status::changes_to_be_committed_safe()
        .await
        .map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to compute staged changes: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
    let unstaged = crate::command::status::changes_to_be_staged().map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to compute unstaged changes: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let staged_set: HashSet<PathBuf> = staged
        .new
        .into_iter()
        .chain(staged.modified)
        .chain(staged.deleted)
        .collect();
    let unstaged_set: HashSet<PathBuf> = unstaged
        .modified
        .into_iter()
        .chain(unstaged.deleted)
        .collect();

    struct PendingBlobToSave {
        id: ObjectHash,
        rel_path: PathBuf,
        payload: PendingPayload,
    }

    enum PendingWorktreeAction {
        WriteFile {
            rel_path: PathBuf,
            payload: PendingPayload,
            executable: bool,
            allow_replace_symlink: bool,
        },
        WriteSymlink {
            rel_path: PathBuf,
            target: PendingPayload,
        },
        Delete(PathBuf),
    }

    let mut new_index = Index::load(&index_path).map_err(|err| {
        CheckoutError::DelegatedCli(
            CliError::fatal(format!("failed to load index: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let mut budget = CheckoutMergeBudget::from_defaults();
    let mut spool = CheckoutMergeSpool::from_defaults(storage_dir);
    let mut blobs_to_save: Vec<PendingBlobToSave> = Vec::new();
    let mut wt_actions: Vec<PendingWorktreeAction> = Vec::new();

    for rel_path in all_paths {
        let path_key = crate::utils::index_path::key_from_path(&rel_path).unwrap_or_else(|| {
            crate::utils::index_path::normalize(&crate::utils::util::path_to_string(&rel_path))
                .into_owned()
        });
        let head_item = head_tree.get(&rel_path).copied();
        let target_item = target_tree.get(&rel_path).copied();
        let idx_meta = current_index
            .get(&path_key, 0)
            .map(|entry| (entry.hash, entry.mode));
        let is_staged = staged_set.contains(&rel_path);
        let is_unstaged = unstaged_set.contains(&rel_path);

        if !is_staged && !is_unstaged {
            // Clean path: adopt target_tree state without buffering target
            // blobs in RAM (bounded size check first, lazy bounded load on apply).
            match target_item {
                Some((t_hash, t_mode)) => {
                    if head_item != target_item || idx_meta.is_none() {
                        if matches!(t_mode, TreeItemMode::Commit) {
                            let mut entry = IndexEntry::new_from_blob(path_key.clone(), t_hash, 0);
                            entry.mode = checkout_tree_mode_to_index_mode(t_mode);
                            crate::utils::index_ext::update_preserving_flags(&mut new_index, entry);
                        } else {
                            let resolved = libra_core::internal::replace::resolve(t_hash);
                            let (size, payload) = match storage.decoded_object_size(&resolved) {
                                Ok(Some(size)) => {
                                    budget.reserve(size, &rel_path, "target blob")?;
                                    (
                                        size,
                                        PendingPayload::BlobRef {
                                            hash: t_hash,
                                            expected_len: size,
                                        },
                                    )
                                }
                                Ok(None) => {
                                    let bytes = load_blob_bytes_checked(
                                        &storage,
                                        &t_hash,
                                        &mut budget,
                                        &rel_path,
                                        "target blob",
                                    )?;
                                    let size = bytes.len() as u64;
                                    (size, spool.store(bytes)?)
                                }
                                Err(_) => {
                                    return Err(CheckoutError::DelegatedCli(CliError::from(
                                        restore::RestoreError::ReadObject,
                                    )));
                                }
                            };
                            let mut entry =
                                IndexEntry::new_from_blob(path_key.clone(), t_hash, size as u32);
                            entry.mode = checkout_tree_mode_to_index_mode(t_mode);
                            crate::utils::index_ext::update_preserving_flags(&mut new_index, entry);
                            if matches!(t_mode, TreeItemMode::Link) && symlinks_enabled {
                                wt_actions.push(PendingWorktreeAction::WriteSymlink {
                                    rel_path: rel_path.clone(),
                                    target: payload,
                                });
                            } else {
                                wt_actions.push(PendingWorktreeAction::WriteFile {
                                    rel_path: rel_path.clone(),
                                    payload,
                                    executable: matches!(t_mode, TreeItemMode::BlobExecutable),
                                    allow_replace_symlink: matches!(
                                        head_item,
                                        Some((_, TreeItemMode::Link))
                                    ),
                                });
                            }
                        }
                    }
                }
                None => {
                    new_index.remove(&path_key, 0);
                    if head_item.is_some() {
                        wt_actions.push(PendingWorktreeAction::Delete(rel_path.clone()));
                    }
                }
            }
            continue;
        }

        if head_item == target_item {
            // Locally dirty, but unchanged between HEAD and target: carry over
            // both the existing index entry and working tree file untouched.
            continue;
        }

        // Locally dirty AND changed between HEAD and target: perform 3-way merge.
        let base_bytes = match head_item {
            Some((h, _)) => {
                load_blob_bytes_checked(&storage, &h, &mut budget, &rel_path, "base blob")?
            }
            None => Vec::new(),
        };
        let ours_bytes = match target_item {
            Some((h, _)) => {
                load_blob_bytes_checked(&storage, &h, &mut budget, &rel_path, "target blob")?
            }
            None => Vec::new(),
        };

        let allow_symlink_leaf = matches!(head_item, Some((_, TreeItemMode::Link)))
            || idx_meta.is_some_and(|(_, mode)| mode & 0o170000 == 0o120000);
        #[cfg(unix)]
        let local_bytes = {
            use std::os::fd::AsRawFd;

            match read_worktree_local_entry_nofollow_bounded(
                workdir_root.as_raw_fd(),
                &rel_path,
                &mut budget,
                allow_symlink_leaf,
            )? {
                LocalWorktreeRead::Missing => Vec::new(),
                LocalWorktreeRead::Regular(bytes) | LocalWorktreeRead::Symlink(bytes) => bytes,
            }
        };
        #[cfg(not(unix))]
        let local_bytes = {
            use std::{fs, io::Read as _};

            let _ = allow_symlink_leaf;
            let abs = workdir.join(&rel_path);
            match fs::symlink_metadata(&abs) {
                Ok(meta) if meta.file_type().is_file() => {
                    budget.check_next(meta.len(), &rel_path, "local file")?;
                    let max_bytes = budget.max_allowed_for_next();
                    let file = fs::File::open(&abs).map_err(|err| {
                        CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to read local file '{}' for merge checkout: {err}",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        )
                    })?;
                    let mut bytes = Vec::with_capacity(
                        usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024),
                    );
                    file.take(max_bytes.saturating_add(1))
                        .read_to_end(&mut bytes)
                        .map_err(|err| {
                            CheckoutError::DelegatedCli(
                                CliError::fatal(format!(
                                    "failed to read local file '{}' for merge checkout: {err}",
                                    rel_path.display()
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed),
                            )
                        })?;
                    budget.reserve(bytes.len() as u64, &rel_path, "local file")?;
                    bytes
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to read symbolic link '{}' for merge checkout",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
                Ok(_) => {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to read non-regular file '{}' for merge checkout",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(err) => {
                    return Err(CheckoutError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to inspect local file '{}' for merge checkout: {err}",
                            rel_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    ));
                }
            }
        };

        let (merged_wt, wt_clean) = merge::merge_checkout_bytes(
            &base_bytes,
            &ours_bytes,
            &local_bytes,
            &target_name,
            "local",
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;

        let target_mode = target_item
            .map(|(_, m)| checkout_tree_mode_to_index_mode(m))
            .or_else(|| idx_meta.map(|(_, mode)| mode))
            .unwrap_or(0o100644);
        let executable = target_mode & 0o100000 == 0o100000 && target_mode & 0o111 != 0;
        let allow_replace_symlink = matches!(head_item, Some((_, TreeItemMode::Link)));

        if wt_clean {
            budget.reserve(merged_wt.len() as u64, &rel_path, "merged worktree output")?;
            if !is_staged {
                let wt_payload = spool.store(merged_wt)?;
                wt_actions.push(PendingWorktreeAction::WriteFile {
                    rel_path: rel_path.clone(),
                    payload: wt_payload,
                    executable,
                    allow_replace_symlink,
                });
                // Unstaged local modification merged cleanly: index stage 0
                // records the target commit's entry while the worktree holds
                // the merged content (matching Git `checkout -m`).
                match target_item {
                    Some((t_hash, t_mode)) => {
                        let mut entry = IndexEntry::new_from_blob(
                            path_key.clone(),
                            t_hash,
                            ours_bytes.len() as u32,
                        );
                        entry.mode = checkout_tree_mode_to_index_mode(t_mode);
                        crate::utils::index_ext::update_preserving_flags(&mut new_index, entry);
                    }
                    None => {
                        new_index.remove(&path_key, 0);
                    }
                }
            } else {
                // Staged local modification: merge index version against target.
                let idx_bytes = match idx_meta {
                    Some((hash, _)) => load_blob_bytes_checked(
                        &storage,
                        &hash,
                        &mut budget,
                        &rel_path,
                        "index blob",
                    )?,
                    None => Vec::new(),
                };
                if idx_bytes == local_bytes {
                    let blob = Blob::from_content_bytes(merged_wt);
                    let blob_id = blob.id;
                    let blob_len = blob.data.len() as u32;
                    let shared_payload = spool.store(blob.data)?;
                    wt_actions.push(PendingWorktreeAction::WriteFile {
                        rel_path: rel_path.clone(),
                        payload: shared_payload.clone(),
                        executable,
                        allow_replace_symlink,
                    });
                    blobs_to_save.push(PendingBlobToSave {
                        id: blob_id,
                        rel_path: rel_path.clone(),
                        payload: shared_payload,
                    });
                    let mut entry = IndexEntry::new_from_blob(path_key.clone(), blob_id, blob_len);
                    entry.mode = target_mode;
                    crate::utils::index_ext::update_preserving_flags(&mut new_index, entry);
                } else {
                    let wt_payload = spool.store(merged_wt)?;
                    wt_actions.push(PendingWorktreeAction::WriteFile {
                        rel_path: rel_path.clone(),
                        payload: wt_payload,
                        executable,
                        allow_replace_symlink,
                    });
                    let (merged_idx, idx_clean) = merge::merge_checkout_bytes(
                        &base_bytes,
                        &ours_bytes,
                        &idx_bytes,
                        &target_name,
                        "local",
                    )
                    .await
                    .map_err(CheckoutError::DelegatedCli)?;
                    if idx_clean {
                        budget.reserve(
                            merged_idx.len() as u64,
                            &rel_path,
                            "merged index output",
                        )?;
                        let blob = Blob::from_content_bytes(merged_idx);
                        let blob_id = blob.id;
                        let blob_len = blob.data.len() as u32;
                        let payload = spool.store(blob.data)?;
                        blobs_to_save.push(PendingBlobToSave {
                            id: blob_id,
                            rel_path: rel_path.clone(),
                            payload,
                        });
                        let mut entry =
                            IndexEntry::new_from_blob(path_key.clone(), blob_id, blob_len);
                        entry.mode = target_mode;
                        crate::utils::index_ext::update_preserving_flags(&mut new_index, entry);
                    } else {
                        budget.reserve(
                            idx_bytes.len() as u64,
                            &rel_path,
                            "staged conflict snapshot",
                        )?;
                        new_index.remove(&path_key, 0);
                        let theirs_blob = Blob::from_content_bytes(idx_bytes);
                        let theirs_id = theirs_blob.id;
                        let theirs_len = theirs_blob.data.len() as u32;
                        let payload = spool.store(theirs_blob.data)?;
                        blobs_to_save.push(PendingBlobToSave {
                            id: theirs_id,
                            rel_path: rel_path.clone(),
                            payload,
                        });
                        if let Some((b_hash, b_mode)) = head_item {
                            let mut e1 = IndexEntry::new_from_blob(
                                path_key.clone(),
                                b_hash,
                                base_bytes.len() as u32,
                            );
                            e1.mode = checkout_tree_mode_to_index_mode(b_mode);
                            e1.flags.stage = 1;
                            new_index.add(e1);
                        }
                        if let Some((o_hash, o_mode)) = target_item {
                            let mut e2 = IndexEntry::new_from_blob(
                                path_key.clone(),
                                o_hash,
                                ours_bytes.len() as u32,
                            );
                            e2.mode = checkout_tree_mode_to_index_mode(o_mode);
                            e2.flags.stage = 2;
                            new_index.add(e2);
                        }
                        let mut e3 =
                            IndexEntry::new_from_blob(path_key.clone(), theirs_id, theirs_len);
                        e3.mode = target_mode;
                        e3.flags.stage = 3;
                        new_index.add(e3);
                    }
                }
            }
        } else {
            // Conflict: write conflict markers to worktree and record stages
            // 1 (HEAD), 2 (target), and 3 (local) in the index (`CSR-12`).
            budget.reserve(
                merged_wt.len() as u64,
                &rel_path,
                "conflict worktree output",
            )?;
            new_index.remove(&path_key, 0);
            let theirs_blob = Blob::from_content_bytes(local_bytes);
            let theirs_id = theirs_blob.id;
            let theirs_len = theirs_blob.data.len() as u32;
            let theirs_payload = spool.store(theirs_blob.data)?;
            blobs_to_save.push(PendingBlobToSave {
                id: theirs_id,
                rel_path: rel_path.clone(),
                payload: theirs_payload,
            });

            if let Some((b_hash, b_mode)) = head_item {
                let mut e1 =
                    IndexEntry::new_from_blob(path_key.clone(), b_hash, base_bytes.len() as u32);
                e1.mode = checkout_tree_mode_to_index_mode(b_mode);
                e1.flags.stage = 1;
                new_index.add(e1);
            }
            if let Some((o_hash, o_mode)) = target_item {
                let mut e2 =
                    IndexEntry::new_from_blob(path_key.clone(), o_hash, ours_bytes.len() as u32);
                e2.mode = checkout_tree_mode_to_index_mode(o_mode);
                e2.flags.stage = 2;
                new_index.add(e2);
            }
            let mut e3 = IndexEntry::new_from_blob(path_key.clone(), theirs_id, theirs_len);
            e3.mode = target_mode;
            e3.flags.stage = 3;
            new_index.add(e3);

            let wt_payload = spool.store(merged_wt)?;
            wt_actions.push(PendingWorktreeAction::WriteFile {
                rel_path: rel_path.clone(),
                payload: wt_payload,
                executable,
                allow_replace_symlink,
            });
        }
    }

    // Capture rollback snapshot only after planning & byte budgets succeed so
    // any refusal leaves disk, object store, index, and HEAD completely untouched.
    let empty_preserve = HashSet::new();
    let mut snapshot = WorktreeRestoreSnapshot::capture_and_preflight_with_options(
        target_commit,
        false,
        &empty_preserve,
    )
    .await?;

    // Save any newly created blobs (stage 3 local snapshots / clean staged merges).
    for pending in blobs_to_save {
        let data = pending
            .payload
            .materialize_bytes(&storage, &pending.rel_path, "merge blob")?;
        let blob = Blob {
            id: pending.id,
            data,
        };
        blob.try_save().map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to persist merge blob: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            )
        })?;
    }

    // Apply worktree mutations (deletes deepest-first, then writes); rollback on any failure.
    let apply_result: Result<(), CheckoutError> = (|| {
        let mut deletes: Vec<&PathBuf> = wt_actions
            .iter()
            .filter_map(|a| match a {
                PendingWorktreeAction::Delete(p) => Some(p),
                _ => None,
            })
            .collect();
        deletes.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| b.cmp(a))
        });
        for rel_path in deletes {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                unlink_worktree_entry_nofollow(workdir_root.as_raw_fd(), rel_path, false)
                    .map_err(CheckoutError::DelegatedCli)?;
                rmdir_worktree_empty_ancestors_nofollow(workdir_root.as_raw_fd(), rel_path, None);
            }
            #[cfg(not(unix))]
            {
                let rel_str = crate::utils::util::path_to_string(rel_path);
                remove_checkout_patch_file_nofollow(&workdir, &rel_str)
                    .map_err(CheckoutError::DelegatedCli)?;
                crate::utils::util::clear_empty_dir(&workdir.join(rel_path));
            }
        }

        for action in &wt_actions {
            match action {
                PendingWorktreeAction::WriteFile {
                    rel_path,
                    payload,
                    executable,
                    allow_replace_symlink,
                } => {
                    #[cfg(unix)]
                    {
                        use std::{fs, io::Cursor, os::fd::AsRawFd};

                        match payload {
                            PendingPayload::Inline(bytes) => {
                                let smudged = prepare_checkout_write_bytes(
                                    &workdir,
                                    rel_path,
                                    bytes.clone(),
                                )?;
                                let mut cursor = Cursor::new(smudged.as_slice());
                                write_worktree_file_atomic_nofollow_reader(
                                    workdir_root.as_raw_fd(),
                                    rel_path,
                                    &mut cursor,
                                    *executable,
                                    None,
                                    None,
                                    *allow_replace_symlink,
                                )
                                .map_err(CheckoutError::DelegatedCli)?;
                            }
                            PendingPayload::SpoolFile { path, .. } => {
                                let config =
                                    crate::utils::worktree_conversion::current_eol_config();
                                let policy =
                                    crate::utils::worktree_conversion::worktree_smudge_policy(
                                        &workdir, rel_path, config,
                                    )
                                    .map_err(|error| checkout_smudge_error(rel_path, error))?;
                                if matches!(
                                    policy,
                                    crate::utils::worktree_conversion::SmudgePolicy::Preserve
                                ) {
                                    let mut spool_file = fs::File::open(path).map_err(|err| {
                                        CheckoutError::DelegatedCli(
                                            CliError::fatal(format!(
                                                "failed to open spooled file for '{}': {err}",
                                                rel_path.display()
                                            ))
                                            .with_stable_code(StableErrorCode::IoReadFailed),
                                        )
                                    })?;
                                    write_worktree_file_atomic_nofollow_reader(
                                        workdir_root.as_raw_fd(),
                                        rel_path,
                                        &mut spool_file,
                                        *executable,
                                        None,
                                        None,
                                        *allow_replace_symlink,
                                    )
                                    .map_err(CheckoutError::DelegatedCli)?;
                                } else {
                                    let bytes = fs::read(path).map_err(|err| {
                                        CheckoutError::DelegatedCli(
                                            CliError::fatal(format!(
                                                "failed to read spooled file for '{}': {err}",
                                                rel_path.display()
                                            ))
                                            .with_stable_code(StableErrorCode::IoReadFailed),
                                        )
                                    })?;
                                    let smudged =
                                        crate::utils::worktree_conversion::smudge_worktree_bytes(
                                            &workdir, rel_path, bytes, config,
                                        )
                                        .map_err(|error| checkout_smudge_error(rel_path, error))?;
                                    let mut cursor = Cursor::new(smudged.as_slice());
                                    write_worktree_file_atomic_nofollow_reader(
                                        workdir_root.as_raw_fd(),
                                        rel_path,
                                        &mut cursor,
                                        *executable,
                                        None,
                                        None,
                                        *allow_replace_symlink,
                                    )
                                    .map_err(CheckoutError::DelegatedCli)?;
                                }
                            }
                            PendingPayload::BlobRef { hash, expected_len } => {
                                let bytes = load_blob_bytes_with_limit(
                                    &storage,
                                    hash,
                                    *expected_len,
                                    rel_path,
                                    "target blob",
                                )?;
                                let smudged =
                                    prepare_checkout_write_bytes(&workdir, rel_path, bytes)?;
                                let mut cursor = Cursor::new(smudged.as_slice());
                                write_worktree_file_atomic_nofollow_reader(
                                    workdir_root.as_raw_fd(),
                                    rel_path,
                                    &mut cursor,
                                    *executable,
                                    None,
                                    None,
                                    *allow_replace_symlink,
                                )
                                .map_err(CheckoutError::DelegatedCli)?;
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = allow_replace_symlink;
                        let abs = workdir.join(rel_path);
                        let rel_str = crate::utils::util::path_to_string(rel_path);
                        validate_checkout_patch_worktree_path(&workdir, &rel_str)
                            .map_err(CheckoutError::DelegatedCli)?;
                        if let Some(parent) = abs.parent() {
                            std::fs::create_dir_all(parent).map_err(|err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to create directory for '{}': {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoWriteFailed),
                                )
                            })?;
                        }
                        let bytes = payload.materialize_bytes(&storage, rel_path, "merged file")?;
                        crate::utils::worktree_blob::write_worktree_blob(&abs, &bytes, *executable)
                            .map_err(|err| {
                                CheckoutError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to write merged file '{}': {err}",
                                        rel_path.display()
                                    ))
                                    .with_stable_code(StableErrorCode::IoWriteFailed),
                                )
                            })?;
                    }
                }
                PendingWorktreeAction::WriteSymlink { rel_path, target } => {
                    #[cfg(unix)]
                    {
                        use std::os::fd::AsRawFd;

                        let target_bytes =
                            target.materialize_bytes(&storage, rel_path, "symlink target")?;
                        write_worktree_symlink_atomic_nofollow(
                            workdir_root.as_raw_fd(),
                            rel_path,
                            &target_bytes,
                        )
                        .map_err(CheckoutError::DelegatedCli)?;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = target;
                        return Err(CheckoutError::DelegatedCli(
                            CliError::fatal(format!(
                                "symbolic links are unsupported on this platform for '{}'",
                                rel_path.display()
                            ))
                            .with_stable_code(StableErrorCode::Unsupported),
                        ));
                    }
                }
                PendingWorktreeAction::Delete(_) => {}
            }
        }

        crate::utils::index_tx::publish(&new_index, &index_path).map_err(|err| {
            CheckoutError::DelegatedCli(
                CliError::fatal(format!("failed to publish merged index: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            )
        })?;
        Ok(())
    })();

    // Spool files are no longer needed once worktree and index mutations finish.
    drop(spool);

    if let Err(err) = apply_result {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        return Err(attach_rollback_conflict(err, report));
    }

    // CSR-12 AC8: debug-only fault injection point immediately after index
    // write and before HEAD/reflog publication.
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
        && std::env::var("LIBRA_TEST_CHECKOUT_MERGE_FAIL_AFTER_INDEX").is_ok_and(|v| v == "1")
    {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        let err = CheckoutError::DelegatedCli(
            CliError::fatal("injected checkout -m failure after index write")
                .with_stable_code(StableErrorCode::IoWriteFailed),
        );
        return Err(attach_rollback_conflict(err, report));
    }

    let head_result = if is_local_branch {
        switch::update_checkout_head_to_branch_in_place(
            &target_name,
            target_commit,
            ignore_other_worktrees,
        )
        .await
        .map_err(map_switch_error)
    } else {
        switch::detach_head_in_place(
            target_commit,
            switch::NavigationCommand::Checkout,
            Some(target_name.as_str()),
        )
        .await
        .map(|_| ())
        .map_err(map_switch_error)
    };
    if let Err(err) = head_result {
        let wt_conflicts = snapshot.rollback();
        let mut report = RollbackReport::default();
        report.conflicts.extend(wt_conflicts);
        return Err(attach_rollback_conflict(err, report));
    }

    let tracking_status = if is_local_branch && !output.quiet && !output.is_json() {
        crate::command::status::format_branch_tracking_status(&target_name, Some(&target_commit))
            .await
    } else {
        None
    };

    let commit_str = target_commit.to_string();
    Ok(CheckoutOutput {
        action: if is_local_branch { "switch" } else { "detach" }.to_string(),
        previous_branch,
        previous_commit,
        branch: is_local_branch.then_some(target_name),
        commit: Some(commit_str.clone()),
        short_commit: Some(short_oid(&commit_str)),
        switched: true,
        created: false,
        pulled: false,
        already_on: false,
        detached: !is_local_branch,
        tracking: None,
        tracking_status,
        restore: None,
    })
}

/// Returns `Ok(Some(true))` if remote branch found, `Ok(Some(false))` if local branch found,
/// `Ok(None)` if already on the branch.
pub async fn check_branch(branch_name: &str) -> CliResult<Option<bool>> {
    check_branch_with_output(branch_name, &OutputConfig::default())
        .await
        .map_err(CliError::from)
}

async fn check_branch_with_output(
    branch_name: &str,
    output: &OutputConfig,
) -> Result<Option<bool>, CheckoutError> {
    if current_branch_result().await? == Some(branch_name.to_string()) {
        info_println!(output, "Already on {branch_name}");
        return Ok(None);
    }

    let target_branch: Option<Branch> = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?;
    if target_branch.is_none() {
        if let Some(tracked) = switch::resolve_checkout_dwim_remote(branch_name, output)
            .await
            .map_err(map_switch_error)?
        {
            info_println!(
                output,
                "branch '{branch_name}' set up to track '{}/{}'.",
                tracked.remote,
                tracked.remote_branch
            );
            Ok(Some(true))
        } else {
            Err(CheckoutError::PathSpecNotMatched(branch_name.to_string()))
        }
    } else {
        info_println!(output, "Switched to branch '{branch_name}'");
        Ok(Some(false))
    }
}

async fn check_and_switch_branch_with_options(
    branch_name: &str,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    output: &OutputConfig,
    ignore_other: bool,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<CheckoutOutput, CheckoutError> {
    let child_output = silent_child_output(output);
    let already_on_same = previous_branch.as_deref() == Some(branch_name);
    if !force && already_on_same {
        return Ok(CheckoutOutput {
            action: "already-on".to_string(),
            previous_branch: previous_branch.clone(),
            previous_commit: previous_commit.clone(),
            branch: Some(branch_name.to_string()),
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: true,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        });
    }

    let commit_hash = switch_branch_with_output(
        branch_name,
        &child_output,
        ignore_other,
        force,
        preserve_paths,
    )
    .await?;
    let tracking_status = if output.quiet || output.is_json() || already_on_same {
        None
    } else {
        crate::command::status::format_branch_tracking_status(branch_name, Some(&commit_hash)).await
    };
    let commit = commit_hash.to_string();
    Ok(CheckoutOutput {
        action: if already_on_same {
            "already-on"
        } else {
            "switch"
        }
        .to_string(),
        previous_branch,
        previous_commit,
        branch: Some(branch_name.to_string()),
        commit: Some(commit.clone()),
        short_commit: Some(short_oid(&commit)),
        switched: !already_on_same,
        created: false,
        pulled: false,
        already_on: already_on_same,
        detached: false,
        tracking: None,
        tracking_status,
        restore: None,
    })
}

async fn checkout_detached_with_options(
    target: String,
    commit_id: ObjectHash,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<CheckoutOutput, CheckoutError> {
    let previous_head = Head::current_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?;
    if let Err(err) = switch::checkout_to_commit_with_options(
        commit_id,
        output,
        force,
        preserve_paths,
        Some(target.as_str()),
    )
    .await
    .map_err(map_switch_error)
    {
        let rollback = rollback_head_to_previous(&previous_head, &commit_id.to_string()).await;
        return Err(attach_rollback_conflict(err, rollback));
    }

    Ok(CheckoutOutput {
        action: "detach".to_string(),
        previous_branch,
        previous_commit,
        branch: None,
        commit: Some(commit_id.to_string()),
        short_commit: Some(short_oid(&commit_id.to_string())),
        switched: true,
        created: false,
        pulled: false,
        already_on: false,
        detached: true,
        tracking: None,
        tracking_status: None,
        restore: None,
    })
}

async fn show_current_branch(
    current_branch: Option<String>,
    current_commit: Option<String>,
) -> Result<CheckoutOutput, CheckoutError> {
    match current_branch {
        None => {
            let commit =
                current_commit
                    .clone()
                    .ok_or_else(|| CheckoutError::BranchStoreCorrupt {
                        context: "resolve detached HEAD".to_string(),
                        detail: "HEAD does not point to a commit".to_string(),
                    })?;
            Ok(CheckoutOutput {
                action: "show-current".to_string(),
                previous_branch: None,
                previous_commit: Some(commit.clone()),
                branch: None,
                commit: Some(commit.clone()),
                short_commit: Some(short_oid(&commit)),
                switched: false,
                created: false,
                pulled: false,
                already_on: false,
                detached: true,
                tracking: None,
                tracking_status: None,
                restore: None,
            })
        }
        Some(current_branch) => Ok(CheckoutOutput {
            action: "show-current".to_string(),
            previous_branch: Some(current_branch.clone()),
            previous_commit: current_commit.clone(),
            branch: Some(current_branch),
            commit: current_commit.clone(),
            short_commit: current_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            tracking_status: None,
            restore: None,
        }),
    }
}

fn render_checkout_output(result: &CheckoutOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("checkout", result, output);
    }
    if output.quiet {
        return Ok(());
    }

    match result.action.as_str() {
        "show-current" if result.detached => {
            if let Some(short_commit) = &result.short_commit {
                println!("HEAD detached at {short_commit}");
            }
        }
        "show-current" => {
            if let Some(branch) = &result.branch {
                println!("Current branch is {branch}.");
            }
        }
        "already-on" => {
            if let Some(branch) = &result.branch {
                println!("Already on {branch}");
            }
        }
        "create" => {
            if let Some(branch) = &result.branch {
                println!("Switched to a new branch '{branch}'");
            }
        }
        "switch" => {
            if let Some(branch) = &result.branch {
                eprintln!("Switched to branch '{branch}'");
            }
            if let Some(tracking_status) = &result.tracking_status {
                print!("{tracking_status}");
            }
        }
        "track" => {
            if let Some(branch) = &result.branch {
                if let Some(tracking) = &result.tracking {
                    println!(
                        "branch '{branch}' set up to track '{}'.",
                        tracking.remote_branch
                    );
                }
                println!("Switched to a new branch '{branch}'");
            }
        }
        "restore-paths" => {
            if let Some(restore) = &result.restore {
                let total = restore.restored_files.len() + restore.deleted_files.len();
                if total > 0 {
                    let source_desc = restore.source.as_deref().unwrap_or("the index");
                    println!("Updated {total} path(s) from {source_desc}");
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn short_oid(oid: &str) -> String {
    oid.chars().take(8).collect()
}

fn silent_child_output(output: &OutputConfig) -> OutputConfig {
    let mut child = output.child_output_config();
    child.quiet = true;
    if !output.is_json()
        && matches!(
            output.progress_preference,
            crate::utils::output::ProgressPreference::Text
                | crate::utils::output::ProgressPreference::Json
        )
    {
        child.progress_preference = output.progress_preference;
    }
    child
}

/// Unit tests for the checkout module
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_error_display_pins_owned_variants() {
        assert_eq!(
            CheckoutError::CheckingOutBranchBlocked("HEAD".to_string()).to_string(),
            "checking out 'HEAD' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::CreatingBranchBlocked("HEAD".to_string()).to_string(),
            "creating/switching to 'HEAD' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::SwitchingToBranchBlocked("intent".to_string()).to_string(),
            "switching to 'intent' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::BranchNotFound("feature".to_string()).to_string(),
            "branch 'feature' not found",
        );
        assert_eq!(
            CheckoutError::PathSpecNotMatched("nonexistent".to_string()).to_string(),
            "path specification 'nonexistent' did not match any files known to libra",
        );
        assert_eq!(
            CheckoutError::DirtyUnstaged.to_string(),
            "unstaged changes, can't switch branch",
        );
        assert_eq!(
            CheckoutError::DirtyUncommitted.to_string(),
            "uncommitted changes, can't switch branch",
        );
        assert_eq!(
            CheckoutError::UntrackedOverwrite("src/new.rs".to_string()).to_string(),
            "untracked working tree file would be overwritten by checkout: src/new.rs",
        );
        assert_eq!(
            CheckoutError::BranchStoreRead {
                context: "load branch 'main'".to_string(),
                detail: "database is locked".to_string(),
            }
            .to_string(),
            "failed to load branch 'main': database is locked",
        );
        assert_eq!(
            CheckoutError::BranchStoreCorrupt {
                context: "resolve branch 'feature'".to_string(),
                detail: "ref points to non-commit object".to_string(),
            }
            .to_string(),
            "failed to resolve branch 'feature': ref points to non-commit object",
        );
        assert_eq!(
            CheckoutError::RemoteHeadMissing.to_string(),
            "checkout remote branch left HEAD without a commit",
        );
        assert_eq!(
            CheckoutError::UnbornHead.to_string(),
            "You are on a branch yet to be born",
        );
        let proxy_err = CliError::failure("remote not configured")
            .with_stable_code(StableErrorCode::NetworkUnavailable);
        assert_eq!(
            CheckoutError::RemoteSyncFailed {
                stage: "pull from remote",
                source: Box::new(proxy_err),
            }
            .to_string(),
            "failed to pull from remote during remote branch checkout: remote not configured",
        );
        assert_eq!(
            CheckoutError::RollbackConflict {
                source: Box::new(CheckoutError::BranchNotFound("feature".to_string())),
                rollback_conflicts: vec![
                    "cannot restore HEAD to branch 'main' because it is now checked out at worktree 'wt1'"
                        .to_string(),
                ],
            }
            .to_string(),
            "branch 'feature' not found; rollback conflict: cannot restore HEAD to branch 'main' because it is now checked out at worktree 'wt1'",
        );
    }

    #[test]
    fn checkout_error_maps_owned_variants_to_stable_codes() {
        let cases: Vec<(CheckoutError, StableErrorCode)> = vec![
            (
                CheckoutError::CheckingOutBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::CreatingBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::SwitchingToBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::BranchNotFound("feature".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::PathSpecNotMatched("nope".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::DirtyUnstaged,
                StableErrorCode::RepoStateInvalid,
            ),
            (
                CheckoutError::DirtyUncommitted,
                StableErrorCode::RepoStateInvalid,
            ),
            (
                CheckoutError::UntrackedOverwrite("a.txt".to_string()),
                StableErrorCode::ConflictOperationBlocked,
            ),
            (
                CheckoutError::BranchStoreRead {
                    context: "resolve branch".to_string(),
                    detail: "database is locked".to_string(),
                },
                StableErrorCode::IoReadFailed,
            ),
            (
                CheckoutError::BranchStoreCorrupt {
                    context: "resolve branch".to_string(),
                    detail: "ref points to non-commit object".to_string(),
                },
                StableErrorCode::RepoCorrupt,
            ),
            (
                CheckoutError::RemoteHeadMissing,
                StableErrorCode::RepoStateInvalid,
            ),
            (CheckoutError::UnbornHead, StableErrorCode::RepoStateInvalid),
            (
                CheckoutError::RollbackConflict {
                    source: Box::new(CheckoutError::BranchNotFound("feature".to_string())),
                    rollback_conflicts: vec!["branch claimed by wt1".to_string()],
                },
                StableErrorCode::ConflictOperationBlocked,
            ),
        ];

        for (err, expected) in cases {
            let cli: CliError = err.into();
            assert_eq!(cli.stable_code(), expected);
        }

        let rollback_cli = CliError::from(CheckoutError::RollbackConflict {
            source: Box::new(CheckoutError::DelegatedCli(CliError::fatal(
                "failed to restore file",
            ))),
            rollback_conflicts: vec![
                "cannot restore HEAD to branch 'main'".to_string(),
                "cannot delete newly created branch 'feat'".to_string(),
            ],
        });
        assert_eq!(
            rollback_cli.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            rollback_cli.message().contains("failed to restore file")
                && rollback_cli.message().contains("rollback conflict:")
                && rollback_cli
                    .message()
                    .contains("cannot restore HEAD to branch 'main'"),
            "unexpected rollback conflict CliError message: {}",
            rollback_cli.message()
        );
        assert!(
            rollback_cli.details().contains_key("rollback_conflicts"),
            "RollbackConflict CliError must expose structured rollback_conflicts detail"
        );
    }

    #[test]
    fn checkout_branch_create_maps_checked_out_elsewhere_before_io_fallback() {
        let checked_out = CliError::from(CheckoutError::BranchCreate {
            branch: "topic".to_string(),
            detail: BranchStoreError::CheckedOutElsewhere {
                name: "topic".to_string(),
                worktree: "wt1".to_string(),
            }
            .to_string(),
        });
        assert_eq!(
            checked_out.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(checked_out.message().contains("checked out at worktree"));

        let io = CliError::from(CheckoutError::BranchCreate {
            branch: "topic".to_string(),
            detail: "database is locked".to_string(),
        });
        assert_eq!(io.stable_code(), StableErrorCode::IoWriteFailed);
    }

    #[test]
    fn checkout_remote_sync_failed_preserves_inner_stable_code() {
        let inner = CliError::fatal("upstream missing")
            .with_stable_code(StableErrorCode::NetworkUnavailable);
        let wrapped = CheckoutError::RemoteSyncFailed {
            stage: "set upstream",
            source: Box::new(inner),
        };
        let cli: CliError = wrapped.into();
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert!(
            cli.message()
                .contains("failed to set upstream during remote branch checkout"),
            "got: {}",
            cli.message()
        );
        assert!(
            cli.message().contains("upstream missing"),
            "got: {}",
            cli.message()
        );
    }

    #[test]
    fn checkout_args_parse_progress_track_and_pathspec_from_file() {
        let p = CheckoutArgs::try_parse_from(["checkout", "--progress", "."]).unwrap();
        assert_eq!(p.progress.as_deref(), Some("text"));
        assert!(!p.no_progress);
        assert_eq!(p.branch.as_deref(), Some("."));

        let np = CheckoutArgs::try_parse_from(["checkout", "--no-progress", "."]).unwrap();
        assert!(np.no_progress);
        assert_eq!(np.progress, None);
        assert_eq!(np.branch.as_deref(), Some("."));

        let bare_track =
            CheckoutArgs::try_parse_from(["checkout", "-b", "n9", "--track", "base"]).unwrap();
        assert_eq!(bare_track.track, Some(branch::BranchTrackMode::Direct));
        assert!(!bare_track.no_track);
        assert_eq!(bare_track.new_branch.as_deref(), Some("n9"));
        assert_eq!(bare_track.branch.as_deref(), Some("base"));

        let inherit_track =
            CheckoutArgs::try_parse_from(["checkout", "-b", "n1", "--track=inherit", "base"])
                .unwrap();
        assert_eq!(inherit_track.track, Some(branch::BranchTrackMode::Inherit));

        let no_track =
            CheckoutArgs::try_parse_from(["checkout", "--no-track", "-b", "n7", "lb"]).unwrap();
        assert!(no_track.no_track);
        assert_eq!(no_track.track, None);

        let bad_track =
            CheckoutArgs::try_parse_from(["checkout", "-b", "n8", "--track=bad", "base"]);
        assert!(bad_track.is_err());

        let pff = CheckoutArgs::try_parse_from([
            "checkout",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ])
        .unwrap();
        assert_eq!(pff.pathspec_from_file.as_deref(), Some("-"));
        assert!(pff.pathspec_file_nul);
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn create_and_switch_new_branch_rolls_back_tracking_config_when_switch_fails() {
        use tempfile::tempdir;

        use crate::{
            command::{add, commit},
            internal::config::ConfigKv,
            utils::test::{ChangeDirGuard, setup_with_new_libra_in},
        };

        let repo = tempdir().expect("isolated repository");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;

        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");
        ConfigKv::set("core.ignorecase", "false", false)
            .await
            .expect("disable core.ignorecase while creating colliding commit");

        // Commit 1 on initial branch (`main`).
        std::fs::write("base.txt", "base\n").expect("write base.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["base.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage base.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("base commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        let initial_branch = current_branch_result()
            .await
            .expect("resolve initial branch")
            .expect("attached initial branch");

        // Create branch `other` with case-colliding paths (`Foo.txt` and `foo.txt`).
        create_and_switch_new_branch("other", None, None, &OutputConfig::default())
            .await
            .expect("create and switch to other");
        #[cfg(windows)]
        {
            use git_internal::internal::{
                index::{Index, IndexEntry},
                object::blob::Blob,
            };

            let upper = Blob::from_content("upper\n");
            let lower = Blob::from_content("lower\n");
            crate::command::save_object(&upper, &upper.id).expect("save Foo.txt blob");
            crate::command::save_object(&lower, &lower.id).expect("save foo.txt blob");
            let index_path = crate::utils::path::index();
            let mut index = Index::load(&index_path).expect("load colliding index");
            let mut upper_entry =
                IndexEntry::new_from_blob("Foo.txt".to_string(), upper.id, upper.data.len() as u32);
            let mut lower_entry =
                IndexEntry::new_from_blob("foo.txt".to_string(), lower.id, lower.data.len() as u32);
            // These index-only paths are intentionally absent from the NTFS
            // worktree; skip-worktree keeps the subsequent switch clean.
            upper_entry.flags.skip_worktree = true;
            lower_entry.flags.skip_worktree = true;
            index.add(upper_entry);
            index.add(lower_entry);
            index.save(&index_path).expect("save colliding index");
        }
        #[cfg(not(windows))]
        {
            std::fs::write("Foo.txt", "upper\n").expect("write Foo.txt");
            std::fs::write("foo.txt", "lower\n").expect("write foo.txt");
            add::execute_safe(
                add::AddArgs {
                    pathspec: vec!["Foo.txt".to_string(), "foo.txt".to_string()],
                    ..Default::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect("stage colliding files");
        }
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("add case-colliding files".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit other");

        // Return to initial branch and enable `core.ignorecase = true` so
        // `switch_branch_with_output` fails in case-collision preflight BEFORE
        // moving HEAD (after `apply_planned_branch_upstream` has succeeded).
        switch_branch(&initial_branch)
            .await
            .expect("switch back to initial branch");
        ConfigKv::set("core.ignorecase", "true", false)
            .await
            .expect("enable core.ignorecase");

        let planned = branch::PlannedBranchUpstream {
            remote: ".".to_string(),
            merge: "other".to_string(),
            local: true,
            display: "other".to_string(),
        };
        let err = create_and_switch_new_branch(
            "feat",
            Some("other".to_string()),
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("switch preflight must fail on case-colliding target tree");
        let _ = err;

        assert_eq!(
            current_branch_result().await.expect("HEAD after rollback"),
            Some(initial_branch),
            "HEAD must stay on the original branch when switch fails"
        );
        assert!(
            Branch::find_branch_result("feat", None)
                .await
                .expect("query feat branch")
                .is_none(),
            "newly created branch ref must be deleted on rollback"
        );
        assert!(
            ConfigKv::get("branch.feat.remote")
                .await
                .expect("query branch.feat.remote")
                .is_none(),
            "branch.feat.remote must not be left orphaned after rollback"
        );
        assert!(
            ConfigKv::get("branch.feat.merge")
                .await
                .expect("query branch.feat.merge")
                .is_none(),
            "branch.feat.merge must not be left orphaned after rollback"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn post_switch_restore_failure_rolls_back_head_ref_and_upstream() {
        use tempfile::tempdir;

        use crate::{
            command::{add, calc_file_blob_hash, commit},
            internal::config::ConfigKv,
            utils::test::{ChangeDirGuard, setup_with_new_libra_in},
        };

        let repo = tempdir().expect("isolated repository");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;

        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        // Commit 1 on initial branch (`main`).
        std::fs::write("base.txt", "base\n").expect("write base.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["base.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage base.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("base commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        let initial_branch = current_branch_result()
            .await
            .expect("resolve initial branch")
            .expect("attached initial branch");
        let base_commit = Head::current_commit_result()
            .await
            .expect("resolve base commit")
            .expect("base commit oid");

        // Commit 2 on branch `other` adds `extra.txt`.
        create_and_switch_new_branch("other", None, None, &OutputConfig::default())
            .await
            .expect("create and switch to other");
        std::fs::write("extra.txt", "extra content for restore failure\n")
            .expect("write extra.txt");
        let extra_blob_oid =
            calc_file_blob_hash(std::path::Path::new("extra.txt")).expect("hash extra.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["extra.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage extra.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("add extra.txt".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit other");
        let other_commit = Head::current_commit_result()
            .await
            .expect("resolve other commit")
            .expect("other commit oid");

        // Return to initial branch and remove the loose blob object for
        // `extra.txt`. Preflights only inspect Commit + Tree objects, so
        // `switch::checkout_to_branch` publishes HEAD at `switch.rs:2710`
        // before `restore_to_commit` fails trying to materialize `extra.txt`.
        switch_branch(&initial_branch)
            .await
            .expect("switch back to initial branch");
        let extra_hex = extra_blob_oid.to_string();
        let blob_path = repo
            .path()
            .join(".libra")
            .join("objects")
            .join(&extra_hex[..2])
            .join(&extra_hex[2..]);
        std::fs::remove_file(&blob_path).expect("remove loose blob object for extra.txt");

        let planned = branch::PlannedBranchUpstream {
            remote: ".".to_string(),
            merge: "other".to_string(),
            local: true,
            display: "other".to_string(),
        };

        // 1. `create_and_switch_new_branch` (`-b`) from attached branch.
        let err = create_and_switch_new_branch(
            "feat-b",
            Some("other".to_string()),
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("post-HEAD restore failure must fail checkout -b");
        assert!(
            err.to_string().contains("failed to read object"),
            "expected post-switch restore object read error, got: {err}"
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == &initial_branch),
            "HEAD must be rolled back to initial branch after checkout -b restore failure"
        );
        assert!(
            Branch::find_branch_result("feat-b", None)
                .await
                .expect("query feat-b")
                .is_none(),
            "newly created branch feat-b must be deleted after post-switch rollback"
        );
        assert!(
            ConfigKv::get("branch.feat-b.remote")
                .await
                .expect("query branch.feat-b.remote")
                .is_none(),
            "branch.feat-b.remote must be rolled back"
        );
        assert!(
            ConfigKv::get("branch.feat-b.merge")
                .await
                .expect("query branch.feat-b.merge")
                .is_none(),
            "branch.feat-b.merge must be rolled back"
        );

        // 2. `reset_and_switch_branch` (`-B`) for a brand-new branch from attached branch.
        let err = reset_and_switch_branch(
            "feat-big-b-new",
            other_commit,
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("post-HEAD restore failure must fail checkout -B for new branch");
        assert!(
            err.to_string().contains("failed to read object"),
            "expected restore object read error, got: {err}"
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == &initial_branch),
            "HEAD must be rolled back to initial branch after checkout -B new failure"
        );
        assert!(
            Branch::find_branch_result("feat-big-b-new", None)
                .await
                .expect("query feat-big-b-new")
                .is_none(),
            "newly created branch feat-big-b-new must be deleted on rollback"
        );
        assert!(
            ConfigKv::get("branch.feat-big-b-new.remote")
                .await
                .expect("query remote")
                .is_none()
                && ConfigKv::get("branch.feat-big-b-new.merge")
                    .await
                    .expect("query merge")
                    .is_none(),
            "tracking config for feat-big-b-new must be rolled back"
        );

        // 3. `reset_and_switch_branch` (`-B`) for an existing branch with prior tip & upstream.
        Branch::update_branch("existing", &base_commit.to_string(), None)
            .await
            .expect("seed existing branch at base_commit");
        ConfigKv::set("branch.existing.remote", "origin", false)
            .await
            .expect("seed branch.existing.remote");
        ConfigKv::set("branch.existing.merge", "refs/heads/old-upstream", false)
            .await
            .expect("seed branch.existing.merge");

        let err = reset_and_switch_branch(
            "existing",
            other_commit,
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("post-HEAD restore failure must fail checkout -B for existing branch");
        assert!(
            err.to_string().contains("failed to read object"),
            "expected restore object read error, got: {err}"
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == &initial_branch),
            "HEAD must be rolled back to initial branch after checkout -B existing failure"
        );
        assert_eq!(
            Branch::find_branch_result("existing", None)
                .await
                .expect("query existing")
                .expect("existing branch must still exist")
                .commit,
            base_commit,
            "existing branch tip must be restored to prior commit on rollback"
        );
        assert_eq!(
            ConfigKv::get("branch.existing.remote")
                .await
                .expect("query existing remote")
                .map(|entry| entry.value),
            Some("origin".to_string()),
            "existing branch remote tracking config must be restored"
        );
        assert_eq!(
            ConfigKv::get("branch.existing.merge")
                .await
                .expect("query existing merge")
                .map(|entry| entry.value),
            Some("refs/heads/old-upstream".to_string()),
            "existing branch merge tracking config must be restored"
        );

        // 4. Detached HEAD prior state for both `-b` and `-B`.
        Head::update_result(Head::Detached(base_commit), None)
            .await
            .expect("detach HEAD at base_commit");
        let err = create_and_switch_new_branch(
            "feat-detached",
            Some("other".to_string()),
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("checkout -b from detached HEAD must fail on restore error");
        assert!(err.to_string().contains("failed to read object"));
        assert!(
            matches!(Head::current_result().await, Ok(Head::Detached(oid)) if oid == base_commit),
            "detached HEAD must be restored to base_commit after checkout -b failure"
        );
        assert!(
            Branch::find_branch_result("feat-detached", None)
                .await
                .expect("query feat-detached")
                .is_none()
        );
        assert!(
            ConfigKv::get("branch.feat-detached.remote")
                .await
                .expect("query remote")
                .is_none()
        );

        let err = reset_and_switch_branch(
            "existing",
            other_commit,
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("checkout -B from detached HEAD must fail on restore error");
        assert!(err.to_string().contains("failed to read object"));
        assert!(
            matches!(Head::current_result().await, Ok(Head::Detached(oid)) if oid == base_commit),
            "detached HEAD must be restored to base_commit after checkout -B failure"
        );
        assert_eq!(
            Branch::find_branch_result("existing", None)
                .await
                .expect("query existing")
                .expect("existing branch")
                .commit,
            base_commit
        );
        assert_eq!(
            ConfigKv::get("branch.existing.remote")
                .await
                .expect("query remote")
                .map(|entry| entry.value),
            Some("origin".to_string())
        );

        // 5. Unborn branch prior state for both `-b` and `-B`.
        Head::update_result(Head::Branch("unborn-branch".to_string()), None)
            .await
            .expect("point HEAD to unborn branch");
        assert!(
            Branch::find_branch_result("unborn-branch", None)
                .await
                .expect("query unborn")
                .is_none(),
            "precondition: unborn-branch has no ref row"
        );
        let err = create_and_switch_new_branch(
            "feat-unborn",
            Some("other".to_string()),
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("checkout -b from unborn HEAD must fail on restore error");
        assert!(err.to_string().contains("failed to read object"));
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "unborn-branch"),
            "HEAD must be restored back to unborn-branch after checkout -b failure"
        );
        assert!(
            Branch::find_branch_result("unborn-branch", None)
                .await
                .expect("query unborn after rollback")
                .is_none(),
            "unborn-branch must remain unborn"
        );
        assert!(
            Branch::find_branch_result("feat-unborn", None)
                .await
                .expect("query feat-unborn")
                .is_none()
        );
        assert!(
            ConfigKv::get("branch.feat-unborn.remote")
                .await
                .expect("query remote")
                .is_none()
        );

        let err = reset_and_switch_branch(
            "existing",
            other_commit,
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err("checkout -B from unborn HEAD must fail on restore error");
        assert!(err.to_string().contains("failed to read object"));
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "unborn-branch"),
            "HEAD must be restored back to unborn-branch after checkout -B failure"
        );
        assert_eq!(
            Branch::find_branch_result("existing", None)
                .await
                .expect("query existing")
                .expect("existing branch")
                .commit,
            base_commit
        );

        // 6. Current-branch `-B` rollback (`previous_head == Head::Branch(branch_name)`):
        // real `reset_and_switch_branch` must attempt worktree restore (hitting
        // the missing blob), keep HEAD on `existing`, and revert both the moved
        // branch ref and upstream config.
        Head::update_result(Head::Branch("existing".to_string()), None)
            .await
            .expect("attach HEAD to existing");
        let err = reset_and_switch_branch(
            "existing",
            other_commit,
            Some(&planned),
            &OutputConfig::default(),
        )
        .await
        .expect_err(
            "same-branch checkout -B must invoke worktree restore and fail on missing blob",
        );
        assert!(
            err.to_string().contains("failed to read object"),
            "expected same-branch -B restore object read error, got: {err}"
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "existing"),
            "HEAD must remain on existing when rolling back same-branch -B"
        );
        assert_eq!(
            Branch::find_branch_result("existing", None)
                .await
                .expect("query existing after same-branch rollback")
                .expect("existing must still exist")
                .commit,
            base_commit,
            "same-branch -B rollback must restore branch ref to prior commit"
        );
        assert_eq!(
            ConfigKv::get("branch.existing.remote")
                .await
                .expect("query existing remote")
                .map(|entry| entry.value),
            Some("origin".to_string())
        );
        assert_eq!(
            ConfigKv::get("branch.existing.merge")
                .await
                .expect("query existing merge")
                .map(|entry| entry.value),
            Some("refs/heads/old-upstream".to_string())
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn rollback_enforces_worktree_branch_attachment_invariants() {
        use std::ffi::OsString;

        use tempfile::tempdir;

        use crate::{
            command::{
                add, commit,
                worktree::{self, WorktreeArgs},
            },
            internal::config::ConfigKv,
            utils::test::{ChangeDirGuard, setup_with_new_libra_in},
        };

        struct EnvVarGuard {
            key: &'static str,
            prev: Option<OsString>,
        }
        impl EnvVarGuard {
            fn set(key: &'static str, val: &str) -> Self {
                let prev = std::env::var_os(key);
                // SAFETY: serialized with `#[serial_test::serial(cwd, env)]`.
                unsafe {
                    std::env::set_var(key, val);
                }
                Self { key, prev }
            }
        }
        impl Drop for EnvVarGuard {
            fn drop(&mut self) {
                // SAFETY: serialized with `#[serial_test::serial(cwd, env)]`.
                unsafe {
                    match &self.prev {
                        Some(val) => std::env::set_var(self.key, val),
                        None => std::env::remove_var(self.key),
                    }
                }
            }
        }

        struct LockDirCleanup(std::path::PathBuf);
        impl Drop for LockDirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = tempdir().expect("isolated repository parent");
        let main_dir = tmp.path().join("main-repo");
        std::fs::create_dir_all(&main_dir).expect("create main repo dir");
        let _guard = ChangeDirGuard::new(&main_dir);
        setup_with_new_libra_in(&main_dir).await;

        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        // Commit 1 on initial branch (`main`).
        std::fs::write("base.txt", "base\n").expect("write base.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["base.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage base.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("base commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        let initial_branch = current_branch_result()
            .await
            .expect("resolve initial branch")
            .expect("attached initial branch");
        let base_commit = Head::current_commit_result()
            .await
            .expect("resolve base commit")
            .expect("base commit oid");

        // Commit 2 on branch `other` so we have a distinct commit hash.
        create_and_switch_new_branch("other", None, None, &OutputConfig::default())
            .await
            .expect("create other");
        std::fs::write("other.txt", "other\n").expect("write other.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["other.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage other.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("other commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit other");
        let other_commit = Head::current_commit_result()
            .await
            .expect("resolve other commit")
            .expect("other commit oid");
        assert_ne!(base_commit, other_commit);

        switch_branch(&initial_branch)
            .await
            .expect("switch back to initial branch");

        // Create a linked worktree (`wt1`) initially detached.
        let wt1_path = tmp.path().join("wt1");
        worktree::execute_safe(
            WorktreeArgs::try_parse_from([
                "worktree",
                "add",
                "wt1",
                "--path",
                wt1_path.to_string_lossy().as_ref(),
                "--detach",
            ])
            .expect("parse worktree add"),
            &OutputConfig::default(),
        )
        .await
        .expect("create linked worktree wt1");

        // 1. Prior branch claimed by another worktree before rollback runs:
        // Main worktree moved HEAD from `initial_branch` to newly created `feat-b`.
        // Before rollback runs, `wt1` claims `initial_branch`.
        Branch::update_branch("feat-b", &base_commit.to_string(), None)
            .await
            .expect("create feat-b");
        Head::update_result(Head::Branch("feat-b".to_string()), None)
            .await
            .expect("move main HEAD to feat-b");
        {
            let _wt1_cwd = ChangeDirGuard::new(&wt1_path);
            switch_branch(&initial_branch)
                .await
                .expect("wt1 claims initial_branch after main worktree released it");
        }

        let report = rollback_branch_mutation(
            &Head::Branch(initial_branch.clone()),
            "feat-b",
            None,
            None,
            true,
        )
        .await;
        assert!(
            !report.head_restored,
            "rollback must not report HEAD restored when prior branch is claimed by wt1"
        );
        assert!(
            report.conflicts.iter().any(|msg| {
                msg.contains(&initial_branch) && msg.contains("wt1") && msg.contains("restore HEAD")
            }),
            "expected HEAD rollback conflict mentioning prior branch and wt1, got: {:?}",
            report.conflicts
        );
        assert!(
            report
                .conflicts
                .iter()
                .any(|msg| msg.contains("cannot delete newly created branch 'feat-b'")),
            "expected conflict noting feat-b was preserved, got: {:?}",
            report.conflicts
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "feat-b"),
            "main worktree must NOT double-attach to prior branch owned by wt1"
        );
        assert!(
            Branch::find_branch_result("feat-b", None)
                .await
                .expect("query feat-b")
                .is_some(),
            "feat-b must not be deleted while main worktree HEAD still points to it"
        );

        let wrapped = attach_rollback_conflict(
            CheckoutError::DelegatedCli(CliError::fatal("restore failed")),
            report,
        );
        let cli_err = CliError::from(wrapped);
        assert_eq!(
            cli_err.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            cli_err.message().contains("rollback conflict:"),
            "returned CliError must surface rollback conflict, got: {}",
            cli_err.message()
        );

        // Standalone `rollback_head_to_previous` must likewise refuse and report conflict.
        let head_report =
            rollback_head_to_previous(&Head::Branch(initial_branch.clone()), "feat-b").await;
        assert!(!head_report.head_restored);
        assert!(
            head_report
                .conflicts
                .iter()
                .any(|msg| msg.contains(&initial_branch) && msg.contains("wt1")),
            "expected standalone HEAD rollback conflict, got: {:?}",
            head_report.conflicts
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "feat-b"),
            "standalone HEAD rollback must not double-attach initial_branch"
        );

        // Detach wt1 and return main worktree to `initial_branch`.
        {
            let _wt1_cwd = ChangeDirGuard::new(&wt1_path);
            Head::update_result(Head::Detached(base_commit), None)
                .await
                .expect("detach wt1");
        }
        Head::update_result(Head::Branch(initial_branch.clone()), None)
            .await
            .expect("return main worktree to initial_branch");

        // 2. Newly created `-b` branch claimed by another worktree before rollback deletes it.
        Branch::update_branch("claimed-new", &base_commit.to_string(), None)
            .await
            .expect("create claimed-new");
        {
            let _wt1_cwd = ChangeDirGuard::new(&wt1_path);
            switch_branch("claimed-new")
                .await
                .expect("wt1 claims newly created branch claimed-new");
        }
        let report = rollback_branch_mutation(
            &Head::Branch(initial_branch.clone()),
            "claimed-new",
            None,
            None,
            true,
        )
        .await;
        assert!(report.head_restored);
        assert!(
            report.conflicts.iter().any(|msg| {
                msg.contains("cannot delete newly created branch 'claimed-new'")
                    && msg.contains("wt1")
            }),
            "expected rollback conflict refusing to delete claimed-new, got: {:?}",
            report.conflicts
        );
        assert!(
            Branch::find_branch_result("claimed-new", None)
                .await
                .expect("query claimed-new")
                .is_some(),
            "claimed-new must NOT be deleted while wt1 has it checked out"
        );

        // 3. Existing `-B` branch claimed by another worktree before rollback restores its tip.
        Branch::update_branch("claimed-existing", &other_commit.to_string(), None)
            .await
            .expect("seed claimed-existing at other_commit");
        {
            let _wt1_cwd = ChangeDirGuard::new(&wt1_path);
            Head::update_result(Head::Detached(base_commit), None)
                .await
                .expect("detach wt1 before switching");
            switch_branch("claimed-existing")
                .await
                .expect("wt1 claims claimed-existing");
        }
        let report = rollback_branch_mutation(
            &Head::Branch(initial_branch.clone()),
            "claimed-existing",
            Some(base_commit),
            None,
            true,
        )
        .await;
        assert!(report.head_restored);
        assert!(
            report.conflicts.iter().any(|msg| {
                msg.contains("cannot restore branch 'claimed-existing'") && msg.contains("wt1")
            }),
            "expected rollback conflict refusing to mutate claimed-existing, got: {:?}",
            report.conflicts
        );
        assert_eq!(
            Branch::find_branch_result("claimed-existing", None)
                .await
                .expect("query claimed-existing")
                .expect("claimed-existing must still exist")
                .commit,
            other_commit,
            "claimed-existing must NOT be mutated while wt1 has it checked out"
        );

        // Detach wt1 so all branches are free for fail-closed lock/probe checks.
        {
            let _wt1_cwd = ChangeDirGuard::new(&wt1_path);
            Head::update_result(Head::Detached(base_commit), None)
                .await
                .expect("detach wt1");
        }

        // 4. Branch-attach lock acquisition failure must FAIL CLOSED.
        Head::update_result(Head::Branch("feat-b".to_string()), None)
            .await
            .expect("move main HEAD to feat-b");
        let lock_path = main_dir.join(".libra").join("branch-attach.lock");
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir_all(&lock_path).expect("replace lock file with directory");
        {
            let _cleanup = LockDirCleanup(lock_path.clone());
            let head_report =
                rollback_head_to_previous(&Head::Branch(initial_branch.clone()), "feat-b").await;
            assert!(!head_report.head_restored);
            assert!(
                head_report
                    .conflicts
                    .iter()
                    .any(|msg| msg.contains("branch-attach lock")),
                "lock failure must report rollback conflict, got: {:?}",
                head_report.conflicts
            );
            assert!(
                matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "feat-b"),
                "HEAD rollback must fail closed when branch-attach lock cannot be acquired"
            );

            let branch_report = rollback_branch_mutation(
                &Head::Branch(initial_branch.clone()),
                "feat-b",
                None,
                None,
                true,
            )
            .await;
            assert!(!branch_report.head_restored);
            assert!(
                branch_report
                    .conflicts
                    .iter()
                    .any(|msg| msg.contains("branch-attach lock")),
                "branch rollback must report lock failure conflict, got: {:?}",
                branch_report.conflicts
            );
            assert!(
                matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "feat-b"),
                "branch rollback must fail closed without mutating HEAD on lock failure"
            );
            assert!(
                Branch::find_branch_result("feat-b", None)
                    .await
                    .expect("query feat-b after lock failure")
                    .is_some(),
                "branch rollback must fail closed without deleting feat-b on lock failure"
            );
        }

        // 5. Branch-attach probe failure must FAIL CLOSED.
        {
            let _fault = EnvVarGuard::set("LIBRA_TEST_FAULT", "branch-attach-probe");
            let head_probe_report = rollback_branch_mutation(
                &Head::Branch(initial_branch.clone()),
                "feat-b",
                None,
                None,
                true,
            )
            .await;
            assert!(!head_probe_report.head_restored);
            assert!(
                head_probe_report.conflicts.iter().any(|msg| {
                    msg.contains(&format!(
                        "cannot verify whether branch '{initial_branch}' is checked out"
                    ))
                }),
                "probe failure during HEAD rollback must report conflict, got: {:?}",
                head_probe_report.conflicts
            );
            assert!(
                matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == "feat-b"),
                "HEAD rollback must fail closed when branch-attach probe fails"
            );
            assert!(
                Branch::find_branch_result("feat-b", None)
                    .await
                    .expect("query feat-b after probe failure")
                    .is_some(),
                "feat-b must not be deleted when HEAD probe fails"
            );
        }

        // Return HEAD to `initial_branch` and verify delete probe failure fails closed too.
        Head::update_result(Head::Branch(initial_branch.clone()), None)
            .await
            .expect("return main HEAD to initial_branch");
        {
            let _fault = EnvVarGuard::set("LIBRA_TEST_FAULT", "branch-attach-probe");
            let delete_probe_report = rollback_branch_mutation(
                &Head::Branch(initial_branch.clone()),
                "feat-b",
                None,
                None,
                true,
            )
            .await;
            assert!(delete_probe_report.head_restored);
            assert!(
                delete_probe_report.conflicts.iter().any(|msg| {
                    msg.contains(
                        "cannot verify whether newly created branch 'feat-b' is checked out",
                    )
                }),
                "probe failure during branch delete must report conflict, got: {:?}",
                delete_probe_report.conflicts
            );
            assert!(
                Branch::find_branch_result("feat-b", None)
                    .await
                    .expect("query feat-b after delete probe failure")
                    .is_some(),
                "feat-b must not be deleted when delete attachment probe fails"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn upstream_config_rollback_failures_produce_rollback_conflict() {
        use tempfile::tempdir;

        use crate::{
            command::{add, commit},
            internal::config::{ConfigKv, ConfigKvEntry},
            utils::test::{ChangeDirGuard, setup_with_new_libra_in},
        };

        let make_entry = |key: &str, value: &str| ConfigKvEntry {
            key: key.to_string(),
            value: value.to_string(),
            encrypted: false,
        };

        let prior_non_empty = BranchUpstreamSnapshot {
            remote: vec![make_entry("branch.feat.remote", "origin")],
            merge: vec![make_entry("branch.feat.merge", "refs/heads/prior")],
        };
        let current_changed = BranchUpstreamSnapshot {
            remote: vec![make_entry("branch.feat.remote", ".")],
            merge: vec![make_entry("branch.feat.merge", "refs/heads/other")],
        };

        // 1. `set` failure on 1-to-1 restore must be recorded (never silently clean).
        let set_conflicts = restore_branch_upstream_config_with(
            "feat",
            &prior_non_empty,
            |_| {
                let current = BranchUpstreamSnapshot {
                    remote: current_changed.remote.clone(),
                    merge: current_changed.merge.clone(),
                };
                async move { Ok(current) }
            },
            |key, _, _| async move { Err(format!("injected set failure for {key}")) },
            |_| async move { Ok(()) },
            |_, _, _| async move { Ok(()) },
        )
        .await;
        assert_eq!(
            set_conflicts.len(),
            2,
            "expected remote + merge set conflicts: {set_conflicts:?}"
        );
        assert!(
            set_conflicts
                .iter()
                .any(|m| m.contains("branch.feat.remote") && m.contains("injected set failure"))
        );
        assert!(
            set_conflicts
                .iter()
                .any(|m| m.contains("branch.feat.merge") && m.contains("injected set failure"))
        );

        // 2. `unset_all` and `add` failures must both be recorded.
        let prior_multi = BranchUpstreamSnapshot {
            remote: vec![],
            merge: vec![
                make_entry("branch.feat.merge", "refs/heads/a"),
                make_entry("branch.feat.merge", "refs/heads/b"),
            ],
        };
        let unset_add_conflicts = restore_branch_upstream_config_with(
            "feat",
            &prior_multi,
            |_| {
                let current = BranchUpstreamSnapshot {
                    remote: vec![make_entry("branch.feat.remote", ".")],
                    merge: vec![make_entry("branch.feat.merge", "refs/heads/other")],
                };
                async move { Ok(current) }
            },
            |_, _, _| async move { Ok(()) },
            |key| async move { Err(format!("injected unset_all failure for {key}")) },
            |key, val, _| async move { Err(format!("injected add failure for {key}={val}")) },
        )
        .await;
        assert!(
            unset_add_conflicts
                .iter()
                .any(|m| m.contains("branch.feat.remote")
                    && m.contains("injected unset_all failure")),
            "unset_all failure must be recorded, got: {unset_add_conflicts:?}"
        );
        assert!(
            unset_add_conflicts
                .iter()
                .any(|m| m.contains("branch.feat.merge") && m.contains("injected add failure")),
            "add failure must be recorded, got: {unset_add_conflicts:?}"
        );

        // 3. Current-config read failure with NON-EMPTY prior must record the read
        //    failure AND attempt best-effort restore (recording any write errors too).
        let read_fail_conflicts = restore_branch_upstream_config_with(
            "feat",
            &prior_non_empty,
            |_| async move { Err("injected config read failure".to_string()) },
            |_, _, _| async move { Ok(()) },
            |key| async move { Err(format!("injected blind unset failure for {key}")) },
            |key, _, _| async move { Err(format!("injected blind add failure for {key}")) },
        )
        .await;
        assert!(
            read_fail_conflicts
                .iter()
                .any(|m| m.contains("failed to read current upstream config")
                    && m.contains("injected config read failure")),
            "read failure must be recorded in rollback conflicts, got: {read_fail_conflicts:?}"
        );
        assert!(
            read_fail_conflicts
                .iter()
                .any(|m| m.contains("injected blind unset failure")),
            "blind unset failure after read failure must be recorded, got: {read_fail_conflicts:?}"
        );
        assert!(
            read_fail_conflicts
                .iter()
                .any(|m| m.contains("injected blind add failure")),
            "blind add failure for non-empty prior after read failure must be recorded, got: {read_fail_conflicts:?}"
        );

        // Even if blind writes succeed, the read failure itself keeps the report non-clean.
        let read_only_fail_conflicts = restore_branch_upstream_config_with(
            "feat",
            &prior_non_empty,
            |_| async move { Err("injected config read failure".to_string()) },
            |_, _, _| async move { Ok(()) },
            |_| async move { Ok(()) },
            |_, _, _| async move { Ok(()) },
        )
        .await;
        assert_eq!(read_only_fail_conflicts.len(), 1);
        let wrapped = attach_rollback_conflict(
            CheckoutError::DelegatedCli(CliError::fatal("restore failed")),
            RollbackReport {
                head_restored: true,
                conflicts: read_only_fail_conflicts,
            },
        );
        assert!(matches!(wrapped, CheckoutError::RollbackConflict { .. }));
        let cli_err = CliError::from(wrapped);
        assert_eq!(
            cli_err.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(cli_err.details().contains_key("rollback_conflicts"));

        // 4. End-to-end `rollback_branch_mutation` in a real repository (works on
        //    both SQLite and Redb): a failing upstream-config write during rollback
        //    must populate `RollbackReport.conflicts` and yield `RollbackConflict`.
        let repo = tempdir().expect("isolated repository");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;
        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");
        std::fs::write("base.txt", "base\n").expect("write base.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["base.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage base.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("base".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");
        let initial_branch = current_branch_result()
            .await
            .expect("resolve initial branch")
            .expect("attached initial branch");
        let base_commit = Head::current_commit_result()
            .await
            .expect("resolve base commit")
            .expect("base commit");

        // Mixed plaintext + encrypted entries for the same key trigger a real
        // `ConfigKv::add` rejection on both SQLite and Redb during rollback.
        let invalid_prior = BranchUpstreamSnapshot {
            remote: vec![
                ConfigKvEntry {
                    key: "branch.feat-cfg.remote".to_string(),
                    value: "origin".to_string(),
                    encrypted: false,
                },
                ConfigKvEntry {
                    key: "branch.feat-cfg.remote".to_string(),
                    value: "upstream".to_string(),
                    encrypted: true,
                },
            ],
            merge: vec![],
        };
        // Fast path (`!ref_mutated`, HEAD already matches previous_head):
        let fast_report = rollback_branch_mutation(
            &Head::Branch(initial_branch.clone()),
            "feat-cfg",
            None,
            Some(&invalid_prior),
            false,
        )
        .await;
        assert!(
            !fast_report.is_clean(),
            "fast-path rollback must surface upstream config failure in conflicts"
        );
        assert!(
            fast_report
                .conflicts
                .iter()
                .any(|m| m.contains("branch.feat-cfg.remote") && m.contains("mix encrypted")),
            "expected config rollback conflict detail, got: {:?}",
            fast_report.conflicts
        );
        let fast_wrapped = attach_rollback_conflict(
            CheckoutError::DelegatedCli(CliError::fatal("upstream apply failed")),
            fast_report,
        );
        assert!(matches!(
            fast_wrapped,
            CheckoutError::RollbackConflict { .. }
        ));

        // Full locked path (`ref_mutated == true`):
        Branch::update_branch("feat-cfg", &base_commit.to_string(), None)
            .await
            .expect("create feat-cfg");
        let full_report = rollback_branch_mutation(
            &Head::Branch(initial_branch),
            "feat-cfg",
            None,
            Some(&invalid_prior),
            true,
        )
        .await;
        assert!(
            !full_report.is_clean(),
            "full rollback must surface upstream config failure in conflicts"
        );
        assert!(
            full_report
                .conflicts
                .iter()
                .any(|m| m.contains("branch.feat-cfg.remote") && m.contains("mix encrypted")),
            "expected config rollback conflict detail, got: {:?}",
            full_report.conflicts
        );
        let full_wrapped = attach_rollback_conflict(
            CheckoutError::DelegatedCli(CliError::fatal("restore failed")),
            full_report,
        );
        assert!(matches!(
            full_wrapped,
            CheckoutError::RollbackConflict { .. }
        ));

        // Real read + blind write failure when repository storage is unreachable:
        let non_repo = tempdir().expect("non-repo dir");
        let _non_repo_guard = ChangeDirGuard::new(non_repo.path());
        let outside_conflicts = restore_branch_upstream_config("feat-cfg", &prior_non_empty).await;
        assert!(
            outside_conflicts
                .iter()
                .any(|m| m.contains("failed to read current upstream config")),
            "real read failure outside repo must produce conflict, got: {outside_conflicts:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn checkout_create_and_reset_coordinate_under_branch_attach_lock() {
        use std::{ffi::OsString, time::Duration};

        use tempfile::tempdir;

        use crate::{
            command::{
                add, commit,
                worktree::{self, WorktreeArgs},
            },
            internal::{config::ConfigKv, worktree_scope::WorktreeScope},
            storage::{StorageBackendKind, runtime},
            utils::test::{ChangeDirGuard, setup_with_new_libra_in},
        };

        async fn update_linked_worktree_head(wt_name: &str, head: Head) {
            let scope = WorktreeScope::Linked(wt_name.to_string());
            match runtime::detect_current_repo_backend().expect("detect backend") {
                StorageBackendKind::Sqlite => {
                    let db = crate::internal::db::get_db_conn_instance().await;
                    let txn = crate::internal::db::begin_write_transaction(&db)
                        .await
                        .expect("begin write txn");
                    Head::update_for_scope_result_with_conn(&txn, head, None, &scope)
                        .await
                        .expect("update linked worktree HEAD on sqlite");
                    txn.commit().await.expect("commit linked worktree HEAD");
                }
                StorageBackendKind::Redb => {
                    let store = runtime::open_current_git_store_read_write()
                        .await
                        .expect("open redb git store");
                    Head::update_for_scope_result_with_store(store.as_ref(), head, None, &scope)
                        .await
                        .expect("update linked worktree HEAD on redb");
                }
            }
        }

        struct EnvVarGuard {
            key: &'static str,
            prev: Option<OsString>,
        }
        impl EnvVarGuard {
            fn set(key: &'static str, val: &str) -> Self {
                let prev = std::env::var_os(key);
                // SAFETY: serialized with `#[serial_test::serial(cwd, env)]`.
                unsafe {
                    std::env::set_var(key, val);
                }
                Self { key, prev }
            }
        }
        impl Drop for EnvVarGuard {
            fn drop(&mut self) {
                // SAFETY: serialized with `#[serial_test::serial(cwd, env)]`.
                unsafe {
                    match &self.prev {
                        Some(val) => std::env::set_var(self.key, val),
                        None => std::env::remove_var(self.key),
                    }
                }
            }
        }

        struct LockDirCleanup(std::path::PathBuf);
        impl Drop for LockDirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = tempdir().expect("isolated repository parent");
        let main_dir = tmp.path().join("main-repo");
        std::fs::create_dir_all(&main_dir).expect("create main repo dir");
        let _guard = ChangeDirGuard::new(&main_dir);
        setup_with_new_libra_in(&main_dir).await;

        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        // Commit 1 on initial branch.
        std::fs::write("base.txt", "base\n").expect("write base.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["base.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage base.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("base commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        let initial_branch = current_branch_result()
            .await
            .expect("resolve initial branch")
            .expect("attached initial branch");
        let base_commit = Head::current_commit_result()
            .await
            .expect("resolve base commit")
            .expect("base commit oid");

        // Commit 2 on `other` so we have a distinct commit hash.
        create_and_switch_new_branch("other", None, None, &OutputConfig::default())
            .await
            .expect("create other");
        std::fs::write("other.txt", "other\n").expect("write other.txt");
        add::execute_safe(
            add::AddArgs {
                pathspec: vec!["other.txt".to_string()],
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("stage other.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("other commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit other");
        let other_commit = Head::current_commit_result()
            .await
            .expect("resolve other commit")
            .expect("other commit oid");
        assert_ne!(base_commit, other_commit);

        switch_branch(&initial_branch)
            .await
            .expect("switch back to initial branch");
        Branch::update_branch("feature", &base_commit.to_string(), None)
            .await
            .expect("seed feature at base_commit");

        // Create a linked worktree (`wt1`) initially detached.
        let wt1_path = tmp.path().join("wt1");
        worktree::execute_safe(
            WorktreeArgs::try_parse_from([
                "worktree",
                "add",
                "wt1",
                "--path",
                wt1_path.to_string_lossy().as_ref(),
                "--detach",
            ])
            .expect("parse worktree add"),
            &OutputConfig::default(),
        )
        .await
        .expect("create linked worktree wt1");

        let dot_libra = main_dir.join(".libra");

        // 1. Deterministic race proof (Finding #1): hold `branch-attach.lock` to
        //    simulate another worktree (`wt1`) mid-attach to `feature`. Start
        //    `reset_and_switch_branch("feature", other_commit)` concurrently; it
        //    MUST block on `branch-attach.lock` BEFORE updating `refs/heads/feature`,
        //    and once `wt1` finishes publishing HEAD and drops the lock, `-B` MUST
        //    fail with `ConflictOperationBlocked` leaving `feature` at `base_commit`.
        let held_lock = crate::utils::util::acquire_branch_attach_lock()
            .expect("acquire branch-attach lock to simulate concurrent attach");
        let reset_task = tokio::spawn(async move {
            reset_and_switch_branch("feature", other_commit, None, &OutputConfig::default()).await
        });

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !reset_task.is_finished(),
            "checkout -B must wait on branch-attach.lock rather than racing ahead"
        );
        assert_eq!(
            Branch::find_branch_result("feature", None)
                .await
                .expect("query feature while lock held")
                .expect("feature exists")
                .commit,
            base_commit,
            "checkout -B must NOT mutate refs/heads/feature while branch-attach.lock is held"
        );

        // Concurrent worktree finishes publishing HEAD -> feature under the lock.
        update_linked_worktree_head("wt1", Head::Branch("feature".to_string())).await;
        drop(held_lock);

        let race_err = reset_task
            .await
            .expect("join reset task")
            .expect_err("checkout -B must fail once wt1 attaches feature under lock");
        let race_cli = CliError::from(race_err);
        assert_eq!(
            race_cli.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            race_cli.message().contains("feature") && race_cli.message().contains("wt1"),
            "expected worktree conflict mentioning feature and wt1, got: {}",
            race_cli.message()
        );
        assert_eq!(
            Branch::find_branch_result("feature", None)
                .await
                .expect("query feature after conflict")
                .expect("feature exists")
                .commit,
            base_commit,
            "refs/heads/feature must remain at base_commit after losing lock race"
        );
        assert!(
            matches!(Head::current_result().await, Ok(Head::Branch(ref name)) if name == &initial_branch),
            "main worktree HEAD must stay on initial branch"
        );

        // 2. `checkout -b` must refuse creating a branch that is currently checked
        //    out as an unborn HEAD in another worktree.
        update_linked_worktree_head("wt1", Head::Branch("wt1-unborn".to_string())).await;
        let unborn_err = create_and_switch_new_branch(
            "wt1-unborn",
            Some(base_commit.to_string()),
            None,
            &OutputConfig::default(),
        )
        .await
        .expect_err("checkout -b must refuse branch owned as unborn HEAD by wt1");
        let unborn_cli = CliError::from(unborn_err);
        assert_eq!(
            unborn_cli.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            Branch::find_branch_result("wt1-unborn", None)
                .await
                .expect("query wt1-unborn")
                .is_none(),
            "wt1-unborn ref must not be created when wt1 owns it"
        );

        // Detach wt1 for fail-closed lock/probe checks.
        update_linked_worktree_head("wt1", Head::Detached(base_commit)).await;

        // 3. Branch-attach lock failure must fail closed for BOTH `-b` and `-B`.
        let lock_path = dot_libra.join("branch-attach.lock");
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir_all(&lock_path).expect("replace lock file with directory");
        {
            let _cleanup = LockDirCleanup(lock_path.clone());
            let err_b = create_and_switch_new_branch(
                "locked-new",
                Some(other_commit.to_string()),
                None,
                &OutputConfig::default(),
            )
            .await
            .expect_err("checkout -b must fail closed on branch-attach lock error");
            assert!(
                err_b.to_string().contains("branch-attach lock"),
                "unexpected lock error (-b): {err_b}"
            );
            assert!(
                Branch::find_branch_result("locked-new", None)
                    .await
                    .expect("query locked-new")
                    .is_none()
            );

            let err_big_b =
                reset_and_switch_branch("feature", other_commit, None, &OutputConfig::default())
                    .await
                    .expect_err("checkout -B must fail closed on branch-attach lock error");
            assert!(
                err_big_b.to_string().contains("branch-attach lock"),
                "unexpected lock error (-B): {err_big_b}"
            );
            assert_eq!(
                Branch::find_branch_result("feature", None)
                    .await
                    .expect("query feature")
                    .expect("feature exists")
                    .commit,
                base_commit
            );
        }

        // 4. Branch-attach probe failure must fail closed for `-b`, cross-branch `-B`,
        //    and same-branch `-B`.
        {
            let _fault = EnvVarGuard::set("LIBRA_TEST_FAULT", "branch-attach-probe");
            let err_b = create_and_switch_new_branch(
                "probe-new",
                Some(other_commit.to_string()),
                None,
                &OutputConfig::default(),
            )
            .await
            .expect_err("checkout -b must fail closed on probe error");
            assert!(err_b.to_string().contains("branch-attach probe"));
            assert!(
                Branch::find_branch_result("probe-new", None)
                    .await
                    .expect("query probe-new")
                    .is_none()
            );

            let err_cross_b =
                reset_and_switch_branch("feature", other_commit, None, &OutputConfig::default())
                    .await
                    .expect_err("cross-branch checkout -B must fail closed on probe error");
            assert!(err_cross_b.to_string().contains("branch-attach probe"));
            assert_eq!(
                Branch::find_branch_result("feature", None)
                    .await
                    .expect("query feature")
                    .expect("feature exists")
                    .commit,
                base_commit
            );

            let err_same_b = reset_and_switch_branch(
                &initial_branch,
                other_commit,
                None,
                &OutputConfig::default(),
            )
            .await
            .expect_err("same-branch checkout -B must fail closed on probe error");
            assert!(err_same_b.to_string().contains("branch-attach probe"));
            assert_eq!(
                Branch::find_branch_result(&initial_branch, None)
                    .await
                    .expect("query initial branch")
                    .expect("initial branch exists")
                    .commit,
                base_commit
            );
        }
    }

    #[test]
    fn checkout_merge_budget_enforces_per_file_and_aggregate_limits() {
        let mut budget = CheckoutMergeBudget::new(64, 100);
        let path = std::path::Path::new("a.txt");

        let err = budget
            .reserve(65, path, "local file")
            .expect_err("single file above per-file cap must be rejected");
        assert!(
            err.to_string().contains("per-file limit"),
            "unexpected error: {err}"
        );
        assert_eq!(budget.used_total_bytes, 0);

        budget
            .reserve(64, path, "local file")
            .expect("exact per-file limit must fit");
        assert_eq!(budget.remaining(), 36);
        assert_eq!(budget.max_allowed_for_next(), 36);

        let err = budget
            .reserve(37, std::path::Path::new("b.txt"), "target blob")
            .expect_err("aggregate overflow must fail closed");
        assert!(
            err.to_string().contains("aggregate byte limit"),
            "unexpected error: {err}"
        );
        assert_eq!(budget.used_total_bytes, 64);

        budget
            .reserve(36, std::path::Path::new("b.txt"), "target blob")
            .expect("exact remaining aggregate budget must fit");
        assert_eq!(budget.remaining(), 0);
        assert!(
            budget
                .reserve(1, std::path::Path::new("c.txt"), "merged output")
                .is_err()
        );
    }

    #[test]
    fn checkout_merge_blob_loads_charge_aggregate_budget() {
        use std::path::Path;

        use git_internal::internal::object::{blob::Blob, types::ObjectType};

        let storage_tmp = tempfile::tempdir().expect("objects tempdir");
        let storage = crate::utils::client_storage::ClientStorage::try_init(
            storage_tmp.path().join("objects"),
        )
        .expect("init client storage");

        let save_blob = |data: Vec<u8>| -> ObjectHash {
            let blob = Blob::from_content_bytes(data);
            storage
                .put(&blob.id, &blob.data, ObjectType::Blob)
                .expect("put blob");
            blob.id
        };

        let base_1 = save_blob(vec![b'a'; 40]);
        let target_1 = save_blob(vec![b'b'; 40]);
        let index_1 = save_blob(vec![b'c'; 40]);
        let base_2 = save_blob(vec![b'd'; 20]);
        let target_2 = save_blob(vec![b'e'; 1]);

        let mut budget = CheckoutMergeBudget::new(64, 100);

        let loaded_base_1 = load_blob_bytes_checked(
            &storage,
            &base_1,
            &mut budget,
            Path::new("d1.txt"),
            "base blob",
        )
        .expect("40-byte base blob must fit");
        assert_eq!(loaded_base_1.len(), 40);
        assert_eq!(budget.used_total_bytes, 40);

        let loaded_target_1 = load_blob_bytes_checked(
            &storage,
            &target_1,
            &mut budget,
            Path::new("d1.txt"),
            "target blob",
        )
        .expect("40-byte target blob must fit");
        assert_eq!(loaded_target_1.len(), 40);
        assert_eq!(budget.used_total_bytes, 80);

        // Next 40-byte index blob is well below max_file_bytes (64), yet pushes
        // cumulative blob reads to 120 > max_total_bytes (100): must fail closed
        // and leave used_total_bytes unchanged.
        let err = load_blob_bytes_checked(
            &storage,
            &index_1,
            &mut budget,
            Path::new("d1.txt"),
            "index blob",
        )
        .expect_err("cumulative blob reads exceeding aggregate limit must fail closed");
        assert!(
            err.to_string().contains("aggregate byte limit"),
            "unexpected aggregate error: {err}"
        );
        assert_eq!(budget.used_total_bytes, 80);

        let loaded_base_2 = load_blob_bytes_checked(
            &storage,
            &base_2,
            &mut budget,
            Path::new("d2.txt"),
            "base blob",
        )
        .expect("exact remaining 20-byte blob must fit");
        assert_eq!(loaded_base_2.len(), 20);
        assert_eq!(budget.used_total_bytes, 100);

        let err_tail = load_blob_bytes_checked(
            &storage,
            &target_2,
            &mut budget,
            Path::new("d2.txt"),
            "target blob",
        )
        .expect_err("1-byte blob over exhausted aggregate budget must fail closed");
        assert!(
            err_tail.to_string().contains("aggregate byte limit"),
            "unexpected tail error: {err_tail}"
        );
        assert_eq!(budget.used_total_bytes, 100);

        // Failed reads (missing object) must not leak reserved bytes.
        let mut clean_budget = CheckoutMergeBudget::new(64, 100);
        let missing_hash = Blob::from_content_bytes(b"never-stored".to_vec()).id;
        assert!(
            load_blob_bytes_checked(
                &storage,
                &missing_hash,
                &mut clean_budget,
                Path::new("missing.txt"),
                "base blob",
            )
            .is_err()
        );
        assert_eq!(clean_budget.used_total_bytes, 0);
    }

    #[test]
    fn checkout_merge_spool_spools_privately_and_cleans_up_on_drop() {
        let storage_tmp = tempfile::tempdir().expect("storage tempdir");
        let storage_dir = storage_tmp.path().to_path_buf();
        let spool_dir_path;
        {
            let mut spool = CheckoutMergeSpool::new(storage_dir.clone(), 32);
            let first = spool
                .store(vec![b'a'; 20])
                .expect("small payload stays inline");
            assert!(matches!(first, PendingPayload::Inline(ref v) if v.len() == 20));
            assert!(spool.spool_dir.is_none());

            let second = spool
                .store(vec![b'b'; 20])
                .expect("overflow payload spools to private temp dir");
            let (spool_file, len) = match second {
                PendingPayload::SpoolFile { path, len } => (path, len),
                _ => panic!("expected spooled payload"),
            };
            assert_eq!(len, 20);
            assert!(spool_file.is_file());
            assert_eq!(
                std::fs::read(&spool_file).expect("read spool"),
                vec![b'b'; 20]
            );

            let dir = spool.spool_dir.clone().expect("spool dir created");
            assert!(dir.starts_with(storage_dir.join("tmp")));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&dir)
                        .expect("stat spool dir")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700,
                    "spool directory must be 0o700"
                );
                assert_eq!(
                    std::fs::metadata(&spool_file)
                        .expect("stat spool file")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600,
                    "spool file must be 0o600"
                );
            }
            spool_dir_path = dir;
        }
        assert!(
            !spool_dir_path.exists(),
            "RAII Drop must delete spool directory '{}'",
            spool_dir_path.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkout_merge_nofollow_rejects_fifo_and_symlink_and_writes_atomically() {
        use std::{
            ffi::CString,
            io::Cursor,
            os::{
                fd::AsRawFd,
                unix::{ffi::OsStrExt, fs::PermissionsExt},
            },
            path::Path,
        };

        let workdir_tmp = tempfile::tempdir().expect("workdir tempdir");
        let outside_tmp = tempfile::tempdir().expect("outside tempdir");
        let workdir = workdir_tmp.path();
        let outside = outside_tmp.path();
        std::fs::write(outside.join("secret.txt"), b"EXTERNAL_SECRET\n").expect("write secret");

        let root_file = open_worktree_root_file(workdir).expect("open workdir root fd");
        let root_fd = root_file.as_raw_fd();

        // 1. FIFO local file must be rejected immediately without blocking.
        let fifo_path = workdir.join("pipe.txt");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("fifo CString");
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our test tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let mut budget = CheckoutMergeBudget::new(1024, 4096);
        let fifo_err = match read_worktree_local_entry_nofollow_bounded(
            root_fd,
            Path::new("pipe.txt"),
            &mut budget,
            false,
        ) {
            Ok(_) => panic!("FIFO must fail closed"),
            Err(err) => err,
        };
        assert!(
            fifo_err.to_string().contains("non-regular"),
            "unexpected FIFO error: {fifo_err}"
        );

        // 2. Swapped symlink leaf must never be followed; when allowed, readlinkat
        //    returns the link target bytes rather than external file content.
        std::os::unix::fs::symlink(outside.join("secret.txt"), workdir.join("link.txt"))
            .expect("create symlink leaf");
        let sym_err = match read_worktree_local_entry_nofollow_bounded(
            root_fd,
            Path::new("link.txt"),
            &mut budget,
            false,
        ) {
            Ok(_) => panic!("unexpected symlink leaf must fail closed"),
            Err(err) => err,
        };
        assert!(
            sym_err.to_string().contains("symbolic link"),
            "unexpected symlink leaf error: {sym_err}"
        );
        match read_worktree_local_entry_nofollow_bounded(
            root_fd,
            Path::new("link.txt"),
            &mut budget,
            true,
        )
        .expect("allowed symlink read uses readlinkat")
        {
            LocalWorktreeRead::Symlink(target_bytes) => {
                assert_eq!(
                    target_bytes.as_slice(),
                    outside.join("secret.txt").as_os_str().as_bytes()
                );
                assert_ne!(target_bytes.as_slice(), b"EXTERNAL_SECRET\n");
            }
            _ => panic!("expected LocalWorktreeRead::Symlink"),
        }

        // 3. Symlink ancestor must be rejected for BOTH reads and atomic writes.
        std::os::unix::fs::symlink(outside, workdir.join("escape")).expect("create escape symlink");
        let read_esc = match read_worktree_local_entry_nofollow_bounded(
            root_fd,
            Path::new("escape/secret.txt"),
            &mut budget,
            false,
        ) {
            Ok(_) => panic!("reading through symlink ancestor must fail closed"),
            Err(err) => err,
        };
        assert!(read_esc.to_string().contains("symbolic link ancestor"));

        let mut payload = Cursor::new(b"pwned\n".as_slice());
        let write_esc = write_worktree_file_atomic_nofollow_reader(
            root_fd,
            Path::new("escape/pwn.txt"),
            &mut payload,
            false,
            None,
            None,
            false,
        )
        .expect_err("writing through symlink ancestor must fail closed");
        assert!(write_esc.message().contains("symbolic link ancestor"));
        assert!(!outside.join("pwn.txt").exists());

        // 4. Atomic write creates dirs via mkdirat+openat, honors executable bit,
        //    symlinkat+renameat publishes symlinks, and unlinkat+rmdir prunes empty dirs.
        let mut exec_payload = Cursor::new(b"#!/bin/sh\necho hi\n".as_slice());
        write_worktree_file_atomic_nofollow_reader(
            root_fd,
            Path::new("sub/run.sh"),
            &mut exec_payload,
            true,
            None,
            None,
            false,
        )
        .expect("atomic executable write");
        let run_path = workdir.join("sub/run.sh");
        assert_eq!(
            std::fs::read(&run_path).expect("read run.sh"),
            b"#!/bin/sh\necho hi\n"
        );
        assert_ne!(
            std::fs::metadata(&run_path).unwrap().permissions().mode() & 0o111,
            0,
            "executable bit must be set"
        );

        let mut plain_payload = Cursor::new(b"plain\n".as_slice());
        write_worktree_file_atomic_nofollow_reader(
            root_fd,
            Path::new("sub/run.sh"),
            &mut plain_payload,
            false,
            None,
            None,
            false,
        )
        .expect("atomic non-executable replacement");
        assert_eq!(
            std::fs::metadata(&run_path).unwrap().permissions().mode() & 0o111,
            0,
            "executable bit must be cleared"
        );

        write_worktree_symlink_atomic_nofollow(root_fd, Path::new("sub/sl"), b"run.sh")
            .expect("atomic symlink write");
        assert_eq!(
            std::fs::read_link(workdir.join("sub/sl")).expect("read_link sub/sl"),
            std::path::PathBuf::from("run.sh")
        );

        unlink_worktree_entry_nofollow(root_fd, Path::new("sub/run.sh"), false).expect("unlink");
        unlink_worktree_entry_nofollow(root_fd, Path::new("sub/sl"), false).expect("unlink sl");
        rmdir_worktree_empty_ancestors_nofollow(root_fd, Path::new("sub/sl"), None);
        assert!(
            !workdir.join("sub").exists(),
            "empty parent dir must be pruned"
        );
    }

    #[test]
    fn csr2_13_rewrite_checkout_pathspec_separator_args_handles_double_dash() {
        let to_os = |slice: &[&str]| -> Vec<std::ffi::OsString> {
            slice.iter().map(std::ffi::OsString::from).collect()
        };
        let to_strs = |vec: Vec<std::ffi::OsString>| -> Vec<String> {
            vec.into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect()
        };

        // `libra checkout spam --` injects sentinel right before `--`.
        assert_eq!(
            to_strs(rewrite_checkout_pathspec_separator_args(to_os(&[
                "libra", "checkout", "spam", "--"
            ]))),
            vec![
                "libra",
                "checkout",
                "spam",
                "--__libra-checkout-double-dash",
                "--"
            ]
        );

        // Global `-C <dir>` prefix is skipped cleanly.
        assert_eq!(
            to_strs(rewrite_checkout_pathspec_separator_args(to_os(&[
                "libra", "-C", "/tmp/r", "checkout", "spam", "--"
            ]))),
            vec![
                "libra",
                "-C",
                "/tmp/r",
                "checkout",
                "spam",
                "--__libra-checkout-double-dash",
                "--"
            ]
        );

        // Path-restore `libra checkout -- file` still injects sentinel and preserves pathspec.
        let rewritten =
            rewrite_checkout_pathspec_separator_args(to_os(&["libra", "checkout", "--", "file"]));
        assert_eq!(
            to_strs(rewritten.clone()),
            vec![
                "libra",
                "checkout",
                "--__libra-checkout-double-dash",
                "--",
                "file"
            ]
        );
        let parsed = CheckoutArgs::try_parse_from(&rewritten[1..]).expect("parse checkout -- file");
        assert!(parsed.has_double_dash);
        assert_eq!(parsed.branch, None);
        assert_eq!(parsed.pathspec, vec!["file"]);

        // Parsed `checkout spam --` sets `branch = Some("spam")`, `has_double_dash = true`, `pathspec = []`.
        let rewritten_branch =
            rewrite_checkout_pathspec_separator_args(to_os(&["libra", "checkout", "spam", "--"]));
        let parsed_branch =
            CheckoutArgs::try_parse_from(&rewritten_branch[1..]).expect("parse checkout spam --");
        assert!(parsed_branch.has_double_dash);
        assert_eq!(parsed_branch.branch.as_deref(), Some("spam"));
        assert!(parsed_branch.pathspec.is_empty());

        // No `--` -> unchanged; other subcommands -> unchanged.
        assert_eq!(
            to_strs(rewrite_checkout_pathspec_separator_args(to_os(&[
                "libra", "checkout", "spam"
            ]))),
            vec!["libra", "checkout", "spam"]
        );
        assert_eq!(
            to_strs(rewrite_checkout_pathspec_separator_args(to_os(&[
                "libra", "switch", "spam", "--"
            ]))),
            vec!["libra", "switch", "spam", "--"]
        );
    }
}
