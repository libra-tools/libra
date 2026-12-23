//! Git-compatible `libra submodule` command family (GAW-04 / #552).

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

use clap::{Parser, Subcommand};
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{
        index::{Index, IndexEntry},
        object::{ObjectTrait, blob::Blob, commit::Commit, tree::Tree, types::ObjectType},
    },
};
use serde::Serialize;

use crate::{
    command::{checkout, clone, fetch, merge, rebase},
    internal::{
        gitmodules::{
            GITMODULES_FILE, Gitmodules, RemoteTipResolution, SubmoduleEntry, get_storage_config,
            infer_submodule_path_from_url, is_submodule_initialized, normalize_submodule_path,
            read_origin_url, read_repo_head, read_repo_head_branch, read_submodule_config_url,
            resolve_relative_url, resolve_remote_tracking_tip, set_origin_url, set_storage_config,
            submodule_config_key, sync_entry_to_local_config, unset_submodule_local_config,
            validate_submodule_name, validate_submodule_path, validate_submodule_path_in_worktree,
            validate_submodule_url,
        },
        worktree_scope::WorktreeScope,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{self, OutputConfig},
        util,
    },
};

pub const SUBMODULE_EXAMPLES: &str = "\
EXAMPLES:
    libra submodule status                              Show status of all submodules
    libra submodule add <url> [<path>]                  Add a submodule and stage its gitlink
    libra submodule init                                Register .gitmodules URLs in local config
    libra submodule update --init --recursive           Initialize and populate all submodules
    libra submodule update --init --no-recommend-shallow  Clone full history for shallow-recommended submodules
    libra submodule foreach 'libra status --short'      Run a shell command in each populated submodule
    libra submodule sync --recursive                    Synchronize submodule URLs from .gitmodules
    libra submodule set-url <path> <newurl>             Change a submodule's URL in .gitmodules
    libra submodule set-branch -b main <path>           Set the tracked branch for a submodule
    libra submodule deinit <path>                       Unregister and clear a submodule checkout
    libra submodule summary                             Summarize commit changes in submodules
    libra submodule absorbgitdirs                       Move embedded submodule .libra dirs into parent modules/";

const GITLINK_MODE: u32 = 0o160000;
const REGULAR_FILE_MODE: u32 = 0o100644;
const DEFAULT_SUMMARY_LIMIT: usize = 1024;
const MAX_SUMMARY_LIMIT: usize = 10_000;

/// Initialize, update, or inspect submodules.
#[derive(Parser, Debug, Clone)]
#[command(after_help = SUBMODULE_EXAMPLES)]
pub struct SubmoduleArgs {
    /// Suppress informational progress messages
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Show commits recorded in the superproject index rather than submodule HEAD
    #[clap(long = "cached")]
    pub cached: bool,

    /// Submodule operation to perform (defaults to `status` when omitted)
    #[command(subcommand)]
    pub command: Option<SubmoduleSubcommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SubmoduleSubcommand {
    /// Show the status of registered submodules
    Status(SubmoduleStatusArgs),
    /// Add a repository as a submodule, update `.gitmodules`, and stage its gitlink
    Add(SubmoduleAddArgs),
    /// Register submodules recorded in `.gitmodules` into local repository config
    Init(SubmoduleInitArgs),
    /// Update registered submodules to match the superproject gitlink commits
    Update(SubmoduleUpdateArgs),
    /// Unregister submodules from local config and remove their working trees
    Deinit(SubmoduleDeinitArgs),
    /// Execute an arbitrary shell command in each populated submodule
    Foreach(SubmoduleForeachArgs),
    /// Synchronize submodules' remote URL configuration from `.gitmodules`
    Sync(SubmoduleSyncArgs),
    /// Update the URL of an existing submodule in `.gitmodules` and local config
    #[command(name = "set-url")]
    SetUrl(SubmoduleSetUrlArgs),
    /// Set or clear the tracked branch for a submodule in `.gitmodules`
    #[command(name = "set-branch")]
    SetBranch(SubmoduleSetBranchArgs),
    /// Show commit summary between the given commit and submodule states
    Summary(SubmoduleSummaryArgs),
    /// Move embedded submodule `.libra` directories into the superproject's `modules/` directory
    Absorbgitdirs(SubmoduleAbsorbArgs),
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleStatusArgs {
    /// Show commits recorded in the superproject index instead of submodule HEAD
    #[clap(long = "cached")]
    pub cached: bool,

    /// Traverse nested submodules recursively
    #[clap(long = "recursive")]
    pub recursive: bool,

    /// Optional submodule paths to inspect
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct SubmoduleAddArgs {
    /// Track the given branch of the submodule repository
    #[clap(short = 'b', long = "branch", value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Allow adding an otherwise ignored or already-present submodule path
    #[clap(short = 'f', long = "force")]
    pub force: bool,

    /// Set the logical submodule name instead of defaulting to its path
    #[clap(long = "name", value_name = "NAME")]
    pub name: Option<String>,

    /// Reference repository to borrow objects from when cloning the submodule
    #[clap(long = "reference", value_name = "REPO")]
    pub reference: Option<String>,

    /// Create a shallow submodule clone truncated to `<depth>` commits
    #[clap(long = "depth", value_name = "DEPTH")]
    pub depth: Option<usize>,

    /// Dissociate from any `--reference` repository after cloning
    #[clap(long = "dissociate")]
    pub dissociate: bool,

    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// URL or local path of the repository to add as a submodule
    #[clap(value_name = "REPOSITORY")]
    pub repository: String,

    /// Path inside the superproject where the submodule will be placed
    #[clap(value_name = "PATH")]
    pub path: Option<String>,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleInitArgs {
    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Optional submodule paths to initialize
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleUpdateArgs {
    /// Initialize uninitialized submodules before updating
    #[clap(long = "init")]
    pub init: bool,

    /// Update nested submodules recursively
    #[clap(long = "recursive")]
    pub recursive: bool,

    /// Fetch and integrate the submodule's remote tracking branch instead of the recorded gitlink
    #[clap(long = "remote")]
    pub remote: bool,

    /// Do not fetch new objects from the submodule remote
    #[clap(short = 'N', long = "no-fetch")]
    pub no_fetch: bool,

    /// Respect `submodule.<name>.shallow` recommendations in `.gitmodules` (default)
    #[clap(long = "recommend-shallow", overrides_with = "no_recommend_shallow")]
    pub recommend_shallow: bool,

    /// Ignore `submodule.<name>.shallow` recommendations and fetch full history
    #[clap(long = "no-recommend-shallow", overrides_with = "recommend_shallow")]
    pub no_recommend_shallow: bool,

    /// Discard local modifications in submodules when updating
    #[clap(short = 'f', long = "force")]
    pub force: bool,

    /// Checkout the recorded commit in detached HEAD mode (default)
    #[clap(long = "checkout", overrides_with_all = ["rebase", "merge"])]
    pub checkout: bool,

    /// Rebase the current submodule branch onto the target commit
    #[clap(long = "rebase", overrides_with_all = ["checkout", "merge"])]
    pub rebase: bool,

    /// Merge the target commit into the current submodule branch
    #[clap(long = "merge", overrides_with_all = ["checkout", "rebase"])]
    pub merge: bool,

    /// Reference repository to borrow objects from when cloning submodules
    #[clap(long = "reference", value_name = "REPO")]
    pub reference: Option<String>,

    /// Dissociate from any `--reference` repository after cloning
    #[clap(long = "dissociate")]
    pub dissociate: bool,

    /// Create a shallow clone truncated to `<depth>` commits
    #[clap(long = "depth", value_name = "DEPTH")]
    pub depth: Option<usize>,

    /// Maximum number of submodule update jobs
    #[clap(short = 'j', long = "jobs", value_name = "N")]
    pub jobs: Option<usize>,

    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Optional submodule paths to update
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleDeinitArgs {
    /// Remove submodule working trees even if they contain local changes
    #[clap(short = 'f', long = "force")]
    pub force: bool,

    /// Unregister all submodules in the repository
    #[clap(long = "all")]
    pub all: bool,

    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Submodule paths to unregister
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct SubmoduleForeachArgs {
    /// Run the command recursively inside nested submodules
    #[clap(long = "recursive")]
    pub recursive: bool,

    /// Suppress `Entering '<path>'` headers
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Shell command to execute in each populated submodule
    #[clap(
        value_name = "COMMAND",
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub command: Vec<String>,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleSyncArgs {
    /// Synchronize nested submodules recursively
    #[clap(long = "recursive")]
    pub recursive: bool,

    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Optional submodule paths to synchronize
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct SubmoduleSetUrlArgs {
    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Path of the submodule to update
    #[clap(value_name = "PATH")]
    pub path: String,

    /// New URL for the submodule
    #[clap(value_name = "NEWURL")]
    pub newurl: String,
}

#[derive(Parser, Debug, Clone)]
pub struct SubmoduleSetBranchArgs {
    /// Branch name to record in `.gitmodules`
    #[clap(
        short = 'b',
        long = "branch",
        value_name = "BRANCH",
        conflicts_with = "default"
    )]
    pub branch: Option<String>,

    /// Remove any explicit branch setting from `.gitmodules`
    #[clap(short = 'd', long = "default", conflicts_with = "branch")]
    pub default: bool,

    /// Suppress informational output
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Path of the submodule to update
    #[clap(value_name = "PATH")]
    pub path: String,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleSummaryArgs {
    /// Compare the commit against the superproject index rather than submodule worktrees
    #[clap(long = "cached")]
    pub cached: bool,

    /// Compare the superproject index against submodule working trees
    #[clap(long = "files")]
    pub files: bool,

    /// Limit the number of commits displayed per submodule
    #[clap(short = 'n', long = "summary-limit", value_name = "N")]
    pub summary_limit: Option<usize>,

    /// Optional commit and/or submodule paths
    #[clap(value_name = "COMMIT_OR_PATH")]
    pub args: Vec<String>,
}

#[derive(Parser, Debug, Clone, Default)]
pub struct SubmoduleAbsorbArgs {
    /// Optional submodule paths whose `.libra` directories should be absorbed
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmoduleStatusRecord {
    pub state: String,
    pub oid: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub describe: Option<String>,
}

/// Options used by `libra clone --recurse-submodules` to populate submodules.
#[derive(Debug, Clone, Default)]
pub struct CloneSubmoduleOptions {
    pub pathspecs: Vec<String>,
    pub shallow_submodules: bool,
    pub remote_submodules: bool,
    pub jobs: Option<usize>,
    pub quiet: bool,
}

struct CwdAndHashGuard {
    original_dir: PathBuf,
    original_hash: HashKind,
}

impl CwdAndHashGuard {
    fn capture() -> CliResult<Self> {
        let original_dir = env::current_dir().map_err(|err| {
            CliError::fatal(format!("failed to read current working directory: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        Ok(Self {
            original_dir,
            original_hash: git_internal::hash::get_hash_kind(),
        })
    }

    fn change_to(&self, target: &Path) -> CliResult<()> {
        env::set_current_dir(target).map_err(|err| {
            CliError::fatal(format!(
                "failed to enter directory '{}': {err}",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })
    }
}

impl Drop for CwdAndHashGuard {
    fn drop(&mut self) {
        let _ = env::set_current_dir(&self.original_dir);
        git_internal::hash::set_hash_kind(self.original_hash);
    }
}

pub async fn execute(args: SubmoduleArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

pub async fn execute_safe(args: SubmoduleArgs, output: &OutputConfig) -> CliResult<()> {
    let storage_dir = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let workdir = util::try_working_dir().map_err(|_| CliError::repo_not_found())?;
    if storage_dir == workdir && util::resolve_configured_worktree(&storage_dir).is_none() {
        return Err(CliError::fatal("this operation must be run in a work tree")
            .with_stable_code(StableErrorCode::RepoStateInvalid));
    }

    let top_quiet = args.quiet || output.quiet;
    match args.command {
        None => {
            let status_args = SubmoduleStatusArgs {
                cached: args.cached,
                recursive: false,
                paths: Vec::new(),
            };
            run_status(&workdir, &storage_dir, &status_args, output).await
        }
        Some(SubmoduleSubcommand::Status(mut status_args)) => {
            status_args.cached |= args.cached;
            run_status(&workdir, &storage_dir, &status_args, output).await
        }
        Some(SubmoduleSubcommand::Add(mut add_args)) => {
            add_args.quiet |= top_quiet;
            run_add(&workdir, &storage_dir, &add_args, output).await
        }
        Some(SubmoduleSubcommand::Init(mut init_args)) => {
            init_args.quiet |= top_quiet;
            run_init(&workdir, &storage_dir, &init_args, output).await
        }
        Some(SubmoduleSubcommand::Update(mut update_args)) => {
            update_args.quiet |= top_quiet;
            run_update(&workdir, &storage_dir, &update_args, false, output).await
        }
        Some(SubmoduleSubcommand::Deinit(mut deinit_args)) => {
            deinit_args.quiet |= top_quiet;
            run_deinit(&workdir, &storage_dir, &deinit_args, output).await
        }
        Some(SubmoduleSubcommand::Foreach(mut foreach_args)) => {
            foreach_args.quiet |= top_quiet;
            run_foreach(&workdir, &storage_dir, &foreach_args, "", output).await
        }
        Some(SubmoduleSubcommand::Sync(mut sync_args)) => {
            sync_args.quiet |= top_quiet;
            run_sync(&workdir, &storage_dir, &sync_args, output).await
        }
        Some(SubmoduleSubcommand::SetUrl(mut set_url_args)) => {
            set_url_args.quiet |= top_quiet;
            run_set_url(&workdir, &storage_dir, &set_url_args, output).await
        }
        Some(SubmoduleSubcommand::SetBranch(mut set_branch_args)) => {
            set_branch_args.quiet |= top_quiet;
            run_set_branch(&workdir, &set_branch_args, output).await
        }
        Some(SubmoduleSubcommand::Summary(summary_args)) => {
            run_summary(&workdir, &storage_dir, &summary_args, output).await
        }
        Some(SubmoduleSubcommand::Absorbgitdirs(absorb_args)) => {
            run_absorbgitdirs(&workdir, &storage_dir, &absorb_args, output).await
        }
    }
}

/// Entry point invoked by `libra clone --recurse-submodules`.
pub async fn run_clone_recurse_submodules(
    workdir: &Path,
    storage_dir: &Path,
    opts: &CloneSubmoduleOptions,
    output: &OutputConfig,
) -> CliResult<()> {
    ensure_head_gitlinks_in_index_and_worktree(workdir, storage_dir).await?;
    if !workdir.join(GITMODULES_FILE).is_file() {
        return Ok(());
    }
    let update_args = SubmoduleUpdateArgs {
        init: true,
        recursive: true,
        remote: opts.remote_submodules,
        no_fetch: false,
        recommend_shallow: !opts.shallow_submodules,
        no_recommend_shallow: false,
        force: false,
        checkout: true,
        rebase: false,
        merge: false,
        reference: None,
        dissociate: false,
        depth: None,
        jobs: opts.jobs,
        quiet: opts.quiet || output.quiet,
        paths: opts.pathspecs.clone(),
    };
    run_update(
        workdir,
        storage_dir,
        &update_args,
        opts.shallow_submodules,
        output,
    )
    .await
}

/// Ensure every `0o160000` gitlink entry in `HEAD`'s tree is recorded in the
/// repository index and has an empty mount directory in `workdir` (matching
/// Git's `clone` / checkout layout before `submodule update --init`).
pub async fn ensure_head_gitlinks_in_index_and_worktree(
    workdir: &Path,
    storage_dir: &Path,
) -> CliResult<()> {
    let head_gitlinks = collect_head_tree_gitlinks(storage_dir).await?;
    if head_gitlinks.is_empty() {
        return Ok(());
    }
    let (index_path, mut index) = load_index_for_storage(storage_dir)?;
    let mut index_changed = false;
    for (rel_path, oid) in head_gitlinks {
        if validate_submodule_path(&rel_path).is_err() {
            continue;
        }
        let needs_entry = index
            .get(&rel_path, 0)
            .is_none_or(|entry| entry.mode != GITLINK_MODE || entry.hash != oid);
        if needs_entry {
            let mut entry = IndexEntry::new_from_blob(rel_path.clone(), oid, 0);
            entry.mode = GITLINK_MODE;
            index.add(entry);
            index_changed = true;
        }
        if let Ok(sub_abs) = validate_submodule_path_in_worktree(workdir, &rel_path)
            && !sub_abs.exists()
        {
            let _ = fs::create_dir_all(&sub_abs);
        }
    }
    if index_changed {
        crate::utils::index_tx::publish(&index, &index_path).map_err(|err| {
            CliError::fatal(format!(
                "failed to save index '{}' with gitlink entries: {err}",
                index_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    Ok(())
}

fn load_index_for_storage(storage_dir: &Path) -> CliResult<(PathBuf, Index)> {
    let index_path = storage_dir.join("index");
    let index = if index_path.exists() {
        Index::load(&index_path).map_err(|err| {
            CliError::fatal(format!(
                "failed to load index '{}': {err}",
                index_path.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?
    } else {
        Index::new()
    };
    Ok((index_path, index))
}

fn collect_index_gitlinks(index: &Index) -> BTreeMap<String, (Option<ObjectHash>, bool)> {
    let mut map: BTreeMap<String, (Option<ObjectHash>, bool)> = BTreeMap::new();
    for entry in index.tracked_entries(0) {
        if entry.mode == GITLINK_MODE {
            map.insert(entry.name.clone(), (Some(entry.hash), false));
        }
    }
    for stage in 1..=3 {
        for entry in index.tracked_entries(stage) {
            if entry.mode == GITLINK_MODE {
                map.entry(entry.name.clone())
                    .and_modify(|(_, unmerged)| *unmerged = true)
                    .or_insert((None, true));
            }
        }
    }
    map
}

fn filter_path_matches(path: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let norm_path = normalize_submodule_path(path);
    filters.iter().any(|raw| {
        let norm_filter = normalize_submodule_path(raw);
        norm_filter == "."
            || norm_filter.is_empty()
            || norm_path == norm_filter
            || norm_path.starts_with(&format!("{norm_filter}/"))
    })
}

fn load_gitmodules_cli(workdir: &Path) -> CliResult<Gitmodules> {
    Gitmodules::load_from_worktree(workdir).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })
}

fn collect_ordered_submodule_paths(
    gitmodules: &Gitmodules,
    gitlinks: &BTreeMap<String, (Option<ObjectHash>, bool)>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for path in gitlinks.keys() {
        if seen.insert(path.clone()) {
            ordered.push(path.clone());
        }
    }
    for entry in gitmodules.entries() {
        if seen.insert(entry.path.clone()) && gitlinks.contains_key(&entry.path) {
            ordered.push(entry.path.clone());
        }
    }
    ordered
}

async fn collect_status_records(
    workdir: &Path,
    storage_dir: &Path,
    cached: bool,
    recursive: bool,
    paths: &[String],
    prefix: &str,
) -> CliResult<Vec<SubmoduleStatusRecord>> {
    let (_, index) = load_index_for_storage(storage_dir)?;
    let gitmodules = load_gitmodules_cli(workdir)?;
    let gitlinks = collect_index_gitlinks(&index);
    let ordered = collect_ordered_submodule_paths(&gitmodules, &gitlinks);
    let zero_oid = ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind());
    let mut records = Vec::new();

    for rel_path in ordered {
        if !filter_path_matches(&rel_path, paths) {
            continue;
        }
        let Some((index_oid_opt, unmerged)) = gitlinks.get(&rel_path) else {
            continue;
        };
        validate_submodule_path(&rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_dir = validate_submodule_path_in_worktree(workdir, &rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let display_path = if prefix.is_empty() {
            rel_path.clone()
        } else {
            format!("{prefix}{rel_path}")
        };

        if *unmerged {
            records.push(SubmoduleStatusRecord {
                state: "U".to_string(),
                oid: zero_oid.to_string(),
                path: display_path,
                describe: None,
            });
            continue;
        }
        let index_oid = index_oid_opt.unwrap_or(zero_oid);
        let Some(sub_storage) = util::resolve_repo_gitdir(&sub_dir) else {
            records.push(SubmoduleStatusRecord {
                state: "-".to_string(),
                oid: index_oid.to_string(),
                path: display_path,
                describe: None,
            });
            continue;
        };

        let (head_oid_opt, describe) = read_repo_head(&sub_storage).await.map_err(|err| {
            CliError::fatal(format!(
                "failed to inspect submodule '{}': {err}",
                display_path
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let head_oid = head_oid_opt.unwrap_or(index_oid);
        let state = if head_oid == index_oid { " " } else { "+" };
        let reported_oid = if cached { index_oid } else { head_oid };

        records.push(SubmoduleStatusRecord {
            state: state.to_string(),
            oid: reported_oid.to_string(),
            path: display_path.clone(),
            describe,
        });

        if recursive {
            let nested_prefix = format!("{display_path}/");
            let nested = Box::pin(collect_status_records(
                &sub_dir,
                &sub_storage,
                cached,
                true,
                &[],
                &nested_prefix,
            ))
            .await?;
            records.extend(nested);
        }
    }

    Ok(records)
}

async fn run_status(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleStatusArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let records = collect_status_records(
        workdir,
        storage_dir,
        args.cached,
        args.recursive,
        &args.paths,
        "",
    )
    .await?;

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "status",
                "submodules": records,
            }),
            output,
        )?;
        return Ok(());
    }

    for rec in &records {
        match &rec.describe {
            Some(desc) => println!("{}{} {} ({})", rec.state, rec.oid, rec.path, desc),
            None => println!("{}{} {}", rec.state, rec.oid, rec.path),
        }
    }
    Ok(())
}

async fn run_add(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleAddArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    validate_submodule_url(&args.repository).map_err(|err| {
        CliError::command_usage(err.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;

    let raw_path = match args.path.as_deref() {
        Some(p) => p.to_string(),
        None => infer_submodule_path_from_url(&args.repository).ok_or_else(|| {
            CliError::command_usage(format!(
                "could not infer submodule path from repository '{}'; pass <path> explicitly",
                args.repository
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?,
    };
    let rel_path = normalize_submodule_path(&raw_path);
    let sub_abs = validate_submodule_path_in_worktree(workdir, &rel_path).map_err(|err| {
        CliError::command_usage(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let logical_name = args.name.clone().unwrap_or_else(|| rel_path.clone());
    validate_submodule_name(&logical_name).map_err(|err| {
        CliError::command_usage(err.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;

    let (index_path, mut index) = load_index_for_storage(storage_dir)?;
    if !args.force && index.tracked(&rel_path, 0) {
        return Err(
            CliError::fatal(format!("'{rel_path}' already exists in the index"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }

    // Resolve relative URLs against parent origin URL (or parent worktree path).
    let parent_origin = read_origin_url(storage_dir)
        .await
        .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
    let base_for_relative = parent_origin.as_deref().or_else(|| workdir.to_str());
    let clone_url = resolve_relative_url(base_for_relative, &args.repository);

    // Clone unless the destination is already an existing Libra repository.
    let existing_sub_storage = util::resolve_repo_gitdir(&sub_abs);
    if existing_sub_storage.is_none() {
        if sub_abs.exists() && !util::is_empty_dir(&sub_abs) && !args.force {
            return Err(CliError::fatal(format!(
                "'{rel_path}' already exists and is not a valid repository"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        if let Some(parent) = sub_abs.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                CliError::fatal(format!(
                    "failed to create parent directory '{}': {err}",
                    parent.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
        clone_submodule_into(
            &clone_url,
            &sub_abs,
            args.branch.as_deref(),
            args.depth,
            args.reference.as_deref(),
            args.dissociate,
            args.quiet,
            output,
        )
        .await?;
    }

    let sub_storage = util::resolve_repo_gitdir(&sub_abs).ok_or_else(|| {
        CliError::fatal(format!(
            "cloned submodule at '{rel_path}' does not contain a valid repository"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let (head_oid, _) = read_repo_head(&sub_storage).await.map_err(|err| {
        CliError::fatal(format!(
            "failed to read HEAD of submodule '{rel_path}': {err}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let sub_oid = head_oid.ok_or_else(|| {
        CliError::fatal(format!(
            "submodule repository at '{rel_path}' has no commits yet"
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid)
    })?;

    // Update `.gitmodules` and write to worktree.
    let mut gitmodules = load_gitmodules_cli(workdir)?;
    let mut entry = SubmoduleEntry::new(
        logical_name.clone(),
        rel_path.clone(),
        args.repository.clone(),
    );
    entry.branch = args.branch.clone();
    gitmodules.upsert(entry.clone()).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;
    gitmodules.write_to_worktree(workdir).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Sync into parent local config (SQLite + pure-Redb).
    sync_entry_to_local_config(storage_dir, &entry, &clone_url)
        .await
        .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed))?;

    // Stage `.gitmodules` blob and `0o160000` gitlink entry in parent index.
    stage_gitmodules_and_gitlink(
        workdir,
        storage_dir,
        &index_path,
        &mut index,
        &rel_path,
        sub_oid,
    )?;

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "add",
                "name": logical_name,
                "path": rel_path,
                "url": args.repository,
                "oid": sub_oid.to_string(),
            }),
            output,
        )?;
    } else if !args.quiet {
        eprintln!("Added submodule '{logical_name}' at '{rel_path}' ({sub_oid})");
    }
    Ok(())
}

fn stage_gitmodules_and_gitlink(
    workdir: &Path,
    storage_dir: &Path,
    index_path: &Path,
    index: &mut Index,
    rel_path: &str,
    sub_oid: ObjectHash,
) -> CliResult<()> {
    let gitmodules_path = workdir.join(GITMODULES_FILE);
    let gitmodules_bytes = fs::read(&gitmodules_path).map_err(|err| {
        CliError::fatal(format!(
            "failed to read '{}': {err}",
            gitmodules_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let blob = Blob::from_content_bytes(gitmodules_bytes);
    let storage = ClientStorage::try_init(storage_dir.join("objects")).map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    storage
        .put(&blob.id, &blob.data, ObjectType::Blob)
        .map_err(|err| {
            CliError::fatal(format!("failed to store .gitmodules blob: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    let mut gm_entry =
        IndexEntry::new_from_blob(GITMODULES_FILE.to_string(), blob.id, blob.data.len() as u32);
    gm_entry.mode = REGULAR_FILE_MODE;
    index.add(gm_entry);

    let mut gitlink_entry = IndexEntry::new_from_blob(rel_path.to_string(), sub_oid, 0);
    gitlink_entry.mode = GITLINK_MODE;
    index.add(gitlink_entry);

    crate::utils::index_tx::publish(index, index_path).map_err(|err| {
        CliError::fatal(format!(
            "failed to save index '{}': {err}",
            index_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    Ok(())
}

async fn run_init(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleInitArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let gitmodules = load_gitmodules_cli(workdir)?;
    let parent_origin = read_origin_url(storage_dir)
        .await
        .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
    let base_for_relative = parent_origin.as_deref().or_else(|| workdir.to_str());
    let mut registered = Vec::new();

    for entry in gitmodules.entries() {
        if !filter_path_matches(&entry.path, &args.paths) {
            continue;
        }
        let already = is_submodule_initialized(storage_dir, &entry.name)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
        if already {
            continue;
        }
        let resolved_url = resolve_relative_url(base_for_relative, &entry.url);
        sync_entry_to_local_config(storage_dir, entry, &resolved_url)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed))?;
        if !args.quiet && !output.is_json() {
            eprintln!(
                "Submodule '{}' ({}) registered for path '{}'",
                entry.name, resolved_url, entry.path
            );
        }
        registered.push(serde_json::json!({
            "name": entry.name,
            "path": entry.path,
            "url": resolved_url,
        }));
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "init",
                "registered": registered,
            }),
            output,
        )?;
    }
    Ok(())
}

async fn run_update(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleUpdateArgs,
    force_shallow_all: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if args.init {
        let init_args = SubmoduleInitArgs {
            quiet: args.quiet,
            paths: args.paths.clone(),
        };
        let init_out = output.child_output_config();
        run_init(workdir, storage_dir, &init_args, &init_out).await?;
    }

    let (_, index) = load_index_for_storage(storage_dir)?;
    let gitmodules = load_gitmodules_cli(workdir)?;
    let gitlinks = collect_index_gitlinks(&index);
    let parent_origin = read_origin_url(storage_dir)
        .await
        .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
    let base_for_relative = parent_origin.as_deref().or_else(|| workdir.to_str());
    let recommend_shallow = !args.no_recommend_shallow;

    let mut updated = Vec::new();
    for entry in gitmodules.entries() {
        if !filter_path_matches(&entry.path, &args.paths) {
            continue;
        }
        let initialized = is_submodule_initialized(storage_dir, &entry.name)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
        if !initialized {
            continue;
        }
        let Some((Some(gitlink_oid), false)) = gitlinks.get(&entry.path) else {
            continue;
        };
        validate_submodule_path(&entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_abs = validate_submodule_path_in_worktree(workdir, &entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;

        // Check `update = none` unless overridden by explicit mode flags.
        // Propagate storage/config read errors fail-closed instead of bypassing `update = none`.
        let effective_update =
            get_storage_config(storage_dir, &submodule_config_key(&entry.name, "update"))
                .await
                .map_err(|err| {
                    CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .or_else(|| entry.update.clone());
        if !args.checkout
            && !args.merge
            && !args.rebase
            && effective_update.as_deref() == Some("none")
        {
            continue;
        }

        let target_url = read_submodule_config_url(storage_dir, &entry.name)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?
            .unwrap_or_else(|| resolve_relative_url(base_for_relative, &entry.url));

        let resolved_remote_branch = if args.remote {
            resolve_configured_remote_branch(storage_dir, entry).await?
        } else {
            None
        };

        let want_depth = if let Some(d) = args.depth {
            Some(d)
        } else if force_shallow_all || (recommend_shallow && entry.shallow == Some(true)) {
            Some(1)
        } else {
            None
        };

        let existing_sub_storage = util::resolve_repo_gitdir(&sub_abs);
        if existing_sub_storage.is_none() {
            if sub_abs.exists() {
                if util::is_empty_dir(&sub_abs) {
                    fs::remove_dir(&sub_abs).map_err(|err| {
                        CliError::fatal(format!(
                            "failed to prepare empty submodule dir '{}': {err}",
                            sub_abs.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                } else if !args.force {
                    return Err(CliError::fatal(format!(
                        "submodule path '{}' exists and is not an empty directory",
                        entry.path
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
                } else {
                    remove_submodule_dir_pinned(workdir, &entry.path).map_err(|err| {
                        CliError::fatal(format!(
                            "failed to clear submodule dir '{}': {err}",
                            sub_abs.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                }
            }
            if let Some(parent) = sub_abs.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to create parent directory '{}': {err}",
                        parent.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
            clone_submodule_into(
                &target_url,
                &sub_abs,
                resolved_remote_branch.as_deref(),
                want_depth,
                args.reference.as_deref(),
                args.dissociate,
                args.quiet,
                output,
            )
            .await?;
        }

        let sub_storage = util::resolve_repo_gitdir(&sub_abs).ok_or_else(|| {
            CliError::fatal(format!(
                "submodule '{}' at '{}' is missing repository metadata",
                entry.name, entry.path
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;

        // Unshallow existing shallow submodule when `--no-recommend-shallow` is requested,
        // or fetch updates when needed (`--remote` or missing target commit).
        let is_currently_shallow = sub_storage.join("shallow").exists();
        let target_oid_for_checkout = if args.remote {
            if !args.no_fetch {
                fetch_submodule(
                    &sub_abs,
                    args.depth,
                    args.no_recommend_shallow && is_currently_shallow,
                    output,
                )
                .await?;
            }
            resolve_remote_submodule_tip(
                &sub_storage,
                &entry.path,
                resolved_remote_branch.as_deref(),
            )
            .await?
        } else {
            let sub_objects =
                ClientStorage::try_init(sub_storage.join("objects")).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to open object storage for submodule '{}': {err}",
                        entry.path
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let has_commit = sub_objects.exist(gitlink_oid);
            if args.no_recommend_shallow && is_currently_shallow {
                fetch_submodule(&sub_abs, None, true, output).await?;
            } else if !has_commit && !args.no_fetch {
                // If shallow clone did not include the pinned gitlink commit, fetch deeper.
                fetch_submodule(&sub_abs, args.depth, is_currently_shallow, output).await?;
            }
            *gitlink_oid
        };

        let (current_head, _) = read_repo_head(&sub_storage).await.map_err(|err| {
            CliError::fatal(format!(
                "failed to read HEAD in submodule '{}': {err}",
                entry.path
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let need_integrate = current_head != Some(target_oid_for_checkout)
            || args.force
            || existing_sub_storage.is_none();
        if need_integrate {
            integrate_submodule_commit(
                &sub_abs,
                target_oid_for_checkout,
                args,
                effective_update.as_deref(),
                output,
            )
            .await?;
            if !args.quiet && !output.is_json() {
                eprintln!(
                    "Submodule path '{}': checked out '{}'",
                    entry.path, target_oid_for_checkout
                );
            }
        }

        updated.push(serde_json::json!({
            "name": entry.name,
            "path": entry.path,
            "oid": target_oid_for_checkout.to_string(),
        }));

        if args.recursive && sub_abs.join(GITMODULES_FILE).is_file() {
            let nested_args = SubmoduleUpdateArgs {
                paths: Vec::new(),
                ..args.clone()
            };
            Box::pin(run_update(
                &sub_abs,
                &sub_storage,
                &nested_args,
                force_shallow_all,
                &output.child_output_config(),
            ))
            .await?;
        }
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "update",
                "updated": updated,
            }),
            output,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn clone_submodule_into(
    url: &str,
    dest: &Path,
    branch: Option<&str>,
    depth: Option<usize>,
    reference: Option<&str>,
    dissociate: bool,
    quiet: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let guard = CwdAndHashGuard::capture()?;
    let _unpinned = WorktreeScope::unpinned();
    let mut argv = vec!["clone".to_string()];
    if quiet || output.quiet {
        argv.push("--quiet".to_string());
    }
    if let Some(b) = branch {
        argv.push("-b".to_string());
        argv.push(b.to_string());
    }
    if let Some(d) = depth {
        // Force transport depth even for plain local source paths so shallow
        // submodule recommendations & `--depth` work uniformly across local and
        // `file://` URLs.
        argv.push("--no-local".to_string());
        argv.push("--depth".to_string());
        argv.push(d.to_string());
    }
    if let Some(r) = reference {
        argv.push("--reference".to_string());
        argv.push(r.to_string());
    }
    if dissociate {
        argv.push("--dissociate".to_string());
    }
    argv.push(url.to_string());
    argv.push(dest.to_string_lossy().into_owned());

    let clone_args = clone::CloneArgs::try_parse_from(&argv).map_err(|err| {
        CliError::fatal(format!(
            "failed to prepare submodule clone arguments: {err}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let mut child_out = output.child_output_config();
    if quiet {
        child_out.quiet = true;
    }
    let result = Box::pin(clone::execute_safe(clone_args, &child_out)).await;
    drop(guard);
    result
}

async fn fetch_submodule(
    sub_dir: &Path,
    depth: Option<usize>,
    unshallow: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let guard = CwdAndHashGuard::capture()?;
    let _unpinned = WorktreeScope::unpinned();
    guard.change_to(sub_dir)?;

    let mut argv = vec!["fetch".to_string()];
    if unshallow {
        argv.push("--unshallow".to_string());
    } else if let Some(d) = depth {
        argv.push("--depth".to_string());
        argv.push(d.to_string());
    }
    argv.push("origin".to_string());

    let fetch_args = fetch::FetchArgs::try_parse_from(&argv).map_err(|err| {
        CliError::fatal(format!(
            "failed to prepare submodule fetch arguments: {err}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let child_out = output.child_output_config();
    let result = fetch::execute_safe(fetch_args, &child_out).await;
    drop(guard);
    result
}

async fn resolve_configured_remote_branch(
    super_storage: &Path,
    entry: &SubmoduleEntry,
) -> CliResult<Option<String>> {
    let local_branch =
        get_storage_config(super_storage, &submodule_config_key(&entry.name, "branch"))
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
    let configured = local_branch.or_else(|| entry.branch.clone());
    match configured.as_deref() {
        Some(".") => {
            let super_branch = read_repo_head_branch(super_storage).await.map_err(|err| {
                CliError::fatal(format!(
                    "failed to read superproject HEAD branch for submodule '{}': {err}",
                    entry.path
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            let Some(branch_name) = super_branch else {
                return Err(CliError::fatal(format!(
                    "submodule '{}' tracks superproject branch ('.'), but superproject HEAD is detached",
                    entry.path
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid));
            };
            Ok(Some(branch_name))
        }
        Some(other) => Ok(Some(other.to_string())),
        None => Ok(None),
    }
}

async fn resolve_remote_submodule_tip(
    sub_storage: &Path,
    submodule_path: &str,
    configured_branch: Option<&str>,
) -> CliResult<ObjectHash> {
    let resolution = resolve_remote_tracking_tip(sub_storage, "origin", configured_branch)
        .await
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to resolve remote revision for submodule '{submodule_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    match resolution {
        RemoteTipResolution::Found(oid) => Ok(oid),
        RemoteTipResolution::MissingBranch(branch) => Err(CliError::fatal(format!(
            "unable to find remote tracking branch 'refs/remotes/origin/{branch}' for submodule '{submodule_path}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)),
        RemoteTipResolution::MissingRemoteHead => Err(CliError::fatal(format!(
            "unable to determine remote default branch for submodule '{submodule_path}': 'refs/remotes/origin/HEAD' is not set"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)),
        RemoteTipResolution::DanglingRemoteHead(branch) => Err(CliError::fatal(format!(
            "remote HEAD 'refs/remotes/origin/HEAD' for submodule '{submodule_path}' points to missing branch 'refs/remotes/origin/{branch}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)),
    }
}

async fn integrate_submodule_commit(
    sub_dir: &Path,
    target_oid: ObjectHash,
    args: &SubmoduleUpdateArgs,
    configured_update: Option<&str>,
    output: &OutputConfig,
) -> CliResult<()> {
    let guard = CwdAndHashGuard::capture()?;
    let _unpinned = WorktreeScope::unpinned();
    guard.change_to(sub_dir)?;

    let oid_str = target_oid.to_string();
    let child_out = output.child_output_config();
    let mode = if args.rebase {
        "rebase"
    } else if args.merge {
        "merge"
    } else if args.checkout {
        "checkout"
    } else {
        configured_update.unwrap_or("checkout")
    };

    let result = match mode {
        "merge" => {
            let merge_args =
                merge::MergeArgs::try_parse_from(["merge", &oid_str]).map_err(|err| {
                    CliError::fatal(format!("failed to prepare submodule merge: {err}"))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
            merge::execute_safe(merge_args, &child_out).await
        }
        "rebase" => {
            let rebase_args =
                rebase::RebaseArgs::try_parse_from(["rebase", &oid_str]).map_err(|err| {
                    CliError::fatal(format!("failed to prepare submodule rebase: {err}"))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
            rebase::execute_safe(rebase_args, &child_out).await
        }
        _ => {
            let mut argv = vec!["checkout".to_string(), "--detach".to_string()];
            if args.force {
                argv.push("--force".to_string());
            }
            argv.push(oid_str);
            let checkout_args = checkout::CheckoutArgs::try_parse_from(&argv).map_err(|err| {
                CliError::fatal(format!("failed to prepare submodule checkout: {err}"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            checkout::execute_safe(checkout_args, &child_out).await
        }
    };
    drop(guard);
    result
}

async fn run_deinit(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleDeinitArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if !args.all && args.paths.is_empty() {
        return Err(CliError::command_usage(
            "Use '--all' if you really want to deinitialize all submodules",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let gitmodules = load_gitmodules_cli(workdir)?;
    let mut deinitialized = Vec::new();
    for entry in gitmodules.entries() {
        if !args.all && !filter_path_matches(&entry.path, &args.paths) {
            continue;
        }
        validate_submodule_path(&entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_abs = validate_submodule_path_in_worktree(workdir, &entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;

        deinit_clear_submodule_dir(workdir, &entry.path, &sub_abs, args.force).await?;

        unset_submodule_local_config(storage_dir, &entry.name)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed))?;
        if !args.quiet && !output.is_json() {
            println!("Cleared directory '{}'", entry.path);
            println!(
                "Submodule '{}' unregistered for path '{}'",
                entry.name, entry.path
            );
        }
        deinitialized.push(entry.path.clone());
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "deinit",
                "deinitialized": deinitialized,
            }),
            output,
        )?;
    }
    Ok(())
}

async fn submodule_has_local_changes(sub_dir: &Path) -> CliResult<bool> {
    let guard = CwdAndHashGuard::capture()?;
    let _unpinned = WorktreeScope::unpinned();
    guard.change_to(sub_dir)?;
    let unstaged = crate::command::status::changes_to_be_staged().map_err(|err| {
        CliError::fatal(format!("failed to inspect submodule status: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let staged = crate::command::status::changes_to_be_committed().await;
    drop(guard);
    Ok(!unstaged.is_empty() || !staged.is_empty())
}

async fn deinit_clear_submodule_dir(
    workdir: &Path,
    rel_path: &str,
    sub_abs: &Path,
    force: bool,
) -> CliResult<()> {
    #[cfg(unix)]
    {
        let Some(dir_fd) = open_submodule_dir_pinned(workdir, rel_path).map_err(|err| {
            let code = if err.raw_os_error() == Some(libc::ELOOP)
                || err.raw_os_error() == Some(libc::ENOTDIR)
            {
                StableErrorCode::CliInvalidTarget
            } else {
                StableErrorCode::IoReadFailed
            };
            CliError::fatal(format!(
                "refusing to clear submodule directory '{rel_path}': {err}"
            ))
            .with_stable_code(code)
        })?
        else {
            return Ok(());
        };

        if util::resolve_repo_gitdir(sub_abs).is_some() {
            if !force {
                let dirty = submodule_has_local_changes(sub_abs).await?;
                if dirty {
                    return Err(CliError::fatal(format!(
                        "submodule '{rel_path}' contains local modifications; use '-f' to force deinit"
                    ))
                    .with_stable_code(StableErrorCode::RepoStateInvalid));
                }
            }
            clear_dir_fd_contents(&dir_fd).map_err(|err| {
                CliError::fatal(format!(
                    "failed to clear submodule directory '{}': {err}",
                    sub_abs.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        } else {
            let entries = read_dir_fd_entries(&dir_fd).map_err(|err| {
                CliError::fatal(format!(
                    "failed to inspect directory '{}': {err}",
                    sub_abs.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if entries.is_empty() {
                return Ok(());
            }
            if !force {
                return Err(CliError::fatal(format!(
                    "directory '{rel_path}' is not a submodule repository and contains files; use '-f' to force deinit"
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid));
            }
            clear_dir_fd_contents(&dir_fd).map_err(|err| {
                CliError::fatal(format!(
                    "failed to clear directory '{}': {err}",
                    sub_abs.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let meta = match fs::symlink_metadata(sub_abs) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect submodule directory '{}': {err}",
                    sub_abs.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        if meta.file_type().is_symlink()
            || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
            || !meta.is_dir()
        {
            return Err(CliError::fatal(format!(
                "refusing to clear '{rel_path}': path is not a regular directory"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        if util::resolve_repo_gitdir(sub_abs).is_some() {
            if !force {
                let dirty = submodule_has_local_changes(sub_abs).await?;
                if dirty {
                    return Err(CliError::fatal(format!(
                        "submodule '{rel_path}' contains local modifications; use '-f' to force deinit"
                    ))
                    .with_stable_code(StableErrorCode::RepoStateInvalid));
                }
            }
            crate::internal::db::close_cached_db_conn_instances_under_dir(sub_abs)
                .await
                .map_err(|err| {
                    CliError::fatal(format!(
                        "failed to close cached database handles in '{}' before clearing: {err}",
                        sub_abs.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            crate::utils::beneath::clear_cached_root();
            #[cfg(windows)]
            {
                crate::internal::vault::close_vault_backends_under_dir(sub_abs).await;
                crate::command::status_io_worker::shutdown_idle_helpers();
            }
            clear_directory_contents_nofollow_fallback(workdir, rel_path, sub_abs).map_err(
                |err| {
                    CliError::fatal(format!(
                        "failed to clear submodule directory '{}': {err}",
                        sub_abs.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                },
            )?;
        } else {
            let is_empty = fs::read_dir(sub_abs)
                .map_err(|err| {
                    CliError::fatal(format!(
                        "failed to inspect directory '{}': {err}",
                        sub_abs.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .next()
                .is_none();
            if is_empty {
                return Ok(());
            }
            if !force {
                return Err(CliError::fatal(format!(
                    "directory '{rel_path}' is not a submodule repository and contains files; use '-f' to force deinit"
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid));
            }
            clear_directory_contents_nofollow_fallback(workdir, rel_path, sub_abs).map_err(
                |err| {
                    CliError::fatal(format!(
                        "failed to clear directory '{}': {err}",
                        sub_abs.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(unix)]
struct DirStreamGuard(*mut libc::DIR);

#[cfg(unix)]
impl Drop for DirStreamGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `libc::fdopendir` and is uniquely owned here.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

#[cfg(unix)]
fn open_worktree_dir_fd(workdir: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(workdir)
}

#[cfg(unix)]
fn open_submodule_dir_pinned(workdir: &Path, rel_path: &str) -> std::io::Result<Option<fs::File>> {
    use std::{
        ffi::CString,
        os::fd::{AsRawFd, FromRawFd},
    };

    let mut cur_dir = open_worktree_dir_fd(workdir)?;
    for segment in rel_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid submodule path segment in '{rel_path}'"),
            ));
        }
        let c_seg = CString::new(segment).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "submodule path segment contains NUL",
            )
        })?;
        // SAFETY: `cur_dir` is a pinned directory fd, `c_seg` is a single-component CString,
        // and `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` rejects symlinks and non-directories.
        let next_raw = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        // SAFETY: `next_raw` is a freshly opened, uniquely owned directory fd.
        cur_dir = unsafe { fs::File::from_raw_fd(next_raw) };
    }
    Ok(Some(cur_dir))
}

#[cfg(unix)]
fn read_dir_fd_entries(dir_fd: &fs::File) -> std::io::Result<Vec<std::ffi::CString>> {
    use std::{ffi::CStr, os::fd::AsRawFd};

    // SAFETY: `dir_fd` is a valid open directory fd; dup so `fdopendir`/`closedir` does not close `dir_fd`.
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: Reset directory stream offset before reading.
    let _ = unsafe { libc::lseek(dup_fd, 0, libc::SEEK_SET) };
    // SAFETY: `dup_fd` is uniquely owned and transfers ownership to `fdopendir` on success.
    let raw_dir = unsafe { libc::fdopendir(dup_fd) };
    if raw_dir.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `dup_fd`.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    }
    let dir_guard = DirStreamGuard(raw_dir);
    let mut entries = Vec::new();
    loop {
        errno::set_errno(errno::Errno(0));
        // SAFETY: `dir_guard.0` is a valid `DIR*`.
        let ent = unsafe { libc::readdir(dir_guard.0) };
        if ent.is_null() {
            let err_num = errno::errno().0;
            if err_num != 0 {
                return Err(std::io::Error::from_raw_os_error(err_num));
            }
            break;
        }
        // SAFETY: `ent` is non-null and `d_name` is a NUL-terminated C string.
        let name_cstr = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = name_cstr.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        entries.push(name_cstr.to_owned());
    }
    drop(dir_guard);
    Ok(entries)
}

#[cfg(unix)]
fn clear_dir_fd_contents(dir_fd: &fs::File) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let entries = read_dir_fd_entries(dir_fd)?;
    for name in entries {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is a valid directory fd, `name` is a single-component NUL-terminated
        // name, and `AT_SYMLINK_NOFOLLOW` never follows symlinks.
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            return Err(err);
        }
        let file_type = st.st_mode & libc::S_IFMT;
        if file_type == libc::S_IFDIR {
            // SAFETY: `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` ensures we never follow a symlink
            // even if an entry is swapped between `fstatat` and `openat`.
            let child_raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if child_raw < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `child_raw` is a newly opened, uniquely owned directory fd.
            let child_dir = unsafe { fs::File::from_raw_fd(child_raw) };
            clear_dir_fd_contents(&child_dir)?;
            drop(child_dir);
            // SAFETY: `unlinkat(..., AT_REMOVEDIR)` removes the empty directory without following symlinks.
            let rm_rc =
                unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
            if rm_rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
        } else {
            // SAFETY: `unlinkat(..., 0)` unlinks files and symlinks without following targets.
            let rm_rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) };
            if rm_rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

fn remove_submodule_dir_pinned(workdir: &Path, rel_path: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::fd::{AsRawFd, FromRawFd},
        };

        let segments: Vec<&str> = rel_path.split('/').collect();
        let Some((&leaf, parents)) = segments.split_last() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "submodule path must not be empty",
            ));
        };
        let mut parent_dir = open_worktree_dir_fd(workdir)?;
        for segment in parents {
            if segment.is_empty() || *segment == "." || *segment == ".." {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid submodule path segment in '{rel_path}'"),
                ));
            }
            let c_seg = CString::new(*segment).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "submodule path segment contains NUL",
                )
            })?;
            // SAFETY: Pinned no-follow directory traversal beneath `workdir`.
            let next_raw = unsafe {
                libc::openat(
                    parent_dir.as_raw_fd(),
                    c_seg.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Ok(());
                }
                return Err(err);
            }
            // SAFETY: `next_raw` is a freshly opened, uniquely owned directory fd.
            parent_dir = unsafe { fs::File::from_raw_fd(next_raw) };
        }
        if leaf.is_empty() || leaf == "." || leaf == ".." {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid submodule leaf segment in '{rel_path}'"),
            ));
        }
        let c_leaf = CString::new(leaf).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "submodule leaf segment contains NUL",
            )
        })?;
        // SAFETY: Pinned no-follow open of target submodule directory.
        let leaf_raw = unsafe {
            libc::openat(
                parent_dir.as_raw_fd(),
                c_leaf.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if leaf_raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(err);
        }
        // SAFETY: `leaf_raw` is a freshly opened, uniquely owned directory fd.
        let leaf_dir = unsafe { fs::File::from_raw_fd(leaf_raw) };
        clear_dir_fd_contents(&leaf_dir)?;
        drop(leaf_dir);
        // SAFETY: Remove empty target directory relative to pinned `parent_dir`.
        let rm_rc =
            unsafe { libc::unlinkat(parent_dir.as_raw_fd(), c_leaf.as_ptr(), libc::AT_REMOVEDIR) };
        if rm_rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err);
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let sub_abs = validate_submodule_path_in_worktree(workdir, rel_path).map_err(|err| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string())
        })?;
        clear_directory_contents_nofollow_fallback(workdir, rel_path, &sub_abs)?;
        fs::remove_dir(&sub_abs)
    }
}

#[cfg(not(unix))]
fn clear_directory_contents_nofollow_fallback(
    workdir: &Path,
    rel_path: &str,
    dir: &Path,
) -> std::io::Result<()> {
    validate_submodule_path_in_worktree(workdir, rel_path)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()))?;
    clear_dir_nofollow_recursive_fallback(dir)
}

#[cfg(not(unix))]
fn clear_dir_nofollow_recursive_fallback(dir: &Path) -> std::io::Result<()> {
    let dir_meta = fs::symlink_metadata(dir)?;
    if dir_meta.file_type().is_symlink()
        || crate::utils::worktree_blob::metadata_is_directory_reparse(&dir_meta)
        || !dir_meta.is_dir()
    {
        return Err(std::io::Error::other(format!(
            "refusing to traverse non-directory or symlink '{}'",
            dir.display()
        )));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink()
            || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
        {
            crate::utils::worktree_blob::remove_worktree_entry(&path).map_err(|err| {
                std::io::Error::new(err.kind(), format!("'{}': {err}", path.display()))
            })?;
            continue;
        }
        if meta.is_dir() {
            clear_dir_nofollow_recursive_fallback(&path)?;
            fs::remove_dir(&path).map_err(|err| {
                std::io::Error::new(err.kind(), format!("'{}': {err}", path.display()))
            })?;
        } else {
            crate::utils::worktree_blob::remove_worktree_entry(&path).map_err(|err| {
                std::io::Error::new(err.kind(), format!("'{}': {err}", path.display()))
            })?;
        }
    }
    Ok(())
}

async fn run_foreach(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleForeachArgs,
    prefix: &str,
    output: &OutputConfig,
) -> CliResult<()> {
    let (_, index) = load_index_for_storage(storage_dir)?;
    let gitmodules = load_gitmodules_cli(workdir)?;
    let gitlinks = collect_index_gitlinks(&index);
    let ordered = collect_ordered_submodule_paths(&gitmodules, &gitlinks);
    let shell_cmd = args.command.join(" ");
    let canonical_toplevel = util::normalize_canonical_path(
        workdir
            .canonicalize()
            .unwrap_or_else(|_| workdir.to_path_buf()),
    );
    let toplevel_str = canonical_toplevel.to_string_lossy().into_owned();

    for rel_path in ordered {
        validate_submodule_path(&rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_abs = validate_submodule_path_in_worktree(workdir, &rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let Some(sub_storage) = util::resolve_repo_gitdir(&sub_abs) else {
            continue;
        };
        let logical_name = gitmodules
            .find_by_path(&rel_path)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| rel_path.clone());
        let display_path = if prefix.is_empty() {
            rel_path.clone()
        } else {
            format!("{prefix}{rel_path}")
        };
        let (head_oid, _) = read_repo_head(&sub_storage).await.map_err(|err| {
            CliError::fatal(format!(
                "failed to read HEAD in submodule '{}': {err}",
                display_path
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let sha1 = head_oid
            .or_else(|| gitlinks.get(&rel_path).and_then(|(oid, _)| *oid))
            .unwrap_or_else(|| ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind()))
            .to_string();

        if !args.quiet && !output.is_json() {
            println!("Entering '{display_path}'");
        }

        #[cfg(windows)]
        let mut cmd = libra_core::utils::shell_cmd::build_git_posix_shell_script(
            std::ffi::OsStr::new(&shell_cmd),
        )
        .map_err(|error| {
            CliError::fatal(format!(
                "invalid foreach shell command in '{}': {error}",
                display_path
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        #[cfg(not(windows))]
        let mut cmd = {
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", &shell_cmd]);
            command
        };
        cmd.current_dir(&sub_abs)
            .env("name", &logical_name)
            .env("sm_path", &rel_path)
            .env("displaypath", &display_path)
            .env("sha1", &sha1)
            .env("toplevel", &toplevel_str)
            .env("prefix", prefix);

        let status = cmd.status().map_err(|err| {
            CliError::fatal(format!(
                "failed to execute foreach command in '{}': {err}",
                display_path
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !status.success() {
            let code = status.code().unwrap_or(1);
            return Err(CliError::failure(format!(
                "stopping at '{display_path}'; script returned non-zero status"
            ))
            .with_exit_code(code));
        }

        if args.recursive && sub_abs.join(GITMODULES_FILE).is_file() {
            let nested_prefix = format!("{display_path}/");
            Box::pin(run_foreach(
                &sub_abs,
                &sub_storage,
                args,
                &nested_prefix,
                output,
            ))
            .await?;
        }
    }
    Ok(())
}

async fn run_sync(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleSyncArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let gitmodules = load_gitmodules_cli(workdir)?;
    let parent_origin = read_origin_url(storage_dir)
        .await
        .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
    let base_for_relative = parent_origin.as_deref().or_else(|| workdir.to_str());
    let mut synced = Vec::new();

    for entry in gitmodules.entries() {
        if !filter_path_matches(&entry.path, &args.paths) {
            continue;
        }
        let resolved_url = resolve_relative_url(base_for_relative, &entry.url);
        let initialized = is_submodule_initialized(storage_dir, &entry.name)
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoReadFailed))?;
        if initialized {
            set_storage_config(
                storage_dir,
                &submodule_config_key(&entry.name, "url"),
                &resolved_url,
            )
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed))?;
        }
        validate_submodule_path(&entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_abs = validate_submodule_path_in_worktree(workdir, &entry.path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        if let Some(sub_storage) = util::resolve_repo_gitdir(&sub_abs) {
            set_origin_url(&sub_storage, &resolved_url)
                .await
                .map_err(|err| {
                    CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            if !args.quiet && !output.is_json() {
                println!("Synchronizing submodule url for '{}'", entry.path);
            }
            if args.recursive && sub_abs.join(GITMODULES_FILE).is_file() {
                let nested_args = SubmoduleSyncArgs {
                    recursive: true,
                    quiet: args.quiet,
                    paths: Vec::new(),
                };
                Box::pin(run_sync(
                    &sub_abs,
                    &sub_storage,
                    &nested_args,
                    &output.child_output_config(),
                ))
                .await?;
            }
        }
        synced.push(serde_json::json!({
            "name": entry.name,
            "path": entry.path,
            "url": resolved_url,
        }));
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "sync",
                "synced": synced,
            }),
            output,
        )?;
    }
    Ok(())
}

async fn run_set_url(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleSetUrlArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    validate_submodule_url(&args.newurl).map_err(|err| {
        CliError::command_usage(err.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let norm_path = normalize_submodule_path(&args.path);
    validate_submodule_path(&norm_path).map_err(|err| {
        CliError::command_usage(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let mut gitmodules = load_gitmodules_cli(workdir)?;
    let name = {
        let Some(entry) = gitmodules.find_by_path_mut(&norm_path) else {
            return Err(CliError::fatal(format!(
                "no submodule mapping found in .gitmodules for path '{norm_path}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        };
        entry.url = args.newurl.clone();
        entry.name.clone()
    };
    gitmodules.write_to_worktree(workdir).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let sync_args = SubmoduleSyncArgs {
        recursive: false,
        quiet: args.quiet,
        paths: vec![norm_path.clone()],
    };
    run_sync(
        workdir,
        storage_dir,
        &sync_args,
        &output.child_output_config(),
    )
    .await?;

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "set-url",
                "name": name,
                "path": norm_path,
                "url": args.newurl,
            }),
            output,
        )?;
    }
    Ok(())
}

async fn run_set_branch(
    workdir: &Path,
    args: &SubmoduleSetBranchArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if args.branch.is_none() && !args.default {
        return Err(CliError::command_usage(
            "either '--branch <branch>' or '--default' must be specified",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let norm_path = normalize_submodule_path(&args.path);
    validate_submodule_path(&norm_path).map_err(|err| {
        CliError::command_usage(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let mut gitmodules = load_gitmodules_cli(workdir)?;
    let (name, branch_value) = {
        let Some(entry) = gitmodules.find_by_path_mut(&norm_path) else {
            return Err(CliError::fatal(format!(
                "no submodule mapping found in .gitmodules for path '{norm_path}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        };
        if args.default {
            entry.branch = None;
        } else {
            entry.branch = args.branch.clone();
        }
        (entry.name.clone(), entry.branch.clone())
    };
    gitmodules.write_to_worktree(workdir).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "set-branch",
                "name": name,
                "path": norm_path,
                "branch": branch_value,
            }),
            output,
        )?;
    }
    Ok(())
}

fn resolve_summary_limit(requested: Option<usize>) -> CliResult<usize> {
    match requested {
        None => Ok(DEFAULT_SUMMARY_LIMIT),
        Some(n) if n > MAX_SUMMARY_LIMIT => Err(CliError::command_usage(format!(
            "--summary-limit value {n} exceeds maximum allowed limit ({MAX_SUMMARY_LIMIT})"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
        Some(n) => Ok(n),
    }
}

async fn run_summary(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleSummaryArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let limit = resolve_summary_limit(args.summary_limit)?;
    let (_, index) = load_index_for_storage(storage_dir)?;
    let gitlinks = collect_index_gitlinks(&index);
    let head_gitlinks = collect_head_tree_gitlinks(storage_dir).await?;
    let zero_oid = ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind());

    let mut all_paths = BTreeSet::new();
    for k in gitlinks.keys() {
        all_paths.insert(k.clone());
    }
    for k in head_gitlinks.keys() {
        all_paths.insert(k.clone());
    }

    let path_filters = &args.args;
    let mut entries = Vec::new();
    for rel_path in all_paths {
        if !path_filters.is_empty() && !filter_path_matches(&rel_path, path_filters) {
            continue;
        }
        validate_submodule_path(&rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_dir = validate_submodule_path_in_worktree(workdir, &rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let old_oid = if args.files {
            gitlinks.get(&rel_path).and_then(|(oid, _)| *oid)
        } else {
            head_gitlinks.get(&rel_path).copied()
        };
        let sub_storage = util::resolve_repo_gitdir(&sub_dir);
        let new_oid = if args.cached {
            gitlinks.get(&rel_path).and_then(|(oid, _)| *oid)
        } else {
            match sub_storage.as_deref() {
                Some(sub_st) => {
                    let (h, _) = read_repo_head(sub_st).await.map_err(|err| {
                        CliError::fatal(format!("failed to inspect submodule '{rel_path}': {err}"))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    h
                }
                None => gitlinks.get(&rel_path).and_then(|(oid, _)| *oid),
            }
        };
        if old_oid == new_oid {
            continue;
        }
        let old_str = old_oid.unwrap_or(zero_oid).to_string();
        let new_str = new_oid.unwrap_or(zero_oid).to_string();
        let old_short = &old_str[..old_str.len().min(7)];
        let new_short = &new_str[..new_str.len().min(7)];

        let mut subjects = Vec::new();
        if let (Some(sub_st), Some(new_c)) = (sub_storage.as_deref(), new_oid) {
            subjects = collect_submodule_commit_subjects(&rel_path, sub_st, old_oid, new_c, limit)?;
        }
        entries.push(serde_json::json!({
            "path": rel_path,
            "old": old_str,
            "new": new_str,
            "commits": subjects,
        }));
        if !output.is_json() {
            println!(
                "* {rel_path} {old_short}...{new_short} ({}):",
                subjects.len()
            );
            for subj in &subjects {
                println!("  > {subj}");
            }
            println!();
        }
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "summary",
                "entries": entries,
            }),
            output,
        )?;
    }
    Ok(())
}

async fn collect_head_tree_gitlinks(storage_dir: &Path) -> CliResult<BTreeMap<String, ObjectHash>> {
    let mut map = BTreeMap::new();
    let (head_oid_opt, _) = read_repo_head(storage_dir).await.map_err(|err| {
        CliError::fatal(format!("failed to read repository HEAD: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let Some(head_oid) = head_oid_opt else {
        return Ok(map);
    };
    let storage = ClientStorage::try_init(storage_dir.join("objects")).map_err(|err| {
        CliError::fatal(format!("failed to open repository object storage: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let commit_bytes = storage.get(&head_oid).map_err(|err| {
        CliError::fatal(format!("failed to read HEAD commit '{head_oid}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let commit = Commit::from_bytes(&commit_bytes, head_oid).map_err(|err| {
        CliError::fatal(format!("failed to parse HEAD commit '{head_oid}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    walk_tree_gitlinks(&storage, &commit.tree_id, "", &mut map)?;
    Ok(map)
}

fn walk_tree_gitlinks(
    storage: &ClientStorage,
    tree_id: &ObjectHash,
    prefix: &str,
    out: &mut BTreeMap<String, ObjectHash>,
) -> CliResult<()> {
    let bytes = storage.get(tree_id).map_err(|err| {
        CliError::fatal(format!("failed to read tree object '{tree_id}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let tree = Tree::from_bytes(&bytes, *tree_id).map_err(|err| {
        CliError::fatal(format!("failed to parse tree object '{tree_id}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    for item in tree.tree_items {
        let full = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        match item.mode {
            git_internal::internal::object::tree::TreeItemMode::Commit => {
                out.insert(full, item.id);
            }
            git_internal::internal::object::tree::TreeItemMode::Tree => {
                walk_tree_gitlinks(storage, &item.id, &full, out)?;
            }
            _ => {}
        }
    }
    Ok(())
}

const MAX_SUBMODULE_SHALLOW_BYTES: u64 = 4 * 1024 * 1024;

fn load_shallow_boundary_commits(
    submodule_path: &str,
    sub_storage: &Path,
    hash_kind: git_internal::hash::HashKind,
) -> CliResult<BTreeSet<ObjectHash>> {
    use std::io::Read;

    let shallow_path = sub_storage.join("shallow");
    let meta = match fs::symlink_metadata(&shallow_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to read shallow metadata for submodule '{submodule_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if !meta.file_type().is_file() {
        return Err(CliError::fatal(format!(
            "submodule '{submodule_path}' shallow metadata is not a regular file"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let file = fs::File::open(&shallow_path).map_err(|err| {
        CliError::fatal(format!(
            "failed to read shallow metadata for submodule '{submodule_path}': {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_SUBMODULE_SHALLOW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to read shallow metadata for submodule '{submodule_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if (bytes.len() as u64) > MAX_SUBMODULE_SHALLOW_BYTES {
        return Err(CliError::fatal(format!(
            "submodule '{submodule_path}' shallow metadata exceeds maximum size ({MAX_SUBMODULE_SHALLOW_BYTES} bytes)"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let raw = String::from_utf8(bytes).map_err(|err| {
        CliError::fatal(format!(
            "submodule '{submodule_path}' shallow metadata is not valid UTF-8: {err}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let mut set = BTreeSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let oid = crate::internal::object_format::parse_hex_for_kind(hash_kind, trimmed).map_err(
            |err| {
                CliError::fatal(format!(
                    "submodule '{submodule_path}' has invalid shallow boundary commit '{trimmed}': {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            },
        )?;
        set.insert(oid);
    }
    Ok(set)
}

fn collect_submodule_commit_subjects(
    submodule_path: &str,
    sub_storage: &Path,
    old_oid: Option<ObjectHash>,
    new_oid: ObjectHash,
    limit: usize,
) -> CliResult<Vec<String>> {
    let storage = ClientStorage::try_init(sub_storage.join("objects")).map_err(|err| {
        CliError::fatal(format!(
            "failed to open object storage for submodule '{submodule_path}': {err}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let shallow_roots = load_shallow_boundary_commits(submodule_path, sub_storage, new_oid.kind())?;
    let mut subjects = Vec::new();
    let mut cursor = Some(new_oid);
    let mut visited = BTreeSet::new();
    while let Some(oid) = cursor {
        if subjects.len() >= limit || old_oid == Some(oid) || !visited.insert(oid) {
            break;
        }
        let bytes = storage.get(&oid).map_err(|err| {
            CliError::fatal(format!(
                "submodule '{submodule_path}' is missing or cannot read commit '{oid}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let commit = Commit::from_bytes(&bytes, oid).map_err(|err| {
            CliError::fatal(format!(
                "submodule '{submodule_path}' has corrupt commit object '{oid}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let first_line = commit
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        subjects.push(first_line);
        if shallow_roots.contains(&oid) {
            cursor = None;
        } else {
            cursor = commit.parent_commit_ids.first().copied();
        }
    }
    Ok(subjects)
}

async fn run_absorbgitdirs(
    workdir: &Path,
    storage_dir: &Path,
    args: &SubmoduleAbsorbArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let gitmodules = load_gitmodules_cli(workdir)?;
    let (_, index) = load_index_for_storage(storage_dir)?;
    let gitlinks = collect_index_gitlinks(&index);
    let ordered = collect_ordered_submodule_paths(&gitmodules, &gitlinks);
    let mut absorbed = Vec::new();

    for rel_path in ordered {
        if !filter_path_matches(&rel_path, &args.paths) {
            continue;
        }
        validate_submodule_path(&rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let sub_abs = validate_submodule_path_in_worktree(workdir, &rel_path).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        let dot_libra = sub_abs.join(util::ROOT_DIR);
        let logical_name = gitmodules
            .find_by_path(&rel_path)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| rel_path.clone());
        validate_submodule_name(&logical_name).map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;

        let target_module_dir = storage_dir.join("modules").join(&logical_name);
        if dot_libra.is_dir() {
            if let Some(parent) = target_module_dir.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to create modules parent '{}': {err}",
                        parent.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
            if target_module_dir.exists() {
                return Err(CliError::fatal(format!(
                    "cannot absorb '{}': destination '{}' already exists",
                    dot_libra.display(),
                    target_module_dir.display()
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid));
            }
            crate::internal::db::close_cached_db_conn_instances_under_dir(&dot_libra)
                .await
                .map_err(|err| {
                    CliError::fatal(format!(
                        "failed to close cached database handles in '{}' before relocating submodule metadata: {err}",
                        dot_libra.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            crate::utils::beneath::clear_cached_root();
            #[cfg(windows)]
            {
                crate::internal::vault::close_vault_backends_under_dir(&dot_libra).await;
                crate::command::status_io_worker::shutdown_idle_helpers();
            }
            if fs::rename(&dot_libra, &target_module_dir).is_err() {
                copy_dir_recursive(&dot_libra, &target_module_dir).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to move '{}' to '{}': {err}",
                        dot_libra.display(),
                        target_module_dir.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                fs::remove_dir_all(&dot_libra).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to remove original '{}': {err}",
                        dot_libra.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
            let canonical_module = util::normalize_canonical_path(
                target_module_dir
                    .canonicalize()
                    .unwrap_or_else(|_| target_module_dir.clone()),
            );
            fs::write(
                &dot_libra,
                format!("gitdir: {}\n", canonical_module.display()),
            )
            .map_err(|err| {
                CliError::fatal(format!(
                    "failed to write gitdir pointer '{}': {err}",
                    dot_libra.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            let canonical_sub = util::normalize_canonical_path(
                sub_abs.canonicalize().unwrap_or_else(|_| sub_abs.clone()),
            );
            set_storage_config(
                &canonical_module,
                "core.worktree",
                &canonical_sub.to_string_lossy(),
            )
            .await
            .map_err(|err| CliError::fatal(err).with_stable_code(StableErrorCode::IoWriteFailed))?;
            if !output.quiet && !output.is_json() {
                println!(
                    "Migrating git directory of '{}' from\n'{}' to\n'{}'",
                    rel_path,
                    dot_libra.display(),
                    canonical_module.display()
                );
            }
            absorbed.push(rel_path.clone());
        }

        if let Some(sub_storage) = util::resolve_repo_gitdir(&sub_abs)
            && sub_abs.join(GITMODULES_FILE).is_file()
        {
            Box::pin(run_absorbgitdirs(
                &sub_abs,
                &sub_storage,
                &SubmoduleAbsorbArgs::default(),
                &output.child_output_config(),
            ))
            .await?;
        }
    }

    if output.is_json() {
        output::emit_json_data(
            "submodule",
            &serde_json::json!({
                "subcommand": "absorbgitdirs",
                "absorbed": absorbed,
            }),
            output,
        )?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_submodule_subcommands() {
        let default_status = SubmoduleArgs::try_parse_from(["submodule"]).unwrap();
        assert!(default_status.command.is_none());

        let status =
            SubmoduleArgs::try_parse_from(["submodule", "status", "--cached", "--recursive"])
                .unwrap();
        assert!(matches!(
            status.command,
            Some(SubmoduleSubcommand::Status(SubmoduleStatusArgs {
                cached: true,
                recursive: true,
                ..
            }))
        ));

        let add = SubmoduleArgs::try_parse_from([
            "submodule",
            "add",
            "-b",
            "main",
            "--depth",
            "1",
            "https://example.com/sub.git",
            "libs/sub",
        ])
        .unwrap();
        assert!(matches!(add.command, Some(SubmoduleSubcommand::Add(_))));

        let update = SubmoduleArgs::try_parse_from([
            "submodule",
            "update",
            "--init",
            "--recursive",
            "--no-recommend-shallow",
        ])
        .unwrap();
        assert!(matches!(
            update.command,
            Some(SubmoduleSubcommand::Update(SubmoduleUpdateArgs {
                init: true,
                recursive: true,
                no_recommend_shallow: true,
                ..
            }))
        ));

        let foreach = SubmoduleArgs::try_parse_from([
            "submodule",
            "foreach",
            "--recursive",
            "echo $name $sm_path",
        ])
        .unwrap();
        assert!(matches!(
            foreach.command,
            Some(SubmoduleSubcommand::Foreach(_))
        ));

        let set_url = SubmoduleArgs::try_parse_from([
            "submodule",
            "set-url",
            "sub",
            "https://example.com/new.git",
        ])
        .unwrap();
        assert!(matches!(
            set_url.command,
            Some(SubmoduleSubcommand::SetUrl(_))
        ));

        let set_branch =
            SubmoduleArgs::try_parse_from(["submodule", "set-branch", "-b", "dev", "sub"]).unwrap();
        assert!(matches!(
            set_branch.command,
            Some(SubmoduleSubcommand::SetBranch(_))
        ));
    }

    #[test]
    fn resolves_bounded_summary_limit_and_rejects_excessive_values() {
        assert_eq!(
            resolve_summary_limit(None).expect("default summary limit"),
            DEFAULT_SUMMARY_LIMIT
        );
        assert_eq!(resolve_summary_limit(Some(0)).expect("zero limit"), 0);
        assert_eq!(
            resolve_summary_limit(Some(MAX_SUMMARY_LIMIT)).expect("max summary limit"),
            MAX_SUMMARY_LIMIT
        );
        let err = resolve_summary_limit(Some(MAX_SUMMARY_LIMIT + 1))
            .expect_err("limit above MAX_SUMMARY_LIMIT must fail");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(
            err.to_string().contains(&MAX_SUMMARY_LIMIT.to_string()),
            "error should report maximum allowed limit: {err}"
        );
    }

    async fn init_committed_libra_repo(dir: &Path, commits: &[(&str, &str, &str)]) {
        fs::create_dir_all(dir).expect("mkdir repo");
        let _cwd = crate::utils::test::ChangeDirGuard::new(dir);
        let init_args = crate::command::init::InitArgs::parse_from(["init", "-q", "."]);
        crate::command::init::execute_safe(init_args, &OutputConfig::default())
            .await
            .expect("init repo");
        crate::internal::config::ConfigKv::set("user.name", "Sub Test", false)
            .await
            .expect("set user.name");
        crate::internal::config::ConfigKv::set("user.email", "sub@example.com", false)
            .await
            .expect("set user.email");
        for (file, content, msg) in commits {
            fs::write(dir.join(file), content).expect("write commit file");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", file]),
                &OutputConfig::default(),
            )
            .await
            .expect("add file");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::parse_from(["commit", "-m", msg]),
                &OutputConfig::default(),
            )
            .await
            .expect("commit file");
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn e2e_submodule_full_lifecycle_and_clone_recurse() {
        let root = tempfile::tempdir().expect("tempdir");
        let sub_src = root.path().join("sub-src");
        init_committed_libra_repo(
            &sub_src,
            &[("lib.txt", "v1\n", "sub c1"), ("lib.txt", "v2\n", "sub c2")],
        )
        .await;
        let sub_storage = util::resolve_repo_gitdir(&sub_src).expect("sub storage");
        let (sub_head, _) = read_repo_head(&sub_storage).await.expect("sub head");
        let sub_head = sub_head.expect("sub has commit");

        let super_src = root.path().join("super-src");
        init_committed_libra_repo(&super_src, &[("README.md", "super\n", "super init")]).await;

        let sub_url = format!("file://{}", sub_src.display());
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(&super_src);
            // 1. submodule add
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "add", &sub_url, "libs/sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule add");
            assert!(super_src.join(".gitmodules").is_file());
            assert!(super_src.join("libs/sub/lib.txt").is_file());

            // Verify 0o160000 gitlink in parent index
            let (_, idx) = load_index_for_storage(&super_src.join(".libra")).expect("load index");
            let gl = idx.get("libs/sub", 0).expect("gitlink entry");
            assert_eq!(gl.mode, GITLINK_MODE);
            assert_eq!(gl.hash, sub_head);

            // Commit superproject
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::parse_from(["commit", "-m", "add submodule"]),
                &OutputConfig::default(),
            )
            .await
            .expect("commit superproject");

            // 2. status, summary, foreach, set-branch, set-url, sync, absorbgitdirs
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "status"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule status");
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "summary"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule summary");

            let marker = root.path().join("foreach-marker.txt");
            #[cfg(windows)]
            let cmd = format!("echo %name%^|%sm_path%^|%sha1%>\"{}\"", marker.display());
            #[cfg(not(windows))]
            let cmd = format!(
                "printf '%s|%s|%s\\n' \"$name\" \"$sm_path\" \"$sha1\" > \"{}\"",
                marker.display()
            );
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "foreach", &cmd]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule foreach");
            let foreach_out = fs::read_to_string(&marker).expect("read foreach marker");
            assert!(
                foreach_out.contains(&format!("libs/sub|libs/sub|{sub_head}")),
                "unexpected foreach output: {foreach_out}"
            );

            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "set-branch", "-b", "main", "libs/sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule set-branch");
            let gm = Gitmodules::load_from_worktree(&super_src).expect("load .gitmodules");
            assert_eq!(
                gm.find_by_path("libs/sub").unwrap().branch.as_deref(),
                Some("main")
            );

            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "set-url", "libs/sub", &sub_url]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule set-url");
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "sync", "--recursive"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule sync");

            // absorbgitdirs turns `libs/sub/.libra` into a pointer file into parent `modules/`
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "absorbgitdirs"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule absorbgitdirs");
            assert!(
                super_src.join("libs/sub/.libra").is_file(),
                "absorbed .libra must be pointer file"
            );
        }

        // 3. clone --recurse-submodules populates submodule automatically
        let cloned = root.path().join("super-cloned");
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(root.path());
            let clone_args = clone::CloneArgs::parse_from([
                "clone",
                "--recurse-submodules",
                &format!("file://{}", super_src.display()),
                cloned.to_str().unwrap(),
            ]);
            clone::execute_safe(clone_args, &OutputConfig::default())
                .await
                .expect("clone --recurse-submodules");
        }
        assert!(
            cloned.join("libs/sub/lib.txt").is_file(),
            "clone --recurse-submodules must populate libs/sub/lib.txt"
        );
        let cloned_sub_storage =
            util::resolve_repo_gitdir(&cloned.join("libs/sub")).expect("cloned sub storage");
        let (cloned_sub_head, _) = read_repo_head(&cloned_sub_storage)
            .await
            .expect("cloned sub head");
        assert_eq!(cloned_sub_head, Some(sub_head));

        // 4. deinit removes checkout and unregisters config
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(&cloned);
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "deinit", "-f", "libs/sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule deinit");
            assert!(!cloned.join("libs/sub/lib.txt").exists());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn e2e_submodule_shallow_recommendation_and_unshallow_tc0660() {
        let root = tempfile::tempdir().expect("tempdir");
        let sub_src = root.path().join("sub-history");
        init_committed_libra_repo(
            &sub_src,
            &[
                ("f.txt", "1\n", "c1"),
                ("f.txt", "2\n", "c2"),
                ("f.txt", "3\n", "c3"),
            ],
        )
        .await;

        let super_src = root.path().join("super-shallow");
        init_committed_libra_repo(&super_src, &[("root.txt", "r\n", "root")]).await;

        let sub_url = format!("file://{}", sub_src.display());
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(&super_src);
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "add", &sub_url, "sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule add");
            // Mark `submodule.sub.shallow = true` in `.gitmodules` (t5614#8 / TC-0660)
            let mut gm = Gitmodules::load_from_worktree(&super_src).expect("load .gitmodules");
            let mut entry = gm.find_by_path("sub").expect("sub entry").clone();
            entry.shallow = Some(true);
            gm.upsert(entry).expect("upsert shallow entry");
            gm.write_to_worktree(&super_src).expect("write .gitmodules");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", ".gitmodules"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add .gitmodules");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::parse_from([
                    "commit",
                    "-m",
                    "recommend shallow",
                ]),
                &OutputConfig::default(),
            )
            .await
            .expect("commit super");
        }

        // Clone without --recurse-submodules, then run `submodule update --init` (shallow!)
        let clone_a = root.path().join("clone-a");
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(root.path());
            clone::execute_safe(
                clone::CloneArgs::parse_from([
                    "clone",
                    &format!("file://{}", super_src.display()),
                    clone_a.to_str().unwrap(),
                ]),
                &OutputConfig::default(),
            )
            .await
            .expect("clone super");
        }
        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(&clone_a);
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "update", "--init"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule update --init (recommended shallow)");
            let sub_storage = util::resolve_repo_gitdir(&clone_a.join("sub")).expect("sub storage");
            assert!(
                sub_storage.join("shallow").exists(),
                "TC-0660: recommended shallow submodule must have .libra/shallow marker"
            );

            // Now run `submodule update --no-recommend-shallow` to unshallow it!
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "update", "--no-recommend-shallow"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule update --no-recommend-shallow");
            assert!(
                !sub_storage.join("shallow").exists(),
                "TC-0660: --no-recommend-shallow must unshallow recommended shallow submodule"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn absorbgitdirs_and_deinit_release_cached_handles_and_normalize_gitdir_pointer() {
        let root = tempfile::tempdir().expect("tempdir");
        let sub_src = root.path().join("sub-src");
        init_committed_libra_repo(&sub_src, &[("lib.txt", "v1\n", "sub c1")]).await;

        let super_src = root.path().join("super-src");
        init_committed_libra_repo(&super_src, &[("README.md", "super\n", "super init")]).await;
        let sub_url = format!("file://{}", sub_src.display());

        {
            let _cwd = crate::utils::test::ChangeDirGuard::new(&super_src);
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "add", &sub_url, "libs/sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule add absorbed");
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "add", &sub_url, "libs/unabsorbed"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule add unabsorbed");
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "status"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule status");
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "sync"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule sync");

            // Earlier commands cache SQLite pools and pin the worktree root; deinit
            // must release both before clearing an unabsorbed submodule directory.
            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "deinit", "libs/unabsorbed"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule deinit unabsorbed");
            assert!(
                !super_src.join("libs/unabsorbed/lib.txt").exists(),
                "deinit must clear an unabsorbed submodule worktree"
            );

            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "absorbgitdirs"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule absorbgitdirs");

            let pointer_path = super_src.join("libs/sub/.libra");
            assert!(
                pointer_path.is_file(),
                "absorbed `.libra` must become a gitdir pointer file"
            );
            let pointer = fs::read_to_string(&pointer_path).expect("read gitdir pointer");
            let gitdir = pointer
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("gitdir: "))
                .expect("gitdir pointer line");
            assert!(
                Path::new(gitdir).is_dir(),
                "gitdir pointer target must exist: {gitdir}"
            );
            #[cfg(windows)]
            assert!(
                !gitdir.starts_with("\\\\?\\"),
                "gitdir pointer must not emit a verbatim prefix for short paths: {gitdir}"
            );

            let absorbed_storage = util::resolve_repo_gitdir(&super_src.join("libs/sub"))
                .expect("resolve absorbed submodule storage");
            let worktree = get_storage_config(&absorbed_storage, "core.worktree")
                .await
                .expect("read absorbed core.worktree")
                .expect("absorbed submodule core.worktree must be set");
            assert!(
                Path::new(&worktree).is_dir(),
                "core.worktree must point at a directory: {worktree}"
            );
            #[cfg(windows)]
            assert!(
                !worktree.starts_with("\\\\?\\"),
                "core.worktree must not emit a verbatim prefix for short paths: {worktree}"
            );

            execute_safe(
                SubmoduleArgs::parse_from(["submodule", "deinit", "-f", "libs/sub"]),
                &OutputConfig::default(),
            )
            .await
            .expect("submodule deinit absorbed");
            assert!(
                !super_src.join("libs/sub/lib.txt").exists(),
                "deinit -f must clear an absorbed submodule worktree"
            );
        }
    }
}
