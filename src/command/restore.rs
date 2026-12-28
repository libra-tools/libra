//! Implements restore flows to reset files or entire trees from commits or the index, respecting pathspecs and staged vs worktree targets.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    },
};
use serde::Serialize;

#[cfg(not(unix))]
use crate::utils::worktree_blob::{WorktreeFileWriter, write_worktree_blob};
use crate::{
    command::{
        diff::{DiffAlgorithm, compute_unified_hunks},
        load_object,
    },
    internal::{
        branch::{self, Branch, BranchStoreError},
        head::Head,
        patch_mode::{
            FileDiff, HunkUse, PatchApplyMode, PatchSessionKind, SessionOptions,
            apply_selected_hunks_to_blob, parse_unified_diff, run_session_with,
        },
        protocol::lfs_client::LFSClient,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        lfs,
        object_ext::{BlobExt, CommitExt, TreeExt},
        output::{OutputConfig, emit_json_data},
        path,
        pathspec::{PathspecError, PathspecSet},
        util,
    },
};

const RESTORE_EXAMPLES: &str = "\
EXAMPLES:
    libra restore file.txt                Restore file from index to worktree
    libra restore -p -- file.txt          Interactively select hunks to discard from worktree
    libra restore --staged file.txt       Unstage a file (restore index from HEAD)
    libra restore -p --staged -- file.txt Interactively unstage hunks from the index
    libra restore --source HEAD~1 .       Restore all files from a previous commit
    libra restore -S -W file.txt          Restore both worktree and index
    libra restore --ours file.txt         Take the 'our' side of a merge conflict
    libra restore --theirs file.txt       Take the 'their' side of a merge conflict
    libra restore --merge file.txt        Recreate the conflict markers from the index stages
    libra restore --json --source HEAD .  Structured JSON output for agents";

// ── Typed error ──────────────────────────────────────────────────────

/// Typed error for checkout / restore operations, providing enough detail for
/// callers (e.g. `clone`) to map each failure into a stable error code without
/// resorting to string matching on `io::Error` messages.
#[derive(thiserror::Error, Debug)]
pub enum RestoreError {
    #[error("failed to resolve checkout source")]
    ResolveSource,
    #[error("reference is not a commit")]
    ReferenceNotCommit,
    #[error("pathspec '{0}' did not match any files")]
    PathspecNotMatched(String),
    #[error("failed to read index")]
    ReadIndex,
    #[error("failed to read object")]
    ReadObject,
    #[error("failed to read worktree")]
    ReadWorktree,
    #[error("invalid path encoding")]
    InvalidPathEncoding,
    #[error("failed to write worktree file: {0}")]
    WriteWorktree(String),
    #[error(
        "Updating the following directories would lose untracked files in them:\n\t{0}\n\nrefusing to replace non-empty worktree directory '{0}'"
    )]
    NonEmptyWorktreeDirectory(String),
    /// The working tree holds something at a `160000` submodule path that Libra
    /// did not write: either an untracked file or symlink where a pointer must
    /// be materialized as a directory placeholder, or an entry where the index
    /// already records a pointer and the restore would remove or overwrite it.
    /// Either way the content is not Libra's, so the whole restore is refused
    /// before any write (ADR-MG-01).
    #[error(
        "refusing to replace worktree path '{0}': Libra does not manage submodule content there"
    )]
    SubmodulePathNotOwned(String),
    #[error("failed to download LFS content")]
    LfsDownload,
    /// Refused to restore from a Libra-managed locked branch (`intent`,
    /// `traces`, …). These refs hold AI-agent state that the user
    /// should not be able to overwrite with `restore --source`.
    #[error("refusing to restore from locked branch '{0}'")]
    LockedSource(String),
    /// Refused to mutate the worktree while HEAD is attached to a
    /// Libra-managed AI branch.
    #[error("refusing to restore worktree while on locked branch '{0}'")]
    LockedCurrentBranch(String),
    #[error("failed to read pathspec file: {0}")]
    PathspecFileRead(String),
    /// A matched path is unmerged (conflict stages 1/2/3 present) and no
    /// conflict-resolution flag was given. Mirrors Git's
    /// `path '<file>' is unmerged`.
    #[error("path '{0}' is unmerged")]
    PathUnmerged(String),
    /// `--overlay --ours`/`--theirs` asked for a conflict stage that the path
    /// does not have (a modify/delete conflict). This is the OVERLAY-mode error:
    /// it mirrors Git's `path '<file>' does not have our/their version`, which
    /// Git also only emits under `--overlay`. In the default (no-overlay) mode
    /// `restore` instead removes the worktree file (the deleting side wins), so
    /// this variant is not reached there.
    #[error("path '{path}' does not have {} version", stage_side(*stage))]
    MissingStageVersion { path: String, stage: u8 },
    /// `--conflict=<style>` was given an unsupported value (only `merge` and
    /// `diff3` are accepted; `zdiff3` is not implemented).
    #[error("unsupported conflict style '{0}' (expected 'merge' or 'diff3')")]
    UnsupportedConflictStyle(String),
    #[error("symlink checkout is not supported on this platform: {0}")]
    SymlinkUnsupported(String),
    #[error("{0}")]
    InvalidPathspec(String),
    /// Object-store construction or a tree read failed. The string is the
    /// I/O error, which names the storage path.
    #[error("{0}")]
    Storage(String),
}

/// Human label for a conflict stage used by [`RestoreError::MissingStageVersion`].
const fn stage_side(stage: u8) -> &'static str {
    match stage {
        2 => "our",
        3 => "their",
        _ => "a",
    }
}

impl RestoreError {
    fn write_worktree(detail: impl Into<String>) -> Self {
        Self::WriteWorktree(detail.into())
    }

    fn write_worktree_io(path: &Path, action: &str, err: impl std::fmt::Display) -> Self {
        Self::WriteWorktree(format!("{action} '{}': {err}", path.display()))
    }

    fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::ResolveSource => StableErrorCode::CliInvalidTarget,
            Self::ReferenceNotCommit => StableErrorCode::CliInvalidTarget,
            Self::PathspecNotMatched(_) => StableErrorCode::CliInvalidTarget,
            Self::ReadIndex => StableErrorCode::IoReadFailed,
            Self::ReadObject => StableErrorCode::IoReadFailed,
            Self::ReadWorktree => StableErrorCode::IoReadFailed,
            Self::InvalidPathEncoding => StableErrorCode::CliInvalidArguments,
            Self::WriteWorktree(_) => StableErrorCode::IoWriteFailed,
            Self::NonEmptyWorktreeDirectory(_) | Self::SubmodulePathNotOwned(_) => {
                StableErrorCode::ConflictOperationBlocked
            }
            Self::LfsDownload => StableErrorCode::NetworkUnavailable,
            Self::LockedSource(_) => StableErrorCode::CliInvalidTarget,
            Self::LockedCurrentBranch(_) => StableErrorCode::ConflictOperationBlocked,
            Self::PathspecFileRead(_) => StableErrorCode::IoReadFailed,
            Self::PathUnmerged(_) => StableErrorCode::ConflictUnresolved,
            Self::MissingStageVersion { .. } => StableErrorCode::ConflictUnresolved,
            Self::UnsupportedConflictStyle(_) => StableErrorCode::CliInvalidArguments,
            Self::SymlinkUnsupported(_) => StableErrorCode::Unsupported,
            Self::InvalidPathspec(_) => StableErrorCode::CliInvalidTarget,
            Self::Storage(_) => StableErrorCode::IoReadFailed,
        }
    }
}

impl From<std::io::Error> for RestoreError {
    fn from(error: std::io::Error) -> Self {
        RestoreError::Storage(error.to_string())
    }
}

impl From<RestoreError> for CliError {
    fn from(error: RestoreError) -> Self {
        let stable_code = error.stable_code();
        let message = error.to_string();
        match error {
            // Ref resolution keeps Git-compatible exit 128 semantics even though
            // the stable code stays target-oriented for machine classification.
            RestoreError::ResolveSource => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("check that the source ref exists with 'libra log'"),
            RestoreError::ReferenceNotCommit => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("only commit references can be used as restore source"),
            RestoreError::PathspecNotMatched(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check the path and try again"),
            RestoreError::LfsDownload => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check LFS server availability"),
            RestoreError::LockedSource(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint(
                    "Libra-managed branches like 'intent' and 'traces' cannot be used as restore sources",
                ),
            RestoreError::LockedCurrentBranch(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("switch to a user branch before modifying the worktree"),
            // Unresolved-conflict failures keep Git's exit 128 while exposing the
            // ConflictUnresolved stable code for machine classification.
            RestoreError::PathUnmerged(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("resolve the conflict, or pass --ours/--theirs/--merge/--ignore-unmerged"),
            RestoreError::MissingStageVersion { .. } => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("the path has no version at that conflict stage"),
            RestoreError::UnsupportedConflictStyle(_) => CliError::command_usage(message)
                .with_stable_code(stable_code)
                .with_hint("use --conflict=merge (default) or --conflict=diff3"),
            RestoreError::InvalidPathspec(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob"),
            RestoreError::NonEmptyWorktreeDirectory(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("move or remove nested files before restoring across the directory"),
            RestoreError::SubmodulePathNotOwned(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("move that path aside — Libra never writes or deletes submodule content"),
            _ => CliError::fatal(message).with_stable_code(stable_code),
        }
    }
}

/// Preserve the actionable policy hint when a typed CLI path guard fails.
///
/// `RestoreError::InvalidPathspec` carries only a message, so the first hint
/// (for example `core.protectNTFS=false` or `core.longpaths=true`) is embedded
/// in that message rather than silently dropped during conversion.
fn ntfs_guard_error(err: CliError) -> RestoreError {
    let mut message = err.message().to_string();
    if let Some(hint) = err.hints().first()
        && !hint.as_str().trim().is_empty()
    {
        message.push_str("\nHint: ");
        message.push_str(hint.as_str().trim());
    }
    RestoreError::InvalidPathspec(message)
}

// ── Structured output ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RestoreOutput {
    pub source: Option<String>,
    pub worktree: bool,
    pub staged: bool,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct RestoreTarget {
    hash: ObjectHash,
    mode: Option<TreeItemMode>,
}

impl RestoreTarget {
    const fn new(hash: ObjectHash, mode: Option<TreeItemMode>) -> Self {
        Self { hash, mode }
    }

    fn index_mode(self) -> u32 {
        self.mode
            .and_then(tree_item_mode_to_index_mode)
            .unwrap_or(0o100644)
    }
}

// ── Entry points ─────────────────────────────────────────────────────

#[derive(Parser, Debug, Default)]
#[command(about = "Restore working tree files")]
#[command(after_help = RESTORE_EXAMPLES)]
pub struct RestoreCliArgs {
    #[command(flatten)]
    pub inner: RestoreArgs,
    /// Interactively select hunks to restore (`-p`/`--patch`)
    #[clap(short = 'p', long = "patch")]
    pub patch: bool,
}

#[derive(Parser, Debug, Default)]
#[command(about = "Restore working tree files")]
#[command(after_help = RESTORE_EXAMPLES)]
pub struct RestoreArgs {
    /// files or dir to restore
    pub pathspec: Vec<String>,
    /// source
    #[clap(long, short)]
    pub source: Option<String>,
    /// worktree
    #[clap(long, short = 'W')]
    pub worktree: bool,
    /// staged
    #[clap(long, short = 'S')]
    pub staged: bool,
    /// Restore the "our" side (conflict stage 2) of unmerged paths to the
    /// working tree. Reads the conflict index stages and writes the worktree
    /// only; the index is left unmerged. Mutually exclusive with `--theirs`,
    /// `--source`, `--staged`, and `--ignore-unmerged`.
    #[clap(
        long,
        short = '2',
        conflicts_with_all = ["theirs", "source", "staged", "ignore_unmerged"],
    )]
    pub ours: bool,
    /// Restore the "their" side (conflict stage 3) of unmerged paths to the
    /// working tree. Mutually exclusive with `--ours`, `--source`, `--staged`,
    /// and `--ignore-unmerged`.
    #[clap(
        long,
        short = '3',
        conflicts_with_all = ["source", "staged", "ignore_unmerged"],
    )]
    pub theirs: bool,
    /// Skip unmerged paths instead of erroring. Without a conflict-resolution
    /// flag, `restore` refuses to touch unmerged paths; `--ignore-unmerged`
    /// silently skips them and restores the rest.
    #[clap(long)]
    pub ignore_unmerged: bool,
    /// Recreate the conflict in the working tree for unmerged paths: write the
    /// conflict markers from the index stages (ours from stage 2, theirs from
    /// stage 3), leaving the index unmerged. Mutually exclusive with
    /// `--ours`/`--theirs`/`--source`/`--staged`/`--ignore-unmerged`. (Implied by
    /// `--conflict`.) Restore independently rebuilds whole-file `ours`/`theirs`
    /// markers from the index stages (one `ours` block / one `theirs` block), with
    /// generic `ours`/`theirs` labels since the stages carry no commit names — not
    /// Git's line-level 3-way merge, and unlike `libra merge`/`cherry-pick`, which
    /// now emit line-level hunks for both-modified text conflicts.
    #[clap(
        long,
        conflicts_with_all = ["ours", "theirs", "source", "staged", "ignore_unmerged"],
    )]
    pub merge: bool,
    /// Conflict-marker style for `--merge` (implies `--merge`): `merge` (default —
    /// `ours`/`theirs` blocks) or `diff3` (also include the `base` from stage 1).
    /// `zdiff3` is not supported.
    #[clap(
        long,
        value_name = "STYLE",
        conflicts_with_all = ["ours", "theirs", "source", "staged", "ignore_unmerged"],
    )]
    pub conflict: Option<String>,
    /// Read pathspecs from the given file, one per line (`-` reads stdin).
    #[clap(long = "pathspec-from-file", value_name = "FILE")]
    pub pathspec_from_file: Option<String>,
    /// Pathspecs read via --pathspec-from-file are separated by NUL, not newlines.
    #[clap(long = "pathspec-file-nul")]
    pub pathspec_file_nul: bool,
    /// Do not show a progress meter (suppresses `Filtering content` progress
    /// output during delayed `filter.<driver>.process` checkout).
    #[clap(long = "no-progress")]
    pub no_progress: bool,
    /// Restore in overlay mode: only create or update the paths present in the
    /// source; tracked paths that are absent from the source are left alone
    /// rather than removed. Toggle pair with `--no-overlay`; the last one wins.
    #[clap(long = "overlay", overrides_with = "no_overlay")]
    pub overlay: bool,
    /// Do not restore in overlay mode (the default): paths missing from the
    /// source are removed from the target so it matches the source exactly.
    /// Toggle pair with `--overlay`; the last one wins.
    #[clap(long = "no-overlay", overrides_with = "overlay")]
    pub no_overlay: bool,
}

pub async fn execute(args: RestoreArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Restores selected paths from the index or a commit tree.
/// - May rewrite index entries when `--staged` is set.
/// - May overwrite working-tree files when the worktree target is active.
/// - Renders human or JSON output for restored paths.
///
/// # Errors
/// Returns [`CliError`] when the repository is missing, the source revision or
/// pathspecs cannot be resolved, object reads fail, or index/worktree writes
/// fail.
fn validate_restore_pathspec_from_file_args(args: &RestoreArgs) -> CliResult<()> {
    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CliError::command_usage(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.pathspec_from_file.is_some() && !args.pathspec.is_empty() {
        return Err(CliError::command_usage(
            "'--pathspec-from-file' and pathspec arguments cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

pub async fn execute_cli_safe(cli_args: RestoreCliArgs, output: &OutputConfig) -> CliResult<()> {
    if cli_args.inner.pathspec_file_nul && cli_args.inner.pathspec_from_file.is_none() {
        return Err(CliError::command_usage(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if cli_args.patch && cli_args.inner.pathspec_from_file.is_some() {
        return Err(CliError::command_usage(
            "options '--pathspec-from-file' and '--patch' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    validate_restore_pathspec_from_file_args(&cli_args.inner)?;
    if !cli_args.patch
        && cli_args.inner.pathspec.is_empty()
        && cli_args.inner.pathspec_from_file.is_none()
    {
        return Err(CliError::command_usage(
            "the following required arguments were not provided:\n  <PATHSPEC>...",
        ));
    }
    if cli_args.patch {
        if output.is_json() {
            return Err(CliError::command_usage(
                "interactive patch mode (-p/--patch) cannot be used with --json/--machine",
            ));
        }
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
        return run_restore_patch(cli_args.inner).await;
    }
    execute_safe(cli_args.inner, output).await
}

/// Progress rendering policy for checkout/restore operations (`CSR2-06` / `#705`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreProgressMode {
    /// Show progress automatically when stderr is a TTY.
    Auto,
    /// Force progress output even when stderr is not a TTY or `--quiet` is set.
    Force,
    /// Suppress all progress output (`--no-progress`, `--quiet` without
    /// `--progress`, or `--json`).
    Suppress,
}

impl RestoreProgressMode {
    pub(crate) fn should_emit_stderr(self) -> bool {
        match self {
            Self::Force => true,
            Self::Suppress => false,
            Self::Auto => std::io::IsTerminal::is_terminal(&std::io::stderr()),
        }
    }

    pub(crate) fn from_output_and_flags(no_progress: bool, output: &OutputConfig) -> Self {
        if output.is_json() || no_progress {
            return Self::Suppress;
        }
        match output.progress_preference {
            crate::utils::output::ProgressPreference::None => Self::Suppress,
            crate::utils::output::ProgressPreference::Text
            | crate::utils::output::ProgressPreference::Json => Self::Force,
            crate::utils::output::ProgressPreference::Auto => {
                if output.quiet {
                    Self::Suppress
                } else {
                    Self::Auto
                }
            }
        }
    }
}

/// Parallel checkout configuration (`checkout.workers` and
/// `checkout.thresholdForParallelism`, `CSR2-07` / `CSR2-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParallelCheckoutConfig {
    workers: usize,
    threshold_for_parallelism: usize,
}

impl Default for ParallelCheckoutConfig {
    fn default() -> Self {
        Self {
            workers: 1,
            threshold_for_parallelism: 100,
        }
    }
}

async fn load_parallel_checkout_config() -> Result<ParallelCheckoutConfig, RestoreError> {
    use crate::internal::config::{LocalIdentityTarget, read_cascaded_config_value_strict};

    const MAX_WORKERS: usize = 128;
    let mut cfg = ParallelCheckoutConfig::default();

    if let Some(raw) =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "checkout.workers")
            .await
            .map_err(|err| {
                RestoreError::Storage(format!("failed to read checkout.workers: {err}"))
            })?
        && let Ok(parsed) = raw.trim().parse::<i64>()
    {
        cfg.workers = if parsed < 1 {
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
                .clamp(1, MAX_WORKERS)
        } else {
            (parsed as usize).clamp(1, MAX_WORKERS)
        };
    }

    if let Some(raw) = read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "checkout.thresholdForParallelism",
    )
    .await
    .map_err(|err| {
        RestoreError::Storage(format!(
            "failed to read checkout.thresholdForParallelism: {err}"
        ))
    })? && let Ok(parsed) = raw.trim().parse::<i64>()
    {
        cfg.threshold_for_parallelism = if parsed <= 0 { 0 } else { parsed as usize };
    }

    Ok(cfg)
}

pub async fn execute_safe(args: RestoreArgs, output: &OutputConfig) -> CliResult<()> {
    validate_restore_pathspec_from_file_args(&args)?;
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let progress_mode = RestoreProgressMode::from_output_and_flags(args.no_progress, output);
    let result = run_restore_with_progress(args, progress_mode)
        .await
        .map_err(CliError::from)?;
    render_restore_output(&result, output)
}

struct RestorePatchCandidate {
    file: FileDiff,
    apply_base_bytes: Vec<u8>,
}

fn restore_patch_bytes_are_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

#[allow(clippy::too_many_arguments)]
fn build_restore_patch_header(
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
        if let Some(mode) = new_mode {
            header.push_str(&format!("new file mode {mode:06o}\n"));
        }
    } else if deleted {
        if let Some(mode) = old_mode {
            header.push_str(&format!("deleted file mode {mode:06o}\n"));
        }
    } else if let (Some(om), Some(nm)) = (old_mode, new_mode)
        && om != nm
    {
        header.push_str(&format!("old mode {om:06o}\nnew mode {nm:06o}\n"));
    }
    let old_hex = old_hash
        .map(|h| h.to_string()[..7].to_string())
        .unwrap_or_else(|| "0000000".to_string());
    let new_hex = new_hash
        .map(|h| h.to_string()[..7].to_string())
        .unwrap_or_else(|| "0000000".to_string());
    if let Some(mode) = new_mode.or(old_mode) {
        header.push_str(&format!("index {old_hex}..{new_hex} {mode:06o}\n"));
    } else {
        header.push_str(&format!("index {old_hex}..{new_hex}\n"));
    }
    if binary {
        header.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
    } else {
        let old_label = if added {
            "/dev/null".to_string()
        } else {
            format!("a/{path}")
        };
        let new_label = if deleted {
            "/dev/null".to_string()
        } else {
            format!("b/{path}")
        };
        header.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));
    }
    header
}

#[allow(clippy::too_many_arguments)]
fn build_restore_patch_candidate(
    path: &str,
    diff_old_bytes: Vec<u8>,
    diff_new_bytes: Vec<u8>,
    apply_base_bytes: Vec<u8>,
    diff_old_mode: Option<u32>,
    diff_new_mode: Option<u32>,
    diff_old_hash: Option<ObjectHash>,
    diff_new_hash: Option<ObjectHash>,
    added: bool,
    deleted: bool,
) -> CliResult<Option<RestorePatchCandidate>> {
    let binary = restore_patch_bytes_are_binary(&diff_old_bytes)
        || restore_patch_bytes_are_binary(&diff_new_bytes);
    let header = build_restore_patch_header(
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
        return Ok(Some(RestorePatchCandidate {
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
            apply_base_bytes,
        }));
    }
    let old_text = String::from_utf8(diff_old_bytes).ok();
    let new_text = String::from_utf8(diff_new_bytes).ok();
    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Ok(Some(RestorePatchCandidate {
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
            apply_base_bytes,
        }));
    };
    let hunk_body = if old_text == new_text {
        String::new()
    } else {
        compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers)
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
    let Some(file) = files.pop() else {
        return Ok(None);
    };
    Ok(Some(RestorePatchCandidate {
        file,
        apply_base_bytes,
    }))
}

async fn run_restore_patch(args: RestoreArgs) -> CliResult<()> {
    let staged = args.staged;
    let worktree = args.worktree || !staged;
    let explicit_source = args.source.clone();
    let effective_source = if explicit_source.is_none() && staged {
        Some("HEAD".to_string())
    } else {
        explicit_source.clone()
    };

    if let Some(src) = effective_source.as_deref()
        && branch::is_locked_revision(src)
    {
        return Err(CliError::from(RestoreError::LockedSource(src.to_string())));
    }
    if worktree {
        reject_restore_on_ai_managed_current_branch()
            .await
            .map_err(CliError::from)?;
    }

    let workdir =
        util::try_working_dir().map_err(|_| CliError::from(RestoreError::ReadWorktree))?;
    let current_dir = env::current_dir().map_err(|_| CliError::from(RestoreError::ReadWorktree))?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|_| CliError::from(RestoreError::ReadWorktree))?;
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        &args.pathspec,
        &current_dir,
        &workdir,
        ignore_case,
    )
    .map_err(|err| CliError::from(invalid_pathspec(err)))?;

    let index_path = path::index();
    let mut index =
        Index::load(&index_path).map_err(|_| CliError::from(RestoreError::ReadIndex))?;
    let storage = util::objects_storage().map_err(CliError::from)?;

    let (session_kind, apply_mode, candidates) = if staged && !args.worktree {
        // `--staged`: restore index from source (default HEAD).
        let target_blobs = resolve_target_blobs(effective_source.as_deref(), true, &storage)
            .await
            .map_err(CliError::from)?;
        let target_map: HashMap<String, RestoreTarget> = target_blobs
            .into_iter()
            .filter_map(|(p, t)| crate::utils::index_path::key_from_path(&p).map(|name| (name, t)))
            .collect();
        let mut names: BTreeSet<String> = BTreeSet::new();
        for p in index.tracked_files() {
            if let Some(name) = crate::utils::index_path::key_from_path(&p)
                && (pathspecs.is_empty() || pathspecs.matches_path(Path::new(&name)))
            {
                names.insert(name);
            }
        }
        for name in target_map.keys() {
            if pathspecs.is_empty() || pathspecs.matches_path(Path::new(name)) {
                names.insert(name.clone());
            }
        }

        let unstage_from_head = explicit_source.is_none();
        let mut out = Vec::new();
        for name in names {
            let index_entry = index.get(&name, 0);
            let target_entry = target_map.get(&name).copied();
            match (index_entry, target_entry) {
                (Some(ie), Some(te)) if ie.hash == te.hash && ie.mode == te.index_mode() => {
                    continue;
                }
                (None, None) => continue,
                _ => {}
            }
            let index_bytes = match index_entry {
                Some(entry) => {
                    load_object::<Blob>(&entry.hash)
                        .map_err(|_| CliError::from(RestoreError::ReadObject))?
                        .data
                }
                None => Vec::new(),
            };
            let target_bytes = match target_entry {
                Some(target) => {
                    load_object::<Blob>(&target.hash)
                        .map_err(|_| CliError::from(RestoreError::ReadObject))?
                        .data
                }
                None => Vec::new(),
            };
            let index_mode = index_entry.map(|e| e.mode);
            let target_mode = target_entry.map(RestoreTarget::index_mode);
            let candidate = if unstage_from_head {
                build_restore_patch_candidate(
                    &name,
                    target_bytes,
                    index_bytes.clone(),
                    index_bytes,
                    target_mode,
                    index_mode,
                    target_entry.map(|t| t.hash),
                    index_entry.map(|e| e.hash),
                    target_entry.is_none() && index_entry.is_some(),
                    index_entry.is_none() && target_entry.is_some(),
                )?
            } else {
                build_restore_patch_candidate(
                    &name,
                    index_bytes.clone(),
                    target_bytes,
                    index_bytes,
                    index_mode,
                    target_mode,
                    index_entry.map(|e| e.hash),
                    target_entry.map(|t| t.hash),
                    index_entry.is_none() && target_entry.is_some(),
                    target_entry.is_none() && index_entry.is_some(),
                )?
            };
            if let Some(candidate) = candidate {
                out.push(candidate);
            }
        }
        let kind = if unstage_from_head {
            PatchSessionKind::Unstage
        } else {
            PatchSessionKind::ApplyToIndex
        };
        let mode = if unstage_from_head {
            PatchApplyMode::ResetHead
        } else {
            PatchApplyMode::ResetNotHead
        };
        (kind, mode, out)
    } else {
        // Worktree restore (default from index, or from `--source`).
        let target_blobs = resolve_target_blobs(effective_source.as_deref(), false, &storage)
            .await
            .map_err(CliError::from)?;
        let mut names: BTreeSet<String> = BTreeSet::new();
        let target_map: HashMap<String, RestoreTarget> = target_blobs
            .into_iter()
            .filter_map(|(p, t)| {
                let name = crate::utils::index_path::key_from_path(&p)?;
                if pathspecs.is_empty() || pathspecs.matches_path(Path::new(&name)) {
                    names.insert(name.clone());
                }
                Some((name, t))
            })
            .collect();

        let discard_from_index = explicit_source.is_none();
        let mut out = Vec::new();
        for name in names {
            let Some(target) = target_map.get(&name).copied() else {
                continue;
            };
            let target_bytes = load_object::<Blob>(&target.hash)
                .map_err(|_| CliError::from(RestoreError::ReadObject))?
                .data;
            let abs = workdir.join(&name);
            let wt_exists = abs.exists();
            let wt_bytes = if wt_exists {
                fs::read(&abs).map_err(|_| CliError::from(RestoreError::ReadWorktree))?
            } else {
                Vec::new()
            };
            if wt_exists && wt_bytes == target_bytes {
                continue;
            }
            let target_mode = Some(target.index_mode());
            let wt_mode = wt_exists.then_some(target.index_mode());
            let wt_hash = wt_exists.then(|| Blob::from_content_bytes(wt_bytes.clone()).id);
            let candidate = if discard_from_index {
                build_restore_patch_candidate(
                    &name,
                    target_bytes,
                    wt_bytes.clone(),
                    wt_bytes,
                    target_mode,
                    wt_mode,
                    Some(target.hash),
                    wt_hash,
                    false,
                    !wt_exists,
                )?
            } else {
                build_restore_patch_candidate(
                    &name,
                    wt_bytes.clone(),
                    target_bytes,
                    wt_bytes,
                    wt_mode,
                    target_mode,
                    wt_hash,
                    Some(target.hash),
                    !wt_exists,
                    false,
                )?
            };
            if let Some(candidate) = candidate {
                out.push(candidate);
            }
        }
        let kind = if discard_from_index {
            PatchSessionKind::DiscardWorktree
        } else {
            PatchSessionKind::ApplyToWorktree
        };
        let mode = if discard_from_index {
            PatchApplyMode::ResetHead
        } else {
            PatchApplyMode::Stage
        };
        (kind, mode, out)
    };

    let mut session_files: Vec<FileDiff> = candidates.iter().map(|c| c.file.clone()).collect();
    let editor = crate::command::editor::resolve_editor().await;
    let storage_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let edit_path = storage_path.join("ADD_EDIT.patch");
    let index_blobs = candidates
        .iter()
        .map(|c| c.apply_base_bytes.clone())
        .collect();
    {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut stdout = io::stdout();
        run_session_with(
            &mut session_files,
            &mut input,
            &mut stdout,
            SessionOptions {
                auto_advance: true,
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
        let _ = crate::utils::atomic_write::remove_file_allow_readonly(&edit_path);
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
        let applied =
            apply_selected_hunks_to_blob(&candidates[i].apply_base_bytes, file, apply_mode)
                .map_err(|source| {
                    CliError::fatal(source.to_string())
                        .with_stable_code(StableErrorCode::RepoStateInvalid)
                })?;
        pending.push((file.path.clone(), applied));
    }

    if pending.is_empty() {
        return Ok(());
    }

    for (rel_path, applied) in pending {
        let rel_key = crate::utils::index_path::key_from_path(Path::new(&rel_path))
            .unwrap_or_else(|| crate::utils::index_path::normalize(&rel_path).into_owned());
        if staged {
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
        if worktree {
            let abs = workdir.join(&rel_path);
            match &applied.bytes {
                None => {
                    if abs.exists() {
                        crate::utils::atomic_write::remove_file_allow_readonly(&abs).map_err(
                            |err| {
                                CliError::from(RestoreError::write_worktree_io(&abs, "remove", err))
                            },
                        )?;
                    }
                }
                Some(bytes) => {
                    if let Some(parent) = abs.parent() {
                        fs::create_dir_all(parent).map_err(|err| {
                            CliError::from(RestoreError::write_worktree_io(
                                parent,
                                "create directory",
                                err,
                            ))
                        })?;
                    }
                    fs::write(&abs, bytes).map_err(|err| {
                        CliError::from(RestoreError::write_worktree_io(&abs, "write", err))
                    })?;
                }
            }
        }
    }

    if staged {
        crate::utils::index_tx::publish(&index, &index_path)
            .map_err(|_| CliError::from(RestoreError::ReadIndex))?;
    }

    Ok(())
}

pub(crate) async fn execute_to_output(args: RestoreArgs) -> CliResult<RestoreOutput> {
    let progress_mode = if args.no_progress {
        RestoreProgressMode::Suppress
    } else {
        RestoreProgressMode::Auto
    };
    execute_to_output_with_progress(args, progress_mode).await
}

pub(crate) async fn execute_to_output_with_progress(
    args: RestoreArgs,
    progress_mode: RestoreProgressMode,
) -> CliResult<RestoreOutput> {
    validate_restore_pathspec_from_file_args(&args)?;
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    run_restore_with_progress(args, progress_mode)
        .await
        .map_err(CliError::from)
}

// ── Core execution ───────────────────────────────────────────────────

/// Maximum byte size accepted from `--pathspec-from-file` (file or stdin) for
/// `restore` and `checkout`, matching `add`'s 16 MiB ceiling.
pub(crate) const MAX_PATHSPEC_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of parsed pathspec entries accepted from
/// `--pathspec-from-file` (file or stdin) for `restore` and `checkout`.
pub(crate) const MAX_PATHSPEC_ENTRIES: usize = 100_000;

/// Read pathspecs from a file for `--pathspec-from-file`. Entries are separated
/// by newlines, or by NUL when `--pathspec-file-nul` is set; `-` reads stdin.
/// In newline mode, a single trailing `\r` before `\n` is stripped and C-style
/// quoted lines are decoded via [`crate::utils::text::decode_c_quoted`]; empty
/// entries (including empty quoted strings `""`) are dropped, and any malformed
/// quote fails the whole batch before any path is restored. NUL mode splits on
/// raw NUL bytes and never unquotes entries.
///
/// Input is streamed with a hard [`MAX_PATHSPEC_FILE_BYTES`] read bound and a
/// [`MAX_PATHSPEC_ENTRIES`] entry bound so oversized files or unbounded stdin
/// pipes fail closed without exhausting memory.
pub(crate) fn read_restore_pathspec_file(
    path: &str,
    nul: bool,
) -> Result<Vec<String>, RestoreError> {
    if path == "-" {
        let stdin = io::stdin();
        let reader = stdin.lock();
        read_restore_pathspec_from_reader(
            reader,
            None,
            nul,
            MAX_PATHSPEC_FILE_BYTES,
            MAX_PATHSPEC_ENTRIES,
        )
    } else {
        let file = fs::File::open(path)
            .map_err(|error| RestoreError::PathspecFileRead(format!("{path}: {error}")))?;
        if let Ok(meta) = file.metadata()
            && meta.is_file()
            && meta.len() > MAX_PATHSPEC_FILE_BYTES
        {
            return Err(RestoreError::PathspecFileRead(format!(
                "{path}: pathspec input exceeds maximum size of {MAX_PATHSPEC_FILE_BYTES} bytes"
            )));
        }
        read_restore_pathspec_from_reader(
            file,
            Some(path),
            nul,
            MAX_PATHSPEC_FILE_BYTES,
            MAX_PATHSPEC_ENTRIES,
        )
    }
}

fn read_restore_pathspec_from_reader<R: io::Read>(
    reader: R,
    source_label: Option<&str>,
    nul: bool,
    max_bytes: u64,
    max_entries: usize,
) -> Result<Vec<String>, RestoreError> {
    use std::io::BufRead;

    let format_err = |detail: String| match source_label {
        Some(label) => RestoreError::PathspecFileRead(format!("{label}: {detail}")),
        None => RestoreError::PathspecFileRead(detail),
    };

    let separator = if nul { b'\0' } else { b'\n' };
    let mut reader = io::BufReader::new(reader.take(max_bytes.saturating_add(1)));
    let mut pathspecs = Vec::new();
    let mut chunk = Vec::new();
    let mut total_bytes: u64 = 0;

    loop {
        chunk.clear();
        let read = reader
            .read_until(separator, &mut chunk)
            .map_err(|error| format_err(error.to_string()))?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read as u64);
        if total_bytes > max_bytes {
            return Err(format_err(format!(
                "pathspec input exceeds maximum size of {max_bytes} bytes"
            )));
        }

        let entry = if nul {
            chunk.strip_suffix(b"\0").unwrap_or(&chunk)
        } else {
            match chunk.strip_suffix(b"\n") {
                Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
                None => &chunk,
            }
        };

        let text = parse_restore_pathspec_entry(entry, !nul)?;
        if pathspecs.len() >= max_entries {
            return Err(format_err(format!(
                "pathspec input exceeds maximum of {max_entries} entries"
            )));
        }
        pathspecs.push(text);
    }

    Ok(pathspecs)
}

fn parse_restore_pathspec_entry(entry: &[u8], decode_quotes: bool) -> Result<String, RestoreError> {
    const EMPTY_PATHSPEC_MSG: &str = "empty string is not a valid pathspec. please use . instead if you meant to match all paths";
    if entry.is_empty() {
        return Err(RestoreError::InvalidPathspec(
            EMPTY_PATHSPEC_MSG.to_string(),
        ));
    }
    let text = std::str::from_utf8(entry).map_err(|_| {
        RestoreError::PathspecFileRead("pathspec list contains a non-UTF-8 entry".to_string())
    })?;
    if !decode_quotes {
        return Ok(text.to_string());
    }
    match crate::utils::text::decode_c_quoted(text) {
        Ok(Some(decoded)) => {
            if decoded.is_empty() {
                Err(RestoreError::InvalidPathspec(
                    EMPTY_PATHSPEC_MSG.to_string(),
                ))
            } else {
                Ok(decoded)
            }
        }
        Ok(None) => Ok(text.to_string()),
        Err(reason) => Err(RestoreError::PathspecFileRead(format!(
            "line is badly quoted in --pathspec-from-file: {reason}: {text}"
        ))),
    }
}

async fn compile_restore_pathspecs(raw: &[String]) -> Result<PathspecSet, RestoreError> {
    let workdir = util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?;
    compile_restore_pathspecs_at(raw, &workdir).await
}

async fn compile_restore_pathspecs_at(
    raw: &[String],
    workdir: &Path,
) -> Result<PathspecSet, RestoreError> {
    if raw.is_empty() {
        return Err(RestoreError::InvalidPathspec(
            "you must specify path(s) to restore (no pathspec was given)".to_string(),
        ));
    }
    let current_dir = env::current_dir().map_err(|_| RestoreError::ReadWorktree)?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|_| RestoreError::ReadWorktree)?;
    PathspecSet::from_workdir_with_default_icase(raw, &current_dir, workdir, ignore_case)
        .map_err(invalid_pathspec)
}

fn invalid_pathspec(error: PathspecError) -> RestoreError {
    RestoreError::InvalidPathspec(error.to_string())
}

// Deterministic filesystem race injection, absent from production builds.
#[cfg(test)]
type RestoreRaceHook = Box<dyn FnOnce(&Path)>;
#[cfg(test)]
thread_local! {
    static RESTORE_RACE_HOOK: std::cell::RefCell<Option<(&'static str, RestoreRaceHook)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn run_restore_race_hook(phase: &str, path: &Path) {
    let hook = RESTORE_RACE_HOOK.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|(expected, _)| *expected == phase)
        {
            slot.take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook(path);
    }
}

async fn run_restore_with_progress(
    mut args: RestoreArgs,
    progress_mode: RestoreProgressMode,
) -> Result<RestoreOutput, RestoreError> {
    // `--pathspec-from-file` populates the pathspec list from a file (or stdin
    // for `-`) before the normal restore logic runs.
    if let Some(file) = args.pathspec_from_file.take() {
        args.pathspec = read_restore_pathspec_file(&file, args.pathspec_file_nul)?;
    }
    let pathspecs = compile_restore_pathspecs(&args.pathspec).await?;
    let staged = args.staged;
    let mut worktree = args.worktree;
    if !staged {
        worktree = true;
    }

    const HEAD: &str = "HEAD";
    let mut source = args.source;
    if source.is_none() && staged {
        source = Some(HEAD.to_string());
    }

    // Refuse to use Libra-managed locked branches (`intent`, `traces`)
    // as a restore source. `is_locked_revision` also strips revision suffixes
    // (`~1`, `^`, `@{0}`) so users can't end-run the guard with `traces~1`.
    if let Some(src) = source.as_deref()
        && branch::is_locked_revision(src)
    {
        return Err(RestoreError::LockedSource(src.to_string()));
    }
    if worktree {
        reject_restore_on_ai_managed_current_branch().await?;
    }

    // Conflict-stage restore (`--ours`/`--theirs`): read the unmerged index
    // stages and write the working tree only, leaving the index unmerged. clap
    // guarantees `--source`/`--staged` are absent here, so this is purely a
    // worktree operation.
    if args.ours || args.theirs {
        let stage = if args.ours { 2 } else { 3 };
        let (restored, deleted) = restore_conflict_stage(&pathspecs, stage, args.overlay).await?;
        return Ok(RestoreOutput {
            source: None,
            worktree: true,
            staged: false,
            restored_files: restored,
            deleted_files: deleted,
        });
    }

    // Conflict re-materialization (`--merge` / `--conflict=<style>`): rewrite the
    // working tree for unmerged paths with the conflict markers rebuilt from the
    // index stages, leaving the index unmerged. clap guarantees
    // `--source`/`--staged` are absent here.
    if args.merge || args.conflict.is_some() {
        let diff3 = match args.conflict.as_deref() {
            None | Some("merge") => false,
            Some("diff3") => true,
            Some(other) => return Err(RestoreError::UnsupportedConflictStyle(other.to_string())),
        };
        let restored = restore_conflict_merge(&pathspecs, diff3).await?;
        return Ok(RestoreOutput {
            source: None,
            worktree: true,
            staged: false,
            restored_files: restored,
            deleted_files: Vec::new(),
        });
    }

    let storage = util::objects_storage()?;
    let mut target_blobs = resolve_target_blobs(source.as_deref(), staged, &storage).await?;

    // Unmerged guard: a plain restore must not silently act on a matched
    // unmerged path. Without an exemption this is a fatal error (Git's
    // `path '<file>' is unmerged`, exit 128); `--ignore-unmerged` instead drops
    // the unmerged paths from the restore set so the rest still restore.
    let mut skipped_unmerged_paths = Vec::new();
    let unmerged_matches = collect_matched_unmerged_paths(&pathspecs)?;
    if !unmerged_matches.is_empty() {
        if args.ignore_unmerged {
            // `skip` holds the index-relative unmerged paths matched by the
            // pathspecs. Drop them from the restore inputs so they are never
            // rewritten...
            skipped_unmerged_paths = unmerged_matches;
            target_blobs.retain(|(p, _)| !skipped_unmerged_paths.contains(p));
            // Paths matched only by skipped unmerged entries are treated as clean
            // no-ops below by including `skip` in the no-match allowance.
        } else {
            let first = path_to_utf8_typed(&unmerged_matches[0])?;
            return Err(RestoreError::PathUnmerged(first.to_string()));
        }
    }

    let mut restored_files = Vec::new();
    let mut deleted_files = Vec::new();

    // Overlay mode (`--overlay`) only creates/updates paths from the source and
    // never removes tracked paths absent from it; the default (`--no-overlay`)
    // removes them so the target matches the source exactly.
    let overlay = args.overlay;
    if overlay && source.is_some() {
        ensure_positive_pathspecs_match(
            &pathspecs,
            target_blobs
                .iter()
                .map(|(path, _)| path)
                .chain(skipped_unmerged_paths.iter()),
        )?;
    }
    let sparse_rules = load_sparse_rules_for_restore().await?;
    let empty_preserve = HashSet::new();
    let (worktree_targets, extra_allowed_unmatched) =
        partition_restore_targets_for_sparse(&target_blobs, sparse_rules.as_ref(), &empty_preserve);
    let mut worktree_allowed_unmatched = skipped_unmerged_paths.clone();
    worktree_allowed_unmatched.extend(extra_allowed_unmatched);

    let stat_snapshots = if worktree {
        prefetch_missing_restore_blobs(&worktree_targets).await?;
        let (restored, deleted, snapshots) = restore_worktree_tracked(
            &pathspecs,
            &worktree_targets,
            overlay,
            &worktree_allowed_unmatched,
            None,
            false,
            &empty_preserve,
            progress_mode,
        )
        .await?;
        restored_files.extend(restored);
        deleted_files.extend(deleted);
        snapshots
    } else {
        HashMap::new()
    };
    if staged {
        let (restored, deleted) = restore_index_tracked(
            &pathspecs,
            &target_blobs,
            overlay,
            &skipped_unmerged_paths,
            worktree,
            None,
            Some(&stat_snapshots),
            false,
            &empty_preserve,
            sparse_rules.as_ref(),
        )?;
        let mut restored_seen: HashSet<String> = restored_files.iter().cloned().collect();
        let mut deleted_seen: HashSet<String> = deleted_files.iter().cloned().collect();

        for f in restored {
            if restored_seen.insert(f.clone()) {
                restored_files.push(f);
            }
        }
        for f in deleted {
            if deleted_seen.insert(f.clone()) {
                deleted_files.push(f);
            }
        }
    }

    Ok(RestoreOutput {
        source: source.clone(),
        worktree,
        staged,
        restored_files,
        deleted_files,
    })
}

// ── Rendering ────────────────────────────────────────────────────────

fn render_restore_output(result: &RestoreOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("restore", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    let total = result.restored_files.len() + result.deleted_files.len();
    if total > 0 {
        let source_desc = result.source.as_deref().unwrap_or("the index");
        println!("Updated {total} path(s) from {source_desc}");
    }
    Ok(())
}

// ── Resolve target blobs ─────────────────────────────────────────────

async fn resolve_target_blobs(
    source: Option<&str>,
    staged: bool,
    storage: &ClientStorage,
) -> Result<Vec<(PathBuf, RestoreTarget)>, RestoreError> {
    const HEAD: &str = "HEAD";

    match source {
        None => {
            if staged {
                return Err(RestoreError::ResolveSource);
            }
            let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
            Ok(index
                .tracked_entries(0)
                .into_iter()
                .map(|entry| {
                    (
                        PathBuf::from(&entry.name),
                        RestoreTarget::new(entry.hash, index_mode_to_tree_item_mode(entry.mode)),
                    )
                })
                .collect())
        }
        Some(src) => {
            let tree_id = if src == HEAD {
                let commit = Head::current_commit_result()
                    .await
                    .map_err(map_restore_branch_store_error)?
                    .ok_or(RestoreError::ResolveSource)?;
                load_object::<Commit>(&commit)
                    .map_err(|_| RestoreError::ReadObject)?
                    .tree_id
            } else if src.contains('~') || src.contains('^') || src.contains("...") {
                match util::get_commit_base_typed(src).await {
                    Ok(commit) => {
                        load_object::<Commit>(&commit)
                            .map_err(|_| RestoreError::ReadObject)?
                            .tree_id
                    }
                    Err(_) => util::resolve_tree_ish_typed(src)
                        .await
                        .map_err(map_commit_base_error_to_restore)?,
                }
            } else {
                match resolve_source_commit(src, storage).await {
                    Ok(commit) => {
                        load_object::<Commit>(&commit)
                            .map_err(|_| RestoreError::ReadObject)?
                            .tree_id
                    }
                    Err(RestoreError::ReferenceNotCommit) => {
                        match util::resolve_tree_ish_typed(src).await {
                            Ok(tree_id) => tree_id,
                            Err(_) => return Err(RestoreError::ReferenceNotCommit),
                        }
                    }
                    Err(err) => return Err(err),
                }
            };
            Ok(load_object::<Tree>(&tree_id)
                .map_err(|_| RestoreError::ReadObject)?
                .get_plain_items_with_mode()?
                .into_iter()
                .map(|(path, hash, mode)| (path, RestoreTarget::new(hash, Some(mode))))
                .collect())
        }
    }
}

/// Restore both the working tree and index to `commit_id` for `checkout` /
/// `switch` transitions without extending `RestoreArgs`.
///
/// When `force` is `true`:
/// - Unmerged conflict stages (1..=3) are cleared and replaced with stage 0.
/// - Leading directory symlinks and blocking regular files at ancestor paths
///   are unlinked (without touching symlink targets) and replaced by real
///   directories (`CSR-14`, `CSR-29`).
/// - Non-submodule non-empty directories being replaced by a file are removed
///   without following symlinks (`CSR-30`).
/// - Leading symlinks on deleted paths are never traversed (`CSR-11`).
///
/// Paths in `preserve_paths` (unchanged between `HEAD` and `commit_id` with
/// mergeable local modifications) are left untouched in both the working tree
/// and the index (`CSR-18`, `CSR-20`).
async fn load_sparse_rules_for_restore()
-> Result<Option<crate::internal::sparse_checkout::SparseCheckoutRules>, RestoreError> {
    crate::internal::sparse_checkout::load_active_rules()
        .await
        .map_err(|_| RestoreError::ReadWorktree)
}

fn partition_restore_targets_for_sparse(
    target_blobs: &[(PathBuf, RestoreTarget)],
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
    preserve_paths: &HashSet<PathBuf>,
) -> (Vec<(PathBuf, RestoreTarget)>, Vec<PathBuf>) {
    let Some(rules) = sparse_rules else {
        return (target_blobs.to_vec(), Vec::new());
    };
    let mut in_cone = Vec::with_capacity(target_blobs.len());
    let mut out_of_cone = Vec::new();
    for (path, target) in target_blobs {
        if preserve_paths.contains(path) || rules.matches_path(&util::path_to_string(path)) {
            in_cone.push((path.clone(), *target));
        } else {
            out_of_cone.push(path.clone());
        }
    }
    (in_cone, out_of_cone)
}

async fn prefetch_missing_restore_blobs(
    targets: &[(PathBuf, RestoreTarget)],
) -> Result<(), RestoreError> {
    if targets.is_empty() {
        return Ok(());
    }
    let Ok(storage) = util::try_objects_storage() else {
        return Ok(());
    };
    let mut missing = BTreeSet::new();
    for (_, target) in targets {
        if matches!(target.mode, Some(TreeItemMode::Commit)) {
            continue;
        }
        if storage.get_object_type(&target.hash).is_err() {
            missing.insert(target.hash);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let missing_vec: Vec<ObjectHash> = missing.into_iter().collect();
    crate::command::fetch::lazy_fetch_objects(&missing_vec)
        .await
        .map_err(|_| RestoreError::ReadObject)?;
    Ok(())
}

pub(crate) async fn restore_to_commit_with_options_and_progress(
    commit_id: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    progress_mode: RestoreProgressMode,
) -> Result<RestoreOutput, RestoreError> {
    restore_to_commit_inner(commit_id, force, preserve_paths, progress_mode, true).await
}

/// Switch/checkout materialization entry point. The caller has already
/// validated the target branch and publishes HEAD only after materialization
/// succeeds, so the AI-managed branch guard must be evaluated by the caller
/// rather than against the still-old HEAD here.
pub(crate) async fn restore_to_commit_for_switch_with_options_and_progress(
    commit_id: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    progress_mode: RestoreProgressMode,
) -> Result<RestoreOutput, RestoreError> {
    restore_to_commit_inner(commit_id, force, preserve_paths, progress_mode, false).await
}

async fn restore_to_commit_inner(
    commit_id: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    progress_mode: RestoreProgressMode,
    enforce_ai_managed_guard: bool,
) -> Result<RestoreOutput, RestoreError> {
    util::require_repo().map_err(|_| RestoreError::ReadWorktree)?;
    if enforce_ai_managed_guard {
        reject_restore_on_ai_managed_current_branch().await?;
    }

    let pathspecs = compile_restore_pathspecs(&[util::working_dir_string()]).await?;
    let source_str = commit_id.to_string();
    let tree_id = load_object::<Commit>(&commit_id)
        .map_err(|_| RestoreError::ReadObject)?
        .tree_id;
    let target_blobs: Vec<(PathBuf, RestoreTarget)> = load_object::<Tree>(&tree_id)
        .map_err(|_| RestoreError::ReadObject)?
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, hash, mode)| (path, RestoreTarget::new(hash, Some(mode))))
        .collect();

    let current_index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
    let unmerged_all = collect_unmerged_paths(&current_index);
    if target_blobs.is_empty()
        && current_index.tracked_entries(0).is_empty()
        && unmerged_all.is_empty()
    {
        return Ok(RestoreOutput {
            source: Some(source_str),
            worktree: true,
            staged: true,
            restored_files: Vec::new(),
            deleted_files: Vec::new(),
        });
    }

    if !force {
        let unmerged_matches = collect_matched_unmerged_paths(&pathspecs)?;
        if !unmerged_matches.is_empty() {
            let first = path_to_utf8_typed(&unmerged_matches[0])?;
            return Err(RestoreError::PathUnmerged(first.to_string()));
        }
    }

    let sparse_rules = load_sparse_rules_for_restore().await?;
    let (worktree_targets, out_of_cone_paths) =
        partition_restore_targets_for_sparse(&target_blobs, sparse_rules.as_ref(), preserve_paths);
    let worktree_paths: Vec<String> = worktree_targets
        .iter()
        .map(|(path, _)| util::path_to_string(path))
        .collect();
    let workdir = util::working_dir();
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &worktree_paths)
        .await
        .map_err(ntfs_guard_error)?;
    let mut allowed_unmatched = out_of_cone_paths;
    if force {
        allowed_unmatched.extend(unmerged_all.iter().cloned());
    }

    prefetch_missing_restore_blobs(&worktree_targets).await?;

    let (mut restored_files, mut deleted_files, stat_snapshots) = restore_worktree_tracked(
        &pathspecs,
        &worktree_targets,
        false,
        &allowed_unmatched,
        None,
        force,
        preserve_paths,
        progress_mode,
    )
    .await?;
    let index_allowed_unmatched: Vec<PathBuf> = if force { unmerged_all } else { Vec::new() };
    let (idx_restored, idx_deleted) = restore_index_tracked(
        &pathspecs,
        &target_blobs,
        false,
        &index_allowed_unmatched,
        true,
        None,
        Some(&stat_snapshots),
        force,
        preserve_paths,
        sparse_rules.as_ref(),
    )?;

    let mut restored_seen: HashSet<String> = restored_files.iter().cloned().collect();
    let mut deleted_seen: HashSet<String> = deleted_files.iter().cloned().collect();
    for f in idx_restored {
        if restored_seen.insert(f.clone()) {
            restored_files.push(f);
        }
    }
    for f in idx_deleted {
        if deleted_seen.insert(f.clone()) {
            deleted_files.push(f);
        }
    }

    Ok(RestoreOutput {
        source: Some(source_str),
        worktree: true,
        staged: true,
        restored_files,
        deleted_files,
    })
}

// ── Worktree restore (unified typed path) ────────────────────────────

struct PreparedParallelBlob {
    path_wd: PathBuf,
    path_abs: PathBuf,
    expected_disk_hash: ObjectHash,
    executable: bool,
    data: Vec<u8>,
    pinned: PinnedRestoreParent,
}

struct ParallelBlobSpec {
    path_wd: PathBuf,
    path_abs: PathBuf,
    target_hash: ObjectHash,
    executable: bool,
}

struct PreparedParallelWork {
    path_wd: PathBuf,
    path_abs: PathBuf,
    expected_disk_hash: ObjectHash,
    executable: bool,
    data: Vec<u8>,
}

enum SerialRestoreWork {
    Standard {
        path_wd: PathBuf,
        target: RestoreTarget,
    },
    Filtered {
        path_wd: PathBuf,
        posix_path: String,
        target: RestoreTarget,
        driver: String,
        blob_data: Vec<u8>,
        executable: bool,
    },
}

fn write_regular_blob_prepared(
    item: PreparedParallelBlob,
) -> Result<(PathBuf, String, Option<fs::Metadata>), RestoreError> {
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
        && std::env::var("LIBRA_TEST_RESTORE_FAIL_PATH").is_ok_and(|target_path| {
            util::path_to_string(&item.path_abs).replace('\\', "/")
                == target_path.replace('\\', "/")
                || util::path_to_string(&item.path_wd).replace('\\', "/")
                    == target_path.replace('\\', "/")
        })
    {
        return Err(RestoreError::write_worktree_io(
            &item.path_wd,
            "write",
            "LIBRA_TEST_RESTORE_FAIL_PATH failpoint",
        ));
    }

    #[cfg(unix)]
    {
        #[cfg(not(test))]
        let _ = &item.path_abs;
        let mut writer = PinnedWorktreeFileWriter::create(&item.pinned, item.executable)
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "create", err))?;
        writer
            .write_all(&item.data)
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "flush", err))?;
        let snapshot = writer.metadata().ok();
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "publish", err))?;
        #[cfg(test)]
        run_restore_race_hook("published", &item.path_abs);
        let stable = snapshot.and_then(|before| {
            stable_published_snapshot_pinned(&before, &item.pinned, item.expected_disk_hash)
        });
        let display = item.path_wd.display().to_string();
        Ok((item.path_wd, display, stable))
    }
    #[cfg(not(unix))]
    {
        let _ = item.pinned;
        let mut writer = WorktreeFileWriter::create(&item.path_abs, item.executable)
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "create", err))?;
        writer
            .write_all(&item.data)
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "flush", err))?;
        let snapshot = fs::symlink_metadata(writer.temp_path()).ok();
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(&item.path_wd, "publish", err))?;
        #[cfg(test)]
        run_restore_race_hook("published", &item.path_abs);
        let stable = snapshot.and_then(|before| {
            stable_published_snapshot(&before, &item.path_abs, item.expected_disk_hash)
        });
        let display = item.path_wd.display().to_string();
        Ok((item.path_wd, display, stable))
    }
}

fn write_regular_blob_parallel(
    workdir: &Path,
    item: PreparedParallelWork,
) -> Result<(PathBuf, String, Option<fs::Metadata>), RestoreError> {
    // Re-pin the parent directory per file inside the worker (`force=false`) so
    // any concurrent symlink swap after the serialized pre-pass still fails
    // closed, and the directory descriptor drops immediately on return.
    let pinned = prepare_worktree_ancestors_for_write(workdir, &item.path_wd, false)?;
    write_regular_blob_prepared(PreparedParallelBlob {
        path_wd: item.path_wd,
        path_abs: item.path_abs,
        expected_disk_hash: item.expected_disk_hash,
        executable: item.executable,
        data: item.data,
        pinned,
    })
}

fn blob_hash_bytes(bytes: &[u8]) -> Result<ObjectHash, RestoreError> {
    let kind = git_internal::hash::get_hash_kind();
    let mut hash = git_internal::utils::HashAlgorithm::new_for_kind(kind);
    hash.update(format!("blob {}\0", bytes.len()).as_bytes());
    hash.update(bytes);
    ObjectHash::from_bytes_for_kind(kind, &hash.finalize())
        .map_err(|err| RestoreError::write_worktree(format!("hash smudged blob content: {err}")))
}

/// Convert stored blob bytes to the worktree representation before writing.
/// Returns the hash used to verify the published on-disk bytes in the race
/// snapshot check; it differs from the blob OID only when CRLF was inserted.
fn prepare_restore_content(
    workdir: &Path,
    relative: &Path,
    bytes: Vec<u8>,
    target_hash: ObjectHash,
) -> Result<(Vec<u8>, ObjectHash), RestoreError> {
    let original_len = bytes.len();
    let smudged = crate::utils::worktree_conversion::smudge_worktree_bytes(
        workdir,
        relative,
        bytes,
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|err| {
        RestoreError::write_worktree_io(relative, "apply line-ending conversion", err)
    })?;
    let expected_disk_hash = if smudged.len() == original_len {
        target_hash
    } else {
        blob_hash_bytes(&smudged)?
    };
    Ok((smudged, expected_disk_hash))
}

fn write_filtered_bytes_to_worktree(
    workdir: &Path,
    path_wd: &Path,
    data: &[u8],
    executable: bool,
    force: bool,
) -> Result<(), RestoreError> {
    let pinned = prepare_worktree_ancestors_for_write(workdir, path_wd, force)?;
    let smudged = crate::utils::worktree_conversion::smudge_worktree_bytes(
        workdir,
        path_wd,
        data.to_vec(),
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|err| RestoreError::write_worktree_io(path_wd, "apply line-ending conversion", err))?;
    #[cfg(unix)]
    {
        remove_existing_directory_for_restore_pinned(&pinned, path_wd, force)?;
        let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "create", err))?;
        writer
            .write_all(&smudged)
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "flush", err))?;
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "publish", err))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = pinned;
        let path_abs = workdir.join(path_wd);
        remove_existing_directory_for_restore(workdir, path_wd, force)?;
        let mut writer = WorktreeFileWriter::create(&path_abs, executable)
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "create", err))?;
        writer
            .write_all(&smudged)
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "flush", err))?;
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(path_wd, "publish", err))?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn restore_worktree_tracked(
    pathspecs: &PathspecSet,
    target_blobs: &[(PathBuf, RestoreTarget)],
    overlay: bool,
    allowed_unmatched: &[PathBuf],
    destination_root: Option<&Path>,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    progress_mode: RestoreProgressMode,
) -> Result<(Vec<String>, Vec<String>, HashMap<PathBuf, fs::Metadata>), RestoreError> {
    let target_map = preprocess_blobs(target_blobs);
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(|error| RestoreError::Storage(format!("failed to read core.symlinks: {error}")))?;
    let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
    let mut file_paths =
        collect_restore_worktree_paths(pathspecs, &target_map, &index, allowed_unmatched)?;
    if force {
        let mut seen: HashSet<PathBuf> = file_paths.iter().cloned().collect();
        for unmerged in filter_paths(&collect_unmerged_paths(&index), pathspecs) {
            if seen.insert(unmerged.clone()) {
                file_paths.push(unmerged);
            }
        }
        file_paths.sort();
    }
    if let Some(root) = destination_root {
        for path in &file_paths {
            validate_explicit_destination_path(root, path)?;
        }
    }
    preflight_worktree_directory_transitions(
        &file_paths,
        &target_map,
        &index,
        overlay,
        destination_root,
        force,
        preserve_paths,
    )?;
    let mut restored = Vec::new();
    let mut deleted = Vec::new();
    let mut stat_snapshots = HashMap::new();
    let workdir = match destination_root {
        Some(root) => root.to_path_buf(),
        None => util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?,
    };

    // Phase 1: execute deletions first (deepest paths first) so tracked
    // directories that become files in the target tree (`CSR-20`) empty cleanly
    // before Phase 2 materializes the replacement file. Deletions strictly
    // refuse to traverse leading symbolic links (`CSR-11`).
    let mut deletion_paths: Vec<PathBuf> = Vec::new();
    for path_wd in &file_paths {
        if preserve_paths.contains(path_wd) || target_map.contains_key(path_wd) {
            continue;
        }
        let path_wd_key = index_key_typed(path_wd)?;
        let tracked = index.tracked(&path_wd_key, 0)
            || (force && (1u8..=3).any(|stage| index.tracked(&path_wd_key, stage)));
        if !tracked {
            return Err(pathspec_not_matched(path_wd));
        }
        if !overlay {
            deletion_paths.push(path_wd.clone());
        }
    }
    deletion_paths.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });
    for path_wd in &deletion_paths {
        if let Some(root) = destination_root {
            validate_explicit_destination_path(root, path_wd)?;
        }
        let path_abs = workdir.join(path_wd);
        if remove_worktree_path_nofollow(&workdir, path_wd)? {
            clear_empty_restore_parents(&path_abs, destination_root);
            deleted.push(path_wd.display().to_string());
        }
    }

    // Phase 2: classify and materialize creations and updates from `target_map`.
    // - When `checkout.workers <= 1` (the default), eligible regular blobs
    //   stream one at a time directly to disk so open directory descriptors and
    //   loaded blob buffers remain strictly O(1).
    // - When `checkout.workers > 1`, eligible paths are collected lightly
    //   (metadata only, no buffered blob data or retained `OwnedFd` handles),
    //   ancestors are prepared once serially (`CSR2-07` / `CSR2-08`), and a
    //   bounded worker pool streams blobs without exhausting `RLIMIT_NOFILE`.
    // - Symlinks, gitlinks, LFS pointers, existing-directory replacements, and
    //   `filter.<driver>.process` entries (`CSR2-06`) execute in the serialized
    //   pass (followed by delayed checkout drain + `Filtering content` progress).
    let parallel_cfg = if destination_root.is_none() {
        load_parallel_checkout_config().await?
    } else {
        ParallelCheckoutConfig::default()
    };
    let mut filter_pool = crate::internal::filter_process::FilterCheckoutPool::new(workdir.clone());

    let decoded_sizes: HashMap<ObjectHash, u64> = if parallel_cfg.workers > 1 {
        let mut needed: Vec<ObjectHash> = Vec::new();
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        for path_wd in &file_paths {
            if preserve_paths.contains(path_wd) {
                continue;
            }
            let Some(target) = target_map.get(path_wd) else {
                continue;
            };
            if matches!(
                target.mode,
                Some(TreeItemMode::Commit) | Some(TreeItemMode::Link)
            ) {
                continue;
            }
            let resolved = crate::command::replace::resolve(target.hash);
            if seen.insert(resolved) {
                needed.push(resolved);
            }
        }
        if needed.is_empty() {
            HashMap::new()
        } else if let Ok(storage) = util::try_objects_storage()
            && let Ok(sizes) = storage.decoded_object_sizes(&needed)
        {
            needed
                .into_iter()
                .zip(sizes)
                .filter_map(|(hash, size)| size.map(|len| (hash, len)))
                .collect()
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    let mut parallel_candidates: Vec<ParallelBlobSpec> = Vec::new();
    let mut serial_work: Vec<SerialRestoreWork> = Vec::new();

    for path_wd in &file_paths {
        if preserve_paths.contains(path_wd) {
            continue;
        }
        let Some(target) = target_map.get(path_wd) else {
            continue;
        };
        if let Some(root) = destination_root {
            validate_explicit_destination_path(root, path_wd)?;
        }
        let path_abs = workdir.join(path_wd);
        let ancestor_state = inspect_worktree_ancestors(&workdir, path_wd)?;
        let exists_under_real_dirs =
            matches!(ancestor_state, AncestorCheck::AllDirs) && worktree_path_exists(&path_abs);

        let needs_write = if !exists_under_real_dirs {
            true
        } else {
            let mode_matches = worktree_mode_matches(&path_abs, target.mode, symlinks_enabled)?;
            let content_matches = if matches!(target.mode, Some(TreeItemMode::Commit)) {
                // Gitlink commits live in the nested repository, so there is no
                // parent-repository blob to hash or load here.
                true
            } else if !mode_matches {
                false
            } else {
                let pre_hash =
                    fs::symlink_metadata(&path_abs).map_err(|_| RestoreError::ReadWorktree)?;
                let matches = restored_worktree_blob_hash(&path_abs, target.hash)
                    .map_err(|_| RestoreError::ReadObject)?
                    == target.hash;
                #[cfg(test)]
                run_restore_race_hook("matched-hash", &path_abs);
                if matches {
                    stat_snapshots.insert(path_wd.clone(), pre_hash);
                }
                matches
            };
            !content_matches || !mode_matches
        };

        if !needs_write {
            continue;
        }

        // Gitlinks and symlinks always materialize serially.
        if matches!(
            target.mode,
            Some(TreeItemMode::Commit) | Some(TreeItemMode::Link)
        ) {
            serial_work.push(SerialRestoreWork::Standard {
                path_wd: path_wd.clone(),
                target: *target,
            });
            continue;
        }

        let mut loaded_blob: Option<Blob> = None;
        let is_lfs_pointer = if parallel_cfg.workers > 1 {
            let resolved = crate::command::replace::resolve(target.hash);
            if decoded_sizes
                .get(&resolved)
                .is_some_and(|&size| size > lfs::LFS_POINTER_MAX_SIZE as u64)
            {
                false
            } else {
                let blob =
                    load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?;
                let is_lfs = lfs::parse_pointer_data(&blob.data).is_some();
                loaded_blob = Some(blob);
                is_lfs
            }
        } else {
            let blob = load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?;
            let is_lfs = lfs::parse_pointer_data(&blob.data).is_some();
            loaded_blob = Some(blob);
            is_lfs
        };

        if is_lfs_pointer {
            serial_work.push(SerialRestoreWork::Standard {
                path_wd: path_wd.clone(),
                target: *target,
            });
            continue;
        }

        let executable = matches!(target.mode, Some(TreeItemMode::BlobExecutable));

        // Check `.gitattributes` `filter=<driver>` -> `filter.<driver>.process` (`CSR2-06`).
        if destination_root.is_none()
            && let Some(crate::utils::attributes::AttributeState::Value(driver)) =
                crate::utils::attributes::attribute_state_for_path("filter", path_wd)
            && filter_pool
                .driver_config(&driver)
                .await
                .map_err(|err| RestoreError::Storage(err.to_string()))?
                .is_some()
        {
            let blob = match loaded_blob {
                Some(blob) => blob,
                None => load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?,
            };
            let posix_path = util::path_to_string(path_wd);
            serial_work.push(SerialRestoreWork::Filtered {
                path_wd: path_wd.clone(),
                posix_path,
                target: *target,
                driver,
                blob_data: blob.data,
                executable,
            });
            continue;
        }

        // If an existing directory occupies the exact leaf path under real dirs,
        // keep replacement on the serial path.
        let leaf_is_existing_dir = exists_under_real_dirs
            && fs::symlink_metadata(&path_abs)
                .ok()
                .is_some_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
        if leaf_is_existing_dir {
            serial_work.push(SerialRestoreWork::Standard {
                path_wd: path_wd.clone(),
                target: *target,
            });
            continue;
        }

        if parallel_cfg.workers <= 1 {
            let blob = match loaded_blob {
                Some(blob) => blob,
                None => load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?,
            };
            let pinned = prepare_worktree_ancestors_for_write(&workdir, path_wd, force)?;
            let (data, expected_disk_hash) =
                prepare_restore_content(&workdir, path_wd, blob.data, target.hash)?;
            let (restored_path, display, stable) =
                write_regular_blob_prepared(PreparedParallelBlob {
                    path_wd: path_wd.clone(),
                    path_abs,
                    expected_disk_hash,
                    executable,
                    data,
                    pinned,
                })?;
            if let Some(meta) = stable {
                stat_snapshots.insert(restored_path, meta);
            }
            restored.push(display);
            continue;
        }

        parallel_candidates.push(ParallelBlobSpec {
            path_wd: path_wd.clone(),
            path_abs,
            target_hash: target.hash,
            executable,
        });
    }

    // Parallel checkout worker pool dispatch (`CSR2-07` / `CSR2-08`):
    let eligible_count = parallel_candidates.len();
    let worker_count = if parallel_cfg.workers > 1
        && eligible_count >= 2
        && eligible_count >= parallel_cfg.threshold_for_parallelism
    {
        parallel_cfg.workers.min(eligible_count)
    } else {
        0
    };

    if worker_count > 0 {
        // Serialized ancestor-preparation pre-pass (`CSR2-07`, `CSR2-08`):
        // Unlink any blocking leading file or leading-directory symlink ONCE
        // without touching symlink targets and ensure real parent directories
        // exist before parallel writes start, dropping each parent fd immediately.
        let mut prepared_parents: HashSet<PathBuf> = HashSet::new();
        for cand in &parallel_candidates {
            let (parents, _leaf) = parse_worktree_rel_components(&cand.path_wd)?;
            if !parents.is_empty() {
                let parent_rel: PathBuf = parents.iter().collect();
                if prepared_parents.insert(parent_rel) {
                    let _ = prepare_worktree_ancestors_for_write(&workdir, &cand.path_wd, force)?;
                }
            }
        }

        // Emit `GIT_TRACE2_EVENT` `child_start` on the main task before spawning
        // worker threads so each worker matches Git's `["git", "checkout--worker"]`.
        let mut trace_handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            trace_handles.push(crate::utils::trace2::start_virtual_git_child(&[
                "checkout--worker",
            ]));
        }

        let channel_cap = (worker_count * 2).clamp(2, 32);
        let (tx, rx) = std::sync::mpsc::sync_channel::<PreparedParallelWork>(channel_cap);
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workdir_ref = &workdir;

        type ParallelWorkerResult =
            Result<(Vec<String>, HashMap<PathBuf, fs::Metadata>), RestoreError>;
        let (worker_results, producer_err): (Vec<ParallelWorkerResult>, Option<RestoreError>) =
            std::thread::scope(|scope| {
                let mut join_handles = Vec::with_capacity(worker_count);
                for _ in 0..worker_count {
                    let rx = std::sync::Arc::clone(&rx);
                    let stop = std::sync::Arc::clone(&stop);
                    join_handles.push(scope.spawn(move || {
                        let mut local_restored = Vec::new();
                        let mut local_snapshots = HashMap::new();
                        loop {
                            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            let item = {
                                let guard = rx.lock().map_err(|_| {
                                    RestoreError::write_worktree(
                                        "parallel checkout worker queue lock poisoned",
                                    )
                                })?;
                                guard.recv()
                            };
                            let Ok(item) = item else {
                                break;
                            };
                            match write_regular_blob_parallel(workdir_ref, item) {
                                Ok((path_wd, display, stable)) => {
                                    if let Some(meta) = stable {
                                        local_snapshots.insert(path_wd, meta);
                                    }
                                    local_restored.push(display);
                                }
                                Err(err) => {
                                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                                    return Err(err);
                                }
                            }
                        }
                        Ok((local_restored, local_snapshots))
                    }));
                }
                drop(rx);

                let mut producer_err: Option<RestoreError> = None;
                for cand in parallel_candidates {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let blob = match load_object::<Blob>(&cand.target_hash) {
                        Ok(blob) => blob,
                        Err(_) => {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            producer_err = Some(RestoreError::ReadObject);
                            break;
                        }
                    };
                    let (data, expected_disk_hash) = match prepare_restore_content(
                        workdir_ref,
                        &cand.path_wd,
                        blob.data,
                        cand.target_hash,
                    ) {
                        Ok(prepared) => prepared,
                        Err(err) => {
                            stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            producer_err = Some(err);
                            break;
                        }
                    };
                    if tx
                        .send(PreparedParallelWork {
                            path_wd: cand.path_wd,
                            path_abs: cand.path_abs,
                            expected_disk_hash,
                            executable: cand.executable,
                            data,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                drop(tx);

                let results = join_handles
                    .into_iter()
                    .map(|jh| match jh.join() {
                        Ok(res) => res,
                        Err(_) => Err(RestoreError::write_worktree(
                            "parallel checkout worker thread panicked",
                        )),
                    })
                    .collect();
                (results, producer_err)
            });

        let mut first_err: Option<RestoreError> = None;
        for (res, handle) in worker_results.into_iter().zip(trace_handles) {
            match res {
                Ok((local_restored, local_snapshots)) => {
                    if let Some(h) = handle {
                        h.finish(0);
                    }
                    restored.extend(local_restored);
                    stat_snapshots.extend(local_snapshots);
                }
                Err(err) => {
                    if let Some(h) = handle {
                        h.finish(1);
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err.or(producer_err) {
            let _ = filter_pool.shutdown_all();
            return Err(err);
        }
    } else {
        for cand in parallel_candidates {
            let blob =
                load_object::<Blob>(&cand.target_hash).map_err(|_| RestoreError::ReadObject)?;
            let pinned = prepare_worktree_ancestors_for_write(&workdir, &cand.path_wd, force)?;
            let (data, expected_disk_hash) =
                prepare_restore_content(&workdir, &cand.path_wd, blob.data, cand.target_hash)?;
            let (path_wd, display, stable) = write_regular_blob_prepared(PreparedParallelBlob {
                path_wd: cand.path_wd,
                path_abs: cand.path_abs,
                expected_disk_hash,
                executable: cand.executable,
                data,
                pinned,
            })?;
            if let Some(meta) = stable {
                stat_snapshots.insert(path_wd, meta);
            }
            restored.push(display);
        }
    }

    // Process serial items and submit `filter.<driver>.process` smudge requests.
    let mut delayed_meta: HashMap<String, (PathBuf, bool)> = HashMap::new();
    for work in serial_work {
        match work {
            SerialRestoreWork::Standard { path_wd, target } => {
                if let Some(root) = destination_root {
                    validate_explicit_destination_path(root, &path_wd)?;
                }
                if let Some(snapshot) =
                    restore_target_to_file_typed(target, &path_wd, Some(&workdir), force).await?
                {
                    stat_snapshots.insert(path_wd.clone(), snapshot);
                }
                restored.push(path_wd.display().to_string());
            }
            SerialRestoreWork::Filtered {
                path_wd,
                posix_path,
                target,
                driver,
                blob_data,
                executable,
            } => {
                let oid_hex = target.hash.to_string();
                let smudge_res = filter_pool
                    .smudge_for_checkout(&driver, &posix_path, Some(&oid_hex), &blob_data, true)
                    .await;
                match smudge_res {
                    Ok(Some(crate::internal::filter_process::SmudgeOutcome::Immediate(bytes))) => {
                        write_filtered_bytes_to_worktree(
                            &workdir, &path_wd, &bytes, executable, force,
                        )?;
                        restored.push(path_wd.display().to_string());
                    }
                    Ok(Some(crate::internal::filter_process::SmudgeOutcome::Delayed)) => {
                        delayed_meta.insert(posix_path, (path_wd, executable));
                    }
                    Ok(Some(crate::internal::filter_process::SmudgeOutcome::Rejected(_)))
                    | Ok(None) => {
                        // Non-required filter rejected or driver does not advertise smudge:
                        // fall back to unfiltered blob content.
                        write_filtered_bytes_to_worktree(
                            &workdir, &path_wd, &blob_data, executable, force,
                        )?;
                        restored.push(path_wd.display().to_string());
                    }
                    Err(err) => {
                        let _ = filter_pool.shutdown_all();
                        return Err(RestoreError::Storage(format!(
                            "external filter '{driver}' failed: {err}"
                        )));
                    }
                }
            }
        }
    }

    // Drain delayed checkout blobs and emit Git-compatible `Filtering content`
    // progress when enabled (`CSR2-06` / `TC-0314`).
    let delayed_total = filter_pool.delayed_count();
    if delayed_total > 0 {
        let emit_progress = progress_mode.should_emit_stderr();
        let mut delayed_done = 0usize;
        let mut delayed_bytes = 0usize;
        let mut delayed_write_err: Option<RestoreError> = None;

        let drain_res = filter_pool.drain_delayed(|_driver, pathname, filtered_bytes| {
            let Some((path_wd, executable)) = delayed_meta.remove(pathname) else {
                return Err(crate::internal::filter_process::FilterProcessError::Protocol(
                    format!("unexpected delayed checkout pathname '{pathname}'"),
                ));
            };
            if let Err(err) = write_filtered_bytes_to_worktree(
                &workdir,
                &path_wd,
                &filtered_bytes,
                executable,
                force,
            ) {
                delayed_write_err = Some(err);
                return Err(crate::internal::filter_process::FilterProcessError::Io(
                    io::Error::other("failed to write delayed filtered file"),
                ));
            }
            delayed_done += 1;
            delayed_bytes += filtered_bytes.len();
            restored.push(path_wd.display().to_string());
            if emit_progress {
                let pct = (delayed_done * 100) / delayed_total;
                if delayed_done < delayed_total {
                    eprint!("\rFiltering content: {pct:>3}% ({delayed_done}/{delayed_total})");
                    let _ = io::stderr().flush();
                } else {
                    eprintln!(
                        "Filtering content: 100% ({delayed_done}/{delayed_total}), {delayed_bytes} bytes, done."
                    );
                }
            }
            Ok(())
        });

        let shutdown_res = filter_pool.shutdown_all();
        if let Some(write_err) = delayed_write_err {
            return Err(write_err);
        }
        if let Err(err) = drain_res {
            return Err(RestoreError::Storage(format!(
                "delayed checkout filter failed: {err}"
            )));
        }
        if let Err(err) = shutdown_res {
            return Err(RestoreError::Storage(format!(
                "external filter process exited with error: {err}"
            )));
        }
    } else if let Err(err) = filter_pool.shutdown_all() {
        return Err(RestoreError::Storage(format!(
            "external filter process exited with error: {err}"
        )));
    }

    Ok((restored, deleted, stat_snapshots))
}

// ── Index restore (unified typed path) ───────────────────────────────

#[allow(clippy::too_many_arguments)]
fn restore_index_tracked(
    pathspecs: &PathspecSet,
    target_blobs: &[(PathBuf, RestoreTarget)],
    overlay: bool,
    allowed_unmatched: &[PathBuf],
    materialized_worktree: bool,
    destination_root: Option<&Path>,
    stat_snapshots: Option<&HashMap<PathBuf, fs::Metadata>>,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<(Vec<String>, Vec<String>), RestoreError> {
    let target_map = preprocess_blobs(target_blobs);

    let idx_file = path::index();
    let mut index = Index::load(&idx_file).map_err(|_| RestoreError::ReadIndex)?;
    // Under `--force` checkout/switch, discard unmerged conflict stages (1..=3)
    // matching the pathspec so the index returns cleanly to stage 0 (`CSR-12`).
    if force {
        for unmerged in filter_paths(&collect_unmerged_paths(&index), pathspecs) {
            if preserve_paths.contains(&unmerged) {
                continue;
            }
            let path_key = index_key_typed(&unmerged)?;
            for stage in 1u8..=3 {
                index.remove(&path_key, stage);
            }
        }
    }
    // Source paths missing from the index — added in BOTH modes. Overlay only
    // suppresses *removal* of index entries absent from the source (gated below).
    let deleted_files_index =
        get_index_deleted_files_in_filters_typed(&index, pathspecs, &target_map)?;

    ensure_positive_pathspecs_match(
        pathspecs,
        restore_match_candidates(&target_map, &index, allowed_unmatched),
    )?;
    let mut file_paths = filter_paths(&index.tracked_files(), pathspecs);
    file_paths.extend(deleted_files_index);
    if !preserve_paths.is_empty() {
        file_paths.retain(|path| !preserve_paths.contains(path));
    }

    // Resolve the destination once for the whole index pass, not per entry.
    let workdir = match destination_root {
        Some(root) => root.to_path_buf(),
        None => util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?,
    };
    let mut verified_entries = HashMap::new();
    if materialized_worktree {
        for path in &file_paths {
            if let Some(target) = target_map.get(path)
                && let Some(entry) = restore_index_entry(
                    path,
                    *target,
                    &workdir,
                    stat_snapshots.and_then(|snapshots| snapshots.get(path)),
                )
            {
                verified_entries.insert(path.clone(), entry);
            }
        }
    }

    // Batch-resolve the blob lengths needed to author new or updated index entries.
    //
    // The helper below otherwise loads an entire blob just to read `data.len()`. On a
    // fresh worktree every path is new, and switching `--source` across commits rewrites
    // every changed entry, so a naive pass would do one full object load (and decompress)
    // per touched entry. Index sizes are the decoded blob length, not an on-disk byte
    // count or delta-chain memory budget; `decoded_object_sizes` answers them without
    // materializing any payload, in one storage-runtime round trip. Unique hashes are
    // deduplicated because one blob is commonly referenced by several paths.
    let mut size_cache: Option<HashMap<ObjectHash, u32>> = Some(HashMap::new());
    {
        let mut needed: Vec<ObjectHash> = Vec::new();
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        for path in &file_paths {
            let path_key = index_key_typed(path)?;
            let Some(target) = target_map.get(path) else {
                continue;
            };
            if verified_entries.contains_key(path)
                || matches!(target.mode, Some(TreeItemMode::Commit))
                || sparse_rules.is_some_and(|rules| !rules.matches_path(&path_key))
            {
                continue;
            }
            let needs_size = match index.get(&path_key, 0) {
                None => true,
                Some(entry) => {
                    !index.verify_hash(&path_key, 0, &target.hash)
                        || entry.mode != target.index_mode()
                        || entry.flags.intent_to_add
                        || materialized_worktree
                }
            };
            if needs_size && seen.insert(target.hash) {
                needed.push(target.hash);
            }
        }
        if !needed.is_empty() {
            match util::objects_storage()?.decoded_object_sizes(&needed) {
                Ok(sizes) => {
                    let mut cache: HashMap<ObjectHash, u32> = HashMap::with_capacity(needed.len());
                    for (hash, size) in needed.into_iter().zip(sizes) {
                        if let Some(size) = size.and_then(|s| u32::try_from(s).ok()) {
                            cache.insert(hash, size);
                        }
                    }
                    size_cache = Some(cache);
                }
                // Fall back to per-object loads; the error surface is unchanged.
                Err(error) => tracing::warn!(
                    count = needed.len(),
                    %error,
                    "batch decoded-object-size lookup failed; falling back to per-object loads"
                ),
            }
        }
    }

    let mut restored = Vec::new();
    let mut deleted = Vec::new();

    for path in &file_paths {
        let path_key = index_key_typed(path)?;
        let out_of_sparse_cone = sparse_rules.is_some_and(|rules| !rules.matches_path(&path_key));
        if !index.tracked(&path_key, 0) {
            if let Some(target) = target_map.get(path) {
                let entry = if out_of_sparse_cone {
                    let size = size_cache
                        .as_ref()
                        .and_then(|cache| cache.get(&target.hash).copied())
                        .unwrap_or(0);
                    index_entry_from_target(path_key.clone(), *target, size)
                } else if let Some(entry) = verified_entries.remove(path) {
                    entry
                } else {
                    index_entry_from_target(
                        path_key.clone(),
                        *target,
                        restore_target_index_size(*target, size_cache.as_mut())?,
                    )
                };
                crate::utils::index_ext::update_preserving_flags(&mut index, entry);
                if sparse_rules.is_some() {
                    crate::utils::index_ext::set_skip_worktree(
                        &mut index,
                        &path_key,
                        out_of_sparse_cone,
                    );
                }
                restored.push(path.display().to_string());
            } else {
                return Err(pathspec_not_matched(path));
            }
        } else if let Some(target) = target_map.get(path) {
            let existing = index.get(&path_key, 0);
            let mode_matches = existing
                .map(|entry| entry.mode == target.index_mode())
                .unwrap_or(false);
            let was_intent_to_add = existing
                .map(|entry| entry.flags.intent_to_add)
                .unwrap_or(false);
            let skip_mismatch = sparse_rules.is_some()
                && existing
                    .map(|entry| entry.flags.skip_worktree != out_of_sparse_cone)
                    .unwrap_or(false);
            let index_changed = !index.verify_hash(&path_key, 0, &target.hash)
                || !mode_matches
                || was_intent_to_add
                || skip_mismatch;
            if index_changed
                || (materialized_worktree
                    && !out_of_sparse_cone
                    && !matches!(target.mode, Some(TreeItemMode::Commit)))
            {
                let entry = if out_of_sparse_cone {
                    let size = size_cache
                        .as_ref()
                        .and_then(|cache| cache.get(&target.hash).copied())
                        .unwrap_or(0);
                    index_entry_from_target(path_key.clone(), *target, size)
                } else if let Some(entry) = verified_entries.remove(path) {
                    entry
                } else {
                    index_entry_from_target(
                        path_key.clone(),
                        *target,
                        restore_target_index_size(*target, size_cache.as_mut())?,
                    )
                };
                crate::utils::index_ext::update_preserving(
                    &mut index,
                    entry,
                    crate::utils::index_ext::FlagPreservation::ExceptIntentToAdd,
                );
                if sparse_rules.is_some() {
                    crate::utils::index_ext::set_skip_worktree(
                        &mut index,
                        &path_key,
                        out_of_sparse_cone,
                    );
                }
                // Refreshing internal stat data is not a user-visible restore.
                if index_changed {
                    restored.push(path.display().to_string());
                }
            }
        } else if !overlay {
            index.remove(&path_key, 0);
            deleted.push(path.display().to_string());
        }
    }

    crate::utils::index_tx::publish(&index, &idx_file)
        .map_err(|err| RestoreError::write_worktree_io(&idx_file, "publish index", err))?;

    Ok((restored, deleted))
}

/// Build from verified worktree bytes, preserving observed size even when the
/// metadata must be smudged. Hash/read failures use the batched size fallback.
fn restore_index_entry(
    path: &Path,
    target: RestoreTarget,
    workdir: &Path,
    pre_hash: Option<&fs::Metadata>,
) -> Option<IndexEntry> {
    if matches!(target.mode, Some(TreeItemMode::Commit)) {
        return None;
    }
    let absolute = workdir.join(path);
    let owned_snapshot;
    let before_hash = if let Some(snapshot) = pre_hash {
        snapshot
    } else {
        owned_snapshot = fs::symlink_metadata(&absolute).ok()?;
        &owned_snapshot
    };
    if before_hash.len() > u64::from(u32::MAX)
        || (pre_hash.is_none()
            && restored_worktree_blob_hash(&absolute, target.hash).ok() != Some(target.hash))
    {
        return None;
    }
    // Non-Unix metadata uses creation time rather than an edit-sensitive ctime.
    // Keep the observed size, but force content comparison on the next status.
    let verification_snapshot = cfg!(unix).then_some(before_hash);
    let mut entry =
        crate::command::verified_index_entry(path, target.hash, workdir, verification_snapshot)
            .ok()?;
    // Smudging must retain the payload size, rather than an LFS pointer length.
    // The shared stat comparator never grants trust to zero timestamps.
    entry.mode = target.index_mode();
    Some(entry)
}

fn restored_worktree_blob_hash(path: &Path, index_hash: ObjectHash) -> io::Result<ObjectHash> {
    #[cfg(test)]
    run_restore_race_hook("fallback-hash", path);
    let inside_workdir = util::try_working_dir().ok().is_some_and(|workdir| {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workdir.join(path)
        };
        absolute.strip_prefix(&workdir).is_ok()
    });
    if !inside_workdir {
        return crate::command::calc_file_blob_hash(path);
    }
    crate::utils::worktree_conversion::hash_clean_worktree_blob(path, || {
        crate::command::status_io_worker::index_has_text_crlf(Some(index_hash))
    })
}

// ── Legacy public API (used by worktree.rs and checkout) ─────────────

/// Low-level restore that skips the repository-existence check.
///
/// # Preconditions
///
/// The caller **must** ensure a valid libra repository is reachable from the
/// current working directory (e.g. by calling `util::require_repo()` or
/// `execute_safe()` first).  This function is `pub` because it is used by
/// `worktree.rs`, which performs its own repository validation.
pub async fn execute_checked(args: RestoreArgs) -> io::Result<()> {
    let staged = args.staged;
    let mut worktree = args.worktree;
    if !staged {
        worktree = true;
    }

    const HEAD: &str = "HEAD";
    let mut source = args.source;
    if source.is_none() && staged {
        source = Some(HEAD.to_string());
    }

    let storage = util::objects_storage()?;
    let target_commit: Option<ObjectHash> = match source {
        None => {
            assert!(!staged);
            None
        }
        Some(ref src) => {
            if src == HEAD {
                Some(
                    Head::current_commit_result()
                        .await
                        .map_err(|error| io::Error::other(error.to_string()))?
                        .ok_or_else(|| io::Error::other("could not resolve HEAD"))?,
                )
            } else if src.contains('~') || src.contains('^') {
                Some(
                    util::get_commit_base_typed(src)
                        .await
                        .map_err(|error| io::Error::other(error.to_string()))?,
                )
            } else {
                resolve_source_commit_io(src, &storage)
                    .await
                    .map(Some)
                    .map_err(|error| io::Error::other(error.to_string()))?
            }
        }
    };

    let target_blobs: Vec<(PathBuf, RestoreTarget)> = {
        match (source.as_ref(), target_commit) {
            (None, _) => {
                assert!(!staged);
                let index =
                    Index::load(path::index()).map_err(|e| io::Error::other(e.to_string()))?;
                index
                    .tracked_entries(0)
                    .into_iter()
                    .map(|entry| {
                        (
                            PathBuf::from(&entry.name),
                            RestoreTarget::new(
                                entry.hash,
                                index_mode_to_tree_item_mode(entry.mode),
                            ),
                        )
                    })
                    .collect()
            }
            (Some(_), Some(commit)) => {
                let tree_id = Commit::load(&commit)?.tree_id;
                let tree = Tree::load(&tree_id)?;
                tree.get_plain_items_with_mode()?
                    .into_iter()
                    .map(|(path, hash, mode)| (path, RestoreTarget::new(hash, Some(mode))))
                    .collect()
            }
            (Some(src), None) => {
                if storage
                    .search_result(src)
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?
                    .len()
                    != 1
                {
                    return Err(io::Error::other(format!("could not resolve {src}")));
                } else {
                    return Err(io::Error::other(format!(
                        "reference is not a commit: {src}"
                    )));
                }
            }
        }
    };

    let pathspecs = compile_restore_pathspecs(&args.pathspec)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;

    let empty_preserve = HashSet::new();
    let stat_snapshots = if worktree {
        let progress_mode = if args.no_progress {
            RestoreProgressMode::Suppress
        } else {
            RestoreProgressMode::Auto
        };
        let (_, _, snapshots) = restore_worktree_tracked(
            &pathspecs,
            &target_blobs,
            false,
            &[],
            None,
            false,
            &empty_preserve,
            progress_mode,
        )
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
        snapshots
    } else {
        HashMap::new()
    };
    if staged {
        restore_index_tracked(
            &pathspecs,
            &target_blobs,
            false,
            &[],
            worktree,
            None,
            Some(&stat_snapshots),
            false,
            &empty_preserve,
            None,
        )
        .map_err(|error| io::Error::other(error.to_string()))?;
    }
    Ok(())
}

/// Typed checkout entry point that returns [`RestoreError`] instead of
/// `io::Error`, allowing callers like `clone` to map each failure category
/// into a distinct stable error code.
pub async fn execute_checked_typed(args: RestoreArgs) -> Result<(), RestoreError> {
    execute_checked_typed_at(args, None).await
}

/// Restore tracked files into an explicit destination directory while keeping
/// the caller's repository objects, index, and branch resolution as the source.
/// Only `:/` is accepted because relative pathspecs would use the caller's cwd.
#[cfg(any(test, all(unix, feature = "worktree-fuse")))]
pub(crate) async fn execute_checked_typed_into(
    args: RestoreArgs,
    destination_root: &Path,
) -> Result<(), RestoreError> {
    if !destination_root.is_absolute() {
        return Err(RestoreError::ReadWorktree);
    }
    if args.staged || args.pathspec.as_slice() != [":/"] {
        return Err(RestoreError::InvalidPathspec(
            "explicit destination restore requires only the repository-root pathspec ':/' and cannot update the index".to_string(),
        ));
    }
    execute_checked_typed_at(args, Some(destination_root)).await
}

async fn execute_checked_typed_at(
    args: RestoreArgs,
    destination_root: Option<&Path>,
) -> Result<(), RestoreError> {
    let staged = args.staged;
    let mut worktree = args.worktree;
    if !staged {
        worktree = true;
    }

    const HEAD: &str = "HEAD";
    let mut source = args.source;
    if source.is_none() && staged {
        source = Some(HEAD.to_string());
    }

    let storage = util::objects_storage()?;
    let target_blobs: Vec<(PathBuf, RestoreTarget)> = match source.as_ref() {
        None => {
            if staged {
                return Err(RestoreError::ResolveSource);
            }
            let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
            index
                .tracked_entries(0)
                .into_iter()
                .map(|entry| {
                    (
                        PathBuf::from(&entry.name),
                        RestoreTarget::new(entry.hash, index_mode_to_tree_item_mode(entry.mode)),
                    )
                })
                .collect()
        }
        Some(src) => {
            let commit = if src == HEAD {
                Head::current_commit_result()
                    .await
                    .map_err(map_restore_branch_store_error)?
                    .ok_or(RestoreError::ResolveSource)?
            } else {
                resolve_source_commit(src, &storage).await?
            };

            let tree_id = load_object::<Commit>(&commit)
                .map_err(|_| RestoreError::ReadObject)?
                .tree_id;
            load_object::<Tree>(&tree_id)
                .map_err(|_| RestoreError::ReadObject)?
                .get_plain_items_with_mode()?
                .into_iter()
                .map(|(path, hash, mode)| (path, RestoreTarget::new(hash, Some(mode))))
                .collect()
        }
    };

    let pathspecs = match destination_root {
        Some(root) => compile_restore_pathspecs_at(&args.pathspec, root).await?,
        None => compile_restore_pathspecs(&args.pathspec).await?,
    };
    let empty_preserve = HashSet::new();
    let stat_snapshots = if worktree {
        let progress_mode = if args.no_progress {
            RestoreProgressMode::Suppress
        } else {
            RestoreProgressMode::Auto
        };
        let (_, _, snapshots) = restore_worktree_tracked(
            &pathspecs,
            &target_blobs,
            false,
            &[],
            destination_root,
            false,
            &empty_preserve,
            progress_mode,
        )
        .await?;
        snapshots
    } else {
        HashMap::new()
    };
    if staged {
        restore_index_tracked(
            &pathspecs,
            &target_blobs,
            false,
            &[],
            worktree,
            destination_root,
            Some(&stat_snapshots),
            false,
            &empty_preserve,
            None,
        )?;
    }
    Ok(())
}

// ── Shared helpers ───────────────────────────────────────────────────

fn restore_absolute_path(path: &Path, destination_root: Option<&Path>) -> PathBuf {
    match destination_root {
        Some(root) => root.join(path),
        None => util::workdir_to_absolute(path),
    }
}

fn validate_explicit_destination_path(root: &Path, relative: &Path) -> Result<(), RestoreError> {
    let mut components = relative.components().peekable();
    if components.peek().is_none() {
        return Err(RestoreError::InvalidPathspec(
            "cannot restore an empty path into an explicit destination".to_string(),
        ));
    }
    let mut parent = root.to_path_buf();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(RestoreError::InvalidPathspec(format!(
                "cannot restore unsafe path '{}' into explicit destination",
                relative.display()
            )));
        };
        if components.peek().is_none() {
            break;
        }
        parent.push(name);
        match fs::symlink_metadata(&parent) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(RestoreError::InvalidPathspec(format!(
                    "cannot restore '{}' through symbolic-link parent '{}'",
                    relative.display(),
                    parent.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err(RestoreError::ReadWorktree),
        }
    }
    Ok(())
}

fn clear_empty_restore_parents(path: &Path, destination_root: Option<&Path>) {
    let Some(root) = destination_root else {
        util::clear_empty_dir(path);
        return;
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return;
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return;
    }
    let mut parent = path.parent();
    while let Some(dir) = parent {
        if dir == root || fs::remove_dir(dir).is_err() {
            break;
        }
        parent = dir.parent();
    }
}

fn map_commit_base_error_to_restore(error: util::CommitBaseError) -> RestoreError {
    match error {
        util::CommitBaseError::ReadFailure(_) => RestoreError::ReadObject,
        util::CommitBaseError::InvalidReference(ref msg) if msg.contains("is not a commit") => {
            RestoreError::ReferenceNotCommit
        }
        _ => RestoreError::ResolveSource,
    }
}

async fn resolve_source_commit(
    src: &str,
    storage: &ClientStorage,
) -> Result<ObjectHash, RestoreError> {
    if let Some(branch) = Branch::find_branch_result(src, None)
        .await
        .map_err(map_restore_branch_store_error)?
    {
        return Ok(branch.commit);
    }

    if Branch::exists_result(src, None)
        .await
        .map_err(map_restore_branch_store_error)?
    {
        return Err(RestoreError::ResolveSource);
    }

    let objs = storage
        .search_result(src)
        .await
        .map_err(|_| RestoreError::ReadObject)?;
    if objs.len() == 1 {
        return match storage.is_object_type_checked(&objs[0], ObjectType::Commit) {
            Ok(true) => Ok(objs[0]),
            Ok(false) => match storage.is_object_type_checked(&objs[0], ObjectType::Tag) {
                Ok(true) => util::get_commit_base_typed(&objs[0].to_string())
                    .await
                    .map_err(map_commit_base_error_to_restore),
                Ok(false) => Err(RestoreError::ReferenceNotCommit),
                Err(_) => Err(RestoreError::ReadObject),
            },
            Err(_) => Err(RestoreError::ReadObject),
        };
    }
    if objs.len() > 1 {
        return Err(RestoreError::ResolveSource);
    }

    // Fall back to full revision resolution so lightweight tags, annotated tags
    // (peeled to their target commit), `refs/tags/*`, and remote-tracking refs
    // resolve as restore / `checkout --no-overlay <tag>` sources (CSR-05).
    util::get_commit_base_typed(src)
        .await
        .map_err(map_commit_base_error_to_restore)
}

async fn resolve_source_commit_io(
    src: &str,
    storage: &ClientStorage,
) -> Result<ObjectHash, String> {
    if let Some(branch) = Branch::find_branch_result(src, None)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(branch.commit);
    }

    if Branch::exists_result(src, None)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(format!("could not resolve {src}"));
    }

    let objs = storage
        .search_result(src)
        .await
        .map_err(|e| e.to_string())?;
    if objs.len() == 1 {
        return match storage.is_object_type_checked(&objs[0], ObjectType::Commit) {
            Ok(true) => Ok(objs[0]),
            Ok(false) => match storage.is_object_type_checked(&objs[0], ObjectType::Tag) {
                Ok(true) => util::get_commit_base_typed(&objs[0].to_string())
                    .await
                    .map_err(|e| e.to_string()),
                Ok(false) => Err(format!("reference is not a commit: {src}")),
                Err(error) => Err(error.to_string()),
            },
            Err(error) => Err(error.to_string()),
        };
    }
    if objs.len() > 1 {
        return Err(format!("could not resolve {src}"));
    }

    util::get_commit_base_typed(src)
        .await
        .map_err(|_| format!("could not resolve {src}"))
}

fn map_restore_branch_store_error(error: BranchStoreError) -> RestoreError {
    match error {
        BranchStoreError::Query(_) | BranchStoreError::AlreadyExists(_) => RestoreError::ReadObject,
        BranchStoreError::Corrupt { .. } => RestoreError::ReadObject,
        BranchStoreError::NotFound(_) => RestoreError::ResolveSource,
        BranchStoreError::Delete { .. } => RestoreError::ReadObject,
        // `restore` only READS HEAD through this mapper, so a checkout
        // collision cannot originate here; classify it as a read fault
        // rather than silently borrowing another variant's meaning.
        BranchStoreError::CheckedOutElsewhere { .. } => RestoreError::ReadObject,
    }
}

async fn reject_restore_on_ai_managed_current_branch() -> Result<(), RestoreError> {
    match Head::current_result()
        .await
        .map_err(map_restore_branch_store_error)?
    {
        Head::Branch(name) if branch::is_ai_managed_branch(&name) => {
            Err(RestoreError::LockedCurrentBranch(name))
        }
        _ => Ok(()),
    }
}

fn preprocess_blobs(blobs: &[(PathBuf, RestoreTarget)]) -> HashMap<PathBuf, RestoreTarget> {
    blobs
        .iter()
        .map(|(path, target)| (path.clone(), *target))
        .collect()
}

fn legacy_targets(blobs: &[(PathBuf, ObjectHash)]) -> Vec<(PathBuf, RestoreTarget)> {
    blobs
        .iter()
        .map(|(path, hash)| (path.clone(), RestoreTarget::new(*hash, None)))
        .collect()
}

fn collect_restore_worktree_paths(
    pathspecs: &PathspecSet,
    target_map: &HashMap<PathBuf, RestoreTarget>,
    index: &Index,
    allowed_unmatched: &[PathBuf],
) -> Result<Vec<PathBuf>, RestoreError> {
    let tracked_paths = index.tracked_files();
    let target_paths = target_map.keys().cloned().collect::<Vec<_>>();
    let candidates = pathspec_candidates(&target_paths, &tracked_paths, allowed_unmatched);
    ensure_positive_pathspecs_match(pathspecs, candidates)?;
    let mut paths = BTreeSet::new();
    paths.extend(filter_paths(&target_paths, pathspecs));
    paths.extend(filter_paths(&tracked_paths, pathspecs));
    Ok(paths.into_iter().collect())
}

fn filter_paths(paths: &[PathBuf], pathspecs: &PathspecSet) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|path| pathspecs.matches_path(path))
        .cloned()
        .collect()
}

fn pathspec_candidates(
    target_paths: &[PathBuf],
    tracked_paths: &[PathBuf],
    allowed_unmatched: &[PathBuf],
) -> Vec<PathBuf> {
    let mut candidates =
        Vec::with_capacity(target_paths.len() + tracked_paths.len() + allowed_unmatched.len());
    candidates.extend(target_paths.iter().cloned());
    candidates.extend(tracked_paths.iter().cloned());
    candidates.extend(allowed_unmatched.iter().cloned());
    candidates
}

fn restore_match_candidates(
    target_map: &HashMap<PathBuf, RestoreTarget>,
    index: &Index,
    allowed_unmatched: &[PathBuf],
) -> Vec<PathBuf> {
    let target_paths = target_map.keys().cloned().collect::<Vec<_>>();
    let tracked_paths = index.tracked_files();
    pathspec_candidates(&target_paths, &tracked_paths, allowed_unmatched)
}

fn ensure_positive_pathspecs_match<I, P>(
    pathspecs: &PathspecSet,
    candidates: I,
) -> Result<(), RestoreError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    // A full-tree restore is also valid when both the source tree and index
    // are empty. There is no individual pathname to satisfy the usual
    // positive-pathspec check, but switching between empty-tree commits is a
    // legitimate no-op for the worktree and index.
    if pathspecs.is_full_tree_match() {
        return Ok(());
    }
    if let Some(unmatched) = pathspecs.unmatched_positive(candidates) {
        return Err(RestoreError::PathspecNotMatched(unmatched.to_string()));
    }
    Ok(())
}

fn tree_item_mode_to_index_mode(mode: TreeItemMode) -> Option<u32> {
    match mode {
        TreeItemMode::Blob => Some(0o100644),
        TreeItemMode::BlobExecutable => Some(0o100755),
        TreeItemMode::Link => Some(0o120000),
        TreeItemMode::Commit => Some(0o160000),
        TreeItemMode::Tree => None,
    }
}

fn index_mode_to_tree_item_mode(mode: u32) -> Option<TreeItemMode> {
    match mode {
        0o100644 => Some(TreeItemMode::Blob),
        0o100755 => Some(TreeItemMode::BlobExecutable),
        0o120000 => Some(TreeItemMode::Link),
        0o160000 => Some(TreeItemMode::Commit),
        _ => None,
    }
}

fn index_entry_from_target(path: String, target: RestoreTarget, size: u32) -> IndexEntry {
    let mut entry = IndexEntry::new_from_blob(path, target.hash, size);
    entry.mode = target.index_mode();
    entry
}

fn worktree_path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn worktree_mode_matches(
    path: &Path,
    mode: Option<TreeItemMode>,
    symlinks_enabled: bool,
) -> Result<bool, RestoreError> {
    let Some(mode) = mode else {
        return Ok(true);
    };
    let metadata = fs::symlink_metadata(path).map_err(|_| RestoreError::ReadWorktree)?;
    let file_type = metadata.file_type();
    Ok(match mode {
        TreeItemMode::Link => {
            if symlinks_enabled {
                file_type.is_symlink()
            } else {
                file_type.is_file() && !file_type.is_symlink()
            }
        }
        TreeItemMode::Blob => file_type.is_file() && blob_exec_matches(&metadata, false),
        TreeItemMode::BlobExecutable => file_type.is_file() && blob_exec_matches(&metadata, true),
        // A gitlink is represented by a directory in the working tree. Its
        // commit belongs to the nested repository and is intentionally not a
        // blob in the parent repository's object store.
        TreeItemMode::Commit => file_type.is_dir() && !file_type.is_symlink(),
        TreeItemMode::Tree => true,
    })
}

/// Compare a regular file's owner-execute bit against the entry mode (ADR-FM-02):
/// a mode-only difference must force a rewrite, not a silent no-op.
fn blob_exec_matches(metadata: &fs::Metadata, want_executable: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (metadata.permissions().mode() & 0o111 != 0) == want_executable
    }
    #[cfg(not(unix))]
    {
        // No POSIX permission bits: the executable distinction is not observable.
        let _ = (metadata, want_executable);
        true
    }
}

fn path_to_utf8_typed(path: &Path) -> Result<&str, RestoreError> {
    path.to_str().ok_or(RestoreError::InvalidPathEncoding)
}

fn index_key_typed(path: &Path) -> Result<String, RestoreError> {
    crate::utils::index_path::key_from_path(path).ok_or(RestoreError::InvalidPathEncoding)
}

fn index_key_io(path: &Path) -> io::Result<String> {
    crate::utils::index_path::key_from_path(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("non-UTF8 path: {}", path.display()),
        )
    })
}

fn pathspec_not_matched(path: &Path) -> RestoreError {
    RestoreError::PathspecNotMatched(path.display().to_string())
}

/// Collect every path that is unmerged in `index` (i.e. has an entry at conflict
/// stage 1, 2, or 3), de-duplicated and in first-seen order. Read-only.
fn collect_unmerged_paths(index: &Index) -> Vec<PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for stage in 1u8..=3 {
        for entry in index.tracked_entries(stage) {
            if seen.insert(entry.name.clone()) {
                out.push(PathBuf::from(&entry.name));
            }
        }
    }
    out
}

/// Unmerged paths (stages 1/2/3) that match the requested `filter` pathspecs.
/// Empty when nothing is unmerged, so the common conflict-free path stays cheap.
fn collect_matched_unmerged_paths(pathspecs: &PathspecSet) -> Result<Vec<PathBuf>, RestoreError> {
    let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
    let unmerged = collect_unmerged_paths(&index);
    if unmerged.is_empty() {
        return Ok(Vec::new());
    }
    Ok(filter_paths(&unmerged, pathspecs))
}

/// Restore target for `path` at conflict `stage` (2 = ours, 3 = theirs).
/// Returns `None` when the path has no such stage.
fn stage_target(index: &Index, path: &str, stage: u8) -> Option<RestoreTarget> {
    index
        .tracked_entries(stage)
        .into_iter()
        .find(|entry| entry.name == path)
        .map(|entry| RestoreTarget::new(entry.hash, index_mode_to_tree_item_mode(entry.mode)))
}

fn preflight_conflict_stage_worktree(
    paths: &[PathBuf],
    index: &Index,
    stage: u8,
    overlay: bool,
) -> Result<(), RestoreError> {
    for path in paths {
        let path_str = path_to_utf8_typed(path)?;
        let target = stage_target(index, path_str, stage);
        if target.is_none() && overlay {
            return Err(RestoreError::MissingStageVersion {
                path: path_str.to_string(),
                stage,
            });
        }

        let absolute = util::workdir_to_absolute(path);
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(RestoreError::ReadWorktree),
        };
        if target.is_some_and(|target| matches!(target.mode, Some(TreeItemMode::Commit))) {
            ensure_submodule_path_is_replaceable(path, &metadata, index)?;
            continue;
        }
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        if fs::read_dir(&absolute)
            .map_err(|_| RestoreError::ReadWorktree)?
            .next()
            .is_some()
        {
            return Err(RestoreError::NonEmptyWorktreeDirectory(
                path.display().to_string(),
            ));
        }
    }
    Ok(())
}

/// Blob OID for `path` at conflict `stage` (2 = ours, 3 = theirs).
fn stage_blob(index: &Index, path: &str, stage: u8) -> Option<ObjectHash> {
    stage_target(index, path, stage).map(|target| target.hash)
}

/// Restore the `stage` side (2 = ours, 3 = theirs) of each matched unmerged path
/// to the working tree. Reads conflict stages only and writes the worktree; the
/// index is intentionally left unmerged so `libra status` still shows the
/// conflict until the user stages a resolution.
///
/// When the requested stage is ABSENT for a matched path (a modify/delete
/// conflict — that side deleted the file), the behavior follows Git's overlay
/// mode, exactly like the rest of `restore`:
/// - default (no-overlay): the deleting side "wins", so the worktree file is
///   removed (idempotently) — restoring a deletion means deleting. Exit 0.
/// - `--overlay`: overlay never removes paths, so this is an error
///   ([`RestoreError::MissingStageVersion`], matching Git's overlay message).
///
/// Returns `(restored, deleted)` working-tree paths.
async fn restore_conflict_stage(
    pathspecs: &PathspecSet,
    stage: u8,
    overlay: bool,
) -> Result<(Vec<String>, Vec<String>), RestoreError> {
    let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
    let unmerged = collect_unmerged_paths(&index);
    let matched = filter_paths(&unmerged, pathspecs);
    if matched.is_empty() {
        if let Some(unmatched) = pathspecs.unmatched_positive(&unmerged) {
            return Err(RestoreError::PathspecNotMatched(unmatched.to_string()));
        }
        return Err(RestoreError::PathspecNotMatched(String::new()));
    }
    preflight_conflict_stage_worktree(&matched, &index, stage, overlay)?;

    let workdir = util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?;
    let mut restored = Vec::new();
    let mut deleted = Vec::new();
    for path in &matched {
        let path_str = path_to_utf8_typed(path)?;
        match stage_target(&index, path_str, stage) {
            Some(target) => {
                restore_target_to_file_typed(target, path, None, false).await?;
                restored.push(path.display().to_string());
            }
            None if overlay => {
                // Overlay mode never removes paths — Git errors here.
                return Err(RestoreError::MissingStageVersion {
                    path: path_str.to_string(),
                    stage,
                });
            }
            None => {
                // Default (no-overlay): the requested side deleted this file, so
                // restore it by removing it from the worktree. Idempotent — an
                // already-absent file is fine (Git exits 0 either way).
                let path_abs = util::workdir_to_absolute(path);
                if remove_worktree_path_nofollow(&workdir, path)? {
                    util::clear_empty_dir(&path_abs);
                }
                deleted.push(path.display().to_string());
            }
        }
    }
    Ok((restored, deleted))
}

/// `restore --merge` / `--conflict=<style>`: for each matched unmerged path,
/// rebuild the conflict markers from the index stages (ours = stage 2, theirs =
/// stage 3, base = stage 1) and write them to the working tree, leaving the index
/// unmerged. When a matched path is not currently unmerged in the index, if the
/// per-index resolve-undo journal's epoch, `(len, mtime)`, `HEAD`, and stage 0
/// entry still match (ADR-I1041-04 / I1041-05 / I1041-10), drop stage 0, restore
/// the saved conflict stages into the index via `index_tx`, remove the consumed
/// path from the journal, and materialize the conflict markers. `diff3`
/// additionally emits the base block. Restore rebuilds the markers independently
/// from the index stages as a single whole-file `ours` block / `theirs` block,
/// with generic `ours`/`theirs` labels (the index stages carry no commit names)
/// — not Git's line-level 3-way merge.
async fn restore_conflict_merge(
    pathspecs: &PathspecSet,
    diff3: bool,
) -> Result<Vec<String>, RestoreError> {
    let index_path = path::index();
    let lock =
        crate::utils::index_tx::acquire_lock(&index_path).map_err(|_| RestoreError::ReadIndex)?;
    let mut index = Index::load(&index_path).map_err(|_| RestoreError::ReadIndex)?;
    let unmerged = collect_unmerged_paths(&index);
    let matched_unmerged = filter_paths(&unmerged, pathspecs);
    let unmerged_set: HashSet<PathBuf> = unmerged.iter().cloned().collect();

    let valid_journal = crate::utils::index_tx::load_valid_journal_locked(&lock, &index_path);
    let mut eligible_undo_paths = Vec::new();
    if let Some(journal) = valid_journal.as_ref()
        && !journal.records.is_empty()
    {
        let current_head = Head::current_commit()
            .await
            .unwrap_or_else(|| ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind()))
            .to_string();
        for (path_str, record) in &journal.records {
            let pb = PathBuf::from(path_str);
            if unmerged_set.contains(&pb) {
                continue;
            }
            if record.head != current_head {
                continue;
            }
            let index_key = crate::utils::index_path::normalize(path_str);
            let Some(stage0) = index.get(index_key.as_ref(), 0) else {
                continue;
            };
            if stage0.mode != record.stage0_mode || stage0.hash.to_string() != record.stage0_hash {
                continue;
            }
            if record.stage1.is_none() && record.stage2.is_none() && record.stage3.is_none() {
                continue;
            }
            eligible_undo_paths.push(pb);
        }
    }
    let matched_undo = filter_paths(&eligible_undo_paths, pathspecs);

    if matched_unmerged.is_empty() && matched_undo.is_empty() {
        drop(lock);
        // No active conflict stages and no valid resolve-undo record matched:
        // fall back to restoring matched stage-0 tracked files from the index
        // without touching the index or reviving any conflict stages (I1041-10).
        let stage0_blobs: Vec<(PathBuf, RestoreTarget)> = index
            .tracked_entries(0)
            .into_iter()
            .map(|entry| {
                (
                    PathBuf::from(&entry.name),
                    RestoreTarget::new(entry.hash, index_mode_to_tree_item_mode(entry.mode)),
                )
            })
            .collect();
        let stage0_paths: Vec<PathBuf> = stage0_blobs.iter().map(|(p, _)| p.clone()).collect();
        let matched_stage0 = filter_paths(&stage0_paths, pathspecs);
        if matched_stage0.is_empty() {
            if let Some(unmatched) = pathspecs.unmatched_positive(&stage0_paths) {
                return Err(RestoreError::PathspecNotMatched(unmatched.to_string()));
            }
            return Err(RestoreError::PathspecNotMatched(String::new()));
        }
        let empty_preserve = HashSet::new();
        let (restored, _, _) = restore_worktree_tracked(
            pathspecs,
            &stage0_blobs,
            false,
            &[],
            None,
            false,
            &empty_preserve,
            RestoreProgressMode::Suppress,
        )
        .await?;
        return Ok(restored);
    }

    let mut all_matched = matched_unmerged.clone();
    let mut consumed_undo_keys: HashSet<String> = HashSet::new();
    for path in &matched_undo {
        let path_key = index_key_typed(path)?;
        consumed_undo_keys.insert(path_key);
        all_matched.push(path.clone());
    }

    let workdir = util::working_dir();
    let workdir_root =
        crate::utils::beneath::open_root(&workdir).map_err(|_| RestoreError::ReadWorktree)?;

    // Preflight worktree targets (non-empty directories, symlinked/non-directory
    // ancestors) before any index or worktree mutation.
    preflight_conflict_merge_worktree(&workdir_root, &all_matched)?;

    // Preflight active unmerged stages (reject gitlinks and unreadable stage
    // blobs) before any index or worktree mutation.
    for path in &matched_unmerged {
        let path_str = path_to_utf8_typed(path)?;
        let path_key = index_key_typed(path)?;
        for stage_num in [1u8, 2u8, 3u8] {
            if let Some(entry) = index.get(&path_key, stage_num) {
                if entry.mode == 0o160000 {
                    return Err(RestoreError::InvalidPathspec(format!(
                        "cannot rebuild conflict markers for gitlink '{path_str}'"
                    )));
                }
                if stage_num == 2 || stage_num == 3 || (diff3 && stage_num == 1) {
                    let _ =
                        load_object::<Blob>(&entry.hash).map_err(|_| RestoreError::ReadObject)?;
                }
            }
        }
    }

    if !consumed_undo_keys.is_empty() {
        let Some(journal) = valid_journal.as_ref() else {
            return Err(RestoreError::ReadIndex);
        };
        // Validate every matched resolve-undo record (no gitlinks, valid OIDs,
        // loadable stage blobs) before writing either the index or worktree.
        struct ParsedResolveUndo {
            path: String,
            stages: Vec<(u8, u32, ObjectHash)>,
        }
        let mut parsed_stages: Vec<ParsedResolveUndo> = Vec::with_capacity(matched_undo.len());
        for path in &matched_undo {
            let path_str = path_to_utf8_typed(path)?;
            let path_key = index_key_typed(path)?;
            let Some(record) = journal.records.get(&path_key) else {
                return Err(RestoreError::ReadIndex);
            };
            if record.stage0_mode == 0o160000 {
                return Err(RestoreError::InvalidPathspec(format!(
                    "cannot rebuild conflict markers for gitlink '{path_str}'"
                )));
            }
            let mut stages = Vec::new();
            for (stage_num, maybe_stage) in [
                (1u8, &record.stage1),
                (2u8, &record.stage2),
                (3u8, &record.stage3),
            ] {
                if let Some(stage_rec) = maybe_stage {
                    if stage_rec.mode == 0o160000 {
                        return Err(RestoreError::InvalidPathspec(format!(
                            "cannot rebuild conflict markers for gitlink '{path_str}'"
                        )));
                    }
                    let oid = crate::internal::object_format::parse_repo_oid(&stage_rec.hash)
                        .map_err(|_| RestoreError::ReadIndex)?;
                    if stage_num == 2 || stage_num == 3 || (diff3 && stage_num == 1) {
                        let _ = load_object::<Blob>(&oid).map_err(|_| RestoreError::ReadObject)?;
                    }
                    stages.push((stage_num, stage_rec.mode, oid));
                }
            }
            parsed_stages.push(ParsedResolveUndo {
                path: path_key,
                stages,
            });
        }

        // Apply index stage restoration in memory: drop stage 0 and re-insert
        // the saved conflict stages (1..=3).
        for ParsedResolveUndo {
            path: path_str,
            stages,
        } in parsed_stages
        {
            let path_key = index_key_typed(Path::new(&path_str))?;
            index.remove(&path_key, 0);
            for (stage_num, mode, oid) in stages {
                let mut entry = IndexEntry::new_from_blob(path_key.clone(), oid, 0);
                entry.mode = mode;
                entry.flags.stage = stage_num;
                index.add(entry);
            }
        }

        // Preserve any remaining unconsumed resolve-undo records for other
        // paths while removing the consumed paths from the journal.
        let remaining_undo: Vec<crate::utils::index_tx::PendingResolveUndo> = journal
            .records
            .iter()
            .filter(|(path_str, _)| !consumed_undo_keys.contains(*path_str))
            .map(
                |(path_str, rec)| crate::utils::index_tx::PendingResolveUndo {
                    path: path_str.clone(),
                    head: rec.head.clone(),
                    stage0_mode: rec.stage0_mode,
                    stage0_hash: rec.stage0_hash.clone(),
                    stage1: rec.stage1.clone(),
                    stage2: rec.stage2.clone(),
                    stage3: rec.stage3.clone(),
                },
            )
            .collect();

        crate::utils::index_tx::publish_with_resolve_undo_locked(
            &lock,
            &index,
            &index_path,
            &remaining_undo,
        )
        .map_err(|err| RestoreError::write_worktree_io(&index_path, "publish index", err))?;

        // When no unconsumed records remain, unlink the empty journal file.
        // An unlink failure warns on stderr without rolling back the completed
        // index publish or failing the command (I1041-11).
        if remaining_undo.is_empty() {
            let journal_file = crate::utils::index_tx::journal_path(&index_path);
            let unlink_result = if cfg!(debug_assertions)
                && std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
                && std::env::var("LIBRA_TEST_RESTORE_JOURNAL_UNLINK_FAIL").is_ok_and(|v| v == "1")
            {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "LIBRA_TEST_RESTORE_JOURNAL_UNLINK_FAIL failpoint",
                ))
            } else {
                crate::utils::atomic_write::remove_file_allow_readonly(&journal_file)
            };
            if let Err(err) = unlink_result
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!(
                    "warning: resolve-undo journal was not removed ({}): {err}",
                    journal_file.display()
                );
            }
        }
    }
    drop(lock);

    let mut restored = Vec::new();
    for path in &all_matched {
        let path_str = path_to_utf8_typed(path)?;
        let ours = stage_payload(&index, path_str, 2)?;
        let theirs = stage_payload(&index, path_str, 3)?;
        let base = if diff3 {
            stage_payload(&index, path_str, 1)?
        } else {
            None
        };
        let eol = if [ours.as_deref(), theirs.as_deref(), base.as_deref()]
            .into_iter()
            .flatten()
            .any(|text| text.contains("\r\n"))
        {
            "\r\n"
        } else {
            "\n"
        };
        let content =
            build_conflict_markers(ours.as_deref(), theirs.as_deref(), base.as_deref(), eol);
        let executable = conflict_payload_is_executable(&index, path_str);
        write_worktree_blob_beneath(
            &workdir,
            &workdir_root,
            path,
            content.as_bytes(),
            executable,
        )?;
        restored.push(path.display().to_string());
    }
    Ok(restored)
}

fn parse_worktree_rel_components(
    path: &Path,
) -> Result<(Vec<std::ffi::OsString>, std::ffi::OsString), RestoreError> {
    use std::path::Component;

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => components.push(part.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RestoreError::write_worktree(format!(
                    "invalid non-relative worktree path '{}'",
                    path.display()
                )));
            }
        }
    }
    if components.is_empty()
        || components[0]
            .to_string_lossy()
            .eq_ignore_ascii_case(util::ROOT_DIR)
    {
        return Err(RestoreError::write_worktree(format!(
            "refusing to write protected metadata path '{}'",
            path.display()
        )));
    }
    let leaf = components.pop().ok_or_else(|| {
        RestoreError::write_worktree(format!("missing leaf component in '{}'", path.display()))
    })?;
    Ok((components, leaf))
}

fn preflight_conflict_merge_worktree(
    workdir_root: &fs::File,
    paths: &[PathBuf],
) -> Result<(), RestoreError> {
    for path in paths {
        let (parents, leaf) = parse_worktree_rel_components(path)?;
        let mut current_dir = crate::utils::beneath::open_beneath(workdir_root, Path::new("."))
            .map_err(|_| RestoreError::ReadWorktree)?;
        let mut missing_ancestor = false;
        for parent in &parents {
            match crate::utils::beneath::open_beneath(&current_dir, Path::new(parent)) {
                Ok(next_dir) => {
                    current_dir = next_dir;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    missing_ancestor = true;
                    break;
                }
                Err(_) => {
                    // Reject symlinked, non-directory, or unreadable ancestors fail-closed
                    // before mutating the index or resolve-undo journal.
                    return Err(RestoreError::write_worktree(format!(
                        "refusing to traverse non-directory or symlinked ancestor '{}' for '{}'",
                        parent.to_string_lossy(),
                        path.display()
                    )));
                }
            }
        }
        if missing_ancestor {
            continue;
        }
        let metadata = match crate::utils::beneath::lstat_beneath(&current_dir, Path::new(&leaf)) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(RestoreError::ReadWorktree),
        };
        if !metadata.is_dir || metadata.is_symlink {
            continue;
        }
        let leaf_dir = crate::utils::beneath::open_beneath(&current_dir, Path::new(&leaf))
            .map_err(|_| RestoreError::ReadWorktree)?;
        let mut entries =
            crate::utils::beneath::read_dir_fd(leaf_dir).map_err(|_| RestoreError::ReadWorktree)?;
        match entries.next() {
            Some(Ok(_)) => {
                return Err(RestoreError::NonEmptyWorktreeDirectory(
                    path.display().to_string(),
                ));
            }
            Some(Err(_)) => return Err(RestoreError::ReadWorktree),
            None => {}
        }
    }
    Ok(())
}

/// Atomically materialize a worktree regular file beneath `workdir_root` using
/// pinned, no-follow directory handles from the worktree root through every
/// parent component, so a symlinked parent can never be traversed to create
/// directories or overwrite files outside the worktree.
fn write_worktree_blob_beneath(
    workdir: &Path,
    workdir_root: &fs::File,
    rel_path: &Path,
    content: &[u8],
    executable: bool,
) -> Result<(), RestoreError> {
    let (parents, leaf) = parse_worktree_rel_components(rel_path)?;
    let smudged = crate::utils::worktree_conversion::smudge_worktree_bytes(
        workdir,
        rel_path,
        content.to_vec(),
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|err| {
        RestoreError::write_worktree_io(rel_path, "apply line-ending conversion", err)
    })?;
    let content = smudged.as_slice();

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd, RawFd},
                unix::ffi::OsStrExt,
            },
            sync::atomic::{AtomicU64, Ordering},
        };

        static RESTORE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        struct TempFileInDirGuard {
            dir_fd: RawFd,
            name: CString,
            armed: bool,
        }

        impl Drop for TempFileInDirGuard {
            fn drop(&mut self) {
                if self.armed {
                    // SAFETY: `dir_fd` remains open for the lifetime of this guard
                    // (declared after `current_dir`) and `name` is a valid CString.
                    unsafe {
                        libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                    }
                }
            }
        }

        let mut current_dir = crate::utils::beneath::open_beneath(workdir_root, Path::new("."))
            .map_err(|_| RestoreError::ReadWorktree)?;

        for parent in &parents {
            let c_parent = CString::new(parent.as_bytes()).map_err(|err| {
                RestoreError::write_worktree_io(
                    Path::new(parent),
                    "encode parent directory name",
                    err,
                )
            })?;
            // SAFETY: `current_dir` is a valid open directory fd and `c_parent` is a
            // single NUL-terminated component name. `mkdirat` does not follow symlinks.
            let mk_rc = unsafe { libc::mkdirat(current_dir.as_raw_fd(), c_parent.as_ptr(), 0o777) };
            if mk_rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(RestoreError::write_worktree_io(
                        Path::new(parent),
                        "create parent directory",
                        err,
                    ));
                }
            }
            // Pin the directory via no-follow beneath open: rejects symlinks and non-dirs.
            current_dir = crate::utils::beneath::open_beneath(&current_dir, Path::new(parent))
                .map_err(|err| {
                    RestoreError::write_worktree_io(Path::new(parent), "open parent directory", err)
                })?;
        }

        let c_leaf = CString::new(leaf.as_bytes()).map_err(|err| {
            RestoreError::write_worktree_io(rel_path, "encode leaf file name", err)
        })?;
        match crate::utils::beneath::lstat_beneath(&current_dir, Path::new(&leaf)) {
            Ok(meta) if meta.is_dir && !meta.is_symlink => {
                // SAFETY: `current_dir` is a verified pinned directory fd and `c_leaf`
                // is a single component name. `AT_REMOVEDIR` only removes empty directories.
                let rc = unsafe {
                    libc::unlinkat(current_dir.as_raw_fd(), c_leaf.as_ptr(), libc::AT_REMOVEDIR)
                };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::DirectoryNotEmpty {
                        return Err(RestoreError::NonEmptyWorktreeDirectory(
                            rel_path.display().to_string(),
                        ));
                    }
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(RestoreError::write_worktree_io(
                            rel_path,
                            "remove empty directory",
                            err,
                        ));
                    }
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(RestoreError::ReadWorktree),
        }

        let mode: libc::mode_t = if executable { 0o777 } else { 0o666 };
        let pid = std::process::id();
        let mut created: Option<(fs::File, CString)> = None;
        for _ in 0..64 {
            let seq = RESTORE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".libra-restore-tmp-{pid}-{seq}");
            let c_tmp = CString::new(tmp_name).map_err(|err| {
                RestoreError::write_worktree_io(rel_path, "encode temporary file name", err)
            })?;
            // SAFETY: `current_dir` is a verified pinned directory fd, `c_tmp` is a
            // valid single-component CString, and `O_CREAT | O_EXCL | O_NOFOLLOW`
            // creates a fresh regular file strictly inside `current_dir`.
            let raw_fd = unsafe {
                libc::openat(
                    current_dir.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    mode as libc::c_uint,
                )
            };
            if raw_fd >= 0 {
                // SAFETY: `raw_fd` is a newly opened exclusive file descriptor.
                let file = unsafe { fs::File::from_raw_fd(raw_fd) };
                created = Some((file, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(RestoreError::write_worktree_io(
                    rel_path,
                    "create temporary file",
                    err,
                ));
            }
        }
        let (mut tmp_file, c_tmp) = created.ok_or_else(|| {
            RestoreError::write_worktree_io(
                rel_path,
                "allocate temporary file",
                "too many name collisions",
            )
        })?;
        let mut guard = TempFileInDirGuard {
            dir_fd: current_dir.as_raw_fd(),
            name: c_tmp,
            armed: true,
        };
        tmp_file
            .write_all(content)
            .and_then(|()| tmp_file.flush())
            .map_err(|err| RestoreError::write_worktree_io(rel_path, "write", err))?;
        drop(tmp_file);

        // SAFETY: both `guard.name` and `c_leaf` are single-component CStrings
        // inside the same pinned directory fd `current_dir`. POSIX `renameat`
        // replaces a regular file or symlink leaf without following it.
        let rename_rc = unsafe {
            libc::renameat(
                current_dir.as_raw_fd(),
                guard.name.as_ptr(),
                current_dir.as_raw_fd(),
                c_leaf.as_ptr(),
            )
        };
        if rename_rc != 0 {
            let err = io::Error::last_os_error();
            return Err(RestoreError::write_worktree_io(rel_path, "publish", err));
        }
        guard.armed = false;
        Ok(())
    }

    #[cfg(windows)]
    {
        let _ = (workdir, executable);
        crate::utils::beneath::write_regular_file_atomic_beneath_windows(
            workdir_root,
            &parents,
            &leaf,
            content,
        )
        .map_err(|err| {
            if err.kind() == io::ErrorKind::DirectoryNotEmpty {
                RestoreError::NonEmptyWorktreeDirectory(rel_path.display().to_string())
            } else {
                RestoreError::write_worktree_io(rel_path, "write", err)
            }
        })
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (workdir, workdir_root, parents, leaf, content, executable);
        Err(RestoreError::write_worktree_io(
            rel_path,
            "write",
            "unsupported platform",
        ))
    }
}

/// Load the blob content for a conflict stage, rendered for inclusion in a
/// conflict marker (UTF-8 text, or a `[binary content, N bytes]` placeholder —
/// matching `libra merge`'s `conflict_payload`). `None` when the stage is absent
/// (e.g. an add/add conflict has no base; a modify/delete conflict lacks a side).
fn stage_payload(index: &Index, path: &str, stage: u8) -> Result<Option<String>, RestoreError> {
    let Some(hash) = stage_blob(index, path, stage) else {
        return Ok(None);
    };
    let blob = load_object::<Blob>(&hash).map_err(|_| RestoreError::ReadObject)?;
    let rendered = match std::str::from_utf8(&blob.data) {
        Ok(text) => text.to_string(),
        Err(_) => format!("[binary content, {} bytes]", blob.data.len()),
    };
    Ok(Some(rendered))
}

/// Build conflict-marker content from the present stages: a single `<<<<<<<
/// ours` block, `=======`, a single `>>>>>>> theirs` block, with an optional
/// `||||||| base` block for `diff3`. A missing ours/theirs side is rendered as
/// `(deleted)`. This is an independent whole-file rebuild from the index stages
/// (one `ours` block / one `theirs` block, not Git's line-level 3-way hunks —
/// and unlike `libra merge`/`cherry-pick`, which now emit line-level hunks for
/// both-modified text conflicts), with the generic `ours`/`theirs`
/// rather than merge's `HEAD` / commit-abbrev — the index stages do not carry the
/// original commit names. (If the labels are ever unified, update both sites.)
fn push_marker_payload(out: &mut String, text: &str, eol: &str) {
    out.push_str(text);
    if !text.is_empty() && !text.ends_with('\n') {
        out.push_str(eol);
    }
}

fn build_conflict_markers(
    ours: Option<&str>,
    theirs: Option<&str>,
    base: Option<&str>,
    eol: &str,
) -> String {
    let mut out = String::new();
    match ours {
        Some(text) => {
            out.push_str(&format!("<<<<<<< ours{eol}"));
            push_marker_payload(&mut out, text, eol);
        }
        None => out.push_str(&format!("<<<<<<< ours (deleted){eol}")),
    }
    if let Some(base_text) = base {
        out.push_str(&format!("||||||| base{eol}"));
        push_marker_payload(&mut out, base_text, eol);
    }
    out.push_str(&format!("======={eol}"));
    match theirs {
        Some(text) => {
            push_marker_payload(&mut out, text, eol);
            out.push_str(&format!(">>>>>>> theirs{eol}"));
        }
        None => out.push_str(&format!(">>>>>>> theirs (deleted){eol}")),
    }
    out
}

#[cfg(unix)]
static RESTORE_PINNED_TMP_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Pinned parent directory handle and validated leaf name returned by
/// [`prepare_worktree_ancestors_for_write`]. Every subsequent worktree
/// publication step (`openat`, `renameat`, `symlinkat`, `mkdirat`, `unlinkat`,
/// `fstatat`) operates directly on `parent_fd` so a concurrent parent-symlink
/// swap after ancestor validation cannot redirect writes outside the worktree.
#[cfg(unix)]
struct PinnedRestoreParent {
    parent_fd: std::os::fd::OwnedFd,
    leaf_c: std::ffi::CString,
}

#[cfg(not(unix))]
struct PinnedRestoreParent;

#[cfg(unix)]
fn unix_fstatat_nofollow(
    dir_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir_fd` is a valid pinned directory fd, `name` is a single
    // NUL-terminated component, and `st` points to writable `libc::stat` memory.
    let rc = unsafe {
        libc::fstatat(
            dir_fd,
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
struct PinnedWorktreeFileWriter<'a> {
    parent_fd: std::os::fd::BorrowedFd<'a>,
    leaf_c: &'a std::ffi::CStr,
    tmp_name: std::ffi::CString,
    file: Option<fs::File>,
    armed: bool,
}

#[cfg(unix)]
impl<'a> PinnedWorktreeFileWriter<'a> {
    fn create(parent: &'a PinnedRestoreParent, executable: bool) -> io::Result<Self> {
        use std::{
            ffi::CString,
            os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
            sync::atomic::Ordering,
        };

        let mode: libc::mode_t = if executable { 0o777 } else { 0o666 };
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = RESTORE_PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = CString::new(format!(".libra-restore-tmp-{pid}-{seq}"))
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
            // SAFETY: `parent.parent_fd` is a pinned no-follow directory fd and
            // `tmp_name` is a single entry name. `O_CREAT | O_EXCL | O_NOFOLLOW`
            // creates a fresh regular file strictly inside `parent.parent_fd`,
            // honoring the process umask just like Git's `create_file`.
            let raw_fd = unsafe {
                libc::openat(
                    parent.parent_fd.as_raw_fd(),
                    tmp_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    mode as libc::c_uint,
                )
            };
            if raw_fd >= 0 {
                // SAFETY: `raw_fd` is a newly created exclusive descriptor.
                let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                return Ok(Self {
                    parent_fd: parent.parent_fd.as_fd(),
                    leaf_c: parent.leaf_c.as_c_str(),
                    tmp_name,
                    file: Some(fs::File::from(owned)),
                    armed: true,
                });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique restore temp file",
        ))
    }

    fn metadata(&self) -> io::Result<fs::Metadata> {
        self.file
            .as_ref()
            .expect("pinned worktree writer is open")
            .metadata()
    }

    fn finish(mut self) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let mut file = self.file.take().expect("pinned worktree writer is open");
        file.flush()?;
        if crate::utils::atomic_write::sync_data_enabled() {
            file.sync_data()?;
        }
        drop(file);

        // SAFETY: `self.parent_fd` is a pinned no-follow directory fd and both
        // `self.tmp_name` and `self.leaf_c` are single NUL-terminated component
        // names. `renameat` atomically replaces a regular file or symlink leaf
        // without following it.
        let rc = unsafe {
            libc::renameat(
                self.parent_fd.as_raw_fd(),
                self.tmp_name.as_ptr(),
                self.parent_fd.as_raw_fd(),
                self.leaf_c.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        self.armed = false;
        Ok(())
    }
}

#[cfg(unix)]
impl Write for PinnedWorktreeFileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file
            .as_mut()
            .expect("pinned worktree writer is open")
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file
            .as_mut()
            .expect("pinned worktree writer is open")
            .flush()
    }
}

#[cfg(unix)]
impl Drop for PinnedWorktreeFileWriter<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        let _ = self.file.take();
        if self.armed {
            // SAFETY: `self.parent_fd` is guaranteed alive by `'a` and
            // `self.tmp_name` is a single component inside that directory.
            unsafe {
                libc::unlinkat(self.parent_fd.as_raw_fd(), self.tmp_name.as_ptr(), 0);
            }
        }
    }
}

/// Create a private `0o600` temporary staging file under `.libra/tmp` (with
/// `0o700` directory mode on Unix) for external LFS downloads, so
/// `LFSClient::download_object` never writes through a worktree path that could
/// be swapped to a symlink while network I/O is in flight.
fn create_private_lfs_download_tempfile() -> io::Result<tempfile::TempPath> {
    let base_dir = match util::try_get_storage_path(None) {
        Ok(storage_dir) => {
            let tmp_dir = storage_dir.join("tmp");
            #[cfg(unix)]
            {
                use std::os::{
                    fd::AsRawFd,
                    unix::fs::{DirBuilderExt, OpenOptionsExt},
                };
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&tmp_dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
                let dir = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                    .open(&tmp_dir)?;
                // SAFETY: `dir` is a valid pinned no-follow directory descriptor.
                let rc = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
                if rc != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(&tmp_dir)?;
            }
            tmp_dir
        }
        Err(_) => std::env::temp_dir(),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix("libra-lfs-restore-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }
    Ok(builder.tempfile_in(&base_dir)?.into_temp_path())
}

#[cfg(unix)]
fn open_downloaded_temp_regular_file(path: &Path) -> io::Result<fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "downloaded LFS temp file is not a regular file",
        ));
    }
    // SAFETY: `file` is a valid open regular-file descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK != 0 {
        // SAFETY: clearing `O_NONBLOCK` on a verified regular-file descriptor.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

#[cfg(unix)]
struct RestoreRegularWriteTarget<'a> {
    parent: &'a PinnedRestoreParent,
    path_wd: &'a Path,
    #[cfg(test)]
    path_abs: &'a Path,
}

#[cfg(not(unix))]
struct RestoreRegularWriteTarget<'a> {
    path_wd: &'a Path,
    path_abs: &'a Path,
}

fn write_restore_regular_bytes(
    target: &RestoreRegularWriteTarget<'_>,
    bytes: &[u8],
    executable: bool,
    expected_hash: ObjectHash,
) -> Result<Option<fs::Metadata>, RestoreError> {
    #[cfg(unix)]
    {
        let mut writer = PinnedWorktreeFileWriter::create(target.parent, executable)
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "create", err))?;
        writer
            .write_all(bytes)
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "flush", err))?;
        let snapshot = writer.metadata().ok();
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "publish", err))?;
        #[cfg(test)]
        run_restore_race_hook("published", target.path_abs);
        Ok(snapshot.and_then(|before| {
            stable_published_snapshot_pinned(&before, target.parent, expected_hash)
        }))
    }
    #[cfg(not(unix))]
    {
        let mut writer = WorktreeFileWriter::create(target.path_abs, executable)
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "create", err))?;
        writer
            .write_all(bytes)
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "write", err))?;
        writer
            .flush()
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "flush", err))?;
        let snapshot = fs::symlink_metadata(writer.temp_path()).ok();
        writer
            .finish()
            .map_err(|err| RestoreError::write_worktree_io(target.path_wd, "publish", err))?;
        #[cfg(test)]
        run_restore_race_hook("published", target.path_abs);
        Ok(snapshot
            .and_then(|before| stable_published_snapshot(&before, target.path_abs, expected_hash)))
    }
}

async fn restore_target_to_file_typed(
    target: RestoreTarget,
    path: &Path,
    destination_root: Option<&Path>,
    force: bool,
) -> Result<Option<fs::Metadata>, RestoreError> {
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
        && std::env::var("LIBRA_TEST_RESTORE_FAIL_PATH").is_ok_and(|target_path| {
            util::path_to_string(path).replace('\\', "/") == target_path.replace('\\', "/")
        })
    {
        return Err(RestoreError::write_worktree_io(
            path,
            "write",
            "LIBRA_TEST_RESTORE_FAIL_PATH failpoint",
        ));
    }

    let workdir = match destination_root {
        Some(root) => root.to_path_buf(),
        None => util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?,
    };
    libra_core::utils::path_ntfs::guard_single_worktree_path(&workdir, &util::path_to_string(path))
        .await
        .map_err(ntfs_guard_error)?;
    #[cfg(any(test, not(unix)))]
    let path_abs = restore_absolute_path(path, destination_root);

    // Ensure every leading ancestor is a real directory without ever traversing
    // a symbolic link (`CSR-14`), and retain the pinned parent directory handle
    // across all subsequent publication operations. Under `--force`, replace
    // blocking regular files (`CSR-29`) or leading directory symlinks (`CSR-14`)
    // without touching any symlink target.
    enum PreparedRegularPayload {
        Lfs {
            oid: String,
            size: u64,
        },
        Blob {
            content: Vec<u8>,
            expected_disk_hash: ObjectHash,
        },
    }

    #[cfg(unix)]
    let pinned = prepare_worktree_ancestors_for_write(&workdir, path, force)?;
    #[cfg(not(unix))]
    prepare_worktree_ancestors_for_write(&workdir, path, force)?;
    let prepared_regular = if matches!(target.mode, Some(TreeItemMode::Commit | TreeItemMode::Link))
    {
        None
    } else {
        let blob = load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?;
        if let Some((oid, size)) = lfs::parse_pointer_data(&blob.data) {
            Some(PreparedRegularPayload::Lfs { oid, size })
        } else {
            let (content, expected_disk_hash) =
                prepare_restore_content(&workdir, path, blob.data, target.hash)?;
            Some(PreparedRegularPayload::Blob {
                content,
                expected_disk_hash,
            })
        }
    };
    #[cfg(test)]
    run_restore_race_hook("after-ancestor-prepare", &path_abs);

    if matches!(target.mode, Some(TreeItemMode::Commit)) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            match unix_fstatat_nofollow(pinned.parent_fd.as_raw_fd(), &pinned.leaf_c) {
                Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
                    return Ok(None);
                }
                Ok(_) => {
                    // SAFETY: `pinned.parent_fd` is a pinned no-follow directory fd
                    // and `pinned.leaf_c` is a single component name.
                    let rc = unsafe {
                        libc::unlinkat(pinned.parent_fd.as_raw_fd(), pinned.leaf_c.as_ptr(), 0)
                    };
                    if rc != 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::NotFound {
                            return Err(RestoreError::write_worktree_io(
                                path,
                                "remove blocking path",
                                err,
                            ));
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(RestoreError::ReadWorktree),
            }
            // SAFETY: `pinned.parent_fd` is a pinned no-follow directory fd and
            // `pinned.leaf_c` is a single component name.
            let mk_rc = unsafe {
                libc::mkdirat(pinned.parent_fd.as_raw_fd(), pinned.leaf_c.as_ptr(), 0o777)
            };
            if mk_rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    let st = unix_fstatat_nofollow(pinned.parent_fd.as_raw_fd(), &pinned.leaf_c)
                        .map_err(|stat_err| {
                            RestoreError::write_worktree_io(
                                path,
                                "stat gitlink directory",
                                stat_err,
                            )
                        })?;
                    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                        return Err(RestoreError::write_worktree(format!(
                            "gitlink target '{}' exists as a non-directory",
                            path.display()
                        )));
                    }
                } else {
                    return Err(RestoreError::write_worktree_io(
                        path,
                        "create gitlink directory",
                        err,
                    ));
                }
            }
            return Ok(None);
        }

        #[cfg(not(unix))]
        {
            match fs::symlink_metadata(&path_abs) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    return Ok(None);
                }
                Ok(_) => crate::utils::worktree_blob::remove_worktree_entry(&path_abs).map_err(
                    |err| RestoreError::write_worktree_io(path, "remove blocking path", err),
                )?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(RestoreError::ReadWorktree),
            }
            fs::create_dir_all(&path_abs).map_err(|err| {
                RestoreError::write_worktree_io(path, "create gitlink directory", err)
            })?;
            return Ok(None);
        }
    }

    let link_blob = if matches!(target.mode, Some(TreeItemMode::Link)) {
        Some(load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?)
    } else {
        None
    };

    #[cfg(unix)]
    remove_existing_directory_for_restore_pinned(&pinned, path, force)?;
    #[cfg(not(unix))]
    remove_existing_directory_for_restore(&workdir, path, force)?;

    #[cfg(unix)]
    let regular_write_target = RestoreRegularWriteTarget {
        parent: &pinned,
        path_wd: path,
        #[cfg(test)]
        path_abs: &path_abs,
    };
    #[cfg(not(unix))]
    let regular_write_target = RestoreRegularWriteTarget {
        path_wd: path,
        path_abs: &path_abs,
    };

    if let Some(blob) = link_blob {
        let symlinks_enabled = crate::internal::config::core_symlinks()
            .await
            .map_err(|error| {
                RestoreError::Storage(format!("failed to read core.symlinks: {error}"))
            })?;
        if symlinks_enabled {
            #[cfg(unix)]
            write_restore_symlink_pinned(&pinned, path, &blob.data)?;
            #[cfg(not(unix))]
            write_restore_symlink(&path_abs, &blob.data)?;
            return Ok(None);
        }
        // `core.symlinks=false` (the Windows default, also honored on Unix):
        // materialize the link target bytes as a regular worktree file, matching Git.
        return write_restore_regular_bytes(&regular_write_target, &blob.data, false, target.hash);
    }

    let executable = matches!(target.mode, Some(TreeItemMode::BlobExecutable));

    match prepared_regular.ok_or(RestoreError::ReadObject)? {
        PreparedRegularPayload::Lfs { oid, size } => {
            let lfs_obj_path = lfs::lfs_object_path(&oid);
            if lfs_obj_path.exists() {
                let mut source = fs::File::open(&lfs_obj_path).map_err(|err| {
                    RestoreError::write_worktree_io(&lfs_obj_path, "open LFS object", err)
                })?;
                #[cfg(unix)]
                {
                    let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)
                        .map_err(|err| RestoreError::write_worktree_io(path, "create", err))?;
                    io::copy(&mut source, &mut writer)
                        .map_err(|err| RestoreError::write_worktree_io(path, "write", err))?;
                    writer
                        .finish()
                        .map_err(|err| RestoreError::write_worktree_io(path, "publish", err))?;
                }
                #[cfg(not(unix))]
                {
                    let mut writer = WorktreeFileWriter::create(&path_abs, executable)
                        .map_err(|err| RestoreError::write_worktree_io(path, "create", err))?;
                    io::copy(&mut source, &mut writer)
                        .map_err(|err| RestoreError::write_worktree_io(path, "write", err))?;
                    writer
                        .finish()
                        .map_err(|err| RestoreError::write_worktree_io(path, "publish", err))?;
                }
            } else {
                let tmp_download = create_private_lfs_download_tempfile().map_err(|err| {
                    RestoreError::write_worktree_io(path, "create LFS temp file", err)
                })?;
                let tmp_download_path: &Path = tmp_download.as_ref();
                LFSClient::get()
                    .await
                    .map_err(|_| RestoreError::LfsDownload)?
                    .download_object(&oid, size, tmp_download_path, None)
                    .await
                    .map_err(|_| RestoreError::LfsDownload)?;
                #[cfg(unix)]
                {
                    let mut source =
                        open_downloaded_temp_regular_file(tmp_download_path).map_err(|err| {
                            RestoreError::write_worktree_io(path, "open downloaded LFS file", err)
                        })?;
                    let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)
                        .map_err(|err| RestoreError::write_worktree_io(path, "create", err))?;
                    io::copy(&mut source, &mut writer)
                        .map_err(|err| RestoreError::write_worktree_io(path, "write", err))?;
                    writer
                        .finish()
                        .map_err(|err| RestoreError::write_worktree_io(path, "publish", err))?;
                }
                #[cfg(not(unix))]
                {
                    let mut source = fs::File::open(tmp_download_path).map_err(|err| {
                        RestoreError::write_worktree_io(path, "open downloaded LFS file", err)
                    })?;
                    let mut writer = WorktreeFileWriter::create(&path_abs, executable)
                        .map_err(|err| RestoreError::write_worktree_io(path, "create", err))?;
                    io::copy(&mut source, &mut writer)
                        .map_err(|err| RestoreError::write_worktree_io(path, "write", err))?;
                    writer
                        .finish()
                        .map_err(|err| RestoreError::write_worktree_io(path, "publish", err))?;
                }
            }
            // LFS payloads are external to the Git blob and must be re-hashed
            // against the pointer before their worktree stat can be trusted.
        }
        PreparedRegularPayload::Blob {
            content,
            expected_disk_hash,
        } => {
            return write_restore_regular_bytes(
                &regular_write_target,
                &content,
                executable,
                expected_disk_hash,
            );
        }
    }

    Ok(None)
}

/// Verify the published bytes via the pinned parent directory descriptor,
/// returning the snapshot taken BEFORE that read.
/// Rename may change ctime, so publication metadata alone cannot prove content
/// identity. restore_index_entry re-stats against this pre-read snapshot and
/// smudges any concurrent change rather than pairing new stat with an old hash.
#[cfg(unix)]
fn stable_published_snapshot_pinned(
    before: &fs::Metadata,
    pinned: &PinnedRestoreParent,
    expected: ObjectHash,
) -> Option<fs::Metadata> {
    use std::{
        io::Read,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::fs::MetadataExt,
        },
    };

    // SAFETY: `pinned.parent_fd` is a pinned no-follow directory fd and
    // `pinned.leaf_c` is a single NUL-terminated entry name.
    let raw_fd = unsafe {
        libc::openat(
            pinned.parent_fd.as_raw_fd(),
            pinned.leaf_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return None;
    }
    // SAFETY: `raw_fd` is a freshly opened descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let file = fs::File::from(owned);
    let after = file.metadata().ok()?;
    if !after.file_type().is_file() {
        return None;
    }
    if before.len() != after.len()
        || before.modified().ok()? != after.modified().ok()?
        || before.dev() != after.dev()
        || before.ino() != after.ino()
    {
        return None;
    }
    let len = after.len();
    if len > u64::from(u32::MAX) {
        return None;
    }
    // Clear `O_NONBLOCK` now that the descriptor is verified to be a regular file.
    // SAFETY: `file` is a valid open regular-file descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return None;
    }
    if flags & libc::O_NONBLOCK != 0 {
        // SAFETY: clearing `O_NONBLOCK` on a valid open regular-file descriptor.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return None;
        }
    }

    let mut reader = io::BufReader::new(file).take(len);
    let mut hasher =
        git_internal::utils::HashAlgorithm::new_for_kind(git_internal::hash::get_hash_kind());
    hasher.update(b"blob ");
    hasher.update(len.to_string().as_bytes());
    hasher.update(b"\0");
    let mut buffer = [0_u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    if total != len {
        return None;
    }
    if reader.into_inner().into_inner().metadata().ok()?.len() != len {
        return None;
    }
    let hash =
        ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &hasher.finalize())
            .ok()?;
    if hash != expected {
        return None;
    }
    Some(after)
}

/// Verify the published bytes, returning the snapshot taken BEFORE that read.
/// Rename may change ctime, so publication metadata alone cannot prove content
/// identity. restore_index_entry re-stats against this pre-read snapshot and
/// smudges any concurrent change rather than pairing new stat with an old hash.
#[cfg(not(unix))]
fn stable_published_snapshot(
    before: &fs::Metadata,
    path: &Path,
    expected: ObjectHash,
) -> Option<fs::Metadata> {
    let after = fs::symlink_metadata(path).ok()?;
    if before.len() != after.len() || before.modified().ok()? != after.modified().ok()? {
        return None;
    }
    let (hash, _) =
        crate::command::stream_file_blob_hash_bounded(path, u64::from(u32::MAX)).ok()?;
    if hash != Some(expected) {
        return None;
    }
    Some(after)
}

/// Refuse now exactly what a `restore --source <commit> --staged --worktree .`
/// would refuse later — without writing anything.
///
/// `merge`'s fast-forward path restores AFTER moving the ref (a deliberate
/// ordering: the updated pointers are what the restore reads). A refusal raised
/// by the restore itself would therefore leave the ref ahead of the index and
/// working tree. Running the same preflight before the ref moves keeps the
/// fast-forward all-or-nothing — most visibly for a materialized submodule
/// directory the target tree no longer declares (ADR-MG-01), which restore
/// refuses to replace when it is non-empty.
pub(crate) async fn preflight_worktree_restore_to_commit(
    commit: &ObjectHash,
) -> Result<(), RestoreError> {
    let empty_preserve = HashSet::new();
    preflight_worktree_restore_to_commit_with_options(commit, false, &empty_preserve).await
}

pub(crate) async fn preflight_worktree_restore_to_commit_with_options(
    commit: &ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<(), RestoreError> {
    let tree_id = load_object::<Commit>(commit)
        .map_err(|_| RestoreError::ReadObject)?
        .tree_id;
    let target_blobs: Vec<(PathBuf, RestoreTarget)> = load_object::<Tree>(&tree_id)
        .map_err(|_| RestoreError::ReadObject)?
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, hash, mode)| (path, RestoreTarget::new(hash, Some(mode))))
        .collect();
    let sparse_rules = load_sparse_rules_for_restore().await?;
    let (worktree_targets, out_of_cone_paths) =
        partition_restore_targets_for_sparse(&target_blobs, sparse_rules.as_ref(), preserve_paths);
    let worktree_paths: Vec<String> = worktree_targets
        .iter()
        .map(|(path, _)| util::path_to_string(path))
        .collect();
    let workdir = util::working_dir();
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &worktree_paths)
        .await
        .map_err(ntfs_guard_error)?;
    let target_map = preprocess_blobs(&worktree_targets);
    let index = Index::load(path::index()).map_err(|_| RestoreError::ReadIndex)?;
    let pathspecs = compile_restore_pathspecs(&[util::working_dir_string()]).await?;
    let mut allowed_unmatched = out_of_cone_paths;
    if force {
        allowed_unmatched.extend(collect_unmerged_paths(&index));
    }
    if target_blobs.is_empty()
        && index.tracked_entries(0).is_empty()
        && allowed_unmatched.is_empty()
    {
        return Ok(());
    }
    let mut file_paths =
        collect_restore_worktree_paths(&pathspecs, &target_map, &index, &allowed_unmatched)?;
    if force {
        let mut seen: HashSet<PathBuf> = file_paths.iter().cloned().collect();
        for unmerged in filter_paths(&collect_unmerged_paths(&index), &pathspecs) {
            if seen.insert(unmerged.clone()) {
                file_paths.push(unmerged);
            }
        }
        file_paths.sort();
    }
    preflight_worktree_directory_transitions(
        &file_paths,
        &target_map,
        &index,
        false,
        None,
        force,
        preserve_paths,
    )
}

fn preflight_worktree_directory_transitions(
    paths: &[PathBuf],
    targets: &HashMap<PathBuf, RestoreTarget>,
    index: &Index,
    overlay: bool,
    destination_root: Option<&Path>,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<(), RestoreError> {
    let workdir = match destination_root {
        Some(root) => root.to_path_buf(),
        None => util::try_working_dir().map_err(|_| RestoreError::ReadWorktree)?,
    };

    let mut planned_deletions: HashSet<PathBuf> = HashSet::new();
    if !overlay {
        for path in paths {
            if preserve_paths.contains(path) || targets.contains_key(path) {
                continue;
            }
            let path_key = index_key_typed(path)?;
            let tracked = index.tracked(&path_key, 0)
                || (force && (1u8..=3).any(|stage| index.tracked(&path_key, stage)));
            if tracked {
                planned_deletions.insert(path.clone());
            }
        }
    }

    for path in paths {
        if preserve_paths.contains(path) {
            continue;
        }
        match inspect_worktree_ancestors(&workdir, path)? {
            AncestorCheck::AllDirs => {}
            AncestorCheck::Missing => continue,
            AncestorCheck::NonDir(blocking) => {
                // Deleting a tracked entry beneath a non-directory is a no-op
                // (`CSR-11`/`CSR-13`); under `--force`, Phase 2 unlinks the
                // blocking file (`CSR-29`); under normal D/F transition, if
                // Phase 1 deletes the blocking tracked file (`CSR-20`), Phase 2
                // can safely materialize the new subtree.
                if force || !targets.contains_key(path) || planned_deletions.contains(&blocking) {
                    continue;
                }
                return Err(RestoreError::write_worktree(format!(
                    "refusing to write '{}' beneath non-directory '{}'",
                    path.display(),
                    blocking.display()
                )));
            }
            AncestorCheck::Symlink(blocking) => {
                // Never follow a leading symlink (`CSR-11`/`CSR-14`). Under
                // `--force`, Phase 1 skips deletions through symlinks and
                // Phase 2 unlinks the symlink without touching its target.
                if force || !targets.contains_key(path) || planned_deletions.contains(&blocking) {
                    continue;
                }
                return Err(RestoreError::write_worktree(format!(
                    "refusing to traverse symlink '{}' while writing '{}'",
                    blocking.display(),
                    path.display()
                )));
            }
        }

        let absolute = restore_absolute_path(path, destination_root);
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(RestoreError::ReadWorktree),
        };
        let is_directory = metadata.is_dir() && !metadata.file_type().is_symlink();
        let target_is_gitlink = targets
            .get(path)
            .is_some_and(|target| matches!(target.mode, Some(TreeItemMode::Commit)));
        let path_key = index_key_typed(path)?;
        let index_is_gitlink = index
            .get(&path_key, 0)
            .is_some_and(|entry| entry.mode & 0o170000 == 0o160000);
        // Either direction across a submodule path: materializing a pointer
        // here, or replacing/dropping one the index already records. `--overlay`
        // only suppresses DELETION of paths the source omits — a source-present
        // replacement still writes, so it stays guarded.
        if target_is_gitlink || (index_is_gitlink && (targets.contains_key(path) || !overlay)) {
            ensure_submodule_path_is_replaceable(path, &metadata, index)?;
        }
        if target_is_gitlink {
            continue;
        }
        if !is_directory {
            continue;
        }
        let will_replace = targets.contains_key(path) || (!overlay && index.tracked(&path_key, 0));
        if will_replace
            && fs::read_dir(&absolute)
                .map_err(|_| RestoreError::ReadWorktree)?
                .next()
                .is_some()
        {
            // Submodule directories remain protected even under `--force`.
            if !index_is_gitlink
                && (force
                    || directory_only_contains_planned_deletions(
                        &workdir,
                        path,
                        &planned_deletions,
                    )?)
            {
                continue;
            }
            return Err(RestoreError::NonEmptyWorktreeDirectory(
                path.display().to_string(),
            ));
        }
    }
    Ok(())
}

/// Refuse a transition that would delete or overwrite something Libra did not
/// write at a `160000` submodule path (ADR-MG-01). Two directions, one rule:
///
/// * **materializing** a pointer replaces the path with a DIRECTORY
///   placeholder, deleting a plain file or symlink sitting exactly there; and
/// * **dropping or replacing** a pointer the index already records would remove
///   or overwrite whatever the user has at that path.
///
/// Only content Libra can put back is replaceable: an ordinary tracked BLOB
/// (recoverable from the object store), or a directory it may own — an empty
/// placeholder is removable, and a non-empty one is caught by the
/// `NonEmptyWorktreeDirectory` rule further down. Everything else is the
/// user's.
fn ensure_submodule_path_is_replaceable(
    path: &Path,
    metadata: &fs::Metadata,
    index: &Index,
) -> Result<(), RestoreError> {
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        return Ok(());
    }
    let path_key = index_key_typed(path)?;
    let recoverable = index
        .get(&path_key, 0)
        .is_some_and(|entry| entry.mode & 0o170000 != 0o160000);
    if recoverable {
        return Ok(());
    }
    Err(RestoreError::SubmodulePathNotOwned(
        path.display().to_string(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AncestorCheck {
    /// Every parent component exists as a real (non-symlink) directory.
    AllDirs,
    /// Some parent component does not exist yet (and earlier parents are real directories).
    Missing,
    /// The given relative ancestor component is a symbolic link (`CSR-11`, `CSR-14`).
    Symlink(PathBuf),
    /// The given relative ancestor component is a non-directory entry (`CSR-13`, `CSR-29`).
    NonDir(PathBuf),
}

fn inspect_worktree_ancestors(
    workdir: &Path,
    rel_path: &Path,
) -> Result<AncestorCheck, RestoreError> {
    let (parents, _leaf) = parse_worktree_rel_components(rel_path)?;
    let mut abs_cursor = workdir.to_path_buf();
    let mut rel_cursor = PathBuf::new();
    for parent in parents {
        abs_cursor.push(&parent);
        rel_cursor.push(&parent);
        match fs::symlink_metadata(&abs_cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Ok(AncestorCheck::Symlink(rel_cursor));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(AncestorCheck::NonDir(rel_cursor)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(AncestorCheck::Missing);
            }
            Err(_) => return Err(RestoreError::ReadWorktree),
        }
    }
    Ok(AncestorCheck::AllDirs)
}

/// Ensure every leading directory component of `rel_path` beneath `workdir` is
/// a real directory without ever following a symbolic link (`CSR-14`, `CSR-29`),
/// returning a pinned handle to the leaf's parent directory on Unix so all
/// subsequent writes operate descriptor-relative without TOCTOU races.
///
/// When `force` is `true`, a blocking symbolic link or regular file at a
/// leading component is unlinked (never touching a symlink's target) and
/// replaced by a real directory. When `force` is `false`, any leading symbolic
/// link or non-directory component fails closed with `WriteWorktree`.
fn prepare_worktree_ancestors_for_write(
    workdir: &Path,
    rel_path: &Path,
    force: bool,
) -> Result<PinnedRestoreParent, RestoreError> {
    let (parents, leaf) = parse_worktree_rel_components(rel_path)?;

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        let root_file =
            crate::utils::beneath::open_root(workdir).map_err(|_| RestoreError::ReadWorktree)?;
        let mut current_dir: OwnedFd = root_file.into();
        for parent in &parents {
            let c_parent = CString::new(parent.as_bytes()).map_err(|err| {
                RestoreError::write_worktree_io(rel_path, "encode parent directory name", err)
            })?;
            match unix_fstatat_nofollow(current_dir.as_raw_fd(), &c_parent) {
                Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {}
                Ok(_) if force => {
                    // Unlink the blocking symlink or regular file itself without
                    // ever touching a symlink target (`CSR-14`, `CSR-29`).
                    // SAFETY: `current_dir` is a valid pinned directory fd and
                    // `c_parent` is a single NUL-terminated entry name.
                    let rc =
                        unsafe { libc::unlinkat(current_dir.as_raw_fd(), c_parent.as_ptr(), 0) };
                    if rc != 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::NotFound {
                            return Err(RestoreError::write_worktree_io(
                                Path::new(parent),
                                "unlink blocking entry",
                                err,
                            ));
                        }
                    }
                    // SAFETY: same pinned directory fd and single entry name.
                    let mk =
                        unsafe { libc::mkdirat(current_dir.as_raw_fd(), c_parent.as_ptr(), 0o777) };
                    if mk != 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::AlreadyExists {
                            return Err(RestoreError::write_worktree_io(
                                Path::new(parent),
                                "create parent directory",
                                err,
                            ));
                        }
                    }
                }
                Ok(_) => {
                    return Err(RestoreError::write_worktree(format!(
                        "refusing to traverse non-directory or symlink parent '{}' while writing '{}'",
                        parent.to_string_lossy(),
                        rel_path.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // SAFETY: `current_dir` is a valid pinned directory fd and
                    // `c_parent` is a single NUL-terminated entry name.
                    let mk =
                        unsafe { libc::mkdirat(current_dir.as_raw_fd(), c_parent.as_ptr(), 0o777) };
                    if mk != 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::AlreadyExists {
                            return Err(RestoreError::write_worktree_io(
                                Path::new(parent),
                                "create parent directory",
                                err,
                            ));
                        }
                    }
                }
                Err(_) => return Err(RestoreError::ReadWorktree),
            }
            // Pin the directory via no-follow `openat`: rejects symlinks and non-dirs.
            // SAFETY: `current_dir` is a pinned directory fd and `c_parent` is a
            // single NUL-terminated entry name.
            let next_raw = unsafe {
                libc::openat(
                    current_dir.as_raw_fd(),
                    c_parent.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                let err = io::Error::last_os_error();
                return Err(RestoreError::write_worktree_io(
                    Path::new(parent),
                    "open parent directory",
                    err,
                ));
            }
            // SAFETY: `next_raw` is a newly opened no-follow directory descriptor.
            current_dir = unsafe { OwnedFd::from_raw_fd(next_raw) };
        }
        let leaf_c = CString::new(leaf.as_bytes()).map_err(|err| {
            RestoreError::write_worktree_io(rel_path, "encode leaf file name", err)
        })?;
        Ok(PinnedRestoreParent {
            parent_fd: current_dir,
            leaf_c,
        })
    }

    #[cfg(not(unix))]
    {
        let _ = leaf;
        let mut cursor = workdir.to_path_buf();
        for parent in &parents {
            cursor.push(parent);
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) if force => {
                    crate::utils::worktree_blob::remove_worktree_entry(&cursor).map_err(|err| {
                        RestoreError::write_worktree_io(&cursor, "remove blocking entry", err)
                    })?;
                    fs::create_dir(&cursor).map_err(|err| {
                        RestoreError::write_worktree_io(&cursor, "create parent directory", err)
                    })?;
                }
                Ok(_) => {
                    return Err(RestoreError::write_worktree(format!(
                        "refusing to traverse non-directory or symlink parent '{}' while writing '{}'",
                        cursor.display(),
                        rel_path.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cursor).map_err(|err| {
                        RestoreError::write_worktree_io(&cursor, "create parent directory", err)
                    })?;
                }
                Err(_) => return Err(RestoreError::ReadWorktree),
            }
        }
        Ok(PinnedRestoreParent)
    }
}

/// Remove `rel_path` beneath `workdir` without ever traversing a symbolic link
/// in any leading directory component (`CSR-11`).
///
/// Returns `Ok(true)` if an entry was removed, or `Ok(false)` if the entry did
/// not exist or any leading component was missing, non-directory, or a
/// symbolic link (matching Git's `check_leading_path` + `unlink_entry`).
fn remove_worktree_path_nofollow(workdir: &Path, rel_path: &Path) -> Result<bool, RestoreError> {
    #[cfg(unix)]
    let (parents, leaf) = parse_worktree_rel_components(rel_path)?;
    #[cfg(not(unix))]
    let _ = parse_worktree_rel_components(rel_path)?;

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::{fd::AsRawFd, unix::ffi::OsStrExt},
        };

        let root_fd =
            crate::utils::beneath::open_root(workdir).map_err(|_| RestoreError::ReadWorktree)?;
        let mut current_dir = crate::utils::beneath::open_beneath(&root_fd, Path::new("."))
            .map_err(|_| RestoreError::ReadWorktree)?;
        for parent in &parents {
            match crate::utils::beneath::open_beneath(&current_dir, Path::new(parent)) {
                Ok(next_dir) => current_dir = next_dir,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) || error.raw_os_error() == Some(libc::ELOOP)
                        || crate::utils::beneath::is_beneath_reparse_or_escape_error(&error) =>
                {
                    return Ok(false);
                }
                Err(_) => return Err(RestoreError::ReadWorktree),
            }
        }
        let meta = match crate::utils::beneath::lstat_beneath(&current_dir, Path::new(&leaf)) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(RestoreError::ReadWorktree),
        };
        let c_leaf = CString::new(leaf.as_bytes()).map_err(|err| {
            RestoreError::write_worktree_io(rel_path, "encode leaf file name", err)
        })?;
        let flags = if meta.is_dir && !meta.is_symlink {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        // SAFETY: `current_dir` is a pinned no-follow directory fd and `c_leaf`
        // is a single NUL-terminated entry name with no path separators.
        let rc = unsafe { libc::unlinkat(current_dir.as_raw_fd(), c_leaf.as_ptr(), flags) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        Err(RestoreError::write_worktree_io(rel_path, "remove", err))
    }

    #[cfg(not(unix))]
    {
        match inspect_worktree_ancestors(workdir, rel_path)? {
            AncestorCheck::AllDirs => {}
            AncestorCheck::Missing | AncestorCheck::Symlink(_) | AncestorCheck::NonDir(_) => {
                return Ok(false);
            }
        }
        let abs = workdir.join(rel_path);
        let _metadata = match fs::symlink_metadata(&abs) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(RestoreError::ReadWorktree),
        };
        crate::utils::worktree_blob::remove_worktree_entry(&abs)
            .map_err(|err| RestoreError::write_worktree_io(rel_path, "remove", err))?;
        Ok(true)
    }
}

/// Remove an existing real directory occupying the target leaf strictly
/// relative to `pinned.parent_fd`, without ever dereferencing a swapped
/// ancestor symlink or any symlink inside the directory (`CSR-30`).
#[cfg(unix)]
fn remove_existing_directory_for_restore_pinned(
    pinned: &PinnedRestoreParent,
    rel_path: &Path,
    force: bool,
) -> Result<(), RestoreError> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };

    fn remove_dir_contents_fd(dir_fd: &fs::File, rel_path: &Path) -> Result<(), RestoreError> {
        let dup = dir_fd.try_clone().map_err(|_| RestoreError::ReadWorktree)?;
        let mut entries = Vec::new();
        for entry in
            crate::utils::beneath::read_dir_fd(dup).map_err(|_| RestoreError::ReadWorktree)?
        {
            let entry = entry.map_err(|_| RestoreError::ReadWorktree)?;
            entries.push(entry.name);
        }
        for name in entries {
            let entry_rel = rel_path.join(&name);
            let c_name = CString::new(name.as_bytes()).map_err(|err| {
                RestoreError::write_worktree_io(&entry_rel, "encode directory entry", err)
            })?;
            let st = match unix_fstatat_nofollow(dir_fd.as_raw_fd(), &c_name) {
                Ok(st) => st,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(RestoreError::ReadWorktree),
            };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                // SAFETY: `dir_fd` is a pinned directory fd and `c_name` is a single
                // entry name. `O_DIRECTORY | O_NOFOLLOW` never follows symlinks.
                let sub_raw = unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if sub_raw < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(RestoreError::write_worktree_io(
                        &entry_rel,
                        "open directory",
                        err,
                    ));
                }
                // SAFETY: `sub_raw` is a newly opened directory descriptor.
                let sub_dir = unsafe { fs::File::from_raw_fd(sub_raw) };
                remove_dir_contents_fd(&sub_dir, &entry_rel)?;
                drop(sub_dir);
                // SAFETY: `dir_fd` is a pinned directory fd and `c_name` is
                // a single NUL-terminated subdirectory name.
                let rc = unsafe {
                    libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR)
                };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(RestoreError::write_worktree_io(
                            &entry_rel,
                            "remove directory",
                            err,
                        ));
                    }
                }
            } else {
                // Unlink regular files and symlinks directly without
                // following any symlink target.
                // SAFETY: `dir_fd` is a pinned directory fd and `c_name` is
                // a single NUL-terminated entry name.
                let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::NotFound {
                        return Err(RestoreError::write_worktree_io(
                            &entry_rel,
                            "remove entry",
                            err,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    let st = match unix_fstatat_nofollow(pinned.parent_fd.as_raw_fd(), &pinned.leaf_c) {
        Ok(st) => st,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(RestoreError::ReadWorktree),
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Ok(());
    }
    if force {
        // SAFETY: `pinned.parent_fd` is a pinned directory fd and `pinned.leaf_c`
        // is a single entry name. `O_DIRECTORY | O_NOFOLLOW` never follows symlinks.
        let target_raw = unsafe {
            libc::openat(
                pinned.parent_fd.as_raw_fd(),
                pinned.leaf_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if target_raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(RestoreError::write_worktree_io(
                rel_path,
                "open directory",
                err,
            ));
        }
        // SAFETY: `target_raw` is a newly opened directory descriptor.
        let target_dir = unsafe { fs::File::from_raw_fd(target_raw) };
        remove_dir_contents_fd(&target_dir, rel_path)?;
        drop(target_dir);
    }
    // SAFETY: `pinned.parent_fd` is a pinned directory fd and `pinned.leaf_c` is
    // a single NUL-terminated directory name.
    let rc = unsafe {
        libc::unlinkat(
            pinned.parent_fd.as_raw_fd(),
            pinned.leaf_c.as_ptr(),
            libc::AT_REMOVEDIR,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(RestoreError::write_worktree_io(
                rel_path,
                "remove directory",
                err,
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn remove_existing_directory_for_restore(
    workdir: &Path,
    rel_path: &Path,
    force: bool,
) -> Result<(), RestoreError> {
    let abs = workdir.join(rel_path);
    match fs::symlink_metadata(&abs) {
        Ok(metadata)
            if (metadata.is_dir() && !metadata.file_type().is_symlink())
                || crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata) =>
        {
            if force && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata) {
                remove_dir_all_nofollow(workdir, rel_path)
            } else {
                fs::remove_dir(&abs).map_err(|err| {
                    RestoreError::write_worktree_io(rel_path, "remove directory", err)
                })
            }
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(RestoreError::ReadWorktree),
    }
}

/// Recursively delete a real worktree directory at `rel_path` without ever
/// following symbolic links inside it (`CSR-30`).
#[cfg(not(unix))]
fn remove_dir_all_nofollow(workdir: &Path, rel_path: &Path) -> Result<(), RestoreError> {
    fn remove_dir_recursive_nofollow(dir: &Path) -> Result<(), RestoreError> {
        for entry in fs::read_dir(dir).map_err(|_| RestoreError::ReadWorktree)? {
            let entry = entry.map_err(|_| RestoreError::ReadWorktree)?;
            let child = entry.path();
            let meta = match fs::symlink_metadata(&child) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(RestoreError::ReadWorktree),
            };
            if meta.is_dir()
                && !meta.file_type().is_symlink()
                && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
            {
                remove_dir_recursive_nofollow(&child)?;
            } else {
                crate::utils::worktree_blob::remove_worktree_entry(&child)
                    .map_err(|err| RestoreError::write_worktree_io(&child, "remove entry", err))?;
            }
        }
        fs::remove_dir(dir)
            .map_err(|err| RestoreError::write_worktree_io(dir, "remove directory", err))
    }

    let _ = parse_worktree_rel_components(rel_path)?;
    let abs = workdir.join(rel_path);
    match fs::symlink_metadata(&abs) {
        Ok(meta)
            if meta.is_dir()
                && !meta.file_type().is_symlink()
                && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta) =>
        {
            remove_dir_recursive_nofollow(&abs)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(RestoreError::ReadWorktree),
    }
}

/// Return `true` iff every file/symlink recursively inside real directory
/// `dir_rel` is scheduled for deletion in Phase 1 (`planned_deletions`), and
/// every nested subdirectory contains at least one such entry (so Phase 1's
/// empty-parent cleanup will completely empty `dir_rel` before Phase 2 writes
/// the replacement file, `CSR-20`).
fn directory_only_contains_planned_deletions(
    workdir: &Path,
    dir_rel: &Path,
    planned_deletions: &HashSet<PathBuf>,
) -> Result<bool, RestoreError> {
    if planned_deletions.is_empty() {
        return Ok(false);
    }

    #[cfg(unix)]
    {
        let root_fd =
            crate::utils::beneath::open_root(workdir).map_err(|_| RestoreError::ReadWorktree)?;
        let start_dir = crate::utils::beneath::open_beneath(&root_fd, dir_rel)
            .map_err(|_| RestoreError::ReadWorktree)?;
        let mut stack = vec![(dir_rel.to_path_buf(), start_dir)];
        while let Some((cur_rel, cur_fd)) = stack.pop() {
            let dup = cur_fd.try_clone().map_err(|_| RestoreError::ReadWorktree)?;
            let mut saw_any = false;
            for entry in
                crate::utils::beneath::read_dir_fd(dup).map_err(|_| RestoreError::ReadWorktree)?
            {
                let entry = entry.map_err(|_| RestoreError::ReadWorktree)?;
                saw_any = true;
                let child_rel = cur_rel.join(&entry.name);
                let meta = crate::utils::beneath::lstat_beneath(&cur_fd, Path::new(&entry.name))
                    .map_err(|_| RestoreError::ReadWorktree)?;
                if meta.is_dir && !meta.is_symlink {
                    let sub_fd =
                        crate::utils::beneath::open_beneath(&cur_fd, Path::new(&entry.name))
                            .map_err(|_| RestoreError::ReadWorktree)?;
                    stack.push((child_rel, sub_fd));
                } else if !planned_deletions.contains(&child_rel) {
                    return Ok(false);
                }
            }
            if !saw_any {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(not(unix))]
    {
        let mut stack = vec![dir_rel.to_path_buf()];
        while let Some(cur_rel) = stack.pop() {
            let cur_abs = workdir.join(&cur_rel);
            let mut saw_any = false;
            for entry in fs::read_dir(&cur_abs).map_err(|_| RestoreError::ReadWorktree)? {
                let entry = entry.map_err(|_| RestoreError::ReadWorktree)?;
                saw_any = true;
                let child_rel = cur_rel.join(entry.file_name());
                let meta =
                    fs::symlink_metadata(entry.path()).map_err(|_| RestoreError::ReadWorktree)?;
                if meta.is_dir()
                    && !meta.file_type().is_symlink()
                    && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
                {
                    stack.push(child_rel);
                } else if !planned_deletions.contains(&child_rel) {
                    return Ok(false);
                }
            }
            if !saw_any {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Resolve the index `size` for `target`, preferring `size_cache` over a full object
/// load.
///
/// The naive form needs `blob.data.len()`. That is the DECODED length, so it cannot be
/// obtained from an on-disk byte count without materializing the blob. Callers that
/// author many entries at once (a fresh worktree makes every path new) prime a
/// batch-resolved cache instead, because one full load per entry dominates
/// `restore --staged` on a large tree. On a miss the length is obtained the original
/// way and written back, so repeated references to one blob cost at most one load and
/// the error surface is unchanged.
fn restore_target_index_size(
    target: RestoreTarget,
    size_cache: Option<&mut HashMap<ObjectHash, u32>>,
) -> Result<u32, RestoreError> {
    if matches!(target.mode, Some(TreeItemMode::Commit)) {
        return Ok(0);
    }
    if let Some(cache) = size_cache.as_deref()
        && let Some(size) = cache.get(&target.hash)
    {
        return Ok(*size);
    }
    #[cfg(test)]
    run_restore_race_hook("fallback-size", Path::new("blob"));
    let blob = load_object::<Blob>(&target.hash).map_err(|_| RestoreError::ReadObject)?;
    let size = u32::try_from(blob.data.len()).map_err(|_| RestoreError::ReadObject)?;
    if let Some(cache) = size_cache {
        cache.insert(target.hash, size);
    }
    Ok(size)
}

fn conflict_payload_is_executable(index: &Index, path: &str) -> bool {
    [2u8, 3, 1].iter().any(|stage| {
        index
            .get(path, *stage)
            .is_some_and(|entry| entry.mode & 0o100000 == 0o100000 && entry.mode & 0o111 != 0)
    })
}

#[cfg(unix)]
fn write_restore_symlink_pinned(
    pinned: &PinnedRestoreParent,
    rel_path: &Path,
    target: &[u8],
) -> Result<(), RestoreError> {
    use std::{ffi::CString, os::fd::AsRawFd, sync::atomic::Ordering};

    let c_target = CString::new(target)
        .map_err(|err| RestoreError::write_worktree_io(rel_path, "encode symlink target", err))?;
    let pid = std::process::id();
    let mut c_tmp: Option<CString> = None;
    for _ in 0..64 {
        let seq = RESTORE_PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = CString::new(format!(".libra-restore-sym-{pid}-{seq}")).map_err(|err| {
            RestoreError::write_worktree_io(rel_path, "encode temporary symlink name", err)
        })?;
        // SAFETY: `pinned.parent_fd` is a pinned no-follow directory fd;
        // `c_target` and `candidate` are valid NUL-terminated C strings.
        let rc = unsafe {
            libc::symlinkat(
                c_target.as_ptr(),
                pinned.parent_fd.as_raw_fd(),
                candidate.as_ptr(),
            )
        };
        if rc == 0 {
            c_tmp = Some(candidate);
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(RestoreError::write_worktree_io(
                rel_path,
                "create symlink",
                err,
            ));
        }
    }
    let c_tmp = c_tmp.ok_or_else(|| {
        RestoreError::write_worktree_io(
            rel_path,
            "allocate temporary symlink",
            "too many name collisions",
        )
    })?;
    // SAFETY: `pinned.parent_fd` is a pinned no-follow directory fd and both
    // `c_tmp` and `pinned.leaf_c` are single NUL-terminated component names.
    // `renameat` atomically replaces any existing non-directory leaf without
    // following symlinks.
    let rename_rc = unsafe {
        libc::renameat(
            pinned.parent_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            pinned.parent_fd.as_raw_fd(),
            pinned.leaf_c.as_ptr(),
        )
    };
    if rename_rc != 0 {
        let rename_err = io::Error::last_os_error();
        // SAFETY: clean up the temp symlink inside the same pinned parent fd.
        unsafe {
            libc::unlinkat(pinned.parent_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
        }
        return Err(RestoreError::write_worktree_io(
            rel_path,
            "publish symlink",
            rename_err,
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_restore_symlink(path: &Path, _target: &[u8]) -> Result<(), RestoreError> {
    Err(RestoreError::SymlinkUnsupported(path.display().to_string()))
}

/// Restore a blob to file.
/// If blob is an LFS pointer, download the actual file from LFS server.
/// - `path` : to workdir
#[allow(clippy::ptr_arg)]
pub async fn restore_to_file(hash: &ObjectHash, path: &PathBuf) -> io::Result<()> {
    let blob = Blob::load(hash)?;
    // Legacy entry point: it receives no explicit mode, so keep the index's
    // executable bit when the path is tracked (ADR-FM-02).
    let executable = Index::load(path::index())
        .ok()
        .and_then(|index| {
            path.to_str().and_then(|name| {
                index
                    .get(name, 0)
                    .map(|entry| entry.mode & 0o100000 == 0o100000 && entry.mode & 0o111 != 0)
            })
        })
        .unwrap_or(false);

    #[cfg(unix)]
    {
        let workdir = util::try_working_dir().map_err(|e| io::Error::other(e.to_string()))?;
        let rel_path = path.strip_prefix(&workdir).unwrap_or(path.as_path());
        let pinned = prepare_worktree_ancestors_for_write(&workdir, rel_path, false)
            .map_err(|e| io::Error::other(e.to_string()))?;
        match lfs::parse_pointer_data(&blob.data) {
            Some((oid, size)) => {
                let lfs_obj_path = lfs::lfs_object_path(&oid);
                if lfs_obj_path.exists() {
                    let mut source = fs::File::open(&lfs_obj_path)?;
                    let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)?;
                    io::copy(&mut source, &mut writer)?;
                    writer.finish()?;
                } else {
                    let tmp_download = create_private_lfs_download_tempfile()?;
                    let tmp_download_path: &Path = tmp_download.as_ref();
                    let client = LFSClient::get()
                        .await
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    if let Err(e) = client
                        .download_object(&oid, size, tmp_download_path, None)
                        .await
                    {
                        return Err(io::Error::other(e.to_string()));
                    }
                    let mut source = open_downloaded_temp_regular_file(tmp_download_path)?;
                    let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)?;
                    io::copy(&mut source, &mut writer)?;
                    writer.finish()?;
                }
            }
            None => {
                let content = crate::utils::worktree_conversion::smudge_worktree_bytes(
                    &workdir,
                    rel_path,
                    blob.data.clone(),
                    crate::utils::worktree_conversion::current_eol_config(),
                )
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "failed to convert line endings for '{}': {error}",
                            rel_path.display()
                        ),
                    )
                })?;
                let mut writer = PinnedWorktreeFileWriter::create(&pinned, executable)?;
                writer.write_all(&content)?;
                writer.finish()?;
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let path_abs = util::workdir_to_absolute(path);
        if let Some(parent) = path_abs.parent() {
            fs::create_dir_all(parent)?;
        }
        match lfs::parse_pointer_data(&blob.data) {
            Some((oid, size)) => {
                let lfs_obj_path = lfs::lfs_object_path(&oid);
                if lfs_obj_path.exists() {
                    let mut source = fs::File::open(&lfs_obj_path)?;
                    let mut writer = WorktreeFileWriter::create(&path_abs, executable)?;
                    io::copy(&mut source, &mut writer)?;
                    writer.finish()?;
                } else {
                    let tmp_download = create_private_lfs_download_tempfile()?;
                    let tmp_download_path: &Path = tmp_download.as_ref();
                    let client = LFSClient::get()
                        .await
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    if let Err(e) = client
                        .download_object(&oid, size, tmp_download_path, None)
                        .await
                    {
                        return Err(io::Error::other(e.to_string()));
                    }
                    let mut source = fs::File::open(tmp_download_path)?;
                    let mut writer = WorktreeFileWriter::create(&path_abs, executable)?;
                    io::copy(&mut source, &mut writer)?;
                    writer.finish()?;
                }
            }
            None => {
                write_worktree_blob(&path_abs, &blob.data, executable)?;
            }
        }
        Ok(())
    }
}

// ── Legacy worktree/index restore (kept for execute_checked) ─────────

pub async fn restore_worktree(
    filter: &[PathBuf],
    target_blobs: &[(PathBuf, ObjectHash)],
) -> io::Result<()> {
    let target_blobs = legacy_targets(target_blobs);
    let target_blobs = preprocess_blobs(&target_blobs);
    let index = Index::load(path::index()).map_err(|e| io::Error::other(e.to_string()))?;
    let raw_pathspecs = filter
        .iter()
        .map(|path| util::path_to_string(path))
        .collect::<Vec<_>>();
    let pathspecs = compile_restore_pathspecs(&raw_pathspecs)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    let file_paths = collect_restore_worktree_paths(&pathspecs, &target_blobs, &index, &[])
        .map_err(|error| io::Error::other(error.to_string()))?;
    let workdir = util::try_working_dir().map_err(|e| io::Error::other(e.to_string()))?;
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(|error| io::Error::other(format!("failed to read core.symlinks: {error}")))?;
    for path_wd in &file_paths {
        let path_abs = util::workdir_to_absolute(path_wd);
        let path_wd_key = index_key_io(path_wd)?;
        let tracked = index.tracked(&path_wd_key, 0);
        if !worktree_path_exists(&path_abs) {
            if let Some(target) = target_blobs.get(path_wd) {
                restore_target_to_file_typed(*target, path_wd, None, false)
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?;
            } else if !tracked {
                return Err(io::Error::other(format!(
                    "pathspec '{}' did not match any files",
                    path_wd.display()
                )));
            }
        } else if let Some(target) = target_blobs.get(path_wd) {
            let hash = restored_worktree_blob_hash(&path_abs, target.hash)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mode_matches = worktree_mode_matches(&path_abs, target.mode, symlinks_enabled)
                .map_err(|error| io::Error::other(error.to_string()))?;
            if hash != target.hash || !mode_matches {
                restore_target_to_file_typed(*target, path_wd, None, false)
                    .await
                    .map_err(|error| io::Error::other(error.to_string()))?;
            }
        } else if tracked
            && remove_worktree_path_nofollow(&workdir, path_wd)
                .map_err(|error| io::Error::other(error.to_string()))?
        {
            util::clear_empty_dir(&path_abs);
        }
    }
    Ok(())
}

pub fn restore_index(filter: &[PathBuf], target_blobs: &[(PathBuf, ObjectHash)]) -> io::Result<()> {
    let target_blobs = legacy_targets(target_blobs);
    let target_blobs = preprocess_blobs(&target_blobs);

    let idx_file = path::index();
    let mut index = Index::load(&idx_file).map_err(|e| io::Error::other(e.to_string()))?;
    let deleted_files_index = get_index_deleted_files_in_filters(&index, filter, &target_blobs)?;

    let filter_vec = filter.to_vec();
    let mut file_paths = util::filter_to_fit_paths(&index.tracked_files(), &filter_vec);
    file_paths.extend(deleted_files_index);

    for path in &file_paths {
        let path_key = index_key_io(path)?;
        if !index.tracked(&path_key, 0) {
            if let Some(target) = target_blobs.get(path) {
                let blob = Blob::load(&target.hash)?;
                crate::utils::index_ext::update_preserving_flags(
                    &mut index,
                    index_entry_from_target(path_key.clone(), *target, blob.data.len() as u32),
                );
            } else {
                return Err(io::Error::other(format!(
                    "pathspec '{}' did not match any files",
                    path.display()
                )));
            }
        } else if let Some(target) = target_blobs.get(path) {
            if !index.verify_hash(&path_key, 0, &target.hash) {
                let blob = Blob::load(&target.hash)?;
                crate::utils::index_ext::update_preserving_flags(
                    &mut index,
                    index_entry_from_target(path_key.clone(), *target, blob.data.len() as u32),
                );
            }
        } else {
            index.remove(&path_key, 0);
        }
    }
    crate::utils::index_tx::publish(&index, &idx_file)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(())
}

fn get_index_deleted_files_in_filters(
    index: &Index,
    filters: &[PathBuf],
    target_blobs: &HashMap<PathBuf, RestoreTarget>,
) -> io::Result<HashSet<PathBuf>> {
    let mut deleted = HashSet::new();
    for path_wd in target_blobs.keys() {
        let path_wd_key = index_key_io(path_wd)?;
        let path_abs = util::workdir_to_absolute(path_wd);
        if !index.tracked(&path_wd_key, 0) && util::is_sub_of_paths(path_abs, filters) {
            deleted.insert(path_wd.clone());
        }
    }
    Ok(deleted)
}

fn get_index_deleted_files_in_filters_typed(
    index: &Index,
    pathspecs: &PathspecSet,
    target_blobs: &HashMap<PathBuf, RestoreTarget>,
) -> Result<HashSet<PathBuf>, RestoreError> {
    let mut deleted = HashSet::new();
    for path_wd in target_blobs.keys() {
        let path_wd_key = index_key_typed(path_wd)?;
        if !index.tracked(&path_wd_key, 0) && pathspecs.matches_path(path_wd) {
            deleted.insert(path_wd.clone());
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;
    use git_internal::{errors::GitError, hash::ObjectHash, internal::object::types::ObjectType};
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::{
        command::{add, commit, init},
        internal::config::ConfigKv,
        utils::{
            client_storage::ClientStorage,
            storage::Storage,
            test::{ChangeDirGuard, setup_with_new_libra_in},
        },
    };

    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_races_do_not_certify_modified_content_as_clean() {
        for phase in ["published", "matched-hash"] {
            let repo = tempdir().expect("isolated repository");
            let _guard = ChangeDirGuard::new(repo.path());
            setup_with_new_libra_in(repo.path()).await;
            ConfigKv::set("user.name", "Restore Race", false)
                .await
                .expect("author");
            ConfigKv::set("user.email", "race@example.invalid", false)
                .await
                .expect("email");
            let output = OutputConfig {
                quiet: true,
                ..OutputConfig::default()
            };
            fs::write("tracked.txt", b"original\n").expect("original content");
            add::execute_safe(add::AddArgs::parse_from(["add", "tracked.txt"]), &output)
                .await
                .expect("add");
            commit::execute_safe(
                commit::CommitArgs::parse_from([
                    "commit",
                    "--no-verify",
                    "--no-gpg-sign",
                    "-m",
                    "race fixture",
                ]),
                &output,
            )
            .await
            .expect("commit");
            if phase == "published" {
                fs::remove_file("tracked.txt").expect("force materialization");
            }
            RESTORE_RACE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some((
                    phase,
                    Box::new(|path| {
                        let modified = fs::symlink_metadata(path)
                            .expect("pre-edit metadata")
                            .modified()
                            .expect("mtime");
                        fs::write(path, b"modified\n").expect("equal-length concurrent edit");
                        fs::File::options()
                            .write(true)
                            .open(path)
                            .expect("file")
                            .set_times(fs::FileTimes::new().set_modified(modified))
                            .expect("preserve mtime");
                    }),
                ))
            });
            execute_checked_typed(RestoreArgs {
                source: Some("HEAD".into()),
                staged: true,
                worktree: true,
                pathspec: vec!["tracked.txt".into()],
                ..Default::default()
            })
            .await
            .expect("restore");
            assert!(
                RESTORE_RACE_HOOK.with(|slot| slot.borrow().is_none()),
                "hook must run"
            );
            let index = Index::load(path::index()).expect("index");
            let entry = index.get("tracked.txt", 0).expect("entry");
            assert_eq!(
                entry.mtime.to_string(),
                "0:0",
                "{phase}: modified bytes must not earn trusted stat"
            );
            let mut status = Vec::new();
            crate::command::status::execute_to(
                crate::command::status::StatusArgs::parse_from(["status", "--porcelain"]),
                &mut status,
            )
            .await
            .expect("status");
            assert_eq!(
                String::from_utf8(status).expect("UTF-8"),
                " M tracked.txt\n",
                "{phase}"
            );
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_trusted_stat_does_not_load_fallback_blob() {
        let repo = tempdir().expect("isolated repository");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;
        ConfigKv::set("user.name", "Restore Race", false)
            .await
            .expect("author");
        ConfigKv::set("user.email", "race@example.invalid", false)
            .await
            .expect("email");
        let output = OutputConfig {
            quiet: true,
            ..OutputConfig::default()
        };
        fs::write("tracked.txt", b"original\n").expect("original content");
        add::execute_safe(add::AddArgs::parse_from(["add", "tracked.txt"]), &output)
            .await
            .expect("add");
        commit::execute_safe(
            commit::CommitArgs::parse_from([
                "commit",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                "race fixture",
            ]),
            &output,
        )
        .await
        .expect("commit");
        RESTORE_RACE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some((
                "fallback-size",
                Box::new(|_| panic!("trusted stat must not load fallback blob")),
            ))
        });
        execute_checked_typed(RestoreArgs {
            source: Some("HEAD".into()),
            staged: true,
            worktree: true,
            pathspec: vec!["tracked.txt".into()],
            ..Default::default()
        })
        .await
        .expect("restore");
        RESTORE_RACE_HOOK.with(|slot| {
            slot.borrow_mut().take();
        });
        let index = Index::load(path::index()).expect("index");
        assert_eq!(
            index
                .get("tracked.txt", 0)
                .expect("entry")
                .mtime
                .to_string()
                == "0:0",
            !cfg!(unix),
            "metadata trust follows the platform's ctime evidence"
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_legacy_api_reuses_published_snapshot() {
        let repo = tempdir().expect("isolated repository");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;
        ConfigKv::set("user.name", "Restore Race", false)
            .await
            .expect("author");
        ConfigKv::set("user.email", "race@example.invalid", false)
            .await
            .expect("email");
        let output = OutputConfig {
            quiet: true,
            ..OutputConfig::default()
        };
        fs::write("tracked.txt", b"original\n").expect("original content");
        add::execute_safe(add::AddArgs::parse_from(["add", "tracked.txt"]), &output)
            .await
            .expect("add");
        commit::execute_safe(
            commit::CommitArgs::parse_from([
                "commit",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                "race fixture",
            ]),
            &output,
        )
        .await
        .expect("commit");
        fs::remove_file("tracked.txt").expect("force new materialization");
        RESTORE_RACE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some((
                "fallback-hash",
                Box::new(|_| panic!("legacy API discarded verified publication snapshot")),
            ))
        });
        execute_checked(RestoreArgs {
            source: Some("HEAD".into()),
            staged: true,
            worktree: true,
            pathspec: vec!["tracked.txt".into()],
            ..Default::default()
        })
        .await
        .expect("legacy restore");
        RESTORE_RACE_HOOK.with(|slot| {
            slot.borrow_mut().take();
        });
        assert_eq!(
            fs::read("tracked.txt").expect("restored bytes"),
            b"original\n"
        );
        let index = Index::load(path::index()).expect("index");
        assert_eq!(
            index
                .get("tracked.txt", 0)
                .expect("entry")
                .mtime
                .to_string()
                == "0:0",
            !cfg!(unix),
            "metadata trust follows the platform's ctime evidence"
        );
    }

    struct UnreadableCommit(ObjectHash);

    #[async_trait::async_trait]
    impl Storage for UnreadableCommit {
        async fn get(&self, _hash: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
            Err(GitError::IOError(std::io::Error::other(
                "simulated type read failure",
            )))
        }

        async fn put(
            &self,
            _hash: &ObjectHash,
            _data: &[u8],
            _obj_type: ObjectType,
        ) -> Result<String, GitError> {
            unreachable!("restore probe test never stores objects")
        }

        async fn exist(&self, _hash: &ObjectHash) -> bool {
            false
        }

        async fn search(&self, prefix: &str) -> Vec<ObjectHash> {
            if self.0.to_string().starts_with(prefix) {
                vec![self.0]
            } else {
                Vec::new()
            }
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_storage_read_error_is_not_non_commit() {
        let tmp = tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        setup_with_new_libra_in(tmp.path()).await;
        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[9; 20]);
        let storage = ClientStorage::from_test_storage(
            Arc::new(UnreadableCommit(hash)),
            std::path::PathBuf::new(),
        );
        let error = resolve_source_commit(&hash.to_string(), &storage)
            .await
            .expect_err("a type read failure must not resolve");
        assert!(
            matches!(error, RestoreError::ReadObject),
            "read failure must not be reported as a non-commit: {error}"
        );
    }

    #[test]
    fn explicit_destination_pruning_stops_at_root() {
        let parent = tempdir().expect("create destination parent");
        let root = parent.path().join("workspace");
        fs::create_dir_all(root.join("nested")).expect("create empty nested directory");

        clear_empty_restore_parents(&root.join("nested/deleted.txt"), Some(&root));

        assert!(!root.join("nested").exists());
        assert!(root.is_dir(), "the destination root must survive pruning");
        assert!(
            parent.path().is_dir(),
            "the destination parent must survive pruning"
        );

        clear_empty_restore_parents(&root, Some(&root));
        assert!(
            root.is_dir(),
            "an empty relative path must not remove the root"
        );
        assert!(parent.path().is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn explicit_destination_rejects_escape_and_symlink_parent() {
        let destination = tempdir().expect("create destination root");
        let outside = tempdir().expect("create outside directory");
        assert!(matches!(
            validate_explicit_destination_path(destination.path(), Path::new("../outside.txt")),
            Err(RestoreError::InvalidPathspec(_))
        ));
        assert!(matches!(
            validate_explicit_destination_path(destination.path(), outside.path()),
            Err(RestoreError::InvalidPathspec(_))
        ));
        std::os::unix::fs::symlink(outside.path(), destination.path().join("link"))
            .expect("create parent symlink");
        assert!(matches!(
            validate_explicit_destination_path(destination.path(), Path::new("link/file.txt")),
            Err(RestoreError::InvalidPathspec(_))
        ));
        assert!(!outside.path().join("file.txt").exists());
    }

    #[tokio::test]
    async fn explicit_destination_rejects_relative_pathspec_and_index_update() {
        let destination = tempdir().expect("create explicit destination");
        for args in [
            RestoreArgs {
                pathspec: vec!["tracked.txt".to_string()],
                ..Default::default()
            },
            RestoreArgs {
                pathspec: vec![":/".to_string()],
                staged: true,
                ..Default::default()
            },
        ] {
            assert!(matches!(
                execute_checked_typed_into(args, destination.path()).await,
                Err(RestoreError::InvalidPathspec(_))
            ));
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn explicit_destination_restores_older_commit_without_touching_source() {
        let repo = tempdir().expect("create source repository");
        let _guard = ChangeDirGuard::new(repo.path());
        init::init(init::InitArgs::parse_from(["init", "-q", "."]))
            .await
            .expect("initialize source repository");
        ConfigKv::set("user.name", "Restore Test User", false)
            .await
            .expect("configure author name");
        ConfigKv::set("user.email", "restore-test@example.com", false)
            .await
            .expect("configure author email");
        let output = OutputConfig {
            quiet: true,
            ..OutputConfig::default()
        };

        fs::write(repo.path().join("tracked.txt"), b"older\n").expect("write older file");
        add::execute_safe(add::AddArgs::parse_from(["add", "tracked.txt"]), &output)
            .await
            .expect("stage older file");
        commit::execute_safe(
            commit::CommitArgs::parse_from(["commit", "--no-verify", "-m", "older"]),
            &output,
        )
        .await
        .expect("commit older revision");
        let older = Head::current_commit_result()
            .await
            .expect("read older revision")
            .expect("older revision exists");

        fs::write(repo.path().join("tracked.txt"), b"newer\n").expect("write newer file");
        fs::write(repo.path().join("new-only.txt"), b"new only\n").expect("write source-only file");
        add::execute_safe(
            add::AddArgs::parse_from(["add", "tracked.txt", "new-only.txt"]),
            &output,
        )
        .await
        .expect("stage newer files");
        commit::execute_safe(
            commit::CommitArgs::parse_from(["commit", "--no-verify", "-m", "newer"]),
            &output,
        )
        .await
        .expect("commit newer revision");
        let source_index = repo.path().join(".libra/index");
        let index_before = fs::read(&source_index).expect("snapshot source index");
        fs::write(repo.path().join("tracked.txt"), b"source dirty\n").expect("dirty source file");

        let destination = tempdir().expect("create explicit destination");
        fs::write(
            destination.path().join("tracked.txt"),
            b"destination dirty\n",
        )
        .expect("dirty destination file");
        fs::write(
            destination.path().join("new-only.txt"),
            b"destination newer\n",
        )
        .expect("seed path absent from older commit");
        execute_checked_typed_into(
            RestoreArgs {
                source: Some(older.to_string()),
                pathspec: vec![":/".to_string()],
                worktree: true,
                ..Default::default()
            },
            destination.path(),
        )
        .await
        .expect("restore older revision into explicit destination");

        assert_eq!(
            fs::read(destination.path().join("tracked.txt")).expect("destination tracked file"),
            b"older\n"
        );
        assert!(!destination.path().join("new-only.txt").exists());
        assert_eq!(
            fs::read(repo.path().join("tracked.txt")).expect("source tracked file"),
            b"source dirty\n"
        );
        assert_eq!(
            fs::read(repo.path().join("new-only.txt")).expect("source-only file"),
            b"new only\n"
        );
        assert_eq!(fs::read(&source_index).expect("source index"), index_before);
    }

    /// Pin the `Display` format for every variant of [`RestoreError`].
    /// These strings are used as the `CliError` message via the
    /// `From<RestoreError> for CliError` mapping and surface in both
    /// human and `--json` envelopes for `restore` and the
    /// checkout-from-commit phase of `clone` / `switch`.
    ///
    /// Every variant carries either a static message or an explicit
    /// `{0}` field interpolation; none wrap an upstream source error,
    /// so all variants are pinned.
    #[test]
    fn restore_error_display_pins_each_variant() {
        assert_eq!(
            RestoreError::ResolveSource.to_string(),
            "failed to resolve checkout source",
        );
        assert_eq!(
            RestoreError::ReferenceNotCommit.to_string(),
            "reference is not a commit",
        );
        assert_eq!(
            RestoreError::PathspecNotMatched("src/missing.rs".to_string()).to_string(),
            "pathspec 'src/missing.rs' did not match any files",
        );
        assert_eq!(RestoreError::ReadIndex.to_string(), "failed to read index");
        assert_eq!(
            RestoreError::ReadObject.to_string(),
            "failed to read object",
        );
        assert_eq!(
            RestoreError::ReadWorktree.to_string(),
            "failed to read worktree",
        );
        assert_eq!(
            RestoreError::InvalidPathEncoding.to_string(),
            "invalid path encoding",
        );
        assert_eq!(
            RestoreError::WriteWorktree("foo.txt: permission denied".to_string()).to_string(),
            "failed to write worktree file: foo.txt: permission denied",
        );
        assert_eq!(
            RestoreError::LfsDownload.to_string(),
            "failed to download LFS content",
        );
        assert_eq!(
            RestoreError::SubmodulePathNotOwned("vendor/sub".to_string()).to_string(),
            "refusing to replace worktree path 'vendor/sub': Libra does not manage submodule content there",
        );
        assert_eq!(
            RestoreError::LockedSource("intent".to_string()).to_string(),
            "refusing to restore from locked branch 'intent'",
        );
        assert_eq!(
            RestoreError::LockedCurrentBranch("traces".to_string()).to_string(),
            "refusing to restore worktree while on locked branch 'traces'",
        );
        assert_eq!(
            RestoreError::PathUnmerged("src/conflict.rs".to_string()).to_string(),
            "path 'src/conflict.rs' is unmerged",
        );
        assert_eq!(
            RestoreError::MissingStageVersion {
                path: "src/conflict.rs".to_string(),
                stage: 2,
            }
            .to_string(),
            "path 'src/conflict.rs' does not have our version",
        );
        assert_eq!(
            RestoreError::MissingStageVersion {
                path: "src/conflict.rs".to_string(),
                stage: 3,
            }
            .to_string(),
            "path 'src/conflict.rs' does not have their version",
        );
        assert_eq!(
            RestoreError::UnsupportedConflictStyle("zdiff3".to_string()).to_string(),
            "unsupported conflict style 'zdiff3' (expected 'merge' or 'diff3')",
        );
        assert_eq!(
            RestoreError::SymlinkUnsupported("src/link".to_string()).to_string(),
            "symlink checkout is not supported on this platform: src/link",
        );
        assert_eq!(
            RestoreError::InvalidPathspec("unsupported pathspec magic".to_string()).to_string(),
            "unsupported pathspec magic",
        );
    }

    /// Pin the `stable_code()` mapping for every variant of
    /// [`RestoreError`]. JSON consumers branch on the
    /// [`StableErrorCode`] in the error envelope — three of the read
    /// variants share `IoReadFailed`, three of the target variants
    /// share `CliInvalidTarget`, and `LfsDownload` is the only
    /// network-coded variant in the family. A future refactor that
    /// reroutes any of them (for example flipping `LfsDownload` from
    /// `NetworkUnavailable` to `IoReadFailed`) silently changes
    /// client retry classification unless every variant has its own
    /// guard. Enumerate every variant so a new variant trips both
    /// this exhaustive list and the `stable_code()` impl's match.
    #[test]
    fn restore_error_stable_code_pins_each_variant() {
        assert_eq!(
            RestoreError::ResolveSource.stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            RestoreError::ReferenceNotCommit.stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            RestoreError::PathspecNotMatched("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            RestoreError::ReadIndex.stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            RestoreError::ReadObject.stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            RestoreError::ReadWorktree.stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            RestoreError::InvalidPathEncoding.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RestoreError::WriteWorktree("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            RestoreError::LfsDownload.stable_code(),
            StableErrorCode::NetworkUnavailable,
        );
        assert_eq!(
            RestoreError::LockedSource("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            RestoreError::LockedCurrentBranch("ignored".to_string()).stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            RestoreError::PathUnmerged("ignored".to_string()).stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            RestoreError::SubmodulePathNotOwned("ignored".to_string()).stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            RestoreError::MissingStageVersion {
                path: "ignored".to_string(),
                stage: 2,
            }
            .stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            RestoreError::UnsupportedConflictStyle("zdiff3".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RestoreError::SymlinkUnsupported("ignored".to_string()).stable_code(),
            StableErrorCode::Unsupported,
        );
        assert_eq!(
            RestoreError::InvalidPathspec("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
    }

    /// Pin the externally-visible `--merge` / `--conflict` marker contract,
    /// including the deleted-side (modify/delete) and `diff3` base-block cases,
    /// independently of how a particular merge stages a conflict.
    #[test]
    fn build_conflict_markers_covers_present_deleted_and_diff3() {
        assert_eq!(
            build_conflict_markers(Some("A"), Some("B"), None, "\n"),
            "<<<<<<< ours\nA\n=======\nB\n>>>>>>> theirs\n",
        );
        assert_eq!(
            build_conflict_markers(Some("A"), Some("B"), Some("BASE"), "\n"),
            "<<<<<<< ours\nA\n||||||| base\nBASE\n=======\nB\n>>>>>>> theirs\n",
        );
        // Stage 2 (ours) missing — theirs modified, ours deleted.
        assert_eq!(
            build_conflict_markers(None, Some("B"), None, "\n"),
            "<<<<<<< ours (deleted)\n=======\nB\n>>>>>>> theirs\n",
        );
        // Stage 3 (theirs) missing — ours modified, theirs deleted.
        assert_eq!(
            build_conflict_markers(Some("A"), None, None, "\n"),
            "<<<<<<< ours\nA\n=======\n>>>>>>> theirs (deleted)\n",
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_target_index_size_handles_cache_hit_miss_and_error() {
        let tmp = tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        setup_with_new_libra_in(tmp.path()).await;

        let blob = Blob::from_content("decoded fallback payload\n");
        crate::command::save_object(&blob, &blob.id).expect("save fallback blob");

        let commit_target = RestoreTarget {
            hash: blob.id,
            mode: Some(TreeItemMode::Commit),
        };
        assert_eq!(
            restore_target_index_size(commit_target, None).expect("gitlink size"),
            0
        );

        let mut cache = HashMap::new();
        let blob_target = RestoreTarget {
            hash: blob.id,
            mode: Some(TreeItemMode::Blob),
        };
        let resolved = restore_target_index_size(blob_target, Some(&mut cache))
            .expect("cache miss must fall back to loading the blob");
        assert_eq!(resolved, blob.data.len() as u32);
        assert_eq!(
            cache.get(&blob.id).copied(),
            Some(blob.data.len() as u32),
            "fallback load must populate size_cache for subsequent paths"
        );

        let missing_target = RestoreTarget {
            hash: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[0xab; 20]),
            mode: Some(TreeItemMode::Blob),
        };
        let error = restore_target_index_size(missing_target, Some(&mut cache))
            .expect_err("missing blob on cache miss must return ReadObject");
        assert!(matches!(error, RestoreError::ReadObject));
    }

    #[cfg(unix)]
    #[test]
    fn write_worktree_blob_beneath_rejects_symlink_parent_without_preflight() {
        use std::os::unix::fs::symlink;

        let workdir = tempdir().expect("workdir");
        let outside = tempdir().expect("outside");
        let outside_file = outside.path().join("target.txt");
        fs::write(&outside_file, "outside-secret\n").expect("write outside target");

        // Replace `sub` inside workdir with a symlink to `outside`.
        symlink(outside.path(), workdir.path().join("sub")).expect("create parent symlink");

        let root = crate::utils::beneath::open_root(workdir.path()).expect("open workdir root");

        // Preflight must fail closed on symlinked parent.
        let preflight_err =
            preflight_conflict_merge_worktree(&root, &[PathBuf::from("sub/target.txt")])
                .expect_err("preflight must reject symlinked parent");
        assert!(matches!(preflight_err, RestoreError::WriteWorktree(_)));

        // Even bypassing preflight (simulating TOCTOU parent swap), direct write
        // must fail closed without touching the outside file or creating outside subdirs.
        let write_err = write_worktree_blob_beneath(
            workdir.path(),
            &root,
            Path::new("sub/target.txt"),
            b"overwritten\n",
            false,
        )
        .expect_err("write must reject symlinked parent");
        assert!(matches!(write_err, RestoreError::WriteWorktree(_)));
        assert_eq!(
            fs::read_to_string(&outside_file).expect("read outside file"),
            "outside-secret\n",
            "outside target must remain untouched"
        );

        let nested_err = write_worktree_blob_beneath(
            workdir.path(),
            &root,
            Path::new("sub/newdir/nested.txt"),
            b"escaped\n",
            false,
        )
        .expect_err("nested write through symlinked parent must fail");
        assert!(matches!(nested_err, RestoreError::WriteWorktree(_)));
        assert!(
            !outside.path().join("newdir").exists(),
            "mkdirat must not follow symlinked parent outside worktree"
        );
    }

    struct CountingReader<'a> {
        inner: &'a [u8],
        pos: usize,
        bytes_read: usize,
    }

    impl<'a> CountingReader<'a> {
        fn new(inner: &'a [u8]) -> Self {
            Self {
                inner,
                pos: 0,
                bytes_read: 0,
            }
        }
    }

    impl io::Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = &self.inner[self.pos..];
            let n = remaining.len().min(buf.len());
            buf[..n].copy_from_slice(&remaining[..n]);
            self.pos += n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    #[test]
    fn read_restore_pathspec_from_reader_enforces_byte_limit_without_overreading() {
        let cap: u64 = 64;

        // Exact boundary succeeds (64 bytes, 32 entries of "a\n").
        let exact = b"a\n".repeat(32);
        assert_eq!(exact.len() as u64, cap);
        let mut exact_reader = CountingReader::new(&exact);
        let parsed = read_restore_pathspec_from_reader(
            &mut exact_reader,
            Some("exact.txt"),
            false,
            cap,
            100,
        )
        .expect("exact byte limit must succeed");
        assert_eq!(parsed.len(), 32);
        assert_eq!(exact_reader.bytes_read as u64, cap);

        // Multi-line input exceeding cap fails closed without reading past cap + 1.
        let oversized_lines = b"a\n".repeat(500);
        let mut line_reader = CountingReader::new(&oversized_lines);
        let err = read_restore_pathspec_from_reader(
            &mut line_reader,
            Some("big.txt"),
            false,
            cap,
            10_000,
        )
        .expect_err("oversized newline input must fail closed");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            line_reader.bytes_read as u64 <= cap + 1,
            "reader consumed {} bytes, exceeding cap + 1 ({})",
            line_reader.bytes_read,
            cap + 1
        );

        // Single huge undelimited token exceeding cap fails closed without reading past cap + 1.
        let single_huge = vec![b'x'; 4096];
        let mut huge_reader = CountingReader::new(&single_huge);
        let err = read_restore_pathspec_from_reader(&mut huge_reader, None, false, cap, 100)
            .expect_err("oversized single line must fail closed");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            huge_reader.bytes_read as u64 <= cap + 1,
            "reader consumed {} bytes, exceeding cap + 1 ({})",
            huge_reader.bytes_read,
            cap + 1
        );

        // NUL-delimited input exceeding cap also fails closed without reading past cap + 1.
        let oversized_nul = b"a\0".repeat(500);
        let mut nul_reader = CountingReader::new(&oversized_nul);
        let err =
            read_restore_pathspec_from_reader(&mut nul_reader, Some("big.nul"), true, cap, 10_000)
                .expect_err("oversized NUL input must fail closed");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            nul_reader.bytes_read as u64 <= cap + 1,
            "reader consumed {} bytes, exceeding cap + 1 ({})",
            nul_reader.bytes_read,
            cap + 1
        );
    }

    #[test]
    fn read_restore_pathspec_from_reader_enforces_entry_limit() {
        // Exactly at cap succeeds.
        let at_cap = b"a.txt\nb.txt\nc.txt\n";
        let parsed = read_restore_pathspec_from_reader(&at_cap[..], Some("ok.txt"), false, 1024, 3)
            .expect("exact entry cap must succeed");
        assert_eq!(parsed, vec!["a.txt", "b.txt", "c.txt"]);

        // One entry over cap fails closed in newline mode.
        let over_cap = b"a.txt\nb.txt\nc.txt\nd.txt\n";
        let err =
            read_restore_pathspec_from_reader(&over_cap[..], Some("many.txt"), false, 1024, 3)
                .expect_err("exceeding entry cap in newline mode must fail closed");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            err.to_string().contains("exceeds maximum of 3 entries"),
            "unexpected error: {err}"
        );

        // One entry over cap fails closed in NUL mode.
        let over_cap_nul = b"a.txt\0b.txt\0c.txt\0d.txt\0";
        let err =
            read_restore_pathspec_from_reader(&over_cap_nul[..], Some("many.nul"), true, 1024, 3)
                .expect_err("exceeding entry cap in NUL mode must fail closed");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn read_restore_pathspec_from_reader_preserves_crlf_quotes_and_nul_semantics() {
        // CRLF strips one CR before LF; unterminated trailing CR stays verbatim; C-quoted line decodes.
        let input = b"a.txt\r\n\"dir/with space.txt\"\r\ntrail\r";
        let parsed = read_restore_pathspec_from_reader(&input[..], None, false, 1024, 16)
            .expect("valid newline pathspec input");
        assert_eq!(parsed, vec!["a.txt", "dir/with space.txt", "trail\r"]);

        // Empty lines, quoted empty strings, and NUL-only entries fail closed matching Git.
        for (label, payload, nul) in [
            ("blank line", &b"\n"[..], false),
            ("quoted empty", &b"\"\"\n"[..], false),
            ("empty NUL entry", &b"\"quoted\"\0a\r\nb\0\0"[..], true),
        ] {
            let err = read_restore_pathspec_from_reader(payload, None, nul, 1024, 16)
                .expect_err(&format!("{label} must be rejected"));
            assert!(
                matches!(err, RestoreError::InvalidPathspec(_)),
                "{label} expected InvalidPathspec, got: {err:?}"
            );
            assert!(
                err.to_string()
                    .contains("empty string is not a valid pathspec"),
                "{label} diagnostic mismatch: {err}"
            );
        }

        // NUL mode keeps CR/LF and quotes literally.
        let nul_input = b"\"quoted\"\0a\r\nb\0";
        let parsed_nul = read_restore_pathspec_from_reader(&nul_input[..], None, true, 1024, 16)
            .expect("valid NUL pathspec input");
        assert_eq!(parsed_nul, vec!["\"quoted\"", "a\r\nb"]);

        // Oversized regular file fails fast on metadata check.
        let dir = tempdir().expect("oversized file dir");
        let big_path = dir.path().join("huge.txt");
        let file = fs::File::create(&big_path).expect("create sparse file");
        file.set_len(MAX_PATHSPEC_FILE_BYTES + 1)
            .expect("set sparse length");
        drop(file);
        let big_str = big_path.to_str().expect("utf8 path");
        let err = read_restore_pathspec_file(big_str, false)
            .expect_err("oversized regular pathspec file must fail fast");
        assert!(matches!(err, RestoreError::PathspecFileRead(_)));
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_pinned_publication_defeats_toctou_parent_symlink_swap() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let repo = tempdir().expect("create repo tempdir");
        let outside = tempdir().expect("create outside tempdir");
        let outside_nested = tempdir().expect("create outside nested tempdir");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;

        let plain_blob = Blob::from_content("pinned regular payload\n");
        crate::command::save_object(&plain_blob, &plain_blob.id).expect("save plain blob");
        let exec_blob = Blob::from_content("#!/bin/sh\necho hi\n");
        crate::command::save_object(&exec_blob, &exec_blob.id).expect("save exec blob");
        let link_blob = Blob::from_content("target-relative.txt");
        crate::command::save_object(&link_blob, &link_blob.id).expect("save link blob");
        let df_blob = Blob::from_content("replaced-dir-with-file\n");
        crate::command::save_object(&df_blob, &df_blob.id).expect("save df blob");
        let dummy_commit_hash =
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[0x55; 20]);

        let outside_plain = outside.path().join("file.txt");
        let outside_exec = outside.path().join("run.sh");
        let outside_submod = outside.path().join("submod");
        let outside_nested_secret = outside_nested.path().join("keep.txt");
        fs::write(&outside_plain, b"outside-plain-secret\n").expect("write outside plain");
        fs::write(&outside_exec, b"outside-exec-secret\n").expect("write outside exec");
        fs::write(&outside_submod, b"outside-submod-file\n").expect("write outside submod");
        fs::write(&outside_nested_secret, b"outside-nested-secret\n")
            .expect("write outside nested secret");

        let cases: Vec<(&str, &str, RestoreTarget, bool)> = vec![
            (
                "regular",
                "sub_reg/file.txt",
                RestoreTarget::new(plain_blob.id, Some(TreeItemMode::Blob)),
                false,
            ),
            (
                "executable",
                "sub_exec/run.sh",
                RestoreTarget::new(exec_blob.id, Some(TreeItemMode::BlobExecutable)),
                false,
            ),
            (
                "symlink",
                "sub_link/lnk",
                RestoreTarget::new(link_blob.id, Some(TreeItemMode::Link)),
                false,
            ),
            (
                "gitlink",
                "sub_gitlink/submod",
                RestoreTarget::new(dummy_commit_hash, Some(TreeItemMode::Commit)),
                false,
            ),
            (
                "force-df",
                "sub_df/victim",
                RestoreTarget::new(df_blob.id, Some(TreeItemMode::Blob)),
                true,
            ),
        ];

        for (label, rel_str, target, force) in cases {
            let rel = Path::new(rel_str);
            let parent_name = rel.parent().expect("parent component");
            let parent_abs = repo.path().join(parent_name);
            let moved_abs = repo
                .path()
                .join(format!("{}_pinned_orig", parent_name.display()));
            fs::create_dir_all(&parent_abs).expect("create real parent dir");

            if label == "force-df" {
                // Seed a non-empty real directory containing both a file and a symlink
                // pointing to `outside_nested` so `--force` directory removal must stay
                // inside the pinned dir and never dereference the inner symlink.
                let victim_dir = parent_abs.join("victim");
                fs::create_dir_all(&victim_dir).expect("create victim dir");
                fs::write(victim_dir.join("inner.txt"), b"inner\n").expect("write inner");
                symlink(outside_nested.path(), victim_dir.join("escape_link"))
                    .expect("create inner escape symlink");
            }

            let swap_parent = parent_abs.clone();
            let swap_moved = moved_abs.clone();
            let swap_outside = outside.path().to_path_buf();
            RESTORE_RACE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some((
                    "after-ancestor-prepare",
                    Box::new(move |_| {
                        fs::rename(&swap_parent, &swap_moved).expect("move original parent dir");
                        symlink(&swap_outside, &swap_parent).expect("swap parent -> outside");
                    }),
                ));
            });

            restore_target_to_file_typed(target, rel, Some(repo.path()), force)
                .await
                .unwrap_or_else(|e| panic!("{label}: pinned restore must succeed: {e}"));

            assert!(
                RESTORE_RACE_HOOK.with(|slot| slot.borrow().is_none()),
                "{label}: race hook must have fired"
            );

            let leaf = rel.file_name().expect("leaf name");
            let pinned_dest = moved_abs.join(leaf);
            match label {
                "regular" => {
                    assert_eq!(
                        fs::read(&pinned_dest).expect("read pinned regular"),
                        b"pinned regular payload\n"
                    );
                }
                "executable" => {
                    assert_eq!(
                        fs::read(&pinned_dest).expect("read pinned exec"),
                        b"#!/bin/sh\necho hi\n"
                    );
                    let mode = fs::symlink_metadata(&pinned_dest)
                        .expect("stat exec")
                        .permissions()
                        .mode();
                    assert_ne!(mode & 0o111, 0, "executable bit must be set via openat");
                }
                "symlink" => {
                    let meta = fs::symlink_metadata(&pinned_dest).expect("stat pinned link");
                    assert!(meta.file_type().is_symlink());
                    assert_eq!(
                        fs::read_link(&pinned_dest).expect("read pinned link"),
                        PathBuf::from("target-relative.txt")
                    );
                }
                "gitlink" => {
                    let meta = fs::symlink_metadata(&pinned_dest).expect("stat pinned gitlink");
                    assert!(meta.is_dir() && !meta.file_type().is_symlink());
                }
                "force-df" => {
                    assert_eq!(
                        fs::read(&pinned_dest).expect("read pinned force-df file"),
                        b"replaced-dir-with-file\n"
                    );
                }
                _ => unreachable!(),
            }
        }

        // Verify outside directories and files were NEVER modified or polluted.
        assert_eq!(
            fs::read(&outside_plain).expect("outside plain"),
            b"outside-plain-secret\n"
        );
        assert_eq!(
            fs::read(&outside_exec).expect("outside exec"),
            b"outside-exec-secret\n"
        );
        assert_eq!(
            fs::read(&outside_submod).expect("outside submod"),
            b"outside-submod-file\n"
        );
        assert_eq!(
            fs::read(&outside_nested_secret).expect("outside nested secret"),
            b"outside-nested-secret\n"
        );
        let mut outside_entries: Vec<_> = fs::read_dir(outside.path())
            .expect("list outside")
            .map(|e| e.expect("entry").file_name())
            .collect();
        outside_entries.sort();
        assert_eq!(
            outside_entries,
            vec![
                std::ffi::OsString::from("file.txt"),
                std::ffi::OsString::from("run.sh"),
                std::ffi::OsString::from("submod"),
            ],
            "no temp files, symlinks, or directories may be created in outside directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn restore_refuses_symlink_ancestor_and_force_replaces_without_following() {
        use std::os::unix::fs::symlink;

        let repo = tempdir().expect("create repo tempdir");
        let outside = tempdir().expect("create outside tempdir");
        let _guard = ChangeDirGuard::new(repo.path());
        setup_with_new_libra_in(repo.path()).await;

        let blob = Blob::from_content("inside-worktree\n");
        crate::command::save_object(&blob, &blob.id).expect("save blob");
        let target = RestoreTarget::new(blob.id, Some(TreeItemMode::Blob));

        let outside_file = outside.path().join("target.txt");
        fs::write(&outside_file, b"outside-secret\n").expect("write outside");
        symlink(outside.path(), repo.path().join("dir")).expect("symlink dir -> outside");

        // Without `--force`, symlink ancestor must fail closed.
        let err = restore_target_to_file_typed(
            target,
            Path::new("dir/target.txt"),
            Some(repo.path()),
            false,
        )
        .await
        .expect_err("symlink ancestor without --force must fail closed");
        assert!(matches!(err, RestoreError::WriteWorktree(_)));
        assert_eq!(
            fs::read(&outside_file).expect("read outside"),
            b"outside-secret\n"
        );

        // With `--force`, the symlink `dir` itself is unlinked and replaced by a real
        // directory, and the file is written inside the worktree while `outside` is untouched.
        restore_target_to_file_typed(target, Path::new("dir/target.txt"), Some(repo.path()), true)
            .await
            .expect("--force must unlink blocking symlink ancestor and write inside worktree");
        let dir_meta = fs::symlink_metadata(repo.path().join("dir")).expect("stat dir");
        assert!(dir_meta.is_dir() && !dir_meta.file_type().is_symlink());
        assert_eq!(
            fs::read(repo.path().join("dir/target.txt")).expect("read inside file"),
            b"inside-worktree\n"
        );
        assert_eq!(
            fs::read(&outside_file).expect("read outside after force"),
            b"outside-secret\n"
        );
    }
}
