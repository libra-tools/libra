//! Implements `clean` to remove untracked files from the working tree.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::internal::index::Index;
use serde::Serialize;

use crate::utils::{
    error::{CliError, CliResult, StableErrorCode},
    ignore::IgnorePolicy,
    output::{OutputConfig, emit_json_data},
    path,
    pathspec::PathspecSet,
    util, worktree,
};

const CLEAN_EXAMPLES: &str = "\
EXAMPLES:
    libra clean -n                      Preview what would be removed (dry-run)
    libra clean -f                      Remove untracked files (files only)
    libra clean -fd                     Also remove untracked directories
    libra clean -fx                     Remove untracked files including ignored ones
    libra clean -fX                     Remove only ignored files
    libra clean -f -e '*.log'           Exclude a pattern (-e is short for --exclude)
    libra clean -f untracked.txt        Remove only files matching the pathspec
    libra clean -fd build/              Remove untracked paths under a directory pathspec
    libra clean -n --json               Structured JSON output for agents";

#[derive(Parser, Debug, Clone)]
#[command(after_help = CLEAN_EXAMPLES)]
pub struct CleanArgs {
    /// Show what would be removed without actually removing
    #[clap(short = 'n', long)]
    pub dry_run: bool,
    /// Force removal of untracked files (`-f -f` also removes nested repos with `-d`)
    #[clap(short, long, action = clap::ArgAction::Count)]
    pub force: u8,
    /// Remove untracked directories in addition to untracked files
    #[clap(short = 'd', long = "dir")]
    pub directories: bool,
    /// Remove all untracked files, including those in .gitignore/.libraignore
    #[clap(short = 'x')]
    pub ignored: bool,
    /// Remove only untracked files that are in .gitignore/.libraignore
    #[clap(short = 'X')]
    pub only_ignored: bool,
    /// Exclude files matching the given pattern (can be repeated)
    #[clap(short = 'e', long = "exclude", value_name = "pattern")]
    pub exclude: Vec<String>,
    /// Limit cleaning to paths matching the given pathspecs (shared engine:
    /// glob, `:(exclude)`, `:(top)`, `:(icase)`, `:(literal)`, `:(glob)`,
    /// subdirectory-relative semantics — same matcher as ls-files/status)
    #[clap(value_name = "pathspec")]
    pub pathspec: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CleanOutput {
    dry_run: bool,
    removed: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
enum CleanError {
    #[error("clean requires -f or -n (use -f to remove files, -n to dry-run)")]
    MissingMode,
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Config(String),
    #[error("failed to load index: {0}")]
    LoadIndex(String),
    #[error("{0}")]
    ScanUntracked(String),
    #[error("failed to resolve working directory: {0}")]
    ResolveWorkdir(String),
    #[error("failed to resolve path {path}: {detail}")]
    ResolvePath { path: String, detail: String },
    #[error("refusing to remove path outside workdir: {0}")]
    OutsideWorkdir(String),
    #[error("failed to remove {path}: {detail}")]
    RemoveFile { path: String, detail: String },
}

pub async fn execute(args: CleanArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Scans the working tree for untracked files.
/// - Removes matching files unless `--dry-run` is active.
/// - Renders removed or would-remove paths in human or JSON form.
///
/// # Errors
/// Returns [`CliError`] when the command is run outside a repository, candidate
/// paths cannot be resolved safely, a path escapes the worktree, or removal
/// fails.
pub async fn execute_safe(args: CleanArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    // PD-07: compile <pathspec>... through the shared engine (same matcher
    // semantics as ls-files/status, add/rm parity for write commands). The
    // compile happens before any filesystem work so invalid magic fails
    // closed, and the empty string stays rejected — under a full-tree
    // fallback it would silently widen the DELETION set.
    let pathspecs = if args.pathspec.is_empty() {
        None
    } else {
        if args.pathspec.iter().any(|raw| raw.is_empty()) {
            return Err(clean_cli_error(CleanError::InvalidArgs(
                "empty string is not a valid pathspec".to_string(),
            )));
        }
        let current_dir = std::env::current_dir()
            .map_err(|error| clean_cli_error(CleanError::ResolveWorkdir(error.to_string())))?;
        let workdir = util::working_dir();
        let ignore_case = crate::utils::path_case::effective_ignore_case()
            .await
            .map_err(|error| clean_cli_error(CleanError::ResolveWorkdir(error.to_string())))?;
        Some(
            PathspecSet::from_workdir_with_default_icase(
                &args.pathspec,
                &current_dir,
                &workdir,
                ignore_case,
            )
            .map_err(|error| {
                clean_cli_error(CleanError::InvalidArgs(error.to_string()))
                    .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob")
            })?,
        )
    };

    // lore.md 2.4 / §C.4.1.1 / §C.10: load THIS worktree's layer-exclusion
    // snapshot before enumerating anything, under the layer MUTATION LOCK held
    // across the deletion.
    //
    // Three separate hazards, all ending in a deleted overlay that only a
    // re-apply could restore: a fresh process that never refreshed sees an
    // EMPTY snapshot; a failed ownership read that resolves to an empty set
    // looks the same; and without the lock a concurrent `layer apply` can
    // record and materialize between the snapshot and the delete. So: strict
    // (fallible) refresh, and the lock spans snapshot-plus-delete.
    let layer_scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let _layer_lock =
        crate::internal::layer::layer_mutation_lock(&layer_scope).map_err(|error| {
            clean_cli_error(CleanError::ScanUntracked(format!(
                "cannot take this worktree's layer lock (refusing to delete without it): {error}"
            )))
        })?;
    crate::internal::layer::refresh_exclusion_snapshot_strict(&layer_scope)
        .await
        .map_err(|error| {
            clean_cli_error(CleanError::ScanUntracked(format!(
                "{error} — refusing to delete without knowing which paths layer overlays own"
            )))
        })?;

    let clean_output = run_clean(args, pathspecs).await.map_err(clean_cli_error)?;

    if output.is_json() {
        emit_json_data("clean", &clean_output, output)?;
    } else if !output.quiet {
        let workdir = util::working_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| workdir.clone());
        for path in &clean_output.removed {
            let display = pathdiff::diff_paths(workdir.join(path), &cwd)
                .map(|relative| relative.display().to_string())
                .unwrap_or_else(|| path.clone());
            if clean_output.dry_run {
                println!("Would remove {display}");
            } else {
                println!("Removing {display}");
            }
        }
    }

    Ok(())
}

async fn run_clean(
    args: CleanArgs,
    pathspecs: Option<PathspecSet>,
) -> Result<CleanOutput, CleanError> {
    let require_force = match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "clean.requireForce",
    )
    .await
    {
        Ok(Some(value)) => {
            crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
                CleanError::Config(format!(
                    "bad boolean config value '{value}' for 'clean.requireforce'"
                ))
            })?
        }
        Ok(None) => true,
        Err(error) => return Err(CleanError::Config(error.to_string())),
    };
    if require_force && args.force == 0 && !args.dry_run {
        return Err(CleanError::MissingMode);
    }

    // Validate mutually exclusive flags
    if args.ignored && args.only_ignored {
        return Err(CleanError::InvalidArgs(
            "cannot use -x and -X together".to_string(),
        ));
    }

    let index_path = path::index();
    let index = match Index::load(&index_path) {
        Ok(index) => index,
        Err(e) => {
            if !index_path.exists() {
                Index::new()
            } else {
                return Err(CleanError::LoadIndex(e.to_string()));
            }
        }
    };

    // Determine the ignore policy based on flags
    let policy = if args.only_ignored {
        IgnorePolicy::OnlyIgnored
    } else if args.ignored {
        IgnorePolicy::IncludeIgnored
    } else {
        IgnorePolicy::Respect
    };

    let workdir_root = util::working_dir();
    let exclude_matcher = util::build_exclude_matcher(&workdir_root, &args.exclude)
        .map_err(CleanError::InvalidArgs)?;

    // Collect workdir files and apply ignore policy + `-e` (`EXC_CMDL`) rules.
    // The default path without `-e` can prune ignored directories; `-x`/`-X`
    // and any `-e` (which may negate `.gitignore` rules via `-e '!pat'`) must
    // inspect all files so command-line rules take precedence like Git.
    let workdir_files = match policy {
        IgnorePolicy::Respect if exclude_matcher.is_none() => util::list_workdir_files(),
        _ => util::list_workdir_files_unfiltered(),
    }
    .map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
    // ONE snapshot for this clean (§C.4.1.1), applied below to files AND to the
    // directory scan. lore.md 2.4: a materialized layer overlay is protected
    // from `clean` under EVERY policy — including `-x` and `-X -e`, where the
    // stake is deletion and only a re-apply could restore the file.
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();

    // Find untracked candidate files under the combined ignore policy and `-e` rules.
    let mut untracked: Vec<PathBuf> = Vec::new();
    for path in workdir_files {
        if is_layer_owned(&path, &layers) {
            continue;
        }
        let path_str = path.to_str().ok_or_else(|| {
            CleanError::ScanUntracked(format!("path {:?} is not valid UTF-8", path))
        })?;
        if worktree::index_has_any_stage(&index, path_str) {
            continue;
        }
        if is_selected_for_clean(
            &workdir_root,
            &path,
            false,
            policy,
            exclude_matcher.as_ref(),
            &layers,
        ) {
            untracked.push(path);
        }
    }

    // If -d, also find untracked directories. When an explicit pathspec is
    // present, consolidate a directory only if the directory itself matches
    // the pathspec AND no candidate file or child directory beneath it is
    // excluded by the pathspec; otherwise leave individual matching files and
    // subdirectories so e.g. `clean -fd dir/file.txt` removes only `dir/file.txt`.
    if args.directories {
        let untracked_dirs =
            find_untracked_dirs(&index, policy, exclude_matcher.as_ref(), &layers)?;
        let untracked_files_snapshot = pathspecs.is_some().then(|| untracked.clone());
        for dir in &untracked_dirs {
            // Skip the root directory (empty path)
            if dir.as_os_str().is_empty() {
                continue;
            }
            if let Some(ps) = &pathspecs {
                let dir_selected = ps.matches_path(dir)
                    && !untracked_files_snapshot
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .any(|f| f.starts_with(dir) && !ps.matches_path(f))
                    && !untracked_dirs
                        .iter()
                        .any(|sub| sub != dir && sub.starts_with(dir) && !ps.matches_path(sub));
                if !dir_selected {
                    continue;
                }
            }
            // Remove any files that are inside this directory from the untracked list
            // since the directory itself will be removed
            untracked.retain(|p| !p.starts_with(dir));
            // Add the directory if it's not already covered by a parent directory
            if !untracked.iter().any(|p| dir.starts_with(p)) {
                untracked.push(dir.clone());
            }
        }
    }

    // WC-04 / REMOVE_DIR_KEEP_NESTED_GIT: a nested repository (a subdirectory
    // containing `.git` or `.libra`) is protected under a single force, both in
    // preview and deletion. Neither its contents nor an ancestor directory that
    // contains it may be removed.
    let nested_roots = nested_repository_roots(&workdir_root);
    if args.force < 2 && !nested_roots.is_empty() {
        untracked.retain(|candidate| {
            !nested_roots.iter().any(|root| {
                candidate == root || candidate.starts_with(root) || root.starts_with(candidate)
            })
        });
    }

    // Without `-d` and without an explicit pathspec, Git does not descend
    // into untracked directories. An explicit pathspec lifts that restriction.
    if !args.directories && pathspecs.is_none() {
        let untracked_dirs =
            find_untracked_dirs(&index, policy, exclude_matcher.as_ref(), &layers)?;
        untracked.retain(|path| {
            !untracked_dirs
                .iter()
                .any(|dir| !dir.as_os_str().is_empty() && path.starts_with(dir))
        });
    }

    // Without an explicit pathspec, Git confines `clean` to the current
    // directory and its descendants. JSON keeps repository-root-relative paths.
    if pathspecs.is_none() {
        let workdir = util::working_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| workdir.clone());
        if let Some(cwd_rel) = pathdiff::diff_paths(&cwd, &workdir)
            && !cwd_rel.as_os_str().is_empty()
        {
            untracked.retain(|path| path.starts_with(&cwd_rel));
        }
    }

    // PD-07: apply <pathspec>... limiting through the shared engine. The
    // SAME filtered list feeds both the -n preview and the -f deletion pass
    // below, so the preview set is definitionally the deletion set; a
    // pathspec (including `:(exclude)` magic) can only NARROW the
    // untracked-only candidate list built above, never widen it.
    if let Some(pathspecs) = &pathspecs {
        untracked.retain(|path| pathspecs.matches_path(path));
    }

    if untracked.is_empty() {
        return Ok(CleanOutput {
            dry_run: args.dry_run,
            removed: Vec::new(),
        });
    }

    if args.dry_run {
        return Ok(CleanOutput {
            dry_run: true,
            removed: untracked
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
        });
    }

    let workdir = fs::canonicalize(util::working_dir())
        .map_err(|e| CleanError::ResolveWorkdir(e.to_string()))?;
    let mut removed = Vec::new();
    for path in untracked {
        let abs_path = util::workdir_to_absolute(&path);
        if abs_path.exists() {
            let resolved = fs::canonicalize(&abs_path).map_err(|e| CleanError::ResolvePath {
                path: abs_path.display().to_string(),
                detail: e.to_string(),
            })?;
            if !resolved.starts_with(&workdir) {
                return Err(CleanError::OutsideWorkdir(abs_path.display().to_string()));
            }
            if abs_path.is_dir() {
                fs::remove_dir_all(&abs_path).map_err(|e| CleanError::RemoveFile {
                    path: abs_path.display().to_string(),
                    detail: e.to_string(),
                })?;
            } else {
                fs::remove_file(&abs_path).map_err(|e| CleanError::RemoveFile {
                    path: abs_path.display().to_string(),
                    detail: e.to_string(),
                })?;
            }
            removed.push(path.display().to_string());
        }
    }
    Ok(CleanOutput {
        dry_run: false,
        removed,
    })
}

/// Roots (workdir-relative) of nested repositories, recognised by a direct
/// `.git` or `.libra` entry. The walk stops at a nested root.
fn nested_repository_roots(workdir: &Path) -> Vec<PathBuf> {
    fn visit(base: &Path, dir: &Path, roots: &mut Vec<PathBuf>) {
        if dir != base && (dir.join(".git").exists() || dir.join(".libra").exists()) {
            if let Ok(relative) = dir.strip_prefix(base) {
                roots.push(relative.to_path_buf());
            }
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == OsStr::new(util::ROOT_DIR) || name == OsStr::new(util::GIT_DIR) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                visit(base, &path, roots);
            }
        }
    }
    let mut roots = Vec::new();
    visit(workdir, workdir, &mut roots);
    roots
}

fn is_layer_owned(relative: &Path, layers: &crate::internal::layer::ExclusionSnapshot) -> bool {
    !layers.is_empty()
        && crate::internal::layer::normalize_key(relative).is_some_and(|key| layers.is_owned(&key))
}

/// Evaluate Git's ignore decision for a single entry without walking ancestors:
/// command-line `-e` (`EXC_CMDL`) rules have highest precedence (including `!`
/// negation), overriding standard ignore sources (`.gitignore`, `.libraignore`,
/// `.libra/info/exclude`, `core.excludesFile`). Under `IncludeIgnored` (`-x`),
/// standard ignore sources are disabled and only `-e` applies.
fn is_entry_ignored_at_level(
    workdir: &Path,
    abs_path: &Path,
    is_dir: bool,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    if let Some(matcher) = exclude_matcher {
        match matcher.matched(abs_path, is_dir) {
            ignore::Match::Ignore(_) => return true,
            ignore::Match::Whitelist(_) => return false,
            ignore::Match::None => {}
        }
    }
    match policy {
        IgnorePolicy::IncludeIgnored => false,
        IgnorePolicy::Respect | IgnorePolicy::OnlyIgnored => {
            util::check_gitignore_with_layers_as_dir(workdir, abs_path, layers, is_dir)
        }
    }
}

/// Evaluate whether `relative` is effectively ignored under `policy` and `-e`
/// (`EXC_CMDL`), honoring Git's top-down parent-directory dominance: once an
/// ancestor directory is ignored, every path beneath it is ignored.
fn is_effectively_ignored(
    workdir: &Path,
    relative: &Path,
    is_dir: bool,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    let comps: Vec<_> = relative.components().collect();
    let mut cur = workdir.to_path_buf();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(comp.as_os_str());
        if is_entry_ignored_at_level(workdir, &cur, true, policy, exclude_matcher, layers) {
            return true;
        }
    }
    if let Some(last) = comps.last() {
        cur.push(last.as_os_str());
    }
    is_entry_ignored_at_level(workdir, &cur, is_dir, policy, exclude_matcher, layers)
}

/// Whether an untracked, non-layer-owned path is selected for removal under
/// `policy` and `-e` (`EXC_CMDL`):
/// - `Respect` (default) and `IncludeIgnored` (`-x`): remove iff NOT ignored.
/// - `OnlyIgnored` (`-X`): remove iff ignored (standard ignore rules OR `-e`).
fn is_selected_for_clean(
    workdir: &Path,
    relative: &Path,
    is_dir: bool,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    let ignored =
        is_effectively_ignored(workdir, relative, is_dir, policy, exclude_matcher, layers);
    match policy {
        IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored => !ignored,
        IgnorePolicy::OnlyIgnored => ignored,
    }
}

/// Find untracked directories eligible for whole-directory removal (or, without
/// `-d`, directory-descent suppression) under `policy` and `-e` (`EXC_CMDL`).
/// A directory is eligible iff nothing inside it must survive (no tracked file,
/// no materialized layer overlay, and no non-selected untracked entry).
fn find_untracked_dirs(
    index: &Index,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> Result<Vec<PathBuf>, CleanError> {
    let workdir = util::working_dir();
    let mut untracked_dirs = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn scan_dir(
        dir: &Path,
        workdir: &Path,
        index: &Index,
        policy: IgnorePolicy,
        exclude_matcher: Option<&ignore::gitignore::Gitignore>,
        layers: &crate::internal::layer::ExclusionSnapshot,
        untracked_dirs: &mut Vec<PathBuf>,
        // Returns `(can_remove_whole, has_removable)`:
        // - `can_remove_whole`: true iff the entire subtree may be removed as a
        //   single directory (nothing inside must survive AND the directory
        //   itself is eligible under `policy`).
        // - `has_removable`: true iff at least one removable item exists inside.
    ) -> Result<(bool, bool), CleanError> {
        let entries = fs::read_dir(dir).map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
        let mut has_protected = false;
        let mut has_removable = false;
        let mut subdirs = Vec::new();

        for entry in entries {
            let entry = entry.map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
            let name = entry.file_name();
            if name == OsStr::new(".git") || name == OsStr::new(util::ROOT_DIR) {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(workdir)
                .map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
            let is_dir = entry
                .file_type()
                .map_err(|e| CleanError::ScanUntracked(e.to_string()))?
                .is_dir();

            if is_dir {
                // Under Respect or IncludeIgnored, a directory that is itself
                // ignored/excluded must survive, so its parent cannot be
                // removed as a whole either. Under OnlyIgnored, we still must
                // descend into ignored directories because they may hold
                // tracked files (e.g. `src/part1.c` under `-d -X -e src`) or
                // layer overlays.
                if matches!(policy, IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored)
                    && is_effectively_ignored(
                        workdir,
                        relative,
                        true,
                        policy,
                        exclude_matcher,
                        layers,
                    )
                {
                    has_protected = true;
                    continue;
                }
                subdirs.push(path);
            } else if let Some(path_str) = relative.to_str() {
                // Tracked files and materialized layer overlays must always survive.
                if worktree::index_has_any_stage(index, path_str)
                    || is_layer_owned(relative, layers)
                {
                    has_protected = true;
                } else if is_selected_for_clean(
                    workdir,
                    relative,
                    false,
                    policy,
                    exclude_matcher,
                    layers,
                ) {
                    has_removable = true;
                } else {
                    has_protected = true;
                }
            } else {
                // Non-UTF-8 paths cannot be checked in the index; protect conservatively.
                has_protected = true;
            }
        }

        // RECURSE FIRST, then decide about this directory. `clean -d` removes a
        // directory TREE, so content that must survive anywhere beneath it
        // protects the whole path — deciding before the recursion queued
        // `dst` for removal while `dst/nested/overlay.txt` was still
        // undiscovered, and the tree took the protected file with it.
        for subdir in subdirs {
            let (child_removable_whole, child_has_removable) = scan_dir(
                &subdir,
                workdir,
                index,
                policy,
                exclude_matcher,
                layers,
                untracked_dirs,
            )?;
            if !child_removable_whole {
                has_protected = true;
            }
            if child_has_removable {
                has_removable = true;
            }
        }

        let relative = dir
            .strip_prefix(workdir)
            .map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
        if relative.as_os_str().is_empty() {
            return Ok((false, has_removable));
        }

        if !has_protected {
            let dir_ignored =
                is_effectively_ignored(workdir, relative, true, policy, exclude_matcher, layers);
            let should_include = match policy {
                IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored => !dir_ignored,
                IgnorePolicy::OnlyIgnored => dir_ignored || has_removable,
            };
            if should_include {
                untracked_dirs.push(relative.to_path_buf());
                return Ok((true, true));
            }
        }

        Ok((false, has_removable))
    }

    scan_dir(
        &workdir,
        &workdir,
        index,
        policy,
        exclude_matcher,
        layers,
        &mut untracked_dirs,
    )?;
    Ok(untracked_dirs)
}

fn clean_cli_error(error: CleanError) -> CliError {
    match error {
        CleanError::MissingMode => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("use 'libra clean -n' to preview removals.")
            .with_hint("use 'libra clean -f' to remove untracked files."),
        CleanError::InvalidArgs(message) => {
            CliError::fatal(format!("invalid arguments: {message}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        }
        CleanError::Config(message) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128),
        CleanError::LoadIndex(message) => {
            CliError::fatal(format!("failed to load index: {message}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ScanUntracked(message) => {
            CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ResolveWorkdir(message) => {
            CliError::fatal(format!("failed to resolve working directory: {message}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ResolvePath { path, detail } => {
            CliError::fatal(format!("failed to resolve path {path}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::OutsideWorkdir(path) => {
            CliError::fatal(format!("refusing to remove path outside workdir: {path}"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        }
        CleanError::RemoveFile { path, detail } => {
            CliError::fatal(format!("failed to remove {path}: {detail}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CleanError, clean_cli_error};
    use crate::utils::error::StableErrorCode;

    #[test]
    fn resolve_workdir_cli_error_keeps_context() {
        let error = clean_cli_error(CleanError::ResolveWorkdir("permission denied".to_string()));

        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            error
                .message()
                .contains("failed to resolve working directory"),
            "unexpected error message: {}",
            error.message()
        );
    }

    /// Pin the `Display` format for every variant of [`CleanError`].
    /// These strings are used as the CliError message via
    /// `clean_cli_error` and surface in both human and `--json`
    /// envelopes for the `clean` subcommand.
    #[test]
    fn clean_error_display_pins_each_variant() {
        assert_eq!(
            CleanError::MissingMode.to_string(),
            "clean requires -f or -n (use -f to remove files, -n to dry-run)",
        );
        assert_eq!(
            CleanError::InvalidArgs("--fff is not a valid flag".to_string()).to_string(),
            "invalid arguments: --fff is not a valid flag",
        );
        assert_eq!(
            CleanError::LoadIndex("index file corrupt".to_string()).to_string(),
            "failed to load index: index file corrupt",
        );
        // ScanUntracked echoes the inner string verbatim.
        assert_eq!(
            CleanError::ScanUntracked("walk failed at /tmp".to_string()).to_string(),
            "walk failed at /tmp",
        );
        assert_eq!(
            CleanError::ResolveWorkdir("permission denied".to_string()).to_string(),
            "failed to resolve working directory: permission denied",
        );
        assert_eq!(
            CleanError::ResolvePath {
                path: "src/foo.rs".to_string(),
                detail: "no such file".to_string(),
            }
            .to_string(),
            "failed to resolve path src/foo.rs: no such file",
        );
        assert_eq!(
            CleanError::OutsideWorkdir("/tmp/elsewhere".to_string()).to_string(),
            "refusing to remove path outside workdir: /tmp/elsewhere",
        );
        assert_eq!(
            CleanError::RemoveFile {
                path: "build/artifact.o".to_string(),
                detail: "permission denied".to_string(),
            }
            .to_string(),
            "failed to remove build/artifact.o: permission denied",
        );
    }
}
