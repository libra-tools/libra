//! Removes paths from the index and working tree according to pathspecs, supporting recursive deletion and cache-only modes.

use std::{
    io,
    path::{Path, PathBuf},
};

use clap::Parser;
use colored::Colorize;
use git_internal::internal::index::Index;
use serde::Serialize;

use crate::{
    command::status::{changes_to_be_committed_safe, changes_to_be_staged},
    utils::{
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        index_path,
        output::{OutputConfig, emit_json_data},
        path,
        pathspec::{PathspecFileError, PathspecSet, parse_pathspec_file},
        util::{self, path_to_string},
    },
};

/// `--help` examples shown in `libra rm --help` output.
///
/// `rm` (aliased to `remove` / `delete`) removes paths from the index
/// and (unless `--cached`) the working tree. The banner pins single-file
/// removal, recursive directory removal, `--cached` for "keep file but
/// untrack", `--force` for overriding the conflicting-state safety
/// rules, `--dry-run` for previewing, pathspec-from-file for scripts,
/// and a JSON variant for agents. Cross-cutting `--help` EXAMPLES
/// rollout per `docs/development/commands/_general.md` item B.
pub const REMOVE_EXAMPLES: &str = "\
EXAMPLES:
    libra rm stale.txt                      Remove a single tracked file from index and working tree
    libra rm -r logs/                       Recursively remove a tracked directory
    libra rm --cached secrets.env           Untrack the file but keep it on disk
    libra rm -f conflicted.txt              Force removal even if the file has unstaged changes
    libra rm --dry-run --cached '*.tmp'     Preview what would be untracked without applying
    libra rm --pathspec-from-file=todo.txt  Read NUL- or newline-separated pathspecs from a file
    libra rm --sparse out/stale.txt         Allow removing entries outside the sparse-checkout cone
    libra rm --json stale.txt               Structured JSON output for agents";

#[derive(Parser, Debug, Clone)]
#[command(after_help = REMOVE_EXAMPLES)]
pub struct RemoveArgs {
    /// file or dir to remove
    pub pathspec: Vec<String>,
    /// whether to remove from index
    #[clap(long)]
    pub cached: bool,
    /// indicate recursive remove dir
    #[clap(short, long)]
    pub recursive: bool,
    /// force removal, skip validation
    #[clap(short, long)]
    pub force: bool,
    /// show what would be removed without actually removing
    #[clap(long, short = 'n')]
    pub dry_run: bool,
    /// Exit with a zero status even if no files matched.
    #[clap(long)]
    pub ignore_unmatch: bool,
    /// Read pathspecs from file
    #[clap(long = "pathspec-from-file")]
    pub pathspec_from_file: Option<String>,
    /// Pathspec file is NUL separated
    #[clap(long = "pathspec-file-nul")]
    pub pathspec_file_nul: bool,

    /// Allow removing index entries outside the sparse-checkout definition
    /// (entries marked `skip-worktree`).
    #[clap(long)]
    pub sparse: bool,
}

//  ==============================================
//  Scenarios where --cached is recommended
//  ==============================================
//  1. Files have local modifications:
//     When the file in the working tree differs from the index,
//     the error message will prompt to use --cached to keep the local file.
//
//  2. Index has staged changes:
//     When the content in the index differs from HEAD,
//     the error message will also prompt to use --cached.

//  ==============================================
//  Scenarios where -f (force) is required
//  ==============================================
//  1. Both index and working tree have modifications:
//     The file's content in the index differs from the working tree,
//     AND the content in the index also differs from HEAD.
//
//  2. Has staged conflicting content:
//     When the staged content of the file differs from both the file itself (working tree) and HEAD,
//     the error message will prompt to use -f to force deletion.
/// Represents the status of files with uncommitted changes, used to determine
/// which files have local modifications, staged changes, or both, relative to the index and HEAD.
#[derive(Debug, Default)]
struct DiffStatus {
    /// Files with local modifications: working tree differs from index.
    index_workingtree: Option<Vec<String>>,
    /// Files with staged changes: index differs from HEAD (commit).
    index_commit: Option<Vec<String>>,
    /// Files with both staged and working tree changes that differ from HEAD.
    index_commit_workingtree: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RemoveOutput {
    pathspecs: Vec<String>,
    paths: Vec<RemovePathOutput>,
    directories: Vec<RemoveDirectoryOutput>,
    cached: bool,
    recursive: bool,
    forced: bool,
    dry_run: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sparse_paths: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RemovePathOutput {
    path: String,
    removed_from_index: bool,
    removed_from_disk: bool,
}

#[derive(Debug, Serialize)]
struct RemoveDirectoryOutput {
    path: String,
    removed_from_disk: bool,
}

pub async fn execute(args: RemoveArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Removes paths from the index and optionally from the
/// working tree, supporting recursive and cache-only modes.
pub async fn execute_safe(args: RemoveArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let result = run_remove(args).await?;
    if !result.sparse_paths.is_empty() && !output.is_json() {
        let emit_advice =
            crate::internal::sparse_checkout::should_emit_update_sparse_path_advice().await;
        eprint!(
            "{}",
            crate::internal::sparse_checkout::format_update_sparse_path_message(
                &result.sparse_paths,
                emit_advice,
            )
        );
    }
    render_remove_output(&result, output)?;
    if !result.sparse_paths.is_empty() {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// Maximum bytes accepted from `--pathspec-from-file` (file or stdin), matching
/// `add --pathspec-from-file` (16 MiB).
const PATHSPEC_FROM_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn read_bounded_pathspec_input<R: std::io::Read>(
    reader: R,
    source_label: &str,
    max_bytes: u64,
) -> CliResult<Vec<u8>> {
    use std::io::Read as _;

    let mut buffer = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buffer)
        .map_err(|e| {
            CliError::fatal(format!("cannot read pathspec {source_label}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
    if buffer.len() as u64 > max_bytes {
        return Err(CliError::fatal(format!(
            "pathspec input {source_label} exceeds {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    Ok(buffer)
}

async fn run_remove(args: RemoveArgs) -> CliResult<RemoveOutput> {
    if args.pathspec_from_file.is_some() && !args.pathspec.is_empty() {
        return Err(CliError::command_usage(
            "'--pathspec-from-file' and pathspec arguments cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CliError::command_usage(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    // Build effective pathspec list before loading or mutating the index.
    let pathspecs: Vec<String> = if let Some(file) = &args.pathspec_from_file {
        if file.is_empty() {
            Vec::new()
        } else {
            let data = if file == "-" {
                read_bounded_pathspec_input(
                    std::io::stdin().lock(),
                    "from stdin",
                    PATHSPEC_FROM_FILE_MAX_BYTES,
                )?
            } else {
                let handle = std::fs::File::open(file).map_err(|e| {
                    CliError::fatal(format!("cannot read pathspec file '{file}': {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                        .with_exit_code(128)
                })?;
                read_bounded_pathspec_input(
                    handle,
                    &format!("file '{file}'"),
                    PATHSPEC_FROM_FILE_MAX_BYTES,
                )?
            };

            parse_pathspec_file(&data, args.pathspec_file_nul).map_err(|err| match err {
                PathspecFileError::InvalidUtf8 => CliError::fatal(err.to_string())
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128),
                PathspecFileError::BadlyQuoted { line, detail } => CliError::fatal(format!(
                    "line is badly quoted in --pathspec-from-file: {detail}: {line}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128),
            })?
        }
    } else {
        args.pathspec.clone()
    };

    if pathspecs.is_empty() {
        return Err(
            CliError::fatal("No pathspec was given. Which files should I remove?")
                .with_exit_code(128),
        );
    }

    let idx_file = path::index();
    let mut index = match Index::load(&idx_file) {
        Ok(index) => index,
        Err(err) => {
            return Err(CliError::fatal(err.to_string()));
        }
    };

    let current_dir = std::env::current_dir()
        .map_err(|error| CliError::fatal(format!("failed to read current directory: {error}")))?;
    let workdir = util::try_working_dir()
        .map_err(|error| CliError::fatal(format!("failed to determine worktree root: {error}")))?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|error| CliError::fatal(error.to_string()))?;
    let compiled = PathspecSet::from_workdir_with_default_icase(
        &pathspecs,
        &current_dir,
        &workdir,
        ignore_case,
    )
    .map_err(|error| {
        CliError::fatal(error.to_string())
            .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob")
    })?;

    let mut unmerged_paths: std::collections::HashSet<String> = (1..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| index_path::normalize(&entry.name).into_owned())
        .collect();
    let skip_worktree_paths: std::collections::HashSet<PathBuf> = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| {
            entry.flags.skip_worktree && !unmerged_contains(&unmerged_paths, &entry.name)
        })
        .map(|entry| PathBuf::from(&entry.name))
        .collect();
    let mut tracked_files = index.tracked_files();
    tracked_files.extend(unmerged_paths.iter().map(std::path::PathBuf::from));
    tracked_files.sort();
    tracked_files.dedup();

    let mut sparse_pathspecs: Vec<String> = Vec::new();
    let selectable_tracked: Vec<PathBuf> = if !args.sparse && !skip_worktree_paths.is_empty() {
        let non_sparse: Vec<PathBuf> = tracked_files
            .iter()
            .filter(|p| !skip_worktree_paths.contains(*p))
            .cloned()
            .collect();
        let skip_candidates: Vec<PathBuf> = skip_worktree_paths.iter().cloned().collect();
        let unmatched_without_skip = compiled.unmatched_positive_specs(&non_sparse);
        let unmatched_with_skip = compiled.unmatched_positive_specs(&skip_candidates);
        for raw in &unmatched_without_skip {
            if !unmatched_with_skip.contains(raw) {
                sparse_pathspecs.push((*raw).to_string());
            } else if !args.ignore_unmatch {
                return Err(
                    CliError::fatal(format!("pathspec '{raw}' did not match any files"))
                        .with_hint("run 'libra status' to inspect tracked paths.")
                        .with_hint("use '--ignore-unmatch' to ignore missing paths."),
                );
            }
        }
        sparse_pathspecs.sort();
        sparse_pathspecs.dedup();
        non_sparse
    } else {
        if let Some(unmatched) = compiled.unmatched_positive(&tracked_files)
            && !args.ignore_unmatch
        {
            return Err(
                CliError::fatal(format!("pathspec '{unmatched}' did not match any files"))
                    .with_hint("run 'libra status' to inspect tracked paths.")
                    .with_hint("use '--ignore-unmatch' to ignore missing paths."),
            );
        }
        tracked_files
    };

    let mut remove_list = selectable_tracked
        .iter()
        .filter(|path| compiled.matches_path(path))
        .map(|path| index_path::normalize(&path_to_string(path)).into_owned())
        .collect::<Vec<_>>();
    remove_list.sort();
    remove_list.dedup();
    if remove_list.is_empty() {
        return Ok(RemoveOutput {
            pathspecs,
            paths: Vec::new(),
            directories: Vec::new(),
            cached: args.cached,
            recursive: args.recursive,
            forced: args.force,
            dry_run: args.dry_run,
            sparse_paths: sparse_pathspecs,
        });
    }
    let matched_dirs = matched_directory_prefixes(&compiled, &remove_list);

    if let Some(dir) = matched_dirs.first()
        && !args.recursive
    {
        let error_msg = format!("not removing '{}' recursively without -r", dir.display());
        return Err(CliError::fatal(error_msg));
    }
    let remove_dir_list = if args.recursive && !args.cached {
        directory_prefixes_for_removal(&compiled, &remove_list, &workdir)
    } else {
        Vec::new()
    };

    // Check all input paths for any uncommitted changes.
    let mut diff_status = DiffStatus::default();
    if !args.force {
        let mut error_msg = String::new();
        let changes_staged = match changes_to_be_staged() {
            Ok(c) => c.polymerization(),
            Err(err) => {
                return Err(CliError::from(err));
            }
        };
        let mut changes_committed = match changes_to_be_committed_safe().await {
            Ok(c) => c.polymerization(),
            Err(err) => {
                return Err(CliError::from(err));
            }
        };
        let mut changes_staged = changes_staged;
        changes_staged.retain(|path| !unmerged_contains(&unmerged_paths, &path.to_string_lossy()));
        changes_committed
            .retain(|path| !unmerged_contains(&unmerged_paths, &path.to_string_lossy()));
        // Check for both
        let mut buf = Vec::new();
        for path_str in remove_list.iter() {
            if unmerged_contains(&unmerged_paths, path_str) {
                // Git skips local-modification checks for unmerged paths.
                continue;
            }
            // WT-07 (ADR-WT-05): `git rm --cached <intent-to-add>` succeeds —
            // the empty-blob entry is only a placeholder, so there is no
            // staged content to protect. A worktree `rm` (no --cached) is the
            // "staged content different from both the file and the HEAD"
            // refusal Git reports.
            let is_intent_to_add = index
                .get(path_str, 0)
                .is_some_and(|entry| entry.flags.intent_to_add);
            if is_intent_to_add {
                if !args.cached {
                    buf.push(path_str.clone());
                }
                continue;
            }
            if changes_staged.contains(&PathBuf::from(&path_str))
                && changes_committed.contains(&PathBuf::from(&path_str))
            {
                buf.push(path_str.clone());
            }
        }
        if !buf.is_empty() {
            diff_status.index_commit_workingtree = buf
        }
        if !args.cached {
            // Check for unstaged changes in workingtree files
            let mut buf = Vec::new();
            for path_str in remove_list.iter() {
                if unmerged_contains(&unmerged_paths, path_str) {
                    continue;
                }
                if changes_staged.contains(&PathBuf::from(path_str))
                    && !diff_status.index_commit_workingtree.contains(path_str)
                {
                    buf.push(path_str.clone());
                }
            }
            if !buf.is_empty() {
                diff_status.index_workingtree = Some(buf)
            }
            // Check for workingtree changes in committed files
            let mut buf = Vec::new();
            for path_str in remove_list.iter() {
                if unmerged_contains(&unmerged_paths, path_str) {
                    continue;
                }
                if changes_committed.contains(&PathBuf::from(path_str))
                    && !diff_status.index_commit_workingtree.contains(path_str)
                {
                    buf.push(path_str.clone());
                }
            }
            if !buf.is_empty() {
                diff_status.index_commit = Some(buf)
            }

            // Print error reason
            if let Some(files) = diff_status.index_commit.as_ref() {
                error_msg.push_str(&format!(
                    "the following {} changes staged in the index:\n",
                    if files.len() > 1 {
                        "files have"
                    } else {
                        "file has"
                    }
                ));
                for file in files {
                    error_msg.push_str(&format!("    {}\n", file));
                }
                error_msg.push_str("(use --cached to keep the file, or -f to force removal)");
            }
            if let Some(files) = diff_status.index_workingtree.as_ref() {
                error_msg.push_str(&format!(
                    "the following {} local modifications:\n",
                    if files.len() > 1 {
                        "files have"
                    } else {
                        "file has"
                    }
                ));
                for file in files {
                    error_msg.push_str(&format!("    {}\n", file));
                }
                error_msg.push_str("(use --cached to keep the file, or -f to force removal)");
            }
        }
        if !diff_status.index_commit_workingtree.is_empty() {
            error_msg.push_str(&format!(
                "the following {} staged content different from both the\nfile and the HEAD:\n",
                if diff_status.index_commit_workingtree.len() > 1 {
                    "files have"
                } else {
                    "file has"
                }
            ));
            for file in diff_status.index_commit_workingtree {
                error_msg.push_str(&format!("    {}\n", file));
            }
            error_msg.push_str("(use -f to force removal)");
        }
        if !error_msg.is_empty() {
            // ADR-WT-02 (WT-04): the three refusal classes are operation
            // conflicts — LBR-CONFLICT-002 with category=conflict — while the
            // exit code stays 128 (Git exits 1; the code change is DEFER-03).
            return Err(CliError::conflict(error_msg.trim_end().to_string()));
        }
    }

    let workdir_root = if !args.cached && !args.dry_run {
        let root = beneath::open_root(&workdir).map_err(|e| {
            CliError::fatal(format!(
                "failed to open worktree root '{}': {e}",
                workdir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        // Pre-validate every removal target through the pinned worktree handle
        // before mutating the index or unlinking any entry so a symlink or
        // Windows junction ancestor can never redirect `rm` / `rm --sparse`
        // outside the working tree (even under `-f`).
        for path_str in &remove_list {
            let rel = Path::new(path_str);
            match beneath::lstat_beneath(&root, rel) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) if is_beneath_symlink_error(&e) => {
                    return Err(CliError::conflict(format!(
                        "'{path_str}' is beyond a symbolic link"
                    )));
                }
                Err(e) => {
                    return Err(CliError::failure(format!(
                        "failed to inspect path '{}': {}",
                        path_str, e
                    )));
                }
            }
        }
        Some(root)
    } else {
        None
    };

    for path_str in remove_list.iter() {
        if !args.dry_run {
            for stage in 0..=3 {
                index.remove(path_str, stage);
            }
            unmerged_paths.remove(index_path::normalize(path_str).as_ref());
        }
    }
    let mut kept_on_disk = std::collections::HashSet::new();
    if let Some(root) = workdir_root.as_ref() {
        for path_str in &remove_list {
            let rel = Path::new(path_str);
            let is_dir_on_disk = match beneath::lstat_beneath(root, rel) {
                Ok(meta) => meta.is_dir && !meta.is_symlink,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) if is_beneath_symlink_error(&e) => {
                    return Err(CliError::conflict(format!(
                        "'{path_str}' is beyond a symbolic link"
                    )));
                }
                Err(e) => {
                    return Err(CliError::failure(format!(
                        "failed to inspect path '{}': {}",
                        path_str, e
                    )));
                }
            };
            if is_dir_on_disk {
                // Tracked file replaced on disk by a directory (e.g. t4013#216
                // `rm file2 && mkdir file2 && rm -f file2`): remove if empty,
                // or leave non-empty directories intact while still dropping
                // the index entry.
                if beneath::remove_empty_dir_beneath(root, rel).is_ok() {
                    prune_empty_ancestors_beneath(root, rel);
                } else {
                    kept_on_disk.insert(path_str.clone());
                }
                continue;
            }
            match beneath::remove_file_or_symlink_beneath(root, rel) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) if is_beneath_symlink_error(&e) => {
                    return Err(CliError::conflict(format!(
                        "'{path_str}' is beyond a symbolic link"
                    )));
                }
                Err(e) => {
                    return Err(CliError::failure(format!(
                        "failed to remove file '{}': {}",
                        path_str, e
                    )));
                }
            }
            prune_empty_ancestors_beneath(root, rel);
        }
    }
    let paths = remove_list
        .iter()
        .map(|path| RemovePathOutput {
            path: path.clone(),
            removed_from_index: !args.dry_run,
            removed_from_disk: !args.cached && !args.dry_run && !kept_on_disk.contains(path),
        })
        .collect();
    let directories = remove_dir_list
        .iter()
        .map(|path| RemoveDirectoryOutput {
            path: path_to_string(path),
            removed_from_disk: workdir_root.as_ref().is_some_and(|root| {
                matches!(
                    beneath::lstat_beneath(root, path),
                    Err(e) if e.kind() == io::ErrorKind::NotFound
                )
            }),
        })
        .collect();

    if crate::utils::index_tx::publish(&index, &idx_file).is_err() {
        return Err(CliError::fatal("failed to save index"));
    }

    Ok(RemoveOutput {
        pathspecs,
        paths,
        directories,
        cached: args.cached,
        recursive: args.recursive,
        forced: args.force,
        dry_run: args.dry_run,
        sparse_paths: sparse_pathspecs,
    })
}

fn is_beneath_symlink_error(err: &io::Error) -> bool {
    beneath::is_beneath_reparse_or_escape_error(err) || {
        #[cfg(unix)]
        {
            matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::EXDEV))
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

/// Prune empty parent directories strictly beneath `workdir_root` without
/// following symlinks or crossing outside the worktree root.
fn prune_empty_ancestors_beneath(workdir_root: &std::fs::File, rel: &Path) {
    let mut cur = rel.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() || dir == Path::new(".") {
            break;
        }
        if beneath::remove_empty_dir_beneath(workdir_root, dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn render_remove_output(result: &RemoveOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("rm", result, output);
    }
    if output.quiet {
        return Ok(());
    }
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    for path in &result.paths {
        if let Err(error) = writeln!(writer, "rm '{}'", path.path.bright_yellow()) {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                return handle_broken_pipe();
            }
            return Err(CliError::fatal(format!(
                "failed to write rm output: {error}"
            )));
        }
    }
    Ok(())
}

fn handle_broken_pipe() -> CliResult<()> {
    #[cfg(unix)]
    {
        // Remove's stdout contract follows Git: a closed pipe terminates the
        // process with SIGPIPE (shell status 141), unlike the generic
        // BrokenPipe→0 renderer used by other commands.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::raise(libc::SIGPIPE);
        }
        Err(CliError::silent_exit(broken_pipe_exit_code()))
    }
    #[cfg(not(unix))]
    {
        Err(CliError::fatal("failed to write rm output: broken pipe")
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed))
    }
}

#[cfg(any(unix, test))]
const fn broken_pipe_exit_code() -> i32 {
    #[cfg(unix)]
    {
        128 + libc::SIGPIPE
    }
    #[cfg(not(unix))]
    {
        1
    }
}

fn matched_directory_prefixes(
    pathspecs: &PathspecSet,
    matched_tracked_files: &[String],
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in pathspecs.positive_prefix_roots() {
        if !root.icase() {
            let path = if root.path().as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                root.path().to_path_buf()
            };
            let has_tracked_descendant = if path == std::path::Path::new(".") {
                !matched_tracked_files.is_empty()
            } else {
                let p_str = path_to_string(&path);
                let prefix = format!("{}/", p_str.trim_end_matches('/'));
                matched_tracked_files
                    .iter()
                    .any(|file| file.starts_with(&prefix))
            };
            if has_tracked_descendant && !dirs.contains(&path) {
                dirs.push(path);
            }
            continue;
        }
        if root.path().as_os_str().is_empty() {
            if !matched_tracked_files.is_empty() {
                let dot = PathBuf::from(".");
                if !dirs.contains(&dot) {
                    dirs.push(dot);
                }
            }
            continue;
        }
        for file in matched_tracked_files {
            let mut cursor = std::path::Path::new(file).parent();
            while let Some(parent) = cursor {
                if parent.as_os_str().is_empty() {
                    break;
                }
                if root.matches_exact_path(parent) {
                    let dir = parent.to_path_buf();
                    if !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
                cursor = parent.parent();
            }
        }
    }
    dirs
}

fn unmerged_contains(unmerged: &std::collections::HashSet<String>, path: &str) -> bool {
    unmerged.contains(index_path::normalize(path).as_ref())
}

fn directory_prefixes_for_removal(
    pathspecs: &PathspecSet,
    matched_tracked_files: &[String],
    workdir: &std::path::Path,
) -> Vec<PathBuf> {
    if let Some(plain) = pathspecs.plain_positive_prefixes() {
        return plain
            .into_iter()
            .filter(|path| path != std::path::Path::new(".") && !path.as_os_str().is_empty())
            .filter(|path| workdir.join(path).is_dir())
            .collect();
    }
    matched_directory_prefixes(pathspecs, matched_tracked_files)
        .into_iter()
        .filter(|path| path != std::path::Path::new(".") && !path.as_os_str().is_empty())
        .filter(|path| workdir.join(path).is_dir())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{broken_pipe_exit_code, read_bounded_pathspec_input, unmerged_contains};
    use crate::utils::error::StableErrorCode;

    #[test]
    fn broken_pipe_policy_by_platform() {
        #[cfg(unix)]
        assert_eq!(broken_pipe_exit_code(), 141);
        #[cfg(not(unix))]
        assert_eq!(broken_pipe_exit_code(), 1);
    }

    #[test]
    fn bounded_pathspec_input_enforces_limit() {
        let exact = read_bounded_pathspec_input(&b"abcd"[..], "test", 4)
            .expect("input at exact limit must succeed");
        assert_eq!(exact, b"abcd");

        let err = read_bounded_pathspec_input(&b"abcde"[..], "test", 4)
            .expect_err("input exceeding limit must fail");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(err.exit_code(), 128);
        assert!(err.to_string().contains("exceeds 4 bytes"));
    }

    #[test]
    fn native_separator_path_matches_normalized_unmerged_entry() {
        let unmerged = std::collections::HashSet::from(["sub/conflict.txt".to_string()]);
        let native = PathBuf::from("sub").join("conflict.txt");
        assert!(unmerged_contains(&unmerged, &native.to_string_lossy()));
    }
}
