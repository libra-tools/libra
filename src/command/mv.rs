//! Implementation of `git mv` command, which moves/renames files and directories in the working directory and updates the index accordingly, with full Git sparse-checkout semantics (`CSR2-01` / `#551`).
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs::File,
    io,
    path::{Component, Path, PathBuf},
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Flags, Index, IndexEntry},
        object::blob::Blob,
    },
};
use serde::Serialize;

use crate::{
    command::{
        calc_regular_file_blob_hash_from_file,
        sparse_checkout::{materialize_entry_nofollow, worktree_entry_matches_index},
    },
    internal::sparse_checkout::{
        SparseCheckoutRules, format_update_sparse_path_message, load_active_rules,
        should_emit_update_sparse_path_advice,
    },
    utils::{
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        index_path,
        output::{OutputConfig, emit_json_data},
        path, path_case, util,
    },
};

/// `--help` examples shown in `libra mv --help` output.
///
/// `mv` accepts `<source>... <destination>` with optional `--dry-run`,
/// `--force`, `--verbose`, `--skip-errors`, and `--sparse`. The banner
/// covers the rename, move-into-dir, multi-source, dry-run, force-overwrite,
/// skip-errors, sparse-checkout move, and JSON-for-agents forms so users can map
/// intent to invocation without reading the design doc.
/// Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
pub const MV_EXAMPLES: &str = "\
EXAMPLES:
    libra mv old.txt new.txt              Rename a single tracked file
    libra mv src/file.rs lib/             Move file into an existing directory
    libra mv a.txt b.txt subdir/          Move multiple files into a directory
    libra mv -n old.txt new.txt           Dry-run: preview the rename without touching the index
    libra mv -f stale.txt fresh.txt       Overwrite the destination if it already exists
    libra mv -k missing.txt tracked.txt dest/    Skip invalid sources and move the valid ones
    libra mv --sparse out/a.txt out/b.txt Allow moving paths outside the sparse-checkout cone
    libra mv -v old.txt new.txt           Verbose: print each move as it happens
    libra mv --json src/foo.rs src/bar.rs    Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = MV_EXAMPLES)]
pub struct MvArgs {
    /// Path list: one or more `<source>` paths followed by a `<destination>`. The `<destination>` is required and must be the last argument; it can be a file or a directory. When multiple `<source>` paths are given, `<destination>` must be an existing directory
    pub paths: Vec<String>,

    /// Enable verbose output.
    #[clap(short = 'v', long)]
    pub verbose: bool,

    /// Perform a dry run.
    #[clap(short = 'n', long)]
    pub dry_run: bool,

    /// Force move/rename even if the destination already exists (overwriting it)
    #[clap(short = 'f', long)]
    pub force: bool,

    /// Skip invalid sources and continue with the remaining valid moves.
    #[clap(short = 'k', long = "skip-errors")]
    pub skip_errors: bool,

    /// Allow moving files and directories into or out of the sparse-checkout cone.
    #[clap(long)]
    pub sparse: bool,
}

#[derive(Debug, Clone)]
struct IndexMoveOp {
    src: PathBuf,
    dst: PathBuf,
    /// Desired `skip_worktree` flag on the destination index entry.
    dst_skip_worktree: bool,
    /// Whether `dst` exists on disk and should be re-stat'd/re-hashed into the index.
    rehash_from_disk: bool,
    /// Whether `dst` must be materialized onto disk from the index blob (out-of-cone -> in-cone).
    materialize_dst: bool,
}

#[derive(Default)]
struct MovePlan {
    fs_moves: Vec<(PathBuf, PathBuf)>,
    /// Empty subdirectories to create at the destination (preserving empty subdirs during sparse directory moves).
    fs_dir_creations: Vec<PathBuf>,
    /// On-disk files to remove (in-cone clean files moved to an out-of-cone sparse path).
    fs_removals: Vec<PathBuf>,
    /// Workdir-relative source directories (deepest-first) to prune after per-entry sparse directory moves.
    fs_empty_dir_removals: Vec<PathBuf>,
    index_updates: Vec<IndexMoveOp>,
    /// Dirty files moved outside sparse cone that remain non-sparse on disk.
    dirty_out_of_cone: Vec<String>,
}

impl MovePlan {
    fn extend(&mut self, mut other: MovePlan) {
        self.fs_moves.append(&mut other.fs_moves);
        self.fs_dir_creations.append(&mut other.fs_dir_creations);
        self.fs_removals.append(&mut other.fs_removals);
        self.fs_empty_dir_removals
            .append(&mut other.fs_empty_dir_removals);
        self.index_updates.append(&mut other.index_updates);
        self.dirty_out_of_cone.append(&mut other.dirty_out_of_cone);
    }
}

#[derive(Debug, Serialize)]
struct MovePair {
    source: String,
    destination: String,
}

#[derive(Debug, Serialize)]
struct MvOutput {
    moves: Vec<MovePair>,
    index_updates: Vec<MovePair>,
    dry_run: bool,
    forced: bool,
    verbose: bool,
    /// Sources skipped under `-k`/`--skip-errors`, with the reason each was
    /// dropped. Empty (and omitted from JSON) when nothing was skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<MvSkipped>,
    /// Paths refused because they lie outside the sparse-checkout definition
    /// without `--sparse`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sparse_paths: Vec<String>,
}

/// A source dropped by `-k`/`--skip-errors`, paired with why it was skipped.
#[derive(Debug, Serialize)]
struct MvSkipped {
    source: String,
    reason: String,
}

enum MvError {
    Message(String),
    SparseRefused(Vec<String>),
}

impl From<String> for MvError {
    fn from(msg: String) -> Self {
        Self::Message(msg)
    }
}

pub async fn execute(args: MvArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Moves or renames files in the working directory and
/// updates the index accordingly.
pub async fn execute_safe(args: MvArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let dry_run = args.dry_run;
    let force = args.force;
    let verbose = args.verbose;
    match execute_inner(args, output).await {
        Ok(result) => {
            if output.is_json() {
                emit_json_data("mv", &result, output)?;
            }
            Ok(())
        }
        Err(MvError::SparseRefused(sparse_paths)) => {
            if output.is_json() {
                let payload = MvOutput {
                    moves: Vec::new(),
                    index_updates: Vec::new(),
                    dry_run,
                    forced: force,
                    verbose,
                    skipped: Vec::new(),
                    sparse_paths,
                };
                emit_json_data("mv", &payload, output)?;
            } else {
                let emit_advice = should_emit_update_sparse_path_advice().await;
                eprint!(
                    "{}",
                    format_update_sparse_path_message(&sparse_paths, emit_advice)
                );
            }
            Err(CliError::silent_exit(1))
        }
        Err(MvError::Message(error)) => {
            if error.contains("is beyond a symbolic link") {
                Err(CliError::command_usage(
                    error.strip_prefix("fatal: ").unwrap_or(&error).to_string(),
                )
                .with_stable_code(StableErrorCode::CliInvalidTarget))
            } else {
                Err(CliError::from_legacy_string(error))
            }
        }
    }
}

fn index_has_dir_prefix(index: &Index, rel_dir: &str) -> bool {
    let rel_dir = index_path::normalize(rel_dir);
    let rel_dir = rel_dir.trim_end_matches('/');
    if rel_dir.is_empty() || rel_dir == "." {
        return true;
    }
    let prefix = format!("{rel_dir}/");
    index
        .tracked_entries(0)
        .into_iter()
        .any(|entry| entry.name.starts_with(&prefix))
}

fn clone_index_entry(entry: &IndexEntry) -> IndexEntry {
    IndexEntry {
        ctime: entry.ctime.clone(),
        mtime: entry.mtime.clone(),
        dev: entry.dev,
        ino: entry.ino,
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        size: entry.size,
        hash: entry.hash,
        flags: git_internal::internal::index::Flags {
            assume_valid: entry.flags.assume_valid,
            extended: entry.flags.extended,
            stage: entry.flags.stage,
            name_length: entry.flags.name_length,
            skip_worktree: entry.flags.skip_worktree,
            intent_to_add: entry.flags.intent_to_add,
        },
        name: entry.name.clone(),
    }
}

fn index_entries_under_dir(index: &Index, rel_dir: &str) -> Vec<IndexEntry> {
    let rel_dir = index_path::normalize(rel_dir);
    let prefix = format!("{}/", rel_dir.trim_end_matches('/'));
    index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.name.starts_with(&prefix))
        .map(clone_index_entry)
        .collect()
}

fn dst_is_in_sparse_cone(rules: Option<&SparseCheckoutRules>, dst_rel: &str) -> bool {
    rules.is_none_or(|r| r.matches_path(dst_rel))
}

async fn execute_inner(args: MvArgs, output: &OutputConfig) -> Result<MvOutput, MvError> {
    if args.paths.len() < 2 {
        return Err(MvError::Message(
            "usage: libra mv [<options>] <source>... <destination>\n\n-v, --verbose         be verbose\n-n, --dry-run         dry run\n-f, --force           force move/rename even if target exists\n-k, --skip-errors     skip invalid sources\n    --sparse          allow updating entries outside of the sparse-checkout cone"
                .to_string(),
        ));
    }

    let sparse_rules = load_active_rules()
        .await
        .map_err(|err| MvError::Message(format!("fatal: {err}")))?;
    let ignore_case = path_case::effective_ignore_case()
        .await
        .map_err(|err| MvError::Message(format!("fatal: {err}")))?;

    let paths: Vec<PathBuf> = args.paths.iter().map(PathBuf::from).collect();
    let sources: Vec<PathBuf> = paths[0..paths.len() - 1]
        .iter()
        .map(to_absolute_path)
        .collect();
    let destination = to_absolute_path(&paths[paths.len() - 1]);

    let workdir = util::working_dir();
    let workdir_root = beneath::open_root(&workdir).map_err(|err| {
        MvError::Message(format!(
            "fatal: failed to open working tree root '{}': {err}",
            workdir.display()
        ))
    })?;

    for src in &sources {
        validate_path_within_workdir(src)?;
    }
    validate_path_within_workdir(&destination)?;
    reject_path_beyond_symlink(&workdir_root, &destination, "destination")?;
    let raw_dst_has_trailing_sep = args
        .paths
        .last()
        .is_some_and(|raw| raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR));
    let dst_meta = lstat_worktree_entry(&workdir_root, &destination, "destination")?;
    if raw_dst_has_trailing_sep && dst_meta.as_ref().is_some_and(|m| m.is_symlink) {
        return Err(MvError::Message(format!(
            "fatal: destination is beyond a symbolic link: '{}'",
            display_workdir_path(&destination)
        )));
    }

    let index_file = path::index();
    let mut index = match Index::load(&index_file) {
        Ok(index) => index,
        Err(err) => {
            return Err(MvError::Message(format!(
                "fatal: failed to load index: {err}"
            )));
        }
    };

    let destination_rel = util::to_workdir_path(&destination);
    let destination_key = index_path::key_from_path(&destination_rel);
    let destination_is_real_dir = dst_meta.as_ref().is_some_and(|m| m.is_dir && !m.is_symlink);
    let destination_is_dir = destination_is_real_dir
        || destination_key
            .as_deref()
            .is_some_and(|key| index_has_dir_prefix(&index, key));
    if sources.len() > 1 && !destination_is_dir {
        return Err(MvError::Message(format!(
            "fatal: destination '{}' is not a directory",
            display_workdir_path(&destination)
        )));
    }

    let mut move_plan = MovePlan::default();
    let mut skipped: Vec<MvSkipped> = Vec::new();
    let mut sparse_refused: Vec<String> = Vec::new();

    for src in &sources {
        match validate_source_and_collect_moves(
            &workdir_root,
            src,
            &destination,
            destination_is_dir,
            &index,
            args.force,
            args.sparse,
            sparse_rules.as_ref(),
            ignore_case,
            &mut sparse_refused,
        ) {
            Ok(plan) => {
                if args.skip_errors && plan_targets_existing_planned_destination(&move_plan, &plan)
                {
                    skipped.push(MvSkipped {
                        source: display_workdir_path(src),
                        reason: "destination is already targeted by an earlier source".to_string(),
                    });
                    continue;
                }
                move_plan.extend(plan);
            }
            Err(err) if args.skip_errors => {
                skipped.push(MvSkipped {
                    source: display_workdir_path(src),
                    reason: strip_fatal_prefix(&err),
                });
                continue;
            }
            Err(err) => {
                return Err(MvError::Message(err));
            }
        }
    }

    if !sparse_refused.is_empty() {
        for path in &mut sparse_refused {
            *path = index_path::normalize(path.as_str()).into_owned();
        }
        sparse_refused.sort();
        sparse_refused.dedup();
        return Err(MvError::SparseRefused(sparse_refused));
    }

    if has_duplicate_target(&move_plan) {
        return Err(MvError::Message(format!(
            "fatal: multiple sources moving to the same target path, source={}, destination={}",
            display_workdir_path(&sources[sources.len() - 1]),
            display_workdir_path(&destination)
        )));
    }

    perform_moves(
        &workdir_root,
        move_plan,
        args.verbose,
        args.dry_run,
        args.force,
        ignore_case,
        skipped,
        &mut index,
        output,
    )
    .await
    .map_err(MvError::Message)
}

fn strip_fatal_prefix(message: &str) -> String {
    message
        .strip_prefix("fatal: ")
        .unwrap_or(message)
        .to_string()
}

fn display_workdir_path(path: &Path) -> String {
    display_rel_path(&util::to_workdir_path(path))
}

fn display_rel_path(path: &Path) -> String {
    index_path::normalize(path.to_string_lossy().as_ref()).into_owned()
}

fn is_beneath_symlink_error(err: &io::Error) -> bool {
    if beneath::is_beneath_reparse_or_escape_error(err) {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::EXDEV)) {
        return true;
    }
    false
}

fn reject_path_beyond_symlink(workdir_root: &File, path: &Path, role: &str) -> Result<(), String> {
    let rel = util::to_workdir_path(path);
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => current.push(name),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "fatal: '{}' is outside of the repository",
                    display_rel_path(&rel)
                ));
            }
        }
        match beneath::lstat_beneath(workdir_root, &current) {
            Ok(meta) if meta.is_symlink => {
                return Err(format!(
                    "fatal: {role} is beyond a symbolic link: '{}'",
                    display_rel_path(&rel)
                ));
            }
            Ok(meta) if !meta.is_dir => {
                return Ok(());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) if is_beneath_symlink_error(&err) => {
                return Err(format!(
                    "fatal: {role} is beyond a symbolic link: '{}'",
                    display_rel_path(&rel)
                ));
            }
            Err(err) => {
                return Err(format!(
                    "fatal: failed to inspect {role} ancestor '{}': {err}",
                    display_rel_path(&current)
                ));
            }
        }
    }
    Ok(())
}

fn lstat_worktree_entry(
    workdir_root: &File,
    path: &Path,
    role: &str,
) -> Result<Option<beneath::RawLstat>, String> {
    reject_path_beyond_symlink(workdir_root, path, role)?;
    let rel = util::to_workdir_path(path);
    match beneath::lstat_beneath(workdir_root, &rel) {
        Ok(meta) => Ok(Some(meta)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) if is_beneath_symlink_error(&err) => Err(format!(
            "fatal: {role} is beyond a symbolic link: '{}'",
            display_rel_path(&rel)
        )),
        Err(err) => Err(format!(
            "fatal: failed to inspect {role} '{}': {err}",
            display_rel_path(&rel)
        )),
    }
}

#[derive(Default)]
struct DiskDirTree {
    /// Workdir-relative paths of all non-directory entries (regular files, symlinks)
    /// beneath `src_rel`, never traversing directory symlinks.
    files: Vec<PathBuf>,
    /// Workdir-relative paths of empty subdirectories strictly beneath `src_rel`.
    empty_subdirs: Vec<PathBuf>,
    /// Workdir-relative paths of all visited directories in post-order (deepest children first,
    /// ending with `src_rel` itself) for bottom-up empty-directory cleanup.
    all_dirs: Vec<PathBuf>,
}

fn collect_dir_tree_beneath(workdir_root: &File, src_rel: &Path) -> io::Result<DiskDirTree> {
    fn visit(
        workdir_root: &File,
        rel_dir: &Path,
        is_root: bool,
        out: &mut DiskDirTree,
    ) -> io::Result<()> {
        let dir_fd = beneath::open_beneath(workdir_root, rel_dir)?;
        let iter_fd = dir_fd.try_clone()?;
        let mut names: Vec<std::ffi::OsString> = Vec::new();
        for entry in beneath::read_dir_fd(iter_fd)? {
            let entry = entry?;
            if entry.name == OsStr::new(".") || entry.name == OsStr::new("..") {
                continue;
            }
            names.push(entry.name);
        }
        names.sort();

        let mut has_any_child = false;
        for name in names {
            has_any_child = true;
            if name == OsStr::new(util::ROOT_DIR) || name == OsStr::new(util::GIT_DIR) {
                continue;
            }
            let meta = beneath::lstat_beneath(&dir_fd, Path::new(&name))?;
            let child_rel = rel_dir.join(&name);
            if meta.is_dir && !meta.is_symlink {
                visit(workdir_root, &child_rel, false, out)?;
            } else {
                out.files.push(child_rel);
            }
        }
        if !has_any_child && !is_root {
            out.empty_subdirs.push(rel_dir.to_path_buf());
        }
        out.all_dirs.push(rel_dir.to_path_buf());
        Ok(())
    }

    let mut out = DiskDirTree::default();
    visit(workdir_root, src_rel, true, &mut out)?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn validate_source_and_collect_moves(
    workdir_root: &File,
    src: &Path,
    destination: &Path,
    destination_is_dir: bool,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    let src_rel = util::to_workdir_path(src);
    let src_rel_str = util::path_to_string(&src_rel);
    let src_rel_key = index_path::key_from_path(&src_rel);
    let src_meta = lstat_worktree_entry(workdir_root, src, "source")?;
    let src_exists_on_disk = src_meta.is_some();
    let src_is_disk_dir = src_meta.as_ref().is_some_and(|m| m.is_dir && !m.is_symlink);
    let src_index_entry = src_rel_key.as_deref().and_then(|key| index.get(key, 0));
    let src_is_index_dir = src_rel_key
        .as_deref()
        .is_some_and(|key| index_has_dir_prefix(index, key));

    if src == destination {
        return Err(format!(
            "fatal: can not move directory into itself, source={}, destination={}",
            display_rel_path(&src_rel),
            display_workdir_path(destination)
        ));
    }

    if !src_exists_on_disk {
        // Sparse-only file in index (`skip_worktree = true`).
        if let Some(entry) = src_index_entry
            && entry.flags.skip_worktree
        {
            return plan_sparse_only_file_move(
                workdir_root,
                src,
                &src_rel_str,
                destination,
                destination_is_dir,
                index,
                force,
                allow_sparse,
                sparse_rules,
                ignore_case,
                sparse_refused,
            );
        }
        // Sparse-only directory in index (all/some entries marked `skip_worktree`).
        if src_is_index_dir {
            let entries = src_rel_key
                .as_deref()
                .map(|key| index_entries_under_dir(index, key))
                .unwrap_or_default();
            if entries.iter().any(|e| e.flags.skip_worktree) {
                return plan_sparse_only_dir_move(
                    workdir_root,
                    src,
                    &src_rel_str,
                    &entries,
                    destination,
                    destination_is_dir,
                    index,
                    force,
                    allow_sparse,
                    sparse_rules,
                    ignore_case,
                    sparse_refused,
                );
            }
        }
        return Err(format!(
            "fatal: bad source, source={}, destination={}",
            display_rel_path(&src_rel),
            display_workdir_path(destination)
        ));
    }

    if src_is_disk_dir {
        let destination_rel = util::to_workdir_path(destination);
        let destination_key = index_path::key_from_path(&destination_rel);
        let case_only_pair = match (src_rel_key.as_deref(), destination_key.as_deref()) {
            (Some(src_key), Some(dst_key)) => path_case::is_case_only_pair(src_key, dst_key),
            _ => false,
        };
        if destination_is_dir
            && lstat_worktree_entry(workdir_root, destination, "destination")?
                .is_some_and(|m| m.is_dir && !m.is_symlink)
            && case_only_pair
            && path_case::same_file_entry(src, destination)
        {
            if !ignore_case {
                return Err(format!(
                    "fatal: destination already exists, source={}, destination={}",
                    display_rel_path(&src_rel),
                    display_rel_path(&destination_rel)
                ));
            }
            return plan_case_only_directory_rename(
                src,
                destination,
                index,
                allow_sparse,
                sparse_rules,
                sparse_refused,
            );
        }
        return validate_source_directory(
            workdir_root,
            src,
            destination,
            destination_is_dir,
            index,
            force,
            allow_sparse,
            sparse_rules,
            ignore_case,
            sparse_refused,
        );
    }

    validate_source_file(
        workdir_root,
        src,
        destination,
        destination_is_dir,
        index,
        force,
        allow_sparse,
        sparse_rules,
        ignore_case,
        sparse_refused,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_sparse_only_file_move(
    workdir_root: &File,
    src: &Path,
    src_rel_str: &str,
    destination: &Path,
    destination_is_dir: bool,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    if is_conflicted_in_index(index, src) {
        return Err(format!(
            "fatal: conflicted, source={}, destination={}",
            display_workdir_path(src),
            display_workdir_path(destination)
        ));
    }
    let target = if destination_is_dir {
        let src_name = src.file_name().ok_or_else(|| {
            format!(
                "fatal: bad source, source={}, destination={}",
                display_workdir_path(src),
                display_workdir_path(destination)
            )
        })?;
        destination.join(src_name)
    } else {
        destination.to_path_buf()
    };
    let dst_rel_str = util::path_to_string(&util::to_workdir_path(&target));
    if !allow_sparse {
        sparse_refused.push(src_rel_str.to_string());
        return Ok(MovePlan::default());
    }
    check_destination_collision(
        workdir_root,
        src,
        &target,
        &dst_rel_str,
        index,
        force,
        ignore_case,
    )?;
    let dst_in_cone = dst_is_in_sparse_cone(sparse_rules, &dst_rel_str);
    Ok(MovePlan {
        index_updates: vec![IndexMoveOp {
            src: src.to_path_buf(),
            dst: target,
            dst_skip_worktree: !dst_in_cone,
            rehash_from_disk: false,
            materialize_dst: dst_in_cone,
        }],
        ..MovePlan::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_sparse_only_dir_move(
    workdir_root: &File,
    src: &Path,
    src_rel_str: &str,
    entries: &[IndexEntry],
    destination: &Path,
    destination_is_dir: bool,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    let target_dir = if destination_is_dir {
        let src_name = src.file_name().ok_or_else(|| {
            format!(
                "fatal: bad source, source={}, destination={}",
                display_workdir_path(src),
                display_workdir_path(destination)
            )
        })?;
        if destination.starts_with(src) {
            return Err(format!(
                "fatal: can not move directory into itself, source={}, destination={}",
                display_workdir_path(src),
                display_workdir_path(destination)
            ));
        }
        destination.join(src_name)
    } else {
        if lstat_worktree_entry(workdir_root, destination, "destination")?.is_some() {
            return Err(format!(
                "fatal: destination '{}' is not a directory",
                display_workdir_path(destination)
            ));
        }
        destination.to_path_buf()
    };

    if !allow_sparse {
        sparse_refused.push(src_rel_str.to_string());
        return Ok(MovePlan::default());
    }

    let src_rel_key = index_path::key_from_path(&util::to_workdir_path(src));
    let prefix = src_rel_key
        .as_deref()
        .map(|key| format!("{}/", key.trim_end_matches('/')));
    let mut plan = MovePlan::default();
    for entry in entries {
        let Some(suffix) = prefix
            .as_deref()
            .and_then(|prefix| entry.name.strip_prefix(prefix))
        else {
            continue;
        };
        let entry_src_abs = util::workdir_to_absolute(Path::new(&entry.name));
        let entry_dst_abs = target_dir.join(suffix);
        let entry_dst_rel = util::path_to_string(&util::to_workdir_path(&entry_dst_abs));
        check_destination_collision(
            workdir_root,
            &entry_src_abs,
            &entry_dst_abs,
            &entry_dst_rel,
            index,
            force,
            ignore_case,
        )?;
        let dst_in_cone = dst_is_in_sparse_cone(sparse_rules, &entry_dst_rel);
        plan.index_updates.push(IndexMoveOp {
            src: entry_src_abs,
            dst: entry_dst_abs,
            dst_skip_worktree: !dst_in_cone,
            rehash_from_disk: false,
            materialize_dst: dst_in_cone,
        });
    }
    Ok(plan)
}

fn check_destination_collision(
    workdir_root: &File,
    src: &Path,
    target: &Path,
    dst_rel_str: &str,
    index: &Index,
    force: bool,
    ignore_case: bool,
) -> Result<(), String> {
    let src_rel = util::to_workdir_path(src);
    let src_rel_key = index_path::key_from_path(&src_rel);
    let dst_rel_key = index_path::key_from_path(Path::new(dst_rel_str));
    let case_only_pair = match (src_rel_key.as_deref(), dst_rel_key.as_deref()) {
        (Some(src_key), Some(dst_key)) => path_case::is_case_only_pair(src_key, dst_key),
        _ => false,
    };
    if let Some(meta) = lstat_worktree_entry(workdir_root, target, "destination")? {
        let same_entry = path_case::same_file_entry(src, target);
        if case_only_pair && same_entry && !ignore_case {
            return Err(format!(
                "fatal: destination already exists, source={}, destination={}",
                display_rel_path(&src_rel),
                display_workdir_path(target)
            ));
        }
        let case_only = ignore_case && case_only_pair && same_entry;
        if !case_only {
            if !force {
                return Err(format!(
                    "fatal: destination already exists, source={}, destination={}",
                    display_rel_path(&src_rel),
                    display_workdir_path(target)
                ));
            }
            if !(meta.is_file || meta.is_symlink) {
                return Err(format!(
                    "fatal: cannot overwrite, source={}, destination={}",
                    display_rel_path(&src_rel),
                    display_workdir_path(target)
                ));
            }
        }
    } else if dst_rel_key
        .as_deref()
        .is_some_and(|dst_key| index.tracked(dst_key, 0))
        && !force
    {
        return Err(format!(
            "fatal: destination already exists, source={}, destination={}",
            display_rel_path(&src_rel),
            display_workdir_path(target)
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_source_directory(
    workdir_root: &File,
    src: &Path,
    destination: &Path,
    destination_is_dir: bool,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    if !destination_is_dir {
        if lstat_worktree_entry(workdir_root, destination, "destination")?.is_some() {
            return Err(format!(
                "fatal: destination '{}' is not a directory",
                display_workdir_path(destination)
            ));
        }
        return plan_directory_rename_with_sparse(
            workdir_root,
            src,
            destination,
            index,
            force,
            allow_sparse,
            sparse_rules,
            ignore_case,
            sparse_refused,
        );
    }

    let src_name = src.file_name().ok_or_else(|| {
        format!(
            "fatal: bad source, source={}, destination={}",
            display_workdir_path(src),
            display_workdir_path(destination)
        )
    })?;

    if destination.starts_with(src) {
        return Err(format!(
            "fatal: can not move directory into itself, source={}, destination={}",
            display_workdir_path(src),
            display_workdir_path(destination)
        ));
    }

    let target_dir = destination.join(src_name);
    let target_dir_rel = util::to_workdir_path(&target_dir);
    let target_dir_key = index_path::key_from_path(&target_dir_rel);
    if (lstat_worktree_entry(workdir_root, &target_dir, "destination")?.is_some()
        || target_dir_key
            .as_deref()
            .is_some_and(|key| index_has_dir_prefix(index, key)))
        && !force
    {
        return Err(format!(
            "fatal: destination already exists, source={}, destination={}",
            display_workdir_path(src),
            display_workdir_path(destination)
        ));
    }

    plan_directory_rename_with_sparse(
        workdir_root,
        src,
        &target_dir,
        index,
        force,
        allow_sparse,
        sparse_rules,
        ignore_case,
        sparse_refused,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_directory_rename_with_sparse(
    workdir_root: &File,
    src: &Path,
    target_dir: &Path,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    let workdir = util::working_dir();
    let src_rel = util::to_workdir_path(src);
    let src_rel_key = index_path::key_from_path(&src_rel);
    let target_dir_rel = util::to_workdir_path(target_dir);
    let target_dir_rel_key = index_path::key_from_path(&target_dir_rel);

    let index_entries = index_entries_under_dir(index, src_rel_key.as_deref().unwrap_or(""));
    let disk_tree = collect_dir_tree_beneath(workdir_root, &src_rel).map_err(|err| {
        if is_beneath_symlink_error(&err) {
            format!(
                "fatal: source is beyond a symbolic link: '{}'",
                display_rel_path(&src_rel)
            )
        } else {
            format!(
                "fatal: failed to list source directory, source={}, destination={}, error={}",
                display_rel_path(&src_rel),
                display_rel_path(&target_dir_rel),
                err
            )
        }
    })?;

    let mut tracked_entries = index_entries;
    if tracked_entries.is_empty() {
        // Preserve existing behavior for directories containing tracked files found on disk
        // (or empty tracked directories moved into an existing dir).
        for file in &disk_tree.files {
            if let Some(key) = index_path::key_from_path(file)
                && let Some(entry) = index.get(&key, 0)
            {
                tracked_entries.push(clone_index_entry(entry));
            }
        }
    }

    // Check whether any entry is sparse or moves outside the sparse cone.
    let prefix = src_rel_key
        .as_deref()
        .map(|key| format!("{}/", key.trim_end_matches('/')));
    let any_sparse_boundary = tracked_entries.iter().any(|entry| {
        if entry.flags.skip_worktree {
            return true;
        }
        let Some(suffix) = prefix
            .as_deref()
            .and_then(|prefix| entry.name.strip_prefix(prefix))
        else {
            return false;
        };
        let Some(target_key) = target_dir_rel_key.as_deref() else {
            return false;
        };
        let dst_key = format!("{}/{}", target_key.trim_end_matches('/'), suffix);
        !dst_is_in_sparse_cone(sparse_rules, &dst_key)
    });

    if any_sparse_boundary && !allow_sparse {
        for entry in &tracked_entries {
            if entry.flags.skip_worktree {
                sparse_refused.push(entry.name.clone());
            } else if let (Some(suffix), Some(target_key)) = (
                prefix
                    .as_deref()
                    .and_then(|prefix| entry.name.strip_prefix(prefix)),
                target_dir_rel_key.as_deref(),
            ) {
                let dst_key = format!("{}/{}", target_key.trim_end_matches('/'), suffix);
                if !dst_is_in_sparse_cone(sparse_rules, &dst_key) {
                    sparse_refused.push(dst_key);
                }
            }
        }
        return Ok(MovePlan::default());
    }

    if !any_sparse_boundary {
        // Pure in-cone (or non-sparse repo) directory move: keep fast whole-directory
        // fs rename so untracked files and empty subdirs move with the directory.
        let mut index_updates = Vec::new();
        for file in &disk_tree.files {
            if let Some(key) = index_path::key_from_path(file)
                && index.tracked(&key, 0)
            {
                let rel_inside = util::to_relative(file, src);
                let dst_abs = target_dir.join(rel_inside);
                index_updates.push(IndexMoveOp {
                    src: util::workdir_to_absolute(file),
                    dst: dst_abs,
                    dst_skip_worktree: false,
                    rehash_from_disk: true,
                    materialize_dst: false,
                });
            }
        }
        if index_updates.is_empty()
            && lstat_worktree_entry(workdir_root, target_dir, "destination")?.is_none()
            && !destination_parent_exists_only(workdir_root, src, target_dir)?
        {
            // Match existing behavior for `mv dir newname`: requires at least one tracked file.
            return Err(format!(
                "fatal: not under version control, source={}, destination={}",
                display_rel_path(&src_rel),
                display_rel_path(&target_dir_rel)
            ));
        }
        return Ok(MovePlan {
            fs_moves: vec![(src.to_path_buf(), target_dir.to_path_buf())],
            index_updates,
            ..MovePlan::default()
        });
    }

    // Sparse-aware per-entry directory move (`--sparse` was passed).
    let mut plan = MovePlan::default();
    let mut tracked_paths: HashSet<String> = HashSet::with_capacity(tracked_entries.len());
    for entry in &tracked_entries {
        tracked_paths.insert(entry.name.clone());
        let Some(suffix) = prefix
            .as_deref()
            .and_then(|prefix| entry.name.strip_prefix(prefix))
        else {
            continue;
        };
        let entry_src_abs = util::workdir_to_absolute(Path::new(&entry.name));
        let entry_dst_abs = target_dir.join(suffix);
        let entry_dst_rel = util::path_to_string(&util::to_workdir_path(&entry_dst_abs));
        reject_path_beyond_symlink(workdir_root, &entry_src_abs, "source")?;
        check_destination_collision(
            workdir_root,
            &entry_src_abs,
            &entry_dst_abs,
            &entry_dst_rel,
            index,
            force,
            ignore_case,
        )?;

        let src_on_disk = lstat_worktree_entry(workdir_root, &entry_src_abs, "source")?.is_some();
        let dst_in_cone = dst_is_in_sparse_cone(sparse_rules, &entry_dst_rel);

        if src_on_disk {
            if dst_in_cone {
                plan.fs_moves
                    .push((entry_src_abs.clone(), entry_dst_abs.clone()));
                plan.index_updates.push(IndexMoveOp {
                    src: entry_src_abs,
                    dst: entry_dst_abs,
                    dst_skip_worktree: false,
                    rehash_from_disk: true,
                    materialize_dst: false,
                });
            } else {
                let is_clean =
                    worktree_entry_matches_index(&workdir, Path::new(&entry.name), entry)
                        .map_err(|err| format!("fatal: {}", err.message()))?;
                if is_clean {
                    plan.fs_removals.push(entry_src_abs.clone());
                    plan.index_updates.push(IndexMoveOp {
                        src: entry_src_abs,
                        dst: entry_dst_abs,
                        dst_skip_worktree: true,
                        rehash_from_disk: false,
                        materialize_dst: false,
                    });
                } else {
                    plan.fs_moves
                        .push((entry_src_abs.clone(), entry_dst_abs.clone()));
                    plan.dirty_out_of_cone
                        .push(index_path::normalize(&entry_dst_rel).into_owned());
                    plan.index_updates.push(IndexMoveOp {
                        src: entry_src_abs,
                        dst: entry_dst_abs,
                        dst_skip_worktree: false,
                        rehash_from_disk: true,
                        materialize_dst: false,
                    });
                }
            }
        } else {
            plan.index_updates.push(IndexMoveOp {
                src: entry_src_abs,
                dst: entry_dst_abs,
                dst_skip_worktree: !dst_in_cone,
                rehash_from_disk: false,
                materialize_dst: dst_in_cone,
            });
        }
    }

    // Move untracked disk files (and symlinks) that live beneath `src` alongside the
    // tracked entries so no untracked children are stranded at the source directory.
    for file_rel in &disk_tree.files {
        let Some(file_key) = index_path::key_from_path(file_rel) else {
            continue;
        };
        if tracked_paths.contains(&file_key) {
            continue;
        }
        let Some(suffix) = prefix
            .as_deref()
            .and_then(|prefix| file_key.strip_prefix(prefix))
        else {
            continue;
        };
        let untracked_src_abs = util::workdir_to_absolute(file_rel);
        let untracked_dst_abs = target_dir.join(suffix);
        let untracked_dst_rel = util::path_to_string(&util::to_workdir_path(&untracked_dst_abs));
        reject_path_beyond_symlink(workdir_root, &untracked_src_abs, "source")?;
        check_destination_collision(
            workdir_root,
            &untracked_src_abs,
            &untracked_dst_abs,
            &untracked_dst_rel,
            index,
            force,
            ignore_case,
        )?;
        plan.fs_moves.push((untracked_src_abs, untracked_dst_abs));
    }

    // Preserve empty subdirectories under `src` at the destination.
    for empty_dir_rel in &disk_tree.empty_subdirs {
        let Some(dir_key) = index_path::key_from_path(empty_dir_rel) else {
            continue;
        };
        let Some(suffix) = prefix
            .as_deref()
            .and_then(|prefix| dir_key.strip_prefix(prefix))
        else {
            continue;
        };
        let dst_dir_abs = target_dir.join(suffix);
        let dst_dir_rel_str = display_workdir_path(&dst_dir_abs);
        if let Some(meta) = lstat_worktree_entry(workdir_root, &dst_dir_abs, "destination")? {
            if !meta.is_dir || meta.is_symlink {
                return Err(format!(
                    "fatal: cannot overwrite, source={}, destination={}",
                    dir_key, dst_dir_rel_str
                ));
            }
            if !force {
                return Err(format!(
                    "fatal: destination already exists, source={}, destination={}",
                    dir_key, dst_dir_rel_str
                ));
            }
        }
        plan.fs_dir_creations.push(dst_dir_abs);
    }

    // Remove the now-empty source subdirectories (deepest-first, ending with `src`).
    plan.fs_empty_dir_removals.extend(disk_tree.all_dirs);

    Ok(plan)
}

fn destination_parent_exists_only(
    workdir_root: &File,
    src: &Path,
    target_dir: &Path,
) -> Result<bool, String> {
    let Some(src_name) = src.file_name() else {
        return Ok(false);
    };
    if target_dir.file_name() != Some(src_name) {
        return Ok(false);
    }
    let Some(parent) = target_dir.parent() else {
        return Ok(false);
    };
    Ok(lstat_worktree_entry(workdir_root, parent, "destination")?
        .is_some_and(|m| m.is_dir && !m.is_symlink))
}

#[allow(clippy::too_many_arguments)]
fn validate_source_file(
    workdir_root: &File,
    src: &Path,
    destination: &Path,
    destination_is_dir: bool,
    index: &Index,
    force: bool,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    ignore_case: bool,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    let workdir = util::working_dir();
    let src_rel = util::to_workdir_path(src);
    let src_rel_key = index_path::key_from_path(&src_rel);
    let Some(src_entry) = src_rel_key.as_deref().and_then(|key| index.get(key, 0)) else {
        return Err(format!(
            "fatal: not under version control, source={}, destination={}",
            display_rel_path(&src_rel),
            display_workdir_path(destination)
        ));
    };

    if is_conflicted_in_index(index, src) {
        return Err(format!(
            "fatal: conflicted, source={}, destination={}",
            display_rel_path(&src_rel),
            display_workdir_path(destination)
        ));
    }

    let target = if destination_is_dir {
        let src_name = src.file_name().ok_or_else(|| {
            format!(
                "fatal: bad source, source={}, destination={}",
                display_rel_path(&src_rel),
                display_workdir_path(destination)
            )
        })?;
        destination.join(src_name)
    } else {
        destination.to_path_buf()
    };
    let dst_rel = util::to_workdir_path(&target);
    let dst_rel_str = util::path_to_string(&dst_rel);
    let dst_rel_key = index_path::key_from_path(&dst_rel)
        .unwrap_or_else(|| index_path::normalize(&dst_rel_str).into_owned());

    let src_is_skip = src_entry.flags.skip_worktree;
    let dst_in_cone = dst_is_in_sparse_cone(sparse_rules, &dst_rel_key);
    let dst_is_skip = index
        .get(&dst_rel_key, 0)
        .is_some_and(|e| e.flags.skip_worktree);

    if !allow_sparse && (src_is_skip || !dst_in_cone || dst_is_skip) {
        if src_is_skip {
            sparse_refused.push(src_rel_key.unwrap_or_default());
        } else {
            sparse_refused.push(dst_rel_key);
        }
        return Ok(MovePlan::default());
    }

    check_destination_collision(
        workdir_root,
        src,
        &target,
        &dst_rel_str,
        index,
        force,
        ignore_case,
    )?;

    if !dst_in_cone {
        let is_clean = worktree_entry_matches_index(&workdir, &src_rel, src_entry)
            .map_err(|err| format!("fatal: {}", err.message()))?;
        if is_clean {
            return Ok(MovePlan {
                fs_removals: vec![src.to_path_buf()],
                index_updates: vec![IndexMoveOp {
                    src: src.to_path_buf(),
                    dst: target,
                    dst_skip_worktree: true,
                    rehash_from_disk: false,
                    materialize_dst: false,
                }],
                ..MovePlan::default()
            });
        }
        return Ok(MovePlan {
            fs_moves: vec![(src.to_path_buf(), target.clone())],
            index_updates: vec![IndexMoveOp {
                src: src.to_path_buf(),
                dst: target,
                dst_skip_worktree: false,
                rehash_from_disk: true,
                materialize_dst: false,
            }],
            dirty_out_of_cone: vec![dst_rel_key],
            ..MovePlan::default()
        });
    }

    Ok(MovePlan {
        fs_moves: vec![(src.to_path_buf(), target.clone())],
        index_updates: vec![IndexMoveOp {
            src: src.to_path_buf(),
            dst: target,
            dst_skip_worktree: false,
            rehash_from_disk: false,
            materialize_dst: false,
        }],
        ..MovePlan::default()
    })
}

fn to_absolute_path(path: impl AsRef<Path>) -> PathBuf {
    let workdir_relative = util::to_workdir_path(path.as_ref());
    util::workdir_to_absolute(workdir_relative)
}

fn validate_path_within_workdir(path: &Path) -> Result<(), String> {
    let workdir = util::working_dir();
    if !util::is_sub_path(path, &workdir) {
        return Err(format!(
            "fatal: '{}' is outside of the repository at '{}'",
            path.display(),
            workdir.display()
        ));
    }
    Ok(())
}

fn is_conflicted_in_index(index: &Index, src: &Path) -> bool {
    let src_rel = util::to_workdir_path(src);
    let Some(src_key) = index_path::key_from_path(&src_rel) else {
        return false;
    };
    (1..=3).any(|stage| index.tracked(&src_key, stage))
}

fn plan_case_only_directory_rename(
    src: &Path,
    destination: &Path,
    index: &Index,
    allow_sparse: bool,
    sparse_rules: Option<&SparseCheckoutRules>,
    sparse_refused: &mut Vec<String>,
) -> Result<MovePlan, String> {
    let src_rel = util::to_workdir_path(src);
    let dst_rel = util::to_workdir_path(destination);
    let Some(src_key) = index_path::key_from_path(&src_rel) else {
        return Err(format!(
            "fatal: not under version control, source={}, destination={}",
            display_rel_path(&src_rel),
            display_rel_path(&dst_rel)
        ));
    };
    let Some(dst_root_key) = index_path::key_from_path(&dst_rel) else {
        return Err(format!(
            "fatal: not under version control, source={}, destination={}",
            display_rel_path(&src_rel),
            display_rel_path(&dst_rel)
        ));
    };
    let src_prefix = format!("{}/", src_key.trim_end_matches('/'));
    let dst_root_key = dst_root_key.trim_end_matches('/').to_string();
    let mut index_updates = Vec::new();
    for tracked in index.tracked_files() {
        let Some(tracked_key) = index_path::key_from_path(&tracked) else {
            continue;
        };
        let Some(suffix) = tracked_key.strip_prefix(&src_prefix) else {
            continue;
        };
        let dst_key = format!("{dst_root_key}/{suffix}");
        let src_skip = index
            .get(&tracked_key, 0)
            .is_some_and(|e| e.flags.skip_worktree);
        let dst_in_cone = dst_is_in_sparse_cone(sparse_rules, &dst_key);
        if !allow_sparse && (src_skip || !dst_in_cone) {
            sparse_refused.push(if src_skip { tracked_key } else { dst_key });
            continue;
        }
        index_updates.push(IndexMoveOp {
            src: util::workdir_to_absolute(&tracked),
            dst: util::workdir_to_absolute(PathBuf::from(&dst_key)),
            dst_skip_worktree: !dst_in_cone,
            rehash_from_disk: !src_skip && dst_in_cone,
            materialize_dst: src_skip && dst_in_cone,
        });
    }
    if !sparse_refused.is_empty() {
        return Ok(MovePlan::default());
    }
    if index_updates.is_empty() {
        return Err(format!(
            "fatal: not under version control, source={}, destination={}",
            display_rel_path(&src_rel),
            display_rel_path(&dst_rel)
        ));
    }
    Ok(MovePlan {
        fs_moves: vec![(src.to_path_buf(), destination.to_path_buf())],
        index_updates,
        ..MovePlan::default()
    })
}

fn has_duplicate_target(plan: &MovePlan) -> bool {
    let mut target_paths = HashSet::new();
    for (_, target) in &plan.fs_moves {
        if !target_paths.insert(target.clone()) {
            return true;
        }
    }
    for dir_target in &plan.fs_dir_creations {
        if !target_paths.insert(dir_target.clone()) {
            return true;
        }
    }
    let mut idx_targets = HashSet::new();
    for op in &plan.index_updates {
        if !idx_targets.insert(op.dst.clone()) {
            return true;
        }
    }
    false
}

fn plan_targets_existing_planned_destination(existing: &MovePlan, candidate: &MovePlan) -> bool {
    candidate.fs_moves.iter().any(|(_, candidate_target)| {
        existing
            .fs_moves
            .iter()
            .any(|(_, existing_target)| existing_target == candidate_target)
            || existing
                .fs_dir_creations
                .iter()
                .any(|existing_dir| existing_dir == candidate_target)
    }) || candidate.fs_dir_creations.iter().any(|candidate_dir| {
        existing
            .fs_moves
            .iter()
            .any(|(_, existing_target)| existing_target == candidate_dir)
            || existing
                .fs_dir_creations
                .iter()
                .any(|existing_dir| existing_dir == candidate_dir)
    }) || candidate
        .index_updates
        .iter()
        .any(|cand| existing.index_updates.iter().any(|ex| ex.dst == cand.dst))
}

fn remove_index_entry_all_stages(index: &mut Index, path: &str) {
    let key = index_path::normalize(path);
    for stage in 0..=3 {
        let _ = index.remove(key.as_ref(), stage);
    }
}

fn clone_entry_with_new_name(
    source_entry: &IndexEntry,
    new_name: String,
    skip_worktree: bool,
) -> IndexEntry {
    let new_name = index_path::normalize(&new_name).into_owned();
    let name_len = new_name.len().min(0x0FFF) as u16;
    IndexEntry {
        ctime: source_entry.ctime.clone(),
        mtime: source_entry.mtime.clone(),
        dev: source_entry.dev,
        ino: source_entry.ino,
        mode: source_entry.mode,
        uid: source_entry.uid,
        gid: source_entry.gid,
        size: source_entry.size,
        hash: source_entry.hash,
        flags: Flags {
            assume_valid: source_entry.flags.assume_valid,
            extended: skip_worktree || source_entry.flags.intent_to_add,
            stage: 0,
            name_length: name_len,
            skip_worktree,
            intent_to_add: source_entry.flags.intent_to_add,
        },
        name: new_name,
    }
}

#[cfg(unix)]
fn split_parent_and_leaf(rel: &Path) -> io::Result<(Option<PathBuf>, std::ffi::CString)> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "worktree path must be relative without '..'",
                ));
            }
        }
    }
    let leaf = parts.pop().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree path has no final component",
        )
    })?;
    let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree path contains interior NUL",
        )
    })?;
    let parent = if parts.is_empty() {
        None
    } else {
        let mut pb = PathBuf::new();
        for p in parts {
            pb.push(p);
        }
        Some(pb)
    };
    Ok((parent, c_leaf))
}

#[cfg(unix)]
fn rename_beneath(
    workdir_root: &File,
    src_rel: &Path,
    dst_rel: &Path,
    case_only: bool,
) -> Result<(), String> {
    use std::{ffi::CString, os::fd::AsRawFd};

    let (src_parent, c_src_leaf) = split_parent_and_leaf(src_rel).map_err(|e| {
        format!(
            "fatal: invalid source path '{}': {e}",
            display_rel_path(src_rel)
        )
    })?;
    let (dst_parent, c_dst_leaf) = split_parent_and_leaf(dst_rel).map_err(|e| {
        format!(
            "fatal: invalid destination path '{}': {e}",
            display_rel_path(dst_rel)
        )
    })?;

    let src_dir = beneath::open_beneath(
        workdir_root,
        src_parent.as_deref().unwrap_or(Path::new(".")),
    )
    .map_err(|err| {
        if is_beneath_symlink_error(&err) {
            format!("fatal: source is beyond a symbolic link: '{}'", display_rel_path(src_rel))
        } else {
            format!(
                "fatal: failed to open source parent directory, source={}, destination={}, error={}",
                display_rel_path(src_rel),
                display_rel_path(dst_rel),
                err
            )
        }
    })?;
    let dst_dir = beneath::open_beneath(
        workdir_root,
        dst_parent.as_deref().unwrap_or(Path::new(".")),
    )
    .map_err(|err| {
        if is_beneath_symlink_error(&err) {
            format!(
                "fatal: destination is beyond a symbolic link: '{}'",
                display_rel_path(dst_rel)
            )
        } else {
            format!(
                "fatal: failed to open destination parent directory, source={}, destination={}, error={}",
                display_rel_path(src_rel),
                display_rel_path(dst_rel),
                err
            )
        }
    })?;

    let mut src_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `src_dir` is a verified pinned directory fd beneath `workdir_root`
    // and `c_src_leaf` is a single-component NUL-terminated name; `AT_SYMLINK_NOFOLLOW`
    // never follows symlinks.
    if unsafe {
        libc::fstatat(
            src_dir.as_raw_fd(),
            c_src_leaf.as_ptr(),
            &mut src_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        return Err(format!(
            "fatal: failed to move, source={}, destination={}, error={}",
            display_rel_path(src_rel),
            display_rel_path(dst_rel),
            err
        ));
    }

    // SAFETY: both `src_dir` and `dst_dir` are pinned directory fds verified beneath
    // `workdir_root` without following any symlink ancestors; `renameat` operates
    // directly on the leaf entries without following symlinks.
    let rc = unsafe {
        libc::renameat(
            src_dir.as_raw_fd(),
            c_src_leaf.as_ptr(),
            dst_dir.as_raw_fd(),
            c_dst_leaf.as_ptr(),
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();

    if case_only {
        let mut tmp_name_chosen: Option<(String, CString)> = None;
        for attempt in 0..64u32 {
            let candidate = format!(".libra-mv-{}-{attempt}-tmp", std::process::id());
            let Ok(c_cand) = CString::new(candidate.as_str()) else {
                continue;
            };
            let mut tmp_st: libc::stat = unsafe { std::mem::zeroed() };
            let stat_rc = unsafe {
                libc::fstatat(
                    dst_dir.as_raw_fd(),
                    c_cand.as_ptr(),
                    &mut tmp_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if stat_rc != 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                tmp_name_chosen = Some((candidate, c_cand));
                break;
            }
        }
        if let Some((tmp_display, c_tmp)) = tmp_name_chosen {
            let step1 = unsafe {
                libc::renameat(
                    src_dir.as_raw_fd(),
                    c_src_leaf.as_ptr(),
                    dst_dir.as_raw_fd(),
                    c_tmp.as_ptr(),
                )
            };
            if step1 == 0 {
                let step2 = unsafe {
                    libc::renameat(
                        dst_dir.as_raw_fd(),
                        c_tmp.as_ptr(),
                        dst_dir.as_raw_fd(),
                        c_dst_leaf.as_ptr(),
                    )
                };
                if step2 == 0 {
                    return Ok(());
                }
                let step2_err = io::Error::last_os_error();
                let restore = unsafe {
                    libc::renameat(
                        dst_dir.as_raw_fd(),
                        c_tmp.as_ptr(),
                        src_dir.as_raw_fd(),
                        c_src_leaf.as_ptr(),
                    )
                };
                if restore != 0 {
                    let restore_err = io::Error::last_os_error();
                    return Err(format!(
                        "fatal: case rename failed mid-way and the file could not \
                         be restored: it is at '{}' (intended '{}'); step error={}, \
                         restore error={}",
                        tmp_display,
                        display_rel_path(dst_rel),
                        step2_err,
                        restore_err
                    ));
                }
            }
        }
    }

    Err(format!(
        "fatal: failed to move, source={}, destination={}, error={}",
        display_rel_path(src_rel),
        display_rel_path(dst_rel),
        err
    ))
}

#[cfg(windows)]
fn split_windows_parent_and_leaf(
    rel: &Path,
) -> Result<(Option<PathBuf>, std::ffi::OsString), String> {
    let mut components: Vec<std::ffi::OsString> = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(part) => components.push(part.to_os_string()),
            std::path::Component::CurDir => {}
            _ => {
                return Err(format!(
                    "path '{}' must be relative to the worktree",
                    display_rel_path(rel)
                ));
            }
        }
    }
    let Some(leaf) = components.pop() else {
        return Err(format!("path '{}' has no file name", display_rel_path(rel)));
    };
    let parent = if components.is_empty() {
        None
    } else {
        let mut pb = PathBuf::new();
        for part in components {
            pb.push(part);
        }
        Some(pb)
    };
    Ok((parent, leaf))
}

#[cfg(windows)]
fn rename_beneath(
    workdir_root: &File,
    src_rel: &Path,
    dst_rel: &Path,
    case_only: bool,
) -> Result<(), String> {
    let (src_parent, src_leaf) = split_windows_parent_and_leaf(src_rel).map_err(|e| {
        format!(
            "fatal: invalid source path '{}': {e}",
            display_rel_path(src_rel)
        )
    })?;
    let (dst_parent, dst_leaf) = split_windows_parent_and_leaf(dst_rel).map_err(|e| {
        format!(
            "fatal: invalid destination path '{}': {e}",
            display_rel_path(dst_rel)
        )
    })?;

    let src_dir = beneath::open_beneath(
        workdir_root,
        src_parent.as_deref().unwrap_or(Path::new(".")),
    )
    .map_err(|err| {
        if is_beneath_symlink_error(&err) {
            format!("fatal: source is beyond a symbolic link: '{}'", display_rel_path(src_rel))
        } else {
            format!(
                "fatal: failed to open source parent directory, source={}, destination={}, error={}",
                display_rel_path(src_rel),
                display_rel_path(dst_rel),
                err
            )
        }
    })?;
    let dst_dir = beneath::open_beneath(
        workdir_root,
        dst_parent.as_deref().unwrap_or(Path::new(".")),
    )
    .map_err(|err| {
        if is_beneath_symlink_error(&err) {
            format!(
                "fatal: destination is beyond a symbolic link: '{}'",
                display_rel_path(dst_rel)
            )
        } else {
            format!(
                "fatal: failed to open destination parent directory, source={}, destination={}, error={}",
                display_rel_path(src_rel),
                display_rel_path(dst_rel),
                err
            )
        }
    })?;

    if case_only {
        // NTFS can keep the old directory-entry casing when a direct
        // case-only rename is requested. Move through a unique sibling name
        // in two no-replace steps so the final directory entry carries the
        // requested casing without ever overwriting another file.
        let mut last_error = None;
        for attempt in 0..64u32 {
            let candidate_name = format!(".libra-mv-{}-{attempt}-tmp", std::process::id());
            let candidate_rel = match &dst_parent {
                Some(parent) => parent.join(&candidate_name),
                None => PathBuf::from(&candidate_name),
            };
            match beneath::lstat_beneath(workdir_root, &candidate_rel) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            }
            match libra_core::utils::windows_fs::rename_entry_beneath_parents(
                &src_dir,
                &src_leaf,
                &dst_dir,
                std::ffi::OsStr::new(&candidate_name),
                false,
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "fatal: failed to move, source={}, destination={}, error={error}",
                        display_rel_path(src_rel),
                        display_rel_path(dst_rel)
                    ));
                }
            }
            match libra_core::utils::windows_fs::rename_entry_beneath_parents(
                &dst_dir,
                std::ffi::OsStr::new(&candidate_name),
                &dst_dir,
                &dst_leaf,
                false,
            ) {
                Ok(()) => return Ok(()),
                Err(step2) => {
                    if let Err(restore) =
                        libra_core::utils::windows_fs::rename_entry_beneath_parents(
                            &dst_dir,
                            std::ffi::OsStr::new(&candidate_name),
                            &src_dir,
                            &src_leaf,
                            false,
                        )
                    {
                        return Err(format!(
                            "fatal: case rename failed mid-way and the file could not \
                             be restored: it is at '{}' (intended '{}'); step error={}, \
                             restore error={}",
                            display_rel_path(&candidate_rel),
                            display_rel_path(dst_rel),
                            step2,
                            restore
                        ));
                    }
                    return Err(format!(
                        "fatal: failed to move, source={}, destination={}, error={step2}",
                        display_rel_path(src_rel),
                        display_rel_path(dst_rel)
                    ));
                }
            }
        }
        let detail = last_error
            .map(|error| format!("; last error: {error}"))
            .unwrap_or_default();
        return Err(format!(
            "fatal: failed to move, source={}, destination={}, could not allocate a temporary sibling name{detail}",
            display_rel_path(src_rel),
            display_rel_path(dst_rel)
        ));
    }

    match libra_core::utils::windows_fs::rename_entry_beneath_parents(
        &src_dir, &src_leaf, &dst_dir, &dst_leaf, true,
    ) {
        Ok(()) => Ok(()),
        Err(error) => Err(format!(
            "fatal: failed to move, source={}, destination={}, error={error}",
            display_rel_path(src_rel),
            display_rel_path(dst_rel)
        )),
    }
}

#[cfg(not(any(unix, windows)))]
fn rename_beneath(
    _workdir_root: &File,
    src_rel: &Path,
    dst_rel: &Path,
    _case_only: bool,
) -> Result<(), String> {
    Err(format!(
        "fatal: handle-relative worktree rename from '{}' to '{}' is unsupported on this platform",
        display_rel_path(src_rel),
        display_rel_path(dst_rel)
    ))
}

fn prune_empty_ancestors_beneath(workdir_root: &File, rel_dir: &Path) {
    let mut cur_rel = rel_dir.to_path_buf();
    while !cur_rel.as_os_str().is_empty() {
        if beneath::remove_empty_dir_beneath(workdir_root, &cur_rel).is_err() {
            break;
        }
        if !cur_rel.pop() {
            break;
        }
    }
}

fn calc_blob_hash_beneath(
    workdir: &Path,
    workdir_root: &File,
    rel: &Path,
) -> io::Result<ObjectHash> {
    let meta = beneath::lstat_beneath(workdir_root, rel)?;
    if meta.is_symlink {
        let target = beneath::read_symlink_beneath(workdir_root, rel)?;
        return Ok(Blob::from_content_bytes(target).id);
    }
    let mut file = beneath::open_file_beneath_blocking(workdir_root, rel)?;
    calc_regular_file_blob_hash_from_file(&mut file, workdir, workdir_root, rel)?
        .ok_or_else(|| io::Error::other("file size changed concurrently while hashing"))
}

#[allow(clippy::too_many_arguments)]
async fn perform_moves(
    workdir_root: &File,
    plan: MovePlan,
    verbose: bool,
    dry_run: bool,
    force: bool,
    ignore_case: bool,
    skipped: Vec<MvSkipped>,
    index: &mut Index,
    output: &OutputConfig,
) -> Result<MvOutput, String> {
    let mut moved_count = 0usize;
    let workdir = util::working_dir();

    let output_moves = if plan.fs_moves.is_empty() {
        index_ops_for_output(&plan.index_updates)
    } else {
        move_pairs_for_output(&plan.fs_moves)
    };
    let output_result = MvOutput {
        moves: output_moves,
        index_updates: index_ops_for_output(&plan.index_updates),
        dry_run,
        forced: force,
        verbose,
        skipped,
        sparse_paths: Vec::new(),
    };

    if dry_run {
        if !output.is_json() && !output.quiet {
            for (src, dst) in &plan.fs_moves {
                let src_wd = util::to_workdir_path(src);
                let dst_wd = util::to_workdir_path(dst);
                println!(
                    "Checking rename of '{}' to '{}'",
                    display_rel_path(&src_wd),
                    display_rel_path(&dst_wd)
                );
                println!(
                    "Renaming {} to {}",
                    display_rel_path(&src_wd),
                    display_rel_path(&dst_wd)
                );
            }
            if plan.fs_moves.is_empty() {
                for op in &plan.index_updates {
                    let src_wd = util::to_workdir_path(&op.src);
                    let dst_wd = util::to_workdir_path(&op.dst);
                    println!(
                        "Checking rename of '{}' to '{}'",
                        display_rel_path(&src_wd),
                        display_rel_path(&dst_wd)
                    );
                    println!(
                        "Renaming {} to {}",
                        display_rel_path(&src_wd),
                        display_rel_path(&dst_wd)
                    );
                }
            }
        }
        return Ok(output_result);
    }

    // Batch-prefetch any missing promisor blobs needed to materialize out-of-cone -> in-cone moves.
    let materialize_oids: BTreeSet<ObjectHash> = plan
        .index_updates
        .iter()
        .filter(|op| op.materialize_dst)
        .filter_map(|op| {
            let src_rel = util::to_workdir_path(&op.src);
            let src_key = index_path::key_from_path(&src_rel)?;
            index.get(&src_key, 0).map(|e| e.hash)
        })
        .collect();
    if !materialize_oids.is_empty()
        && let Ok(storage) = util::try_objects_storage()
    {
        let missing: Vec<ObjectHash> = materialize_oids
            .into_iter()
            .filter(|oid| storage.get_object_type(oid).is_err())
            .collect();
        if !missing.is_empty() {
            crate::command::fetch::lazy_fetch_objects(&missing)
                .await
                .map_err(|err| {
                    format!(
                        "fatal: failed to fetch {} missing blob(s) for mv: {err}",
                        missing.len()
                    )
                })?;
        }
    }

    for (src, dst) in &plan.fs_moves {
        let src_workdir = util::to_workdir_path(src);
        let dst_workdir = util::to_workdir_path(dst);

        if let Some(parent) = dst_workdir.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = beneath::ensure_dir_beneath(workdir_root, parent, None)
        {
            if is_beneath_symlink_error(&err) {
                return Err(format!(
                    "fatal: destination is beyond a symbolic link: '{}'",
                    display_rel_path(&dst_workdir)
                ));
            }
            return Err(format!(
                "fatal: failed to create destination directory, source={}, destination={}, error={}",
                display_rel_path(&src_workdir),
                display_rel_path(&dst_workdir),
                err
            ));
        }

        let src_key = index_path::key_from_path(&src_workdir);
        let dst_key = index_path::key_from_path(&dst_workdir);
        let case_only_pair = match (src_key.as_deref(), dst_key.as_deref()) {
            (Some(src_key), Some(dst_key)) => path_case::is_case_only_pair(src_key, dst_key),
            _ => false,
        };
        let same_entry = path_case::same_file_entry(src, dst);
        if case_only_pair && same_entry && !ignore_case {
            return Err(format!(
                "fatal: destination already exists, source={}, destination={}",
                display_rel_path(&src_workdir),
                display_rel_path(&dst_workdir)
            ));
        }
        let case_only = ignore_case && case_only_pair && same_entry;
        if force
            && !case_only
            && let Some(meta) = lstat_worktree_entry(workdir_root, dst, "destination")?
            && (meta.is_file || meta.is_symlink)
            && let Err(err) = beneath::remove_file_or_symlink_beneath(workdir_root, &dst_workdir)
        {
            return Err(format!(
                "fatal: failed to remove destination before force move, source={}, destination={}, error={}",
                display_rel_path(&src_workdir),
                display_rel_path(&dst_workdir),
                err
            ));
        }

        rename_beneath(workdir_root, &src_workdir, &dst_workdir, case_only)?;

        moved_count += 1;

        if verbose && !output.is_json() && !output.quiet {
            println!(
                "Renaming {} to {}",
                display_rel_path(&src_workdir),
                display_rel_path(&dst_workdir)
            );
        }
    }

    // Create destination empty subdirectories preserved during sparse directory moves.
    for dst_dir in &plan.fs_dir_creations {
        let dst_dir_workdir = util::to_workdir_path(dst_dir);
        if let Err(err) = beneath::ensure_dir_beneath(workdir_root, &dst_dir_workdir, None) {
            if is_beneath_symlink_error(&err) {
                return Err(format!(
                    "fatal: destination is beyond a symbolic link: '{}'",
                    display_rel_path(&dst_dir_workdir)
                ));
            }
            return Err(format!(
                "fatal: failed to create destination directory '{}': {err}",
                display_rel_path(&dst_dir_workdir)
            ));
        }
        moved_count += 1;
    }

    // Remove clean in-cone files that moved out-of-cone into sparse-only entries.
    for removal in &plan.fs_removals {
        let removal_workdir = util::to_workdir_path(removal);
        if let Err(err) = beneath::remove_file_or_symlink_beneath(workdir_root, &removal_workdir)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(format!(
                "fatal: failed to remove '{}' while moving outside sparse cone: {err}",
                display_rel_path(&removal_workdir)
            ));
        }
        if let Some(parent) = removal_workdir.parent()
            && !parent.as_os_str().is_empty()
        {
            prune_empty_ancestors_beneath(workdir_root, parent);
        }
        moved_count += 1;
    }

    // Remove empty source directories left behind after per-entry sparse directory moves.
    for rel_dir in &plan.fs_empty_dir_removals {
        if !rel_dir.as_os_str().is_empty() {
            let _ = beneath::remove_empty_dir_beneath(workdir_root, rel_dir);
        }
    }

    // Update index entries (and materialize any out-of-cone -> in-cone moves).
    for op in &plan.index_updates {
        let src_workdir = util::to_workdir_path(&op.src);
        let src_rel = display_rel_path(&src_workdir);
        let src_key = index_path::key_from_path(&src_workdir)
            .ok_or_else(|| format!("fatal: source path is not valid UTF-8: '{src_rel}'"))?;
        let dst_workdir = util::to_workdir_path(&op.dst);
        let dst_rel = display_rel_path(&dst_workdir);
        let dst_key = index_path::key_from_path(&dst_workdir)
            .ok_or_else(|| format!("fatal: destination path is not valid UTF-8: '{dst_rel}'"))?;

        remove_index_entry_all_stages(index, &dst_key);

        if let Some(source_entry) = index.remove(&src_key, 0) {
            if op.materialize_dst {
                if force
                    && let Some(meta) = lstat_worktree_entry(workdir_root, &op.dst, "destination")?
                    && (meta.is_file || meta.is_symlink)
                {
                    beneath::remove_file_or_symlink_beneath(workdir_root, &dst_workdir).map_err(
                        |err| {
                            format!(
                                "fatal: failed to remove destination '{}' before materializing: {err}",
                                dst_rel
                            )
                        },
                    )?;
                }
                let mat_entry = clone_entry_with_new_name(&source_entry, dst_key.clone(), false);
                materialize_entry_nofollow(&workdir, &dst_workdir, &mat_entry)
                    .map_err(|err| format!("fatal: {}", err.message()))?;
                let pre_read = std::fs::symlink_metadata(&op.dst).ok();
                let mut entry = crate::command::verified_index_entry(
                    &dst_workdir,
                    mat_entry.hash,
                    &workdir,
                    pre_read.as_ref(),
                )
                .map_err(|err| {
                    format!(
                        "fatal: failed to build index entry for materialized file '{}': {err}",
                        dst_rel
                    )
                })?;
                entry.mode = source_entry.mode;
                entry.flags.skip_worktree = false;
                entry.flags.intent_to_add = source_entry.flags.intent_to_add;
                index.add(entry);
            } else if op.rehash_from_disk {
                let pre_read = std::fs::symlink_metadata(&op.dst).ok();
                let new_entry = calc_blob_hash_beneath(&workdir, workdir_root, &dst_workdir)
                    .map_err(|err| {
                        format!(
                            "failed to calculate hash for moved file, source={}, destination={}, error={}",
                            src_rel, dst_rel, err
                        )
                    })
                    .and_then(|hash| {
                        crate::command::verified_index_entry(
                            &dst_workdir,
                            hash,
                            &workdir,
                            pre_read.as_ref(),
                        )
                        .map_err(|err| {
                            format!(
                                "failed to build index entry for moved file, source={}, destination={}, error={}",
                                src_rel, dst_rel, err
                            )
                        })
                    });
                match new_entry {
                    Ok(mut entry) => {
                        entry.flags.skip_worktree = op.dst_skip_worktree;
                        entry.flags.intent_to_add = source_entry.flags.intent_to_add;
                        index.add(entry);
                    }
                    Err(err) => {
                        return Err(format!("fatal: {err}"));
                    }
                }
            } else {
                let entry =
                    clone_entry_with_new_name(&source_entry, dst_key.clone(), op.dst_skip_worktree);
                index.add(entry);
            }
            moved_count += 1;
        }
    }

    if !plan.dirty_out_of_cone.is_empty() && !output.is_json() && !output.quiet {
        eprintln!(
            "The following paths have been moved outside the\n\
             sparse-checkout definition but are not sparse due to local\n\
             modifications."
        );
        for p in &plan.dirty_out_of_cone {
            eprintln!("{p}");
        }
        if should_emit_update_sparse_path_advice().await {
            eprintln!(
                "hint: To correct the sparsity of these paths, do the following:\n\
                 hint: * Use \"libra add --sparse <paths>\" to update the index\n\
                 hint: * Use \"libra sparse-checkout reapply\" to apply the sparsity rules\n\
                 hint: Disable this message with \"libra config set advice.updateSparsePath false\""
            );
        }
    }

    if moved_count > 0
        && let Err(e) = crate::utils::index_tx::publish(index, &path::index())
    {
        return Err(format!("fatal: failed to save index after mv: {e}"));
    }

    Ok(output_result)
}

fn move_pairs_for_output(pairs: &[(PathBuf, PathBuf)]) -> Vec<MovePair> {
    pairs
        .iter()
        .map(|(source, destination)| MovePair {
            source: display_workdir_path(source),
            destination: display_workdir_path(destination),
        })
        .collect()
}

fn index_ops_for_output(ops: &[IndexMoveOp]) -> Vec<MovePair> {
    ops.iter()
        .map(|op| MovePair {
            source: display_workdir_path(&op.src),
            destination: display_workdir_path(&op.dst),
        })
        .collect()
}
