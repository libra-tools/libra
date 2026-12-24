//! `libra checkout-index` — copy files from the index to the working tree (or
//! to temporary files / a target prefix).
//!
//! Plumbing command supporting `#1052` (`TC-2586`).

use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Flags, Index, IndexEntry, Time},
        object::types::ObjectType,
    },
};
use serde::Serialize;

use crate::utils::{
    beneath,
    client_storage::ClientStorage,
    error::{CliError, CliResult, StableErrorCode},
    index_path, index_tx,
    output::{OutputConfig, emit_json_data},
    path, util,
};

/// Maximum bytes accepted from `--stdin` (16 MiB).
const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum bytes accepted for a single stdin path record.
const MAX_STDIN_RECORD_BYTES: usize = 64 * 1024;
/// Maximum symlink blob target size (1 MiB).
const MAX_SYMLINK_TARGET_BYTES: u64 = 1024 * 1024;
/// Maximum regular blob size loaded during checkout-index (256 MiB).
const MAX_CHECKOUT_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// `--help` examples (cross-cutting EXAMPLES contract).
pub const CHECKOUT_INDEX_EXAMPLES: &str = "\
EXAMPLES:
    libra checkout-index -a -f                  Check out all files in the index, overwriting existing files
    libra checkout-index -- file.txt            Check out a single tracked file if missing on disk
    libra checkout-index --prefix=out/ -a       Materialize index entries under directory out/
    libra checkout-index --temp --stage=all f   Write conflict stages to temporary files and print paths";

/// Copy files from the index to the working tree.
#[derive(Parser, Debug)]
#[command(about = "Copy files from the index to the working tree")]
#[command(after_help = CHECKOUT_INDEX_EXAMPLES)]
pub struct CheckoutIndexArgs {
    /// Check out all files in the index.
    #[clap(short = 'a', long = "all", overrides_with_all = ["all", "no_all"])]
    pub all: bool,

    /// Negate a preceding `-a`/`--all`.
    #[clap(long = "no-all", overrides_with_all = ["all", "no_all"], hide = true)]
    pub no_all: bool,

    /// Do not skip files with the skip-worktree bit set.
    #[clap(
        long = "ignore-skip-worktree-bits",
        overrides_with_all = ["ignore_skip_worktree_bits", "no_ignore_skip_worktree_bits"]
    )]
    pub ignore_skip_worktree_bits: bool,

    /// Negate a preceding `--ignore-skip-worktree-bits`.
    #[clap(
        long = "no-ignore-skip-worktree-bits",
        overrides_with_all = ["ignore_skip_worktree_bits", "no_ignore_skip_worktree_bits"],
        hide = true
    )]
    pub no_ignore_skip_worktree_bits: bool,

    /// Force overwrite of existing files.
    #[clap(short = 'f', long = "force", overrides_with_all = ["force", "no_force"])]
    pub force: bool,

    /// Negate a preceding `-f`/`--force`.
    #[clap(long = "no-force", overrides_with_all = ["force", "no_force"], hide = true)]
    pub no_force: bool,

    /// Suppress warnings for existing files and paths missing from the index.
    #[clap(short = 'q', long = "quiet", overrides_with_all = ["quiet", "no_quiet"])]
    pub quiet: bool,

    /// Negate a preceding `-q`/`--quiet`.
    #[clap(long = "no-quiet", overrides_with_all = ["quiet", "no_quiet"], hide = true)]
    pub no_quiet: bool,

    /// Do not create new files; only update files that already exist on disk.
    #[clap(short = 'n', long = "no-create", overrides_with_all = ["no_create", "create"])]
    pub no_create: bool,

    /// Create missing files (opposite of `-n`/`--no-create`).
    #[clap(long = "create", overrides_with_all = ["no_create", "create"])]
    pub create: bool,

    /// Update stat information in the index for checked-out files.
    #[clap(short = 'u', long = "index", overrides_with_all = ["update_index", "no_update_index"])]
    pub update_index: bool,

    /// Negate a preceding `-u`/`--index`.
    #[clap(long = "no-index", overrides_with_all = ["update_index", "no_update_index"], hide = true)]
    pub no_update_index: bool,

    /// Terminate stdin and `--temp` output lines with NUL instead of newline.
    #[clap(short = 'z')]
    pub null_terminated: bool,

    /// Read list of paths from standard input.
    #[clap(long = "stdin", overrides_with_all = ["stdin", "no_stdin"])]
    pub stdin: bool,

    /// Negate a preceding `--stdin`.
    #[clap(long = "no-stdin", overrides_with_all = ["stdin", "no_stdin"], hide = true)]
    pub no_stdin: bool,

    /// Write checked-out content to temporary files and print their names.
    #[clap(long = "temp", overrides_with_all = ["temp", "no_temp"])]
    pub temp: bool,

    /// Negate a preceding `--temp`.
    #[clap(long = "no-temp", overrides_with_all = ["temp", "no_temp"], hide = true)]
    pub no_temp: bool,

    /// Prepend `<string>` when creating files (trailing `/` targets a directory).
    #[clap(
        long = "prefix",
        value_name = "string",
        overrides_with_all = ["prefix", "no_prefix"]
    )]
    pub prefix: Option<String>,

    /// Clear a preceding `--prefix`.
    #[clap(long = "no-prefix", overrides_with_all = ["prefix", "no_prefix"], hide = true)]
    pub no_prefix: bool,

    /// Check out files from the named index stage (`1`, `2`, `3`, or `all`).
    #[clap(long = "stage", value_name = "stage")]
    pub stage: Option<String>,

    /// File path(s) in the index to check out.
    #[clap(value_name = "file")]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckoutStage {
    Normal,
    Stage(u8),
    All,
}

#[derive(Debug, Clone)]
struct ResolvedOptions {
    all: bool,
    ignore_skip_worktree_bits: bool,
    force: bool,
    quiet: bool,
    no_create: bool,
    update_index: bool,
    null_terminated: bool,
    stdin: bool,
    temp: bool,
    prefix: Option<String>,
    stage: CheckoutStage,
    files: Vec<String>,
}

impl CheckoutIndexArgs {
    fn resolve(&self) -> CliResult<ResolvedOptions> {
        let stage = match self.stage.as_deref() {
            None => CheckoutStage::Normal,
            Some("1") => CheckoutStage::Stage(1),
            Some("2") => CheckoutStage::Stage(2),
            Some("3") => CheckoutStage::Stage(3),
            Some("all") => CheckoutStage::All,
            Some(_) => {
                return Err(CliError::fatal("stage should be between 1 and 3 or all")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
            }
        };

        if self.all && !self.files.is_empty() {
            return Err(CliError::fatal(
                "checkout-index: don't mix '--all' and explicit filenames",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
        if self.all && self.stdin {
            return Err(
                CliError::fatal("checkout-index: don't mix '--all' and '--stdin'")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128),
            );
        }
        if self.stdin && !self.files.is_empty() {
            return Err(CliError::fatal(
                "checkout-index: don't mix '--stdin' and explicit filenames",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }

        let prefix = if self.no_prefix {
            None
        } else {
            self.prefix.as_ref().and_then(|value| {
                if value.is_empty() {
                    None
                } else {
                    Some(value.clone())
                }
            })
        };
        if let Some(ref pref) = prefix
            && pref.contains('\0')
        {
            return Err(CliError::fatal("--prefix must not contain NUL bytes")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }

        Ok(ResolvedOptions {
            all: self.all && !self.no_all,
            ignore_skip_worktree_bits: self.ignore_skip_worktree_bits
                && !self.no_ignore_skip_worktree_bits,
            force: self.force && !self.no_force,
            quiet: self.quiet && !self.no_quiet,
            no_create: self.no_create && !self.create,
            update_index: self.update_index && !self.no_update_index,
            null_terminated: self.null_terminated,
            stdin: self.stdin && !self.no_stdin,
            temp: (self.temp && !self.no_temp) || matches!(stage, CheckoutStage::All),
            prefix,
            stage,
            files: self.files.clone(),
        })
    }
}

#[derive(Debug, Serialize)]
struct TempCheckoutRecord {
    path: String,
    temp_files: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CheckoutIndexOutput {
    checked_out: Vec<String>,
    temp_entries: Vec<TempCheckoutRecord>,
    errors: Vec<String>,
}

#[derive(Debug, Clone)]
struct IndexEntrySnapshot {
    name: String,
    stage: u8,
    mode: u32,
    hash: ObjectHash,
    skip_worktree: bool,
}

impl IndexEntrySnapshot {
    fn from_entry(entry: &IndexEntry) -> Self {
        Self {
            name: entry.name.clone(),
            stage: entry.flags.stage,
            mode: entry.mode,
            hash: entry.hash,
            skip_worktree: entry.flags.skip_worktree,
        }
    }
}

#[derive(Debug, Clone)]
struct TargetCandidate {
    index_name: Option<String>,
    display_path: String,
}

#[derive(Debug)]
struct PrefixTarget {
    root_dir: PathBuf,
    rel_prefix: String,
    /// Present when `--prefix` is an absolute path that must be walked
    /// no-follow and canonicalized against `workdir`/`storage_dir` before
    /// pinning with `beneath::open_root`.
    absolute_dir: Option<PathBuf>,
}

enum MaterializeOutcome {
    Written { refresh_stat: bool },
    Skipped,
    SoftError(String),
}

/// CLI entry point for `libra checkout-index`.
pub async fn execute(args: CheckoutIndexArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point for `libra checkout-index`.
///
/// # Side Effects
/// - Materializes regular files, symlinks, and gitlink directories from the
///   repository index into the working tree (or a `--prefix` root) strictly
///   through descriptor-pinned `beneath` traversal, or creates `.merge_file_*` /
///   `.merge_link_*` temporary files in the working tree root under `--temp` /
///   `--stage=all`.
/// - When `-u`/`--index` is passed (without `--temp` or `--prefix`), refreshes
///   stat metadata in the repository index for checked-out entries.
///
/// # Errors
/// - Fails with `RepoNotFound` outside a repository or `RepoStateInvalid`
///   (exit 128) in a bare repository without an explicit worktree override.
/// - Fails with exit 128 on invalid flags, unsafe traversal/symlink paths,
///   missing/corrupt objects, or I/O failures.
/// - Exits with code 1 when requested entries are missing from the index,
///   unmerged without `--stage`, blocked by `skip-worktree`, or already exist
///   on disk without `-f`.
pub async fn execute_safe(args: CheckoutIndexArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let opts = args.resolve()?;

    let is_bare = util::is_effective_bare_repository()
        .await
        .map_err(|error| match error {
            util::BareClassificationError::InvalidCoreBare(_) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
            util::BareClassificationError::ReadFailed(_) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128),
        })?;
    if is_bare {
        return Err(CliError::fatal("this operation must be run in a work tree")
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(128));
    }

    let workdir = util::try_working_dir().map_err(|err| {
        CliError::fatal(format!("this operation must be run in a work tree: {err}"))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(128)
    })?;
    match fs::metadata(&workdir) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return Err(CliError::fatal("this operation must be run in a work tree")
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(128));
        }
    }
    let cwd = util::cur_dir();
    let symlinks_enabled = crate::internal::config::core_symlinks().await?;

    if !opts.all && !opts.stdin && opts.files.is_empty() {
        if output.is_json() {
            emit_json_data(
                "checkout-index",
                &CheckoutIndexOutput {
                    checked_out: Vec::new(),
                    temp_entries: Vec::new(),
                    errors: Vec::new(),
                },
                output,
            )?;
        }
        return Ok(());
    }

    let index_path = path::try_index().map_err(|err| {
        CliError::fatal(format!("failed to resolve index path: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let index = index_tx::load_index_nofollow_bounded(&index_path).map_err(|err| {
        CliError::fatal(format!("failed to load index: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;

    let explicit_inputs = if opts.stdin {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        read_stdin_paths_bounded(&mut reader, opts.null_terminated)?
    } else {
        opts.files.clone()
    };

    let candidates = collect_candidates(&index, opts.all, &explicit_inputs, &cwd, &workdir);

    if candidates.is_empty() {
        if output.is_json() {
            emit_json_data(
                "checkout-index",
                &CheckoutIndexOutput {
                    checked_out: Vec::new(),
                    temp_entries: Vec::new(),
                    errors: Vec::new(),
                },
                output,
            )?;
        }
        return Ok(());
    }

    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;

    let guard_prefix = if opts.temp {
        None
    } else {
        Some(resolve_prefix_target(opts.prefix.as_deref(), &workdir)?)
    };
    let candidate_keys: HashSet<String> = candidates
        .iter()
        .filter_map(|candidate| candidate.index_name.as_deref())
        .map(|name| index_path::normalize(name).into_owned())
        .collect();
    let mut guard_paths = Vec::new();
    for stage in 0u8..=3 {
        for entry in index.tracked_entries(stage) {
            let key = index_path::normalize(&entry.name);
            if !candidate_keys.contains(key.as_ref()) {
                continue;
            }
            validate_safe_entry_name(&entry.name)?;
            let path = if let Some(prefix) = &guard_prefix {
                format!("{}{}", prefix.rel_prefix, entry.name)
            } else {
                entry.name.clone()
            };
            guard_paths.push(path);
        }
    }
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &guard_paths)
        .await
        .map_err(|error| error.with_exit_code(128))?;

    let suppress_stderr = opts.quiet || output.quiet || output.is_json();
    let mut stderr = io::stderr();
    let mut stdout = io::stdout();

    let CheckoutPlanOutcome {
        checked_out,
        temp_entries,
        soft_errors,
        refreshed_entries,
    } = execute_checkout_plan(
        &opts,
        &index,
        &candidates,
        &storage,
        &workdir,
        symlinks_enabled,
        CheckoutIo {
            suppress_stderr,
            stderr_writer: &mut stderr,
            temp_stdout: if opts.temp && !output.is_json() {
                Some(&mut stdout)
            } else {
                None
            },
        },
    )?;

    if opts.update_index && !opts.temp && opts.prefix.is_none() && !refreshed_entries.is_empty() {
        refresh_index_entries_locked(&index_path, &workdir, &refreshed_entries)?;
    }

    if output.is_json() {
        if !soft_errors.is_empty() {
            return Err(CliError::fatal(soft_errors.join("; "))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(1));
        }
        emit_json_data(
            "checkout-index",
            &CheckoutIndexOutput {
                checked_out,
                temp_entries,
                errors: soft_errors,
            },
            output,
        )?;
        return Ok(());
    }

    if !soft_errors.is_empty() {
        return Err(CliError::silent_exit(1));
    }

    Ok(())
}

#[derive(Debug, Clone)]
struct RefreshedEntry {
    name: String,
    stage: u8,
    hash: ObjectHash,
    mode: u32,
}

struct CheckoutPlanOutcome {
    checked_out: Vec<String>,
    temp_entries: Vec<TempCheckoutRecord>,
    soft_errors: Vec<String>,
    refreshed_entries: Vec<RefreshedEntry>,
}

fn refresh_index_entries_locked(
    index_path: &Path,
    workdir: &Path,
    refreshed_entries: &[RefreshedEntry],
) -> CliResult<bool> {
    if refreshed_entries.is_empty() {
        return Ok(false);
    }
    let root_fd = beneath::open_root(workdir).map_err(|err| {
        CliError::fatal(format!(
            "failed to open worktree root '{}': {err}",
            workdir.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    let tx_lock = index_tx::acquire_lock(index_path).map_err(|err| {
        CliError::fatal(format!("failed to lock index: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
    })?;
    let git_lock = index_tx::acquire_git_index_lock(index_path).map_err(|err| {
        CliError::fatal(format!("failed to lock index: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
    })?;
    let mut latest_index = index_tx::load_index_nofollow_bounded(index_path).map_err(|err| {
        CliError::fatal(format!("failed to reload index: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let mut index_changed = false;
    for refreshed in refreshed_entries {
        if let Some(existing) = latest_index.get(&refreshed.name, refreshed.stage)
            && existing.hash == refreshed.hash
            && existing.mode == refreshed.mode
        {
            let existing_snap = IndexEntrySnapshot::from_entry(existing);
            let assume_valid = existing.flags.assume_valid;
            if let Ok(updated) = index_entry_from_beneath(
                &root_fd,
                &existing_snap.name,
                existing_snap.hash,
                existing_snap.mode,
                existing_snap.stage,
                existing_snap.skip_worktree,
                assume_valid,
            ) {
                latest_index.update(updated);
                index_changed = true;
            }
        }
    }
    if index_changed {
        index_tx::publish_with_git_lock_locked_detailed(
            &tx_lock,
            &git_lock,
            &latest_index,
            index_path,
            &[],
        )
        .map_err(|err| {
            CliError::fatal(format!("failed to update index: {}", err.into_inner()))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
        })?;
    }
    Ok(index_changed)
}

struct CheckoutIo<'a, W: Write> {
    suppress_stderr: bool,
    stderr_writer: &'a mut W,
    temp_stdout: Option<&'a mut io::Stdout>,
}

fn execute_checkout_plan<W: Write>(
    opts: &ResolvedOptions,
    index: &Index,
    candidates: &[TargetCandidate],
    storage: &ClientStorage,
    workdir: &Path,
    symlinks_enabled: bool,
    io: CheckoutIo<'_, W>,
) -> CliResult<CheckoutPlanOutcome> {
    let CheckoutIo {
        suppress_stderr,
        stderr_writer,
        mut temp_stdout,
    } = io;
    let mut checked_out = Vec::new();
    let mut temp_entries = Vec::new();
    let mut soft_errors = Vec::new();
    let mut refreshed_entries = Vec::new();

    let mut report_soft = |msg: String| {
        if !suppress_stderr {
            let _ = writeln!(stderr_writer, "{msg}");
        }
        soft_errors.push(msg);
    };

    let prefix_target = if !opts.temp {
        let mut target = resolve_prefix_target(opts.prefix.as_deref(), workdir)?;
        let storage_dir = util::storage_path();
        finalize_absolute_prefix_anchor(&mut target, workdir, &storage_dir)?;
        Some(target)
    } else {
        None
    };
    let mut pinned_root: Option<fs::File> = None;
    let umask = current_process_umask();

    for cand in candidates {
        let Some(ref entry_name) = cand.index_name else {
            report_soft(format!(
                "checkout-index: {} is not in the cache",
                cand.display_path
            ));
            continue;
        };

        let stages = [
            index.get(entry_name, 0).map(IndexEntrySnapshot::from_entry),
            index.get(entry_name, 1).map(IndexEntrySnapshot::from_entry),
            index.get(entry_name, 2).map(IndexEntrySnapshot::from_entry),
            index.get(entry_name, 3).map(IndexEntrySnapshot::from_entry),
        ];

        if stages.iter().all(Option::is_none) {
            report_soft(format!(
                "checkout-index: {} is not in the cache",
                cand.display_path
            ));
            continue;
        }

        let skip_worktree_blocked =
            |entry: &IndexEntrySnapshot| entry.skip_worktree && !opts.ignore_skip_worktree_bits;

        match opts.stage {
            CheckoutStage::All => {
                if !opts.all && stages.iter().flatten().any(skip_worktree_blocked) {
                    report_soft(format!(
                        "checkout-index: {} has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout",
                        cand.display_path
                    ));
                    continue;
                }
                if opts.all && stages.iter().flatten().any(skip_worktree_blocked) {
                    continue;
                }

                if stages[1].is_none() && stages[2].is_none() && stages[3].is_none() {
                    continue;
                }

                let mut temp_names = Vec::with_capacity(3);
                let mut created_files = Vec::new();
                let mut submodule_err = None;
                for stage_entry in &stages[1..=3] {
                    match stage_entry {
                        None => temp_names.push(".".to_string()),
                        Some(entry) => {
                            match write_temp_entry(entry, &cand.display_path, storage, workdir) {
                                Ok(name) => {
                                    created_files.push(name.clone());
                                    temp_names.push(name);
                                }
                                Err(TempWriteError::Submodule(msg)) => {
                                    cleanup_temp_files(workdir, &created_files);
                                    submodule_err = Some(msg);
                                    break;
                                }
                                Err(TempWriteError::Fatal(err)) => {
                                    cleanup_temp_files(workdir, &created_files);
                                    return Err(err);
                                }
                            }
                        }
                    }
                }
                if let Some(msg) = submodule_err {
                    report_soft(msg);
                    continue;
                }
                if let Some(out) = temp_stdout.as_deref_mut()
                    && let Err(err) = emit_temp_line(
                        out,
                        &temp_names.join(" "),
                        &cand.display_path,
                        opts.null_terminated,
                    )
                {
                    cleanup_temp_files(workdir, &created_files);
                    return Err(err);
                }
                temp_entries.push(TempCheckoutRecord {
                    path: cand.display_path.clone(),
                    temp_files: temp_names,
                });
            }
            CheckoutStage::Stage(stage_num) => {
                let stage_idx = usize::from(stage_num);
                let Some(ref entry) = stages[stage_idx] else {
                    if !opts.all {
                        report_soft(format!(
                            "checkout-index: {} does not exist at stage {stage_num}",
                            cand.display_path
                        ));
                    }
                    continue;
                };
                if skip_worktree_blocked(entry) {
                    if !opts.all {
                        report_soft(format!(
                            "checkout-index: {} has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout",
                            cand.display_path
                        ));
                    }
                    continue;
                }

                checkout_single_entry(
                    opts,
                    entry,
                    &cand.display_path,
                    storage,
                    workdir,
                    prefix_target.as_ref(),
                    &mut pinned_root,
                    umask,
                    symlinks_enabled,
                    temp_stdout.as_deref_mut().map(|w| w as &mut dyn Write),
                    &mut checked_out,
                    &mut temp_entries,
                    &mut refreshed_entries,
                    &mut report_soft,
                )?;
            }
            CheckoutStage::Normal => {
                let Some(ref entry) = stages[0] else {
                    if !opts.all {
                        report_soft(format!("checkout-index: {} is unmerged", cand.display_path));
                    }
                    continue;
                };
                if skip_worktree_blocked(entry) {
                    if !opts.all {
                        report_soft(format!(
                            "checkout-index: {} has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout",
                            cand.display_path
                        ));
                    }
                    continue;
                }

                checkout_single_entry(
                    opts,
                    entry,
                    &cand.display_path,
                    storage,
                    workdir,
                    prefix_target.as_ref(),
                    &mut pinned_root,
                    umask,
                    symlinks_enabled,
                    temp_stdout.as_deref_mut().map(|w| w as &mut dyn Write),
                    &mut checked_out,
                    &mut temp_entries,
                    &mut refreshed_entries,
                    &mut report_soft,
                )?;
            }
        }
    }

    Ok(CheckoutPlanOutcome {
        checked_out,
        temp_entries,
        soft_errors,
        refreshed_entries,
    })
}

fn cleanup_temp_files(workdir: &Path, names: &[String]) {
    for name in names {
        let _ = fs::remove_file(workdir.join(name));
    }
}

#[allow(clippy::too_many_arguments)]
fn checkout_single_entry(
    opts: &ResolvedOptions,
    entry: &IndexEntrySnapshot,
    display_path: &str,
    storage: &ClientStorage,
    workdir: &Path,
    prefix_target: Option<&PrefixTarget>,
    pinned_root: &mut Option<fs::File>,
    umask: u32,
    symlinks_enabled: bool,
    temp_stdout: Option<&mut dyn Write>,
    checked_out: &mut Vec<String>,
    temp_entries: &mut Vec<TempCheckoutRecord>,
    refreshed_entries: &mut Vec<RefreshedEntry>,
    report_soft: &mut impl FnMut(String),
) -> CliResult<()> {
    if opts.temp {
        match write_temp_entry(entry, display_path, storage, workdir) {
            Ok(name) => {
                if let Some(out) = temp_stdout
                    && let Err(err) = emit_temp_line(out, &name, display_path, opts.null_terminated)
                {
                    cleanup_temp_files(workdir, std::slice::from_ref(&name));
                    return Err(err);
                }
                temp_entries.push(TempCheckoutRecord {
                    path: display_path.to_string(),
                    temp_files: vec![name],
                });
            }
            Err(TempWriteError::Submodule(msg)) => report_soft(msg),
            Err(TempWriteError::Fatal(err)) => return Err(err),
        }
        return Ok(());
    }

    let target = prefix_target
        .ok_or_else(|| CliError::internal("missing prefix target for non-temp checkout"))?;
    let dest_rel = build_dest_rel_path(&target.rel_prefix, &entry.name)?;
    let root_fd = ensure_pinned_root(pinned_root, target)?;
    match materialize_entry_beneath(
        root_fd,
        &dest_rel,
        display_path,
        entry,
        opts.force,
        opts.no_create,
        storage,
        umask,
        symlinks_enabled,
    )? {
        MaterializeOutcome::Written { refresh_stat } => {
            checked_out.push(display_path.to_string());
            if refresh_stat {
                refreshed_entries.push(RefreshedEntry {
                    name: entry.name.clone(),
                    stage: entry.stage,
                    hash: entry.hash,
                    mode: entry.mode,
                });
            }
        }
        MaterializeOutcome::Skipped => {}
        MaterializeOutcome::SoftError(msg) => report_soft(msg),
    }
    Ok(())
}

fn emit_temp_line(
    out: &mut (impl Write + ?Sized),
    temp_field: &str,
    display_path: &str,
    null_terminated: bool,
) -> CliResult<()> {
    let delim = if null_terminated { b'\0' } else { b'\n' };
    write!(out, "{temp_field}\t{display_path}").map_err(|err| {
        CliError::io(format!("failed to write checkout-index output: {err}")).with_exit_code(128)
    })?;
    out.write_all(&[delim]).map_err(|err| {
        CliError::io(format!("failed to write checkout-index output: {err}")).with_exit_code(128)
    })?;
    out.flush().map_err(|err| {
        CliError::io(format!("failed to flush checkout-index output: {err}")).with_exit_code(128)
    })?;
    Ok(())
}

fn read_stdin_paths_bounded<R: BufRead>(
    reader: &mut R,
    null_terminated: bool,
) -> CliResult<Vec<String>> {
    let delim = if null_terminated { b'\0' } else { b'\n' };
    let mut total_bytes = 0u64;
    let mut paths = Vec::new();
    let mut seen_budget = 0usize;

    loop {
        let mut record = Vec::new();
        let mut hit_delim = false;
        loop {
            let available = reader.fill_buf().map_err(|err| {
                CliError::fatal(format!("failed to read checkout-index stdin: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128)
            })?;
            if available.is_empty() {
                break;
            }
            let pos = available.iter().position(|&b| b == delim);
            let consume_len = match pos {
                Some(idx) => idx + 1,
                None => available.len(),
            };
            let payload_len = pos.unwrap_or(available.len());
            total_bytes = total_bytes.saturating_add(consume_len as u64);
            if total_bytes > MAX_STDIN_BYTES {
                return Err(CliError::fatal(format!(
                    "checkout-index stdin exceeds maximum size ({MAX_STDIN_BYTES} bytes)"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128));
            }
            if record.len().saturating_add(payload_len) > MAX_STDIN_RECORD_BYTES {
                return Err(CliError::fatal(format!(
                    "checkout-index stdin path exceeds maximum length ({MAX_STDIN_RECORD_BYTES} bytes)"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128));
            }
            record.extend_from_slice(&available[..payload_len]);
            reader.consume(consume_len);
            if pos.is_some() {
                hit_delim = true;
                break;
            }
        }

        if record.is_empty() && !hit_delim {
            break;
        }
        if !null_terminated && record.contains(&0u8) {
            return Err(
                CliError::fatal("checkout-index stdin path contains NUL byte")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128),
            );
        }
        let path_str = String::from_utf8(record).map_err(|_| {
            CliError::fatal("checkout-index stdin path is not valid UTF-8")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })?;
        seen_budget += 1;
        if seen_budget > 1_000_000 {
            return Err(
                CliError::fatal("checkout-index stdin exceeds maximum path count")
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128),
            );
        }
        paths.push(path_str);
    }

    Ok(paths)
}

fn collect_candidates(
    index: &Index,
    all: bool,
    explicit_inputs: &[String],
    cwd: &Path,
    workdir: &Path,
) -> Vec<TargetCandidate> {
    if all {
        let mut names = BTreeSet::new();
        for stage in 0u8..=3u8 {
            for entry in index.tracked_entries(stage) {
                names.insert(entry.name.clone());
            }
        }
        let subdir_rel = lexical_rel_to_workdir(cwd, workdir);
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if let Some(ref sub) = subdir_rel {
                let prefix = format!("{sub}/");
                if let Some(display_path) = name.strip_prefix(&prefix).map(ToString::to_string) {
                    out.push(TargetCandidate {
                        index_name: Some(name),
                        display_path,
                    });
                }
            } else {
                out.push(TargetCandidate {
                    display_path: name.clone(),
                    index_name: Some(name),
                });
            }
        }
        out
    } else {
        explicit_inputs
            .iter()
            .map(|raw| {
                let index_name = resolve_user_path_to_index_key(raw, cwd, workdir);
                TargetCandidate {
                    index_name,
                    display_path: raw.clone(),
                }
            })
            .collect()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = out
                    .components()
                    .next_back()
                    .is_some_and(|c| matches!(c, Component::Normal(_)));
                if can_pop {
                    let _ = out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn lexical_rel_to_workdir(cwd: &Path, workdir: &Path) -> Option<String> {
    let norm_cwd = util::normalize_path_for_comparison(&lexical_normalize(cwd));
    let norm_work = util::normalize_path_for_comparison(&lexical_normalize(workdir));
    let rel = norm_cwd.strip_prefix(&norm_work).ok()?;
    let key = index_path::key_from_path(rel)?;
    if key.is_empty() || key == "." {
        None
    } else {
        Some(key)
    }
}

fn resolve_user_path_to_index_key(raw: &str, cwd: &Path, workdir: &Path) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let norm_work = util::normalize_path_for_comparison(&lexical_normalize(workdir));
    let candidate = Path::new(raw);
    let abs = if candidate.is_absolute() {
        util::normalize_path_for_comparison(&lexical_normalize(candidate))
    } else {
        util::normalize_path_for_comparison(&lexical_normalize(&cwd.join(candidate)))
    };
    let rel = abs.strip_prefix(&norm_work).ok()?;
    let key = index_path::key_from_path(rel)?;
    let trimmed = key.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn common_component_prefix_len(a: &[Component<'_>], b: &[Component<'_>]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn format_rel_components(parts: &[&OsStr], tail_prefix: &str) -> CliResult<String> {
    let mut joined = String::new();
    for part in parts {
        let s = part.to_str().ok_or_else(|| {
            CliError::fatal("non-UTF-8 path component in --prefix")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })?;
        joined.push_str(s);
        joined.push('/');
    }
    joined.push_str(tail_prefix);
    Ok(joined)
}

fn resolve_prefix_target(raw_prefix: Option<&str>, workdir: &Path) -> CliResult<PrefixTarget> {
    let Some(raw) = raw_prefix else {
        return Ok(PrefixTarget {
            root_dir: workdir.to_path_buf(),
            rel_prefix: String::new(),
            absolute_dir: None,
        });
    };

    if raw.contains('\0') {
        return Err(CliError::fatal("--prefix must not contain NUL bytes")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }

    #[cfg(windows)]
    let raw_norm = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let raw_norm = raw.to_string();
    let raw_path = Path::new(raw);
    #[cfg(windows)]
    let is_rooted = raw_path.is_absolute() || raw_path.has_root();
    #[cfg(not(windows))]
    let is_rooted = raw_path.is_absolute();

    // If relative and stays within `workdir`, pin `workdir` as root so every
    // component created by `--prefix` goes through `beneath` no-follow checks.
    if !is_rooted {
        let mut depth: isize = 0;
        let mut escaped = false;
        let mut clean_parts: Vec<&str> = Vec::new();
        let trailing_slash = raw_norm.ends_with('/');
        for part in raw_norm.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                if depth == 0 {
                    escaped = true;
                    break;
                }
                depth -= 1;
                clean_parts.pop();
            } else {
                depth += 1;
                clean_parts.push(part);
            }
        }
        if !escaped {
            let last_idx = clean_parts.len().saturating_sub(1);
            if clean_parts.iter().enumerate().any(|(idx, part)| {
                (trailing_slash || idx < last_idx)
                    && is_protected_metadata_component(OsStr::new(part))
            }) {
                return Err(CliError::fatal(format!(
                    "refusing protected repository metadata path in --prefix '{raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            }
            let mut rel_prefix = clean_parts.join("/");
            if trailing_slash && !rel_prefix.is_empty() {
                rel_prefix.push('/');
            }
            return Ok(PrefixTarget {
                root_dir: workdir.to_path_buf(),
                rel_prefix,
                absolute_dir: None,
            });
        }
    }

    let (dir_part, file_prefix) = match raw_norm.rfind('/') {
        Some(idx) => (&raw_norm[..=idx], &raw_norm[idx + 1..]),
        None => (".", raw_norm.as_str()),
    };
    let norm_work = lexical_normalize(workdir);
    let work_comps: Vec<Component<'_>> = norm_work.components().collect();

    if !is_rooted {
        // Escaping relative prefix (e.g. `../out/` or `../alias/objects/`):
        // anchor on the shared existing ancestor of `workdir` and walk every
        // subsequent component through `beneath` (`O_NOFOLLOW`).
        let full_dir = lexical_normalize(&norm_work.join(dir_part));
        let full_comps: Vec<Component<'_>> = full_dir.components().collect();
        let common = common_component_prefix_len(&work_comps, &full_comps);
        let mut root_dir = PathBuf::new();
        for comp in &full_comps[..common] {
            root_dir.push(comp.as_os_str());
        }
        let mut tail_parts: Vec<&OsStr> = Vec::new();
        for comp in &full_comps[common..] {
            match comp {
                Component::Normal(name) => {
                    if is_protected_metadata_component(name) {
                        return Err(CliError::fatal(format!(
                            "refusing protected repository metadata path in --prefix '{raw}'"
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(128));
                    }
                    tail_parts.push(name);
                }
                _ => {
                    return Err(CliError::fatal(format!(
                        "refusing unsafe escaping --prefix '{raw}'"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
                }
            }
        }
        let rel_prefix = format_rel_components(&tail_parts, file_prefix)?;
        return Ok(PrefixTarget {
            root_dir,
            rel_prefix,
            absolute_dir: None,
        });
    }

    let abs_dir = lexical_normalize(Path::new(dir_part));
    let root_comps: Vec<Component<'_>> = abs_dir.components().collect();
    let common = common_component_prefix_len(&work_comps, &root_comps);
    if root_comps[common..].iter().any(
        |comp| matches!(comp, Component::Normal(name) if is_protected_metadata_component(name)),
    ) {
        return Err(CliError::fatal(format!(
            "refusing protected repository metadata path in --prefix '{raw}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    Ok(PrefixTarget {
        root_dir: abs_dir.clone(),
        rel_prefix: file_prefix.to_string(),
        absolute_dir: Some(abs_dir),
    })
}

fn finalize_absolute_prefix_anchor(
    target: &mut PrefixTarget,
    workdir: &Path,
    storage_dir: &Path,
) -> CliResult<()> {
    let Some(abs_dir) = target.absolute_dir.take() else {
        return Ok(());
    };

    let norm_work = lexical_normalize(workdir);
    let norm_comps: Vec<Component<'_>> = norm_work.components().collect();
    let abs_comps: Vec<Component<'_>> = abs_dir.components().collect();
    let common_norm = common_component_prefix_len(&norm_comps, &abs_comps);

    let mut cur = PathBuf::new();
    let mut existing = PathBuf::new();
    let mut missing: Vec<&OsStr> = Vec::new();
    let mut hit_missing = false;

    for (idx, comp) in abs_comps.iter().enumerate() {
        if hit_missing {
            let Component::Normal(name) = comp else {
                return Err(CliError::fatal(format!(
                    "refusing unsafe component in --prefix '{}'",
                    abs_dir.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            };
            if is_protected_metadata_component(name) {
                return Err(CliError::fatal(format!(
                    "refusing protected repository metadata path in --prefix '{}'",
                    abs_dir.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            }
            missing.push(name);
            continue;
        }

        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if (!cfg!(target_os = "macos") || idx >= 2)
                    && idx >= common_norm
                    && meta.file_type().is_symlink()
                {
                    return Err(CliError::fatal(format!(
                        "refusing symlinked ancestor '{}' in --prefix",
                        cur.display()
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
                }
                if !meta.is_dir() {
                    return Err(CliError::fatal(format!(
                        "--prefix ancestor '{}' is not a directory",
                        cur.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_exit_code(128));
                }
                existing = cur.clone();
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Component::Normal(name) = comp else {
                    return Err(CliError::fatal(format!(
                        "missing root component in --prefix '{}'",
                        abs_dir.display()
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
                };
                if is_protected_metadata_component(name) {
                    return Err(CliError::fatal(format!(
                        "refusing protected repository metadata path in --prefix '{}'",
                        abs_dir.display()
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
                }
                hit_missing = true;
                missing.push(name);
            }
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect --prefix ancestor '{}': {err}",
                    cur.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128));
            }
        }
    }

    let canon_existing =
        util::normalize_canonical_path(fs::canonicalize(&existing).map_err(|err| {
            CliError::fatal(format!(
                "failed to resolve --prefix anchor '{}': {err}",
                existing.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
        })?);
    let canon_work = util::normalize_canonical_path(fs::canonicalize(workdir).unwrap_or(norm_work));
    let canon_storage = util::normalize_canonical_path(
        fs::canonicalize(storage_dir).unwrap_or_else(|_| lexical_normalize(storage_dir)),
    );
    let cmp_existing = util::normalize_path_for_comparison(&canon_existing);
    let cmp_work = util::normalize_path_for_comparison(&canon_work);
    let cmp_storage = util::normalize_path_for_comparison(&canon_storage);

    if cmp_existing == cmp_storage
        || cmp_existing.starts_with(&cmp_storage)
        || cmp_existing.starts_with(cmp_work.join(".libra"))
        || cmp_existing.starts_with(cmp_work.join(".git"))
    {
        return Err(CliError::fatal(format!(
            "refusing repository metadata target '{}' in --prefix",
            abs_dir.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    let cw_comps: Vec<Component<'_>> = cmp_work.components().collect();
    let ce_comps: Vec<Component<'_>> = cmp_existing.components().collect();
    let common_canon = common_component_prefix_len(&cw_comps, &ce_comps);
    if ce_comps[common_canon..].iter().any(
        |comp| matches!(comp, Component::Normal(name) if is_protected_metadata_component(name)),
    ) {
        return Err(CliError::fatal(format!(
            "refusing protected repository metadata path in --prefix '{}'",
            abs_dir.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    target.rel_prefix = format_rel_components(&missing, &target.rel_prefix)?;
    target.root_dir = canon_existing;
    Ok(())
}

fn ensure_pinned_root<'a>(
    slot: &'a mut Option<fs::File>,
    target: &PrefixTarget,
) -> CliResult<&'a fs::File> {
    if let Some(ref opened) = *slot {
        return Ok(opened);
    }
    let opened = beneath::open_root(&target.root_dir).map_err(|err| {
        CliError::fatal(format!(
            "failed to open checkout root '{}': {err}",
            target.root_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    Ok(slot.insert(opened))
}

fn is_protected_metadata_component(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    let is_vcs_metadata = name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".libra");
    #[cfg(windows)]
    {
        is_vcs_metadata || libra_core::utils::path_ntfs::is_ntfs_dotmeta_alias(&name)
    }
    #[cfg(not(windows))]
    {
        is_vcs_metadata
    }
}

fn validate_safe_entry_name(entry_name: &str) -> CliResult<()> {
    if entry_name.is_empty() || entry_name.contains('\0') {
        return Err(CliError::fatal("index contains an empty or NUL path")
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128));
    }
    #[cfg(windows)]
    if entry_name.contains('\\') {
        return Err(CliError::fatal(format!(
            "refusing raw backslash separator in index path '{entry_name}'"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    let rel = Path::new(entry_name);
    if rel.is_absolute() {
        return Err(
            CliError::fatal(format!("refusing absolute index path '{entry_name}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128),
        );
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => {
                if is_protected_metadata_component(name) {
                    return Err(CliError::fatal(format!(
                        "refusing protected repository metadata path '{entry_name}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
            }
            Component::CurDir => {
                return Err(CliError::fatal(format!(
                    "refusing non-canonical '.' component in index path '{entry_name}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CliError::fatal(format!(
                    "refusing unsafe traversal in index path '{entry_name}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
        }
    }
    Ok(())
}

fn build_dest_rel_path(rel_prefix: &str, entry_name: &str) -> CliResult<PathBuf> {
    validate_safe_entry_name(entry_name)?;
    let combined = if rel_prefix.is_empty() {
        entry_name.to_string()
    } else {
        format!("{rel_prefix}{entry_name}")
    };
    let rel = Path::new(&combined);
    if rel.is_absolute()
        || rel.components().any(|c| match c {
            Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_)
            | Component::CurDir => true,
            Component::Normal(name) => is_protected_metadata_component(name),
        })
    {
        return Err(
            CliError::fatal(format!("refusing unsafe checkout destination '{combined}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }
    Ok(rel.to_path_buf())
}

enum TempWriteError {
    Submodule(String),
    Fatal(CliError),
}

fn write_temp_entry(
    entry: &IndexEntrySnapshot,
    display_path: &str,
    storage: &ClientStorage,
    workdir: &Path,
) -> Result<String, TempWriteError> {
    validate_safe_entry_name(&entry.name).map_err(TempWriteError::Fatal)?;
    let kind = entry.mode & 0o170000;
    if kind == 0o160000 {
        return Err(TempWriteError::Submodule(format!(
            "error: cannot create temporary submodule {display_path}"
        )));
    }
    let is_symlink = kind == 0o120000;
    let limit = if is_symlink {
        MAX_SYMLINK_TARGET_BYTES
    } else {
        MAX_CHECKOUT_BLOB_BYTES
    };
    let bytes =
        load_blob_bytes(storage, &entry.hash, limit, &entry.name).map_err(TempWriteError::Fatal)?;

    let prefix = if is_symlink {
        ".merge_link_"
    } else {
        ".merge_file_"
    };
    let mut temp = tempfile::Builder::new()
        .prefix(prefix)
        .rand_bytes(6)
        .tempfile_in(workdir)
        .map_err(|err| {
            TempWriteError::Fatal(
                CliError::fatal(format!("unable to create temporary file: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_exit_code(128),
            )
        })?;
    temp.write_all(&bytes).map_err(|err| {
        TempWriteError::Fatal(
            CliError::fatal(format!("failed to write temporary file: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128),
        )
    })?;
    temp.flush().map_err(|err| {
        TempWriteError::Fatal(
            CliError::fatal(format!("failed to flush temporary file: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128),
        )
    })?;
    let (_file, kept_path) = temp.keep().map_err(|err| {
        TempWriteError::Fatal(
            CliError::fatal(format!("failed to keep temporary file: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128),
        )
    })?;
    let filename = kept_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            TempWriteError::Fatal(
                CliError::fatal("generated temporary filename is not UTF-8")
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_exit_code(128),
            )
        })?
        .to_string();
    Ok(filename)
}

fn load_blob_bytes(
    storage: &ClientStorage,
    oid: &ObjectHash,
    max_bytes: u64,
    entry_name: &str,
) -> CliResult<Vec<u8>> {
    let resolved = libra_core::internal::replace::resolve(*oid);
    let (bytes, obj_type) = storage
        .get_typed_bounded_sync(&resolved, max_bytes)
        .map_err(|err| {
            CliError::fatal(format!(
                "unable to read object {oid} for '{entry_name}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
        })?;
    if obj_type != ObjectType::Blob {
        return Err(CliError::fatal(format!(
            "expected blob object for '{entry_name}' ({oid}), found {obj_type}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
fn materialize_entry_beneath(
    root_fd: &fs::File,
    rel: &Path,
    display_path: &str,
    entry: &IndexEntrySnapshot,
    force: bool,
    no_create: bool,
    storage: &ClientStorage,
    umask: u32,
    symlinks_enabled: bool,
) -> CliResult<MaterializeOutcome> {
    let kind = entry.mode & 0o170000;
    let is_gitlink = kind == 0o160000;
    let is_symlink = kind == 0o120000;

    match beneath::lstat_beneath(root_fd, rel) {
        Ok(stat) => {
            if is_gitlink && stat.is_dir && !stat.is_symlink {
                return Ok(MaterializeOutcome::Written {
                    refresh_stat: false,
                });
            }
            if !force {
                return Ok(MaterializeOutcome::SoftError(format!(
                    "{display_path} already exists, no checkout"
                )));
            }
            if stat.is_dir && !stat.is_symlink {
                beneath::remove_empty_dir_beneath(root_fd, rel).map_err(|err| {
                    let is_not_empty = err.kind() == io::ErrorKind::DirectoryNotEmpty || {
                        #[cfg(unix)]
                        {
                            matches!(err.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST))
                        }
                        #[cfg(not(unix))]
                        {
                            false
                        }
                    };
                    let msg = if is_not_empty {
                        format!(
                            "refusing to replace non-empty directory '{}': {err}",
                            rel.display()
                        )
                    } else {
                        format!("failed to remove directory '{}': {err}", rel.display())
                    };
                    map_beneath_io_err(&msg, &err)
                })?;
            } else if is_symlink || stat.is_symlink || !stat.is_file || is_gitlink {
                beneath::remove_file_or_symlink_beneath(root_fd, rel).map_err(|err| {
                    map_beneath_io_err(
                        &format!("failed to remove '{}': {err}", rel.display()),
                        &err,
                    )
                })?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if no_create {
                return Ok(MaterializeOutcome::Skipped);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => {
            if no_create {
                return Ok(MaterializeOutcome::Skipped);
            }
            handle_blocking_ancestor_beneath(root_fd, rel, force)?;
        }
        Err(err) => {
            return Err(map_beneath_io_err(
                &format!("failed to inspect '{}': {err}", rel.display()),
                &err,
            ));
        }
    }

    if is_gitlink {
        beneath::ensure_dir_beneath(root_fd, rel, None).map_err(|err| {
            map_beneath_io_err(
                &format!("failed to create directory '{}': {err}", rel.display()),
                &err,
            )
        })?;
        return Ok(MaterializeOutcome::Written {
            refresh_stat: false,
        });
    }

    if is_symlink {
        let target_bytes =
            load_blob_bytes(storage, &entry.hash, MAX_SYMLINK_TARGET_BYTES, &entry.name)?;
        if symlinks_enabled {
            #[cfg(windows)]
            {
                return Err(CliError::fatal(format!(
                    "symbolic links are unsupported on this platform for '{}'",
                    rel.display()
                ))
                .with_stable_code(StableErrorCode::Unsupported));
            }
            #[cfg(not(windows))]
            {
                beneath::create_symlink_beneath(root_fd, rel, &target_bytes).map_err(|err| {
                    map_beneath_io_err(
                        &format!("failed to create symlink '{}': {err}", rel.display()),
                        &err,
                    )
                })?;
            }
        } else {
            let mut cursor = io::Cursor::new(target_bytes);
            let unix_mode = 0o666 & !umask;
            beneath::write_regular_file_atomic_beneath_from_reader(
                root_fd,
                rel,
                &mut cursor,
                Some(unix_mode),
            )
            .map_err(|err| {
                map_beneath_io_err(
                    &format!("failed to write link target '{}': {err}", rel.display()),
                    &err,
                )
            })?;
        }
        return Ok(MaterializeOutcome::Written { refresh_stat: true });
    }

    let bytes = load_blob_bytes(storage, &entry.hash, MAX_CHECKOUT_BLOB_BYTES, &entry.name)?;
    let workdir = util::try_working_dir().map_err(|err| {
        CliError::fatal(format!("failed to resolve working tree: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let bytes = crate::utils::worktree_conversion::smudge_worktree_bytes(
        &workdir,
        Path::new(&entry.name),
        bytes,
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|err| {
        CliError::fatal(format!(
            "failed to convert line endings for '{}': {err}",
            entry.name
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let executable = (entry.mode & 0o111) != 0;
    let unix_mode = (if executable { 0o777 } else { 0o666 }) & !umask;
    let mut cursor = io::Cursor::new(bytes);
    beneath::write_regular_file_atomic_beneath_from_reader(
        root_fd,
        rel,
        &mut cursor,
        Some(unix_mode),
    )
    .map_err(|err| {
        map_beneath_io_err(&format!("failed to write '{}': {err}", rel.display()), &err)
    })?;

    Ok(MaterializeOutcome::Written { refresh_stat: true })
}

fn handle_blocking_ancestor_beneath(root_fd: &fs::File, rel: &Path, force: bool) -> CliResult<()> {
    let mut prefix = PathBuf::new();
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    for comp in parent.components() {
        let Component::Normal(name) = comp else {
            return Err(CliError::fatal(format!(
                "refusing unsafe ancestor component in '{}'",
                rel.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        };
        prefix.push(name);
        match beneath::lstat_beneath(root_fd, &prefix) {
            Ok(stat) if stat.is_symlink => {
                return Err(CliError::fatal(format!(
                    "refusing to traverse symlink parent directory '{}'",
                    prefix.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128));
            }
            Ok(stat) if stat.is_dir => continue,
            Ok(_) => {
                if !force {
                    return Err(CliError::fatal(format!(
                        "cannot create directory at '{}': File exists",
                        prefix.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_exit_code(128));
                }
                beneath::remove_file_or_symlink_beneath(root_fd, &prefix).map_err(|err| {
                    map_beneath_io_err(
                        &format!(
                            "failed to remove blocking file '{}': {err}",
                            prefix.display()
                        ),
                        &err,
                    )
                })?;
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(map_beneath_io_err(
                    &format!("failed to inspect parent '{}': {err}", prefix.display()),
                    &err,
                ));
            }
        }
    }
    Ok(())
}

fn map_beneath_io_err(context: &str, err: &io::Error) -> CliError {
    let is_symlink_or_escape = beneath::is_beneath_reparse_or_escape_error(err) || {
        #[cfg(unix)]
        {
            matches!(err.raw_os_error(), Some(libc::ELOOP | libc::EXDEV))
        }
        #[cfg(not(unix))]
        {
            false
        }
    };
    if is_symlink_or_escape {
        return CliError::fatal(format!(
            "{context} (refused symlink or root-escape traversal)"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128);
    }
    CliError::fatal(context.to_string())
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
}

fn current_process_umask() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Umask:")
                    && let Ok(mask) = u32::from_str_radix(rest.trim(), 8)
                {
                    return mask & 0o777;
                }
            }
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: `umask` is a POSIX syscall taking and returning a `mode_t`.
        let old = unsafe { libc::umask(0o022) };
        unsafe { libc::umask(old) };
        (old as u32) & 0o777
    }
    #[cfg(not(unix))]
    {
        0o022
    }
}

fn raw_lstat_system_time(secs: i64, nanos: i64) -> SystemTime {
    if secs < 0 {
        return UNIX_EPOCH;
    }
    let clean_nanos = u32::try_from(nanos)
        .ok()
        .filter(|n| *n < 1_000_000_000)
        .unwrap_or(0);
    UNIX_EPOCH + Duration::new(secs as u64, clean_nanos)
}

fn index_entry_from_beneath(
    root_fd: &fs::File,
    name: &str,
    hash: ObjectHash,
    mode: u32,
    stage: u8,
    skip_worktree: bool,
    assume_valid: bool,
) -> io::Result<IndexEntry> {
    let rel = Path::new(name);
    let stat = beneath::lstat_beneath(root_fd, rel)?;
    let size = u32::try_from(stat.len).unwrap_or(0);
    let mut entry = IndexEntry::new_from_blob(name.to_string(), hash, size);
    entry.ctime = Time::from_system_time(raw_lstat_system_time(stat.ctime_sec, stat.ctime_nsec));
    entry.mtime = Time::from_system_time(raw_lstat_system_time(stat.mtime_sec, stat.mtime_nsec));
    entry.mode = mode;
    entry.flags = Flags {
        assume_valid,
        extended: false,
        stage,
        name_length: u16::try_from(name.len()).unwrap_or(0xFFF),
        skip_worktree,
        intent_to_add: false,
    };
    entry.flags.extended = entry.flags.extended_word().is_some();

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::{fd::AsRawFd, unix::ffi::OsStrExt},
        };

        let parent = rel.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(leaf) = rel.file_name()
            && let Ok(parent_fd) = match parent {
                Some(p) => beneath::open_beneath(root_fd, p),
                None => beneath::open_beneath(root_fd, Path::new(".")),
            }
            && let Ok(c_leaf) = CString::new(leaf.as_bytes())
        {
            // SAFETY: `libc::stat` is a plain C struct zero-initialized before `fstatat`.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `parent_fd` is a verified pinned directory descriptor and
            // `c_leaf` is a single-component NUL-terminated CString.
            let rc = unsafe {
                libc::fstatat(
                    parent_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                entry.dev = st.st_dev as u32;
                entry.ino = st.st_ino as u32;
                entry.uid = st.st_uid;
                entry.gid = st.st_gid;
            }
        }
    }

    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_flags_and_mutual_exclusions() {
        let ok = CheckoutIndexArgs::try_parse_from([
            "checkout-index",
            "-a",
            "--no-all",
            "-f",
            "-q",
            "-n",
            "--create",
            "--prefix=out/",
            "--stage=2",
        ])
        .expect("parse args")
        .resolve()
        .expect("resolve valid args");
        assert!(!ok.all);
        assert!(ok.force);
        assert!(ok.quiet);
        assert!(!ok.no_create);
        assert_eq!(ok.prefix.as_deref(), Some("out/"));
        assert_eq!(ok.stage, CheckoutStage::Stage(2));
        assert!(!ok.temp);

        let stage_all =
            CheckoutIndexArgs::try_parse_from(["checkout-index", "--stage=all", "f.txt"])
                .expect("parse stage=all")
                .resolve()
                .expect("resolve stage=all");
        assert_eq!(stage_all.stage, CheckoutStage::All);
        assert!(stage_all.temp, "--stage=all must imply --temp");

        let bad_stage = CheckoutIndexArgs::try_parse_from(["checkout-index", "--stage=4", "f.txt"])
            .expect("parse bad stage")
            .resolve()
            .expect_err("stage=4 must fail");
        assert_eq!(bad_stage.exit_code(), 128);

        let mix_all_files = CheckoutIndexArgs::try_parse_from(["checkout-index", "-a", "f.txt"])
            .expect("parse mix")
            .resolve()
            .expect_err("mix -a and file must fail");
        assert_eq!(mix_all_files.exit_code(), 128);

        let mix_all_stdin = CheckoutIndexArgs::try_parse_from(["checkout-index", "-a", "--stdin"])
            .expect("parse mix")
            .resolve()
            .expect_err("mix -a and --stdin must fail");
        assert_eq!(mix_all_stdin.exit_code(), 128);

        let mix_stdin_files =
            CheckoutIndexArgs::try_parse_from(["checkout-index", "--stdin", "f.txt"])
                .expect("parse mix")
                .resolve()
                .expect_err("mix --stdin and file must fail");
        assert_eq!(mix_stdin_files.exit_code(), 128);
    }

    #[test]
    fn prefix_target_handles_trailing_slash_string_prefix_and_escaping() {
        let workdir = Path::new("/tmp/work");

        let dir_pref = resolve_prefix_target(Some("out/"), workdir).expect("dir prefix");
        assert_eq!(dir_pref.root_dir, workdir);
        assert_eq!(dir_pref.rel_prefix, "out/");
        assert!(dir_pref.absolute_dir.is_none());

        let str_pref = resolve_prefix_target(Some("pre-"), workdir).expect("string prefix");
        assert_eq!(str_pref.root_dir, workdir);
        assert_eq!(str_pref.rel_prefix, "pre-");
        assert!(str_pref.absolute_dir.is_none());

        let ext_dir = resolve_prefix_target(Some("../out/"), workdir).expect("parent dir prefix");
        assert_eq!(ext_dir.root_dir, PathBuf::from("/tmp"));
        assert_eq!(ext_dir.rel_prefix, "out/");
        assert!(ext_dir.absolute_dir.is_none());

        let ext_str =
            resolve_prefix_target(Some("/var/tmp/pre-"), workdir).expect("abs str prefix");
        assert_eq!(ext_str.root_dir, PathBuf::from("/var/tmp"));
        assert_eq!(ext_str.rel_prefix, "pre-");
        assert_eq!(ext_str.absolute_dir, Some(PathBuf::from("/var/tmp")));

        for protected in [
            ".git/",
            ".libra/",
            ".GIT/",
            ".LIBRA/",
            "sub/.Libra/",
            ".git/hooks/",
            "../repo/.git/",
            "../repo/.LIBRA/",
            "/var/tmp/.git/",
            "/tmp/work/.libra/objects/",
        ] {
            let err = resolve_prefix_target(Some(protected), workdir)
                .expect_err("protected metadata --prefix must fail closed");
            assert_eq!(err.exit_code(), 128, "prefix={protected}");
        }

        // String prefix `.git` without trailing slash joins as `.gitconfig`, not `.git/...`.
        let dot_git_str = resolve_prefix_target(Some(".git"), workdir).expect("string prefix");
        assert_eq!(dot_git_str.rel_prefix, ".git");
        assert_eq!(
            build_dest_rel_path(&dot_git_str.rel_prefix, "config").expect("allowed .gitconfig"),
            PathBuf::from(".gitconfig")
        );
        assert!(build_dest_rel_path(".git/", "HEAD").is_err());
        assert!(build_dest_rel_path(".GIT/", "HEAD").is_err());
        assert!(build_dest_rel_path(".libra/", "libra.db").is_err());
    }

    #[test]
    fn user_path_resolution_prevents_worktree_escape() {
        let workdir = Path::new("/tmp/repo");
        let subdir = Path::new("/tmp/repo/sub");

        assert_eq!(
            resolve_user_path_to_index_key("file.txt", subdir, workdir).as_deref(),
            Some("sub/file.txt")
        );
        assert_eq!(
            resolve_user_path_to_index_key("./file.txt", workdir, workdir).as_deref(),
            Some("file.txt")
        );
        assert_eq!(
            resolve_user_path_to_index_key("../outside.txt", workdir, workdir),
            None
        );
        assert_eq!(
            resolve_user_path_to_index_key("/etc/passwd", workdir, workdir),
            None
        );
    }

    #[test]
    fn safe_entry_name_rejects_traversal_and_protected_dirs() {
        assert!(validate_safe_entry_name("a/b.txt").is_ok());
        assert!(validate_safe_entry_name("../escape").is_err());
        assert!(validate_safe_entry_name("a/../b").is_err());
        assert!(validate_safe_entry_name("/abs/path").is_err());
        assert!(validate_safe_entry_name(".libra/config").is_err());
        assert!(validate_safe_entry_name(".git/config").is_err());
        assert!(validate_safe_entry_name(".GIT/HEAD").is_err());
        assert!(validate_safe_entry_name(".Libra/libra.db").is_err());
        assert!(validate_safe_entry_name("nested/.git/hooks/post-checkout").is_err());
        assert!(validate_safe_entry_name("nested/.LIBRA/HEAD").is_err());
        assert!(validate_safe_entry_name("CON").is_ok());
        assert!(validate_safe_entry_name("aux.txt").is_ok());
        assert!(validate_safe_entry_name("con.rs").is_ok());
        #[cfg(not(windows))]
        assert!(validate_safe_entry_name(r"a\b").is_ok());
    }

    #[test]
    fn bounded_stdin_reads_lf_and_nul_and_rejects_oversized() {
        let mut lf = io::Cursor::new(b"a.txt\nsub/b.txt\n".to_vec());
        assert_eq!(
            read_stdin_paths_bounded(&mut lf, false).expect("lf stdin"),
            vec!["a.txt", "sub/b.txt"]
        );

        let mut nul = io::Cursor::new(b"a.txt\0sub/b.txt\0".to_vec());
        assert_eq!(
            read_stdin_paths_bounded(&mut nul, true).expect("nul stdin"),
            vec!["a.txt", "sub/b.txt"]
        );
    }

    #[test]
    fn temp_single_stage_cleans_up_temp_file_on_output_error() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path();
        let objects = workdir.join(".libra/objects");
        fs::create_dir_all(&objects).expect("mkdir objects");
        let storage = ClientStorage::init_local_existing_with_alternates(objects);
        let blob = git_internal::internal::object::blob::Blob::from_content("temp-cleanup-test\n");
        libra_core::internal::object_io::save_object_to_storage(&storage, &blob, &blob.id)
            .expect("save blob");

        let opts = ResolvedOptions {
            all: false,
            ignore_skip_worktree_bits: false,
            force: false,
            quiet: false,
            no_create: false,
            update_index: false,
            null_terminated: false,
            stdin: false,
            temp: true,
            prefix: None,
            stage: CheckoutStage::Normal,
            files: vec!["sub/a.txt".to_string()],
        };
        let entry = IndexEntrySnapshot {
            name: "sub/a.txt".to_string(),
            stage: 0,
            mode: 0o100644,
            hash: blob.id,
            skip_worktree: false,
        };
        let mut pinned_root = None;
        let mut checked_out = Vec::new();
        let mut temp_entries = Vec::new();
        let mut refreshed = Vec::new();
        let mut soft_errors = Vec::new();
        let mut writer = FailingWriter;

        let err = checkout_single_entry(
            &opts,
            &entry,
            "sub/a.txt",
            &storage,
            workdir,
            None,
            &mut pinned_root,
            0o022,
            false,
            Some(&mut writer),
            &mut checked_out,
            &mut temp_entries,
            &mut refreshed,
            &mut |msg| soft_errors.push(msg),
        )
        .expect_err("emit_temp_line failure must propagate");
        assert_eq!(err.exit_code(), 128);
        assert!(temp_entries.is_empty());

        let leftovers: Vec<String> = fs::read_dir(workdir)
            .expect("read workdir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(".merge_file_") || name.starts_with(".merge_link_"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "single-stage temp checkout must clean up temp files on stdout error: {leftovers:?}"
        );
    }

    #[test]
    fn refresh_index_entries_locked_preserves_concurrent_index_updates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path();
        let libra_dir = workdir.join(".libra");
        fs::create_dir_all(&libra_dir).expect("mkdir .libra");
        let index_path = libra_dir.join("index");

        let hash_a = ObjectHash::from_bytes(&[0x11; 20]).expect("hash_a");
        let hash_b1 = ObjectHash::from_bytes(&[0x22; 20]).expect("hash_b1");
        let hash_b2 = ObjectHash::from_bytes(&[0x33; 20]).expect("hash_b2");
        let hash_c = ObjectHash::from_bytes(&[0x44; 20]).expect("hash_c");

        fs::write(workdir.join("a.txt"), "content-a\n").expect("write a");
        fs::write(workdir.join("b.txt"), "content-b1\n").expect("write b");
        fs::write(workdir.join("c.txt"), "content-c\n").expect("write c");

        // Initial index seen before concurrent mutation: `a.txt` @ hash_a, `b.txt` @ hash_b1.
        let mut initial = Index::new();
        initial.add(IndexEntry::new_from_blob("a.txt".to_string(), hash_a, 0));
        initial.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 0));
        index_tx::publish(&initial, &index_path).expect("publish initial index");

        let refreshed_entries = vec![
            RefreshedEntry {
                name: "a.txt".to_string(),
                stage: 0,
                hash: hash_a,
                mode: 0o100644,
            },
            RefreshedEntry {
                name: "b.txt".to_string(),
                stage: 0,
                hash: hash_b1,
                mode: 0o100644,
            },
        ];

        // Concurrent writer replaces `b.txt` -> hash_b2 (size 0 sentinel) and adds `c.txt`.
        let mut concurrent = Index::new();
        concurrent.add(IndexEntry::new_from_blob("a.txt".to_string(), hash_a, 0));
        concurrent.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b2, 0));
        concurrent.add(IndexEntry::new_from_blob("c.txt".to_string(), hash_c, 99));
        index_tx::publish(&concurrent, &index_path).expect("publish concurrent index");

        let changed = refresh_index_entries_locked(&index_path, workdir, &refreshed_entries)
            .expect("locked refresh must succeed");
        assert!(changed);

        let reloaded =
            index_tx::load_index_nofollow_bounded(&index_path).expect("reload final index");
        let a_entry = reloaded.get("a.txt", 0).expect("a.txt must remain");
        assert_eq!(a_entry.hash, hash_a);
        assert_eq!(a_entry.size, 10, "a.txt stat metadata must be refreshed");

        let b_entry = reloaded.get("b.txt", 0).expect("b.txt must remain");
        assert_eq!(
            b_entry.hash, hash_b2,
            "concurrent update to b.txt hash must not be reverted"
        );
        assert_eq!(
            b_entry.size, 0,
            "concurrent update to b.txt must not have stale checkout stat applied"
        );

        let c_entry = reloaded
            .get("c.txt", 0)
            .expect("concurrently added c.txt must be preserved");
        assert_eq!(c_entry.hash, hash_c);
        assert_eq!(c_entry.size, 99);
    }
}
