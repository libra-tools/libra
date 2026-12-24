//! Reset command covering soft/mixed/hard/merge/keep behaviors to move HEAD and align the index or working tree to a chosen commit.

#[cfg(target_os = "linux")]
use std::sync::{Arc, OnceLock};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs, io,
    io::{BufRead, Read, Write},
    path::{Component, Path, PathBuf},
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
        },
    },
};
use serde::Serialize;

use crate::{
    command::{
        diff::{DiffAlgorithm, compute_unified_hunks_with_inter_hunk_context},
        load_object, symlink_target_blob_bytes,
    },
    common_utils::parse_commit_msg,
    internal::{
        branch::{self, Branch},
        db::get_db_conn_instance,
        head::Head,
        patch_mode::{
            AppliedIndexBlob, FileDiff, HunkUse, PatchApplyMode, PatchSessionKind, SessionOptions,
            apply_selected_hunks_to_blob, parse_unified_diff, run_session_with,
        },
        reflog::{ReflogAction, ReflogContext, with_reflog},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_post_envelope_warning},
        object_ext::{BlobExt, TreeExt},
        output::{OutputConfig, emit_json_data},
        path,
        pathspec::{PathspecError, PathspecSet},
        text::short_display_hash,
        util, worktree,
    },
};

const RESET_EXAMPLES: &str = "\
EXAMPLES:
    libra reset HEAD~1                    Move HEAD and reset index to the previous commit
    libra reset --soft HEAD~2             Move HEAD only, keep index and worktree
    libra reset --hard main               Reset HEAD, index, and worktree to branch 'main'
    libra reset --merge HEAD~1            Preserve safe unstaged worktree changes
    libra reset --keep HEAD~1             Refuse if affected paths have local changes
    libra reset src/lib.rs                 Unstage a path back to HEAD
    libra reset HEAD -- src/lib.rs        Unstage a path back to HEAD
    libra reset --pathspec-from-file=paths.txt   Unstage paths read from a file ('-' for stdin)
    libra reset --json --hard HEAD~1      Structured JSON output for agents
    libra reset -p                        Interactively unstage hunks";

pub(crate) const RESET_PATHSPEC_SEPARATOR_FLAG: &str = "__libra-reset-pathspec-separator";
pub(crate) const DEFAULT_RESET_TARGET: &str = "HEAD";

#[derive(Parser, Debug)]
#[command(after_help = RESET_EXAMPLES)]
pub struct ResetArgs {
    /// The commit to reset to (default: HEAD)
    pub target: Option<String>,

    /// Soft reset: only move HEAD pointer
    #[clap(long, group = "mode")]
    pub soft: bool,

    /// Mixed reset: move HEAD and reset index (default)
    #[clap(long, group = "mode")]
    pub mixed: bool,

    /// Hard reset: move HEAD, reset index and working directory
    #[clap(long, group = "mode")]
    pub hard: bool,

    /// Reset HEAD/index and update only safely replaceable working-tree paths,
    /// preserving unstaged changes.
    #[clap(long, group = "mode")]
    pub merge: bool,

    /// Reset HEAD/index while preserving local changes on paths changed between
    /// HEAD and the target.
    #[clap(long, group = "mode")]
    pub keep: bool,

    /// Pathspecs to reset specific files
    #[clap(value_name = "PATH")]
    pub pathspecs: Vec<String>,

    /// Internal flag injected by the top-level CLI when the user typed `--`
    /// inside `reset` arguments. Clap does not preserve the separator itself,
    /// but reset needs to distinguish `reset HEAD` from `reset -- HEAD`.
    #[clap(long = RESET_PATHSPEC_SEPARATOR_FLAG, hide = true)]
    pub pathspec_separator: bool,

    /// Read pathspecs from the given file (`-` for stdin), one per line (or
    /// NUL-separated with --pathspec-file-nul). Mutually exclusive with
    /// command-line pathspecs.
    #[clap(long, value_name = "FILE")]
    pub pathspec_from_file: Option<String>,

    /// Treat --pathspec-from-file input as NUL-separated instead of
    /// line-separated. Requires --pathspec-from-file.
    #[clap(long)]
    pub pathspec_file_nul: bool,

    /// Refresh the index after reset (default; last one wins against
    /// `--no-refresh`).
    #[clap(long = "refresh", overrides_with = "no_refresh")]
    pub refresh: bool,

    /// Do not refresh the index after a mixed reset (last one wins against
    /// `--refresh`).
    #[clap(long = "no-refresh", overrides_with = "refresh")]
    pub no_refresh: bool,

    /// Interactively choose hunks to unstage or apply to the index (`reset -p`).
    #[clap(short = 'p', long = "patch")]
    pub patch: bool,

    /// Auto-advance after each hunk decision (the `reset -p` default). Last
    /// one wins against `--no-auto-advance`.
    #[clap(long = "auto-advance", overrides_with = "no_auto_advance")]
    pub auto_advance: bool,

    /// Stay on the current hunk after `y`/`n` and enable `>`/`<` file
    /// navigation. Requires `-p`.
    #[clap(long = "no-auto-advance", overrides_with = "auto_advance")]
    pub no_auto_advance: bool,

    /// Recover an interrupted `reset --hard` operation by UUID (or pair with
    /// `--list` to inspect recovery manifests, or `--confirm <PATH>` to delete
    /// a quarantined backup).
    #[clap(long = "recover")]
    pub recover: bool,

    /// List `reset --hard` recovery manifests for the current worktree.
    /// Requires `--recover`.
    #[clap(long = "list")]
    pub list: bool,

    /// Confirm deletion of a single quarantined backup path belonging to the
    /// named `--recover <UUID>` manifest.
    #[clap(long = "confirm", value_name = "PATH")]
    pub confirm: Option<String>,

    /// Record removed paths in mixed reset as intent-to-add index entries.
    #[clap(short = 'N', long = "intent-to-add")]
    pub intent_to_add: bool,

    /// Generate patch-mode hunks with `<n>` lines of context (requires `-p`).
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,

    /// Show context between patch-mode hunks up to `<n>` lines (requires `-p`).
    #[clap(long = "inter-hunk-context", value_name = "N")]
    pub inter_hunk_context: Option<usize>,

    /// Recursively update active submodules on reset (last one wins).
    #[clap(
        long = "recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    pub recurse_submodules: bool,

    /// Do not recursively update submodules on reset (last one wins).
    #[clap(
        long = "no-recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    pub no_recurse_submodules: bool,
}

impl ResetArgs {
    /// Whether index stat refresh is enabled after `--refresh`/`--no-refresh`
    /// last-wins resolution (defaults to `true` when neither flag is given).
    pub fn refresh(&self) -> bool {
        !self.no_refresh
    }
}

#[derive(Debug, Clone, Copy)]
enum ResetMode {
    Soft,
    Mixed,
    Hard,
    Merge,
    Keep,
}

impl ResetMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Mixed => "mixed",
            Self::Hard => "hard",
            Self::Merge => "merge",
            Self::Keep => "keep",
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ResetStats {
    files_restored: usize,
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct ResetExecution {
    output: ResetOutput,
    notices: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResetOutput {
    pub mode: String,
    pub target_kind: String,
    pub commit: String,
    pub short_commit: String,
    pub subject: String,
    pub previous_commit: Option<String>,
    pub files_unstaged: usize,
    pub files_restored: usize,
    pub pathspecs: Vec<String>,
}

/// Execute the reset command with the given arguments.
/// Resets the current HEAD to the specified state, with different modes:
/// - Soft: Only moves HEAD pointer
/// - Mixed: Moves HEAD and resets index (default)
/// - Hard: Moves HEAD, resets index and working directory
pub async fn execute(args: ResetArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Extended `reset` options (`GAW-02` / `DEFER-RS-05`) kept in a companion
/// options struct so `ResetArgs`'s public struct layout stays compatible with
/// external struct-literal callers until wired into `ResetArgs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResetExtraOptions {
    /// `-N` / `--intent-to-add`: record removed paths in mixed reset as
    /// stage-0 empty-blob intent-to-add index entries.
    pub intent_to_add: bool,
    /// `-U<n>` / `--unified=<n>`: context lines for `reset -p`.
    pub unified: Option<usize>,
    /// `--inter-hunk-context=<n>`: inter-hunk context lines for `reset -p`.
    pub inter_hunk_context: Option<usize>,
    /// Explicit `--recurse-submodules` (`Some(true)`) or
    /// `--no-recurse-submodules` (`Some(false)`). `None` defers to
    /// `submodule.recurse` config.
    pub recurse_submodules: Option<bool>,
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Moves HEAD/current branch to the resolved target commit.
/// - In mixed mode, rewrites the index from the target tree or pathspecs.
/// - In hard mode, rewrites both the index and working tree.
/// - Emits warnings for recoverable filesystem cleanup issues.
///
/// # Errors
/// Returns [`CliError`] when the repository is missing, the revision or
/// pathspecs cannot be resolved, object reads fail, or HEAD/index/worktree
/// updates fail.
pub async fn execute_safe(args: ResetArgs, output: &OutputConfig) -> CliResult<()> {
    let extra = ResetExtraOptions {
        intent_to_add: args.intent_to_add,
        unified: args.unified,
        inter_hunk_context: args.inter_hunk_context,
        recurse_submodules: if args.recurse_submodules {
            Some(true)
        } else if args.no_recurse_submodules {
            Some(false)
        } else {
            None
        },
    };
    execute_safe_inner(args, extra, output, true).await
}

/// Safe entry point accepting extended `GAW-02` (`-N`, `-U`,
/// `--inter-hunk-context`, `--[no-]recurse-submodules`) options.
#[allow(dead_code)]
pub(crate) async fn execute_safe_with_extra_options(
    args: ResetArgs,
    extra: ResetExtraOptions,
    output: &OutputConfig,
) -> CliResult<()> {
    execute_safe_inner(args, extra, output, true).await
}

/// `reset` as an INTERNAL step of another sequencer command (cherry-pick's
/// `--ff`/`--skip`/`--abort`, `am`'s rollback).
///
/// #477 HF-01: those commands drive their own sequence row, so the
/// external-conclusion rule (ADR-HF-03 item 1) must not fire underneath them —
/// it is the user's own `libra reset` that concludes a stopped item.
pub(crate) async fn execute_safe_internal(args: ResetArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_inner(args, ResetExtraOptions::default(), output, false).await
}

async fn execute_safe_inner(
    args: ResetArgs,
    extra: ResetExtraOptions,
    output: &OutputConfig,
    conclude_sequences: bool,
) -> CliResult<()> {
    if (args.list || args.confirm.is_some()) && !args.recover {
        let option = if args.list { "--list" } else { "--confirm" };
        return Err(
            CliError::command_usage(format!("the option '{option}' requires '--recover'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if args.recover {
        return run_reset_recover(&args, output).await;
    }
    if (args.no_auto_advance || args.auto_advance) && !args.patch {
        let option = if args.no_auto_advance {
            "--no-auto-advance"
        } else {
            "--auto-advance"
        };
        return Err(
            CliError::fatal(format!("the option '{option}' requires '--patch'"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if extra.unified.is_some() && !args.patch {
        return Err(CliError::fatal("the option '--unified' requires '--patch'")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if extra.inter_hunk_context.is_some() && !args.patch {
        return Err(
            CliError::fatal("the option '--inter-hunk-context' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if extra.intent_to_add && (args.soft || args.hard || args.merge || args.keep) {
        return Err(CliError::fatal("the option '-N' requires '--mixed'")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.pathspec_from_file.is_some() && args.patch {
        return Err(CliError::fatal(
            "options '--pathspec-from-file' and '--patch' cannot be used together",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.pathspec_from_file.is_some() && !args.pathspecs.is_empty() {
        return Err(CliError::from(ResetError::PathspecSourceConflict));
    }
    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CliError::from(ResetError::PathspecFileNulRequiresFromFile));
    }
    if args.patch {
        if args.soft || args.mixed || args.hard || args.merge || args.keep {
            return Err(CliError::command_usage(
                "options '--patch' and '--soft/--mixed/--hard/--merge/--keep' cannot be used together",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if output.is_json() {
            return Err(CliError::command_usage(
                "options '--json' and '--patch' cannot be used together",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return run_reset_patch(
            &args,
            extra.unified.unwrap_or(3),
            extra.inter_hunk_context.unwrap_or(0),
        )
        .await;
    }
    let result = run_reset(args, extra, conclude_sequences)
        .await
        .map_err(CliError::from)?;
    render_reset_output(&result.output, output)?;
    if !output.quiet && !output.is_json() {
        for notice in result.notices {
            eprintln!("{notice}");
        }
    }
    for warning in result.warnings {
        emit_post_envelope_warning(warning);
    }
    Ok(())
}

struct ResetPatchCandidate {
    file: FileDiff,
    old_bytes: Vec<u8>,
}

async fn run_reset_patch(
    args: &ResetArgs,
    unified: usize,
    inter_hunk_context: usize,
) -> CliResult<()> {
    util::require_repo().map_err(|_| ResetError::NotInRepo)?;
    let request = normalize_reset_request(args).await?;
    let target_tree = util::resolve_tree_ish_typed(&request.target)
        .await
        .map_err(map_commit_base_error)?;
    let head_oid = Head::current_commit_result()
        .await
        .map_err(map_reset_head_commit_error)?
        .ok_or(ResetError::HeadUnborn)?;
    let head_commit: Commit = load_object(&head_oid)
        .map_err(|error| object_load_error("commit", head_oid.to_string(), error.to_string()))?;
    let unstage = target_tree == head_commit.tree_id;
    let apply_mode = if unstage {
        PatchApplyMode::ResetHead
    } else {
        PatchApplyMode::ResetNotHead
    };
    let session_kind = if unstage {
        PatchSessionKind::Unstage
    } else {
        PatchSessionKind::ApplyToIndex
    };

    let workdir = util::working_dir();
    let current_dir =
        std::env::current_dir().map_err(|source| ResetError::WorktreeRead(source.to_string()))?;
    let pathspecs =
        PathspecSet::from_workdir(&request.pathspecs, &current_dir, &workdir).map_err(|error| {
            CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;

    let index_path = path::index();
    let (mut index, baseline_index_sha256) = load_index_and_baseline_sha256_nofollow(&index_path)?;
    let target_index = index_for_tree(&target_tree)?;
    let mut candidates = collect_reset_patch_candidates(
        &index,
        &target_index,
        &pathspecs,
        unstage,
        unified,
        inter_hunk_context,
    )?;
    candidates.sort_by(|a, b| a.file.path.as_bytes().cmp(b.file.path.as_bytes()));

    let mut session_files: Vec<FileDiff> = candidates.iter().map(|c| c.file.clone()).collect();
    let editor = crate::command::editor::resolve_editor().await;
    let storage_path = util::try_get_storage_path(None).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            ResetError::NotInRepo
        } else {
            ResetError::WorktreeRead(source.to_string())
        }
    })?;
    let edit_path = storage_path.join("ADD_EDIT.patch");
    let index_blobs = candidates.iter().map(|c| c.old_bytes.clone()).collect();
    {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut stdout = std::io::stdout();
        run_session_with(
            &mut session_files,
            &mut input,
            &mut stdout,
            SessionOptions {
                auto_advance: !args.no_auto_advance,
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
        let _ = std::fs::remove_file(&edit_path);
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
        let applied = apply_selected_hunks_to_blob(&candidates[i].old_bytes, file, apply_mode)
            .map_err(|source| {
                CliError::fatal(source.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
        pending.push((file.path.clone(), applied));
    }
    if pending.is_empty() {
        return Ok(());
    }
    apply_reset_patch_pending_under_lock(&index_path, baseline_index_sha256, &mut index, pending)
        .await?;
    Ok(())
}

/// Apply selected patch-mode index edits under `branch-attach.lock ->
/// IndexTxLock -> GitIndexLockGuard`, failing closed if the on-disk index
/// changed while the interactive prompt was open (Codex R9 P1).
async fn apply_reset_patch_pending_under_lock(
    index_path: &Path,
    baseline_index_sha256: Option<[u8; 32]>,
    index: &mut Index,
    pending: Vec<(String, AppliedIndexBlob)>,
) -> Result<(), ResetError> {
    let branch_attach_lock = acquire_reset_branch_attach_lock().await?;
    let tx_lock = crate::utils::index_tx::acquire_lock(index_path)
        .map_err(|source| ResetError::IndexSave(source.to_string()))?;
    let git_lock = crate::utils::index_tx::acquire_git_index_lock(index_path)
        .map_err(|source| ResetError::IndexSave(source.to_string()))?;

    let current_index_sha256 = hash_index_nofollow(index_path)?;
    if current_index_sha256 != baseline_index_sha256 {
        drop(git_lock);
        drop(tx_lock);
        drop(branch_attach_lock);
        return Err(ResetError::IndexSave(
            "concurrent modification: index changed while interactive patch selection was open; aborting without overwriting staged changes"
                .to_string(),
        ));
    }

    for (path, applied) in pending {
        match applied.bytes {
            None => {
                index.remove(&path, 0);
            }
            Some(bytes) => {
                let blob = Blob::from_content_bytes(bytes);
                blob.try_save().map_err(|source| ResetError::ObjectLoad {
                    kind: "blob",
                    object_id: path.clone(),
                    detail: source.to_string(),
                })?;
                let mut entry =
                    IndexEntry::new_from_blob(path.clone(), blob.id, blob.data.len() as u32);
                if let Some(mode) = applied.mode {
                    entry.mode = mode;
                }
                index.update(entry);
            }
        }
    }

    let publish_res = crate::utils::index_tx::publish_with_git_lock_locked_detailed(
        &tx_lock,
        &git_lock,
        index,
        index_path,
        &[],
    )
    .map(|_| ())
    .map_err(|source| ResetError::IndexSave(source.into_inner().to_string()));
    drop(git_lock);
    drop(tx_lock);
    drop(branch_attach_lock);
    publish_res
}

/// Open `index_file` once (no-follow, non-blocking, size-bounded), returning
/// both the parsed [`Index`] and the SHA-256 digest of the exact file bytes
/// loaded (`None` only when `index_file` does not exist).
fn load_index_and_baseline_sha256_nofollow(
    index_file: &Path,
) -> Result<(Index, Option<[u8; 32]>), ResetError> {
    use sha2::Digest as _;

    let Some(mut file) = open_index_file_nofollow(index_file)? else {
        return Ok((Index::new(), None));
    };
    let meta = file
        .metadata()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    if !meta.is_file() {
        return Err(ResetError::IndexLoad(
            "index path is not a regular file".to_string(),
        ));
    }
    if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(ResetError::IndexLoad(format!(
            "index file exceeds maximum size limit ({} bytes)",
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        )));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".libra-idx-patch-")
        .tempfile()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
            return Err(ResetError::IndexLoad(format!(
                "index file exceeds maximum size limit ({} bytes)",
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
            )));
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n])
            .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    }
    tmp.flush()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    let index = Index::load(tmp.path()).map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    Ok((index, Some(hasher.finalize().into())))
}

/// Stream-hash `index_file` (no-follow, non-blocking, size-bounded) in O(1)
/// memory, returning `Ok(None)` only when `index_file` does not exist.
fn hash_index_nofollow(index_file: &Path) -> Result<Option<[u8; 32]>, ResetError> {
    use sha2::Digest as _;

    let Some(mut file) = open_index_file_nofollow(index_file)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    if !meta.is_file() {
        return Err(ResetError::IndexLoad(
            "index path is not a regular file".to_string(),
        ));
    }
    if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(ResetError::IndexLoad(format!(
            "index file exceeds maximum size limit ({} bytes)",
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        )));
    }
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
            return Err(ResetError::IndexLoad(format!(
                "index file exceeds maximum size limit ({} bytes)",
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(hasher.finalize().into()))
}

fn index_for_tree(tree_id: &ObjectHash) -> Result<Index, ResetError> {
    let tree: Tree = load_object(tree_id)
        .map_err(|error| object_load_error("tree", tree_id.to_string(), error.to_string()))?;
    let mut index = Index::new();
    rebuild_index_from_tree_typed(&tree, &mut index, "")?;
    Ok(index)
}

fn collect_reset_patch_candidates(
    index: &Index,
    target_index: &Index,
    pathspecs: &PathspecSet,
    unstage: bool,
    unified: usize,
    inter_hunk_context: usize,
) -> Result<Vec<ResetPatchCandidate>, ResetError> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for path in index.tracked_files() {
        if let Some(name) = path.to_str()
            && pathspecs.matches_path(&path)
        {
            names.insert(name.to_string());
        }
    }
    for path in target_index.tracked_files() {
        if let Some(name) = path.to_str()
            && pathspecs.matches_path(&path)
        {
            names.insert(name.to_string());
        }
    }

    let mut out = Vec::new();
    for path in names {
        let index_entry = index.get(&path, 0);
        let target_entry = target_index.get(&path, 0);
        match (index_entry, target_entry) {
            (Some(index_ent), Some(target_ent))
                if index_ent.hash == target_ent.hash && index_ent.mode == target_ent.mode =>
            {
                continue;
            }
            (None, None) => continue,
            _ => {}
        }
        if let Some(candidate) = build_reset_patch_candidate(
            &path,
            index_entry,
            target_entry,
            unstage,
            unified,
            inter_hunk_context,
        )? {
            out.push(candidate);
        }
    }
    Ok(out)
}

fn build_reset_patch_candidate(
    path: &str,
    index_entry: Option<&IndexEntry>,
    target_entry: Option<&IndexEntry>,
    unstage: bool,
    unified: usize,
    inter_hunk_context: usize,
) -> Result<Option<ResetPatchCandidate>, ResetError> {
    let index_bytes = match index_entry {
        Some(entry) => load_blob_bytes(&entry.hash, path)?,
        None => Vec::new(),
    };
    let target_bytes = match target_entry {
        Some(entry) => load_blob_bytes(&entry.hash, path)?,
        None => Vec::new(),
    };
    let index_mode = index_entry.map(|entry| entry.mode);
    let target_mode = target_entry.map(|entry| entry.mode);
    let binary = patch_bytes_are_binary(&index_bytes) || patch_bytes_are_binary(&target_bytes);

    let (old_bytes, new_bytes, old_mode, new_mode, old_hash, new_hash, added, deleted) = if unstage
    {
        (
            target_bytes,
            index_bytes.clone(),
            target_mode,
            index_mode,
            target_entry.map(|entry| entry.hash),
            index_entry.map(|entry| entry.hash),
            target_entry.is_none() && index_entry.is_some(),
            index_entry.is_none() && target_entry.is_some(),
        )
    } else {
        (
            index_bytes.clone(),
            target_bytes,
            index_mode,
            target_mode,
            index_entry.map(|entry| entry.hash),
            target_entry.map(|entry| entry.hash),
            index_entry.is_none() && target_entry.is_some(),
            target_entry.is_none() && index_entry.is_some(),
        )
    };

    let header = build_reset_patch_header(
        path,
        old_hash.as_ref(),
        new_hash.as_ref(),
        old_mode,
        new_mode,
        added,
        deleted,
        binary,
        !unstage,
    );
    if binary {
        return Ok(Some(ResetPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode,
                new_mode,
                added,
                deleted,
                mode_change: old_mode.zip(new_mode).is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            old_bytes: index_bytes,
        }));
    }

    let old_text = String::from_utf8(old_bytes.clone()).ok();
    let new_text = String::from_utf8(new_bytes).ok();
    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Ok(Some(ResetPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode,
                new_mode,
                added,
                deleted,
                mode_change: old_mode.zip(new_mode).is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            old_bytes: index_bytes,
        }));
    };
    let hunk_body = if old_text == new_text {
        String::new()
    } else {
        compute_unified_hunks_with_inter_hunk_context(
            &old_text,
            &new_text,
            unified,
            inter_hunk_context,
            &DiffAlgorithm::Myers,
        )
    };
    if hunk_body.is_empty() && old_mode == new_mode {
        return Ok(None);
    }
    let mut patch = header;
    patch.push_str(&hunk_body);
    let mut files = parse_unified_diff(&patch).map_err(|source| ResetError::ObjectLoad {
        kind: "patch",
        object_id: path.to_string(),
        detail: source.to_string(),
    })?;
    let Some(mut file) = files.pop() else {
        return Ok(None);
    };
    file.path = path.to_string();
    file.added = added;
    file.deleted = deleted;
    file.old_mode = old_mode;
    file.new_mode = new_mode;
    file.mode_change = old_mode.zip(new_mode).is_some_and(|(a, b)| a != b) && !added && !deleted;
    Ok(Some(ResetPatchCandidate {
        file,
        old_bytes: index_bytes,
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_reset_patch_header(
    path: &str,
    old_hash: Option<&ObjectHash>,
    new_hash: Option<&ObjectHash>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    added: bool,
    deleted: bool,
    binary: bool,
    reverse_names: bool,
) -> String {
    let (left, right) = if reverse_names {
        ("b", "a")
    } else {
        ("a", "b")
    };
    let mut header = format!("diff --git {left}/{path} {right}/{path}\n");
    let old_mode = old_mode.unwrap_or(0o100644);
    if deleted {
        header.push_str(&format!("deleted file mode {old_mode:06o}\n"));
        if let Some(hash) = old_hash {
            header.push_str(&format!("index {}..0000000\n", abbrev7(hash)));
        }
        header.push_str(&format!("--- {left}/{path}\n+++ /dev/null\n"));
        return header;
    }
    if added {
        let new_mode = new_mode.unwrap_or(0o100644);
        header.push_str(&format!("new file mode {new_mode:06o}\n"));
        if let Some(hash) = new_hash {
            header.push_str(&format!("index 0000000..{}\n", abbrev7(hash)));
        }
        header.push_str(&format!("--- /dev/null\n+++ {right}/{path}\n"));
        return header;
    }
    let new_mode = new_mode.unwrap_or(old_mode);
    if old_mode != new_mode {
        header.push_str(&format!("old mode {old_mode:06o}\n"));
        header.push_str(&format!("new mode {new_mode:06o}\n"));
    }
    header.push_str(&format!(
        "index {}..{} {old_mode:06o}\n",
        old_hash.map(abbrev7).unwrap_or_else(|| "0000000".into()),
        new_hash.map(abbrev7).unwrap_or_else(|| "0000000".into())
    ));
    if binary {
        header.push_str(&format!(
            "Binary files {left}/{path} and {right}/{path} differ\n"
        ));
    } else {
        header.push_str(&format!("--- {left}/{path}\n+++ {right}/{path}\n"));
    }
    header
}

fn load_blob_bytes(hash: &ObjectHash, path: &str) -> Result<Vec<u8>, ResetError> {
    let blob: Blob = load_object(hash)
        .map_err(|error| object_load_error("blob", format!("{path} {hash}"), error.to_string()))?;
    Ok(blob.data)
}

fn patch_bytes_are_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

fn abbrev7(hash: &ObjectHash) -> String {
    hash.to_string().chars().take(7).collect()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResetError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("{0}")]
    InvalidRevision(String),

    #[error("ambiguous argument '{0}': both revision and filename")]
    AmbiguousRevisionPath(String),

    #[error("Cannot reset: HEAD is unborn and points to no commit.")]
    HeadUnborn,

    #[error("failed to resolve HEAD commit: {0}")]
    HeadRead(String),

    #[error("stored HEAD reference is corrupt: {0}")]
    HeadCorrupt(String),

    #[error("failed to load {kind} '{object_id}': {detail}")]
    ObjectLoad {
        kind: &'static str,
        object_id: String,
        detail: String,
    },

    #[error("failed to load index: {0}")]
    IndexLoad(String),

    #[error("failed to save index: {0}")]
    IndexSave(String),

    #[error("refusing to reset index: index is a symbolic link")]
    SymlinkIndexUnsupported,

    #[error("failed to update HEAD: {0}")]
    HeadUpdate(String),

    #[error("failed to read working tree: {0}")]
    WorktreeRead(String),

    #[error("failed to restore working tree: {0}")]
    WorktreeRestore(String),

    #[error("{0}")]
    RevisionRead(String),

    #[error("{0}")]
    RevisionCorrupt(String),

    #[error("path contains invalid UTF-8: {0}")]
    InvalidPathspecEncoding(String),

    #[error("Cannot do soft reset with paths.")]
    PathspecWithSoft,

    #[error("Cannot do hard reset with paths.")]
    PathspecWithHard,

    #[error("Cannot do {0} reset with paths.")]
    PathspecWithPreservingMode(&'static str),

    #[error("local changes to '{path}' would be overwritten by reset --{mode}")]
    LocalChangesWouldBeOverwritten { mode: &'static str, path: String },

    #[error("pathspec '{0}' did not match any file(s) known to libra")]
    PathspecNotMatched(String),

    #[error("'--pathspec-from-file' and pathspec arguments cannot be used together")]
    PathspecSourceConflict,

    #[error("the option '--pathspec-file-nul' requires '--pathspec-from-file'")]
    PathspecFileNulRequiresFromFile,

    #[error("line is badly quoted in --pathspec-from-file: {reason}: {line}")]
    BadlyQuotedPathspec { reason: String, line: String },

    #[error(
        "empty string is not a valid pathspec. please use . instead if you meant to match all paths"
    )]
    EmptyPathspec,

    #[error("pathspec '{0}' is outside the repository working directory")]
    PathspecOutsideWorkdir(String),

    #[error("failed to read pathspecs from {path}: {source}")]
    PathspecFileRead {
        path: String,
        #[source]
        source: io::Error,
    },

    /// Refused to reset onto a Libra-managed locked branch (`intent`,
    /// `traces`, …). These refs hold AI-agent state that the user
    /// should not be able to overwrite by `reset`.
    #[error("refusing to reset to locked branch '{0}'")]
    LockedTarget(String),

    /// Refused to move HEAD/index/worktree while HEAD is attached to a
    /// Libra-managed AI branch.
    #[error("refusing to reset locked current branch '{0}'")]
    LockedCurrentBranch(String),

    #[error("this operation must be run in a work tree")]
    WorkTreeRequired,

    #[error("mixed reset is not allowed in a bare repository")]
    MixedInBare,

    #[error("invalid core.bare value '{0}': expected true/false/yes/no/on/off/1/0")]
    InvalidCoreBare(String),

    #[error("cannot read core.bare to classify this repository: {0}")]
    CoreBareRead(String),

    #[error("Cannot do a {0} reset in the middle of a merge.")]
    MiddleOfMerge(&'static str),

    #[error(
        "concurrent modification detected on '{path}' ({detail}); preserved worktree content and quarantined backup at '{backup_path}'"
    )]
    ConcurrentWorktreeChange {
        path: String,
        backup_path: String,
        detail: String,
    },

    #[error("atomic no-replace worktree rename is not supported: {0}")]
    UnsupportedAtomicNoReplace(String),

    #[error("{0}")]
    ExternalRefConflict(String),

    #[error("reset recovery state is corrupt: {0}")]
    RecoveryCorrupt(String),

    #[error("{0}")]
    Config(CliError),

    #[error("failed to recurse into submodule '{path}': {detail}")]
    Submodule { path: String, detail: String },

    #[error("cannot recurse into Git-only submodule '{0}': repository has '.git' without '.libra'")]
    UnsupportedGitOnlySubmodule(String),

    #[error("{primary}; rollback failed: {rollback}")]
    Rollback {
        primary: Box<ResetError>,
        rollback: Box<ResetError>,
    },
}

impl ResetError {
    fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::NotInRepo => StableErrorCode::RepoNotFound,
            Self::InvalidRevision(_) => StableErrorCode::CliInvalidTarget,
            Self::AmbiguousRevisionPath(_) => StableErrorCode::CliInvalidArguments,
            Self::HeadUnborn => StableErrorCode::RepoStateInvalid,
            Self::HeadRead(_) => StableErrorCode::IoReadFailed,
            Self::HeadCorrupt(_) => StableErrorCode::RepoCorrupt,
            Self::ObjectLoad { .. } => StableErrorCode::RepoCorrupt,
            Self::IndexLoad(_) => StableErrorCode::RepoCorrupt,
            Self::IndexSave(_) => StableErrorCode::IoWriteFailed,
            Self::SymlinkIndexUnsupported => StableErrorCode::CliInvalidTarget,
            Self::HeadUpdate(_) => StableErrorCode::IoWriteFailed,
            Self::WorktreeRead(_) => StableErrorCode::IoReadFailed,
            Self::WorktreeRestore(_) => StableErrorCode::IoWriteFailed,
            Self::RevisionRead(_) => StableErrorCode::IoReadFailed,
            Self::RevisionCorrupt(_) => StableErrorCode::RepoCorrupt,
            Self::InvalidPathspecEncoding(_) => StableErrorCode::CliInvalidArguments,
            Self::PathspecWithSoft => StableErrorCode::CliInvalidArguments,
            Self::PathspecWithHard => StableErrorCode::CliInvalidArguments,
            Self::PathspecWithPreservingMode(_) => StableErrorCode::CliInvalidArguments,
            Self::LocalChangesWouldBeOverwritten { .. } => {
                StableErrorCode::ConflictOperationBlocked
            }
            Self::PathspecNotMatched(_) => StableErrorCode::CliInvalidTarget,
            Self::PathspecSourceConflict => StableErrorCode::CliInvalidArguments,
            Self::PathspecFileNulRequiresFromFile => StableErrorCode::CliInvalidArguments,
            Self::BadlyQuotedPathspec { .. } => StableErrorCode::IoReadFailed,
            Self::EmptyPathspec => StableErrorCode::CliInvalidTarget,
            Self::PathspecOutsideWorkdir(_) => StableErrorCode::CliInvalidArguments,
            Self::PathspecFileRead { .. } => StableErrorCode::IoReadFailed,
            Self::LockedTarget(_) => StableErrorCode::CliInvalidTarget,
            Self::LockedCurrentBranch(_) => StableErrorCode::ConflictOperationBlocked,
            Self::WorkTreeRequired => StableErrorCode::RepoStateInvalid,
            Self::MixedInBare => StableErrorCode::RepoStateInvalid,
            Self::InvalidCoreBare(_) => StableErrorCode::CliInvalidArguments,
            Self::CoreBareRead(_) => StableErrorCode::IoReadFailed,
            Self::MiddleOfMerge(_) => StableErrorCode::RepoStateInvalid,
            Self::ConcurrentWorktreeChange { .. } => StableErrorCode::ConflictOperationBlocked,
            Self::UnsupportedAtomicNoReplace(_) => StableErrorCode::Unsupported,
            Self::ExternalRefConflict(_) => StableErrorCode::ConflictOperationBlocked,
            Self::RecoveryCorrupt(_) => StableErrorCode::RepoCorrupt,
            Self::Config(err) => err.stable_code(),
            Self::Submodule { .. } => StableErrorCode::RepoStateInvalid,
            Self::UnsupportedGitOnlySubmodule(_) => StableErrorCode::Unsupported,
            Self::Rollback { primary, .. } => primary.stable_code(),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotInRepo => {
                Some("run 'libra init' to create a repository in the current directory.")
            }
            Self::InvalidRevision(_) => Some("check the revision name and try again."),
            Self::AmbiguousRevisionPath(_) => Some(
                "use '--' to separate paths from revisions, like 'libra reset <revision> -- <file>' or 'libra reset -- <file>'.",
            ),
            Self::HeadUnborn => Some("create a commit first before resetting HEAD."),
            Self::HeadRead(_) => Some("check whether the repository database is readable."),
            Self::HeadCorrupt(_) => Some("the HEAD reference or branch metadata may be corrupted."),
            Self::ObjectLoad { .. } => Some("the object store may be corrupted."),
            Self::IndexLoad(_) => Some("the index file may be corrupted."),
            Self::SymlinkIndexUnsupported => {
                Some("remove or dereference the index symbolic link before running reset.")
            }
            Self::InvalidPathspecEncoding(_) => {
                Some("rename the path or invoke libra from a path representable as UTF-8.")
            }
            Self::PathspecWithSoft => {
                Some("--soft only moves HEAD; use --mixed to reset index for specific paths.")
            }
            Self::PathspecWithHard => Some(
                "--hard updates the working tree; omit pathspecs or use --mixed for specific paths.",
            ),
            Self::PathspecWithPreservingMode(_) => Some(
                "--merge/--keep operate on the whole tree; omit pathspecs or use --mixed for specific paths.",
            ),
            Self::LocalChangesWouldBeOverwritten { .. } => {
                Some("commit or stash the local changes, then retry the reset.")
            }
            Self::PathspecNotMatched(_) => Some("check the path and try again."),
            Self::PathspecSourceConflict => Some(
                "provide pathspecs either on the command line or via --pathspec-from-file, not both.",
            ),
            Self::PathspecOutsideWorkdir(_) => {
                Some("pathspecs must stay within the repository working directory.")
            }
            Self::PathspecFileRead { .. } => {
                Some("check that the pathspec file exists and is readable.")
            }
            Self::LockedTarget(_) => Some(
                "Libra-managed branches like 'intent' and 'traces' cannot be used as reset targets",
            ),
            Self::LockedCurrentBranch(_) => Some("switch to a user branch before running reset"),
            Self::RevisionRead(_) => {
                Some("check whether the repository references and object storage are readable.")
            }
            Self::RevisionCorrupt(_) => {
                Some("the referenced branch, tag, or object metadata may be corrupted.")
            }
            Self::UnsupportedGitOnlySubmodule(_) => Some(
                "initialize or convert the submodule as a Libra repository, or rerun with --no-recurse-submodules.",
            ),
            Self::IndexSave(_)
            | Self::HeadUpdate(_)
            | Self::WorktreeRead(_)
            | Self::WorktreeRestore(_)
            | Self::WorkTreeRequired
            | Self::MixedInBare
            | Self::InvalidCoreBare(_)
            | Self::CoreBareRead(_)
            | Self::MiddleOfMerge(_)
            | Self::PathspecFileNulRequiresFromFile
            | Self::BadlyQuotedPathspec { .. }
            | Self::EmptyPathspec
            | Self::ConcurrentWorktreeChange { .. }
            | Self::UnsupportedAtomicNoReplace(_)
            | Self::ExternalRefConflict(_)
            | Self::RecoveryCorrupt(_)
            | Self::Submodule { .. }
            | Self::Config(_) => None,
            Self::Rollback { primary, .. } => primary.hint(),
        }
    }

    fn is_command_usage(&self) -> bool {
        match self {
            Self::AmbiguousRevisionPath(_) | Self::PathspecOutsideWorkdir(_) => true,
            Self::Rollback { primary, .. } => primary.is_command_usage(),
            _ => false,
        }
    }

    fn explicit_exit_code(&self) -> Option<i32> {
        match self {
            Self::InvalidRevision(_)
            | Self::EmptyPathspec
            | Self::InvalidCoreBare(_)
            | Self::PathspecWithSoft
            | Self::PathspecWithHard
            | Self::PathspecWithPreservingMode(_)
            | Self::PathspecSourceConflict
            | Self::PathspecFileNulRequiresFromFile
            | Self::Submodule { .. }
            | Self::UnsupportedGitOnlySubmodule(_) => Some(128),
            Self::Rollback { primary, .. } => primary.explicit_exit_code(),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ResetError {
    fn from(error: std::io::Error) -> Self {
        ResetError::ObjectLoad {
            kind: "object",
            object_id: "storage".to_string(),
            detail: error.to_string(),
        }
    }
}

impl From<ResetError> for CliError {
    fn from(error: ResetError) -> Self {
        match error {
            ResetError::NotInRepo => CliError::repo_not_found(),
            ResetError::Config(cli) => cli,
            other => {
                let message = other.to_string();
                let stable_code = other.stable_code();
                let mut cli = if other.is_command_usage() {
                    CliError::command_usage(message)
                } else {
                    CliError::fatal(message)
                }
                .with_stable_code(stable_code);

                if let Some(code) = other.explicit_exit_code() {
                    cli = cli.with_exit_code(code);
                }

                if let Some(hint) = other.hint() {
                    cli = cli.with_hint(hint);
                }

                cli
            }
        }
    }
}

fn object_load_error(
    kind: &'static str,
    object_id: impl Into<String>,
    detail: impl Into<String>,
) -> ResetError {
    ResetError::ObjectLoad {
        kind,
        object_id: object_id.into(),
        detail: detail.into(),
    }
}

fn map_reset_head_commit_error(error: branch::BranchStoreError) -> ResetError {
    match error {
        branch::BranchStoreError::Query(detail) => ResetError::HeadRead(detail),
        other => ResetError::HeadCorrupt(other.to_string()),
    }
}

async fn reject_reset_on_ai_managed_current_branch() -> Result<(), ResetError> {
    match Head::current_result()
        .await
        .map_err(map_reset_head_commit_error)?
    {
        Head::Branch(name) if branch::is_ai_managed_branch(&name) => {
            Err(ResetError::LockedCurrentBranch(name))
        }
        _ => Ok(()),
    }
}

/// RAII guard for the repository-wide `branch-attach.lock` shared across
/// `checkout`, `switch`, `cherry-pick`, `worktree`, and `reset` mutations.
enum ResetBranchAttachLock {
    Repo(#[allow(dead_code)] util::BranchAttachLockGuard),
    Scoped(fs::File),
}

impl Drop for ResetBranchAttachLock {
    fn drop(&mut self) {
        if let Self::Scoped(file) = self {
            let _ = file.unlock();
        }
    }
}

async fn acquire_branch_attach_lock_in_storage(
    storage: PathBuf,
) -> Result<ResetBranchAttachLock, ResetError> {
    tokio::task::spawn_blocking(move || {
        let path = storage.join("branch-attach.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        file.lock()?;
        Ok::<ResetBranchAttachLock, io::Error>(ResetBranchAttachLock::Scoped(file))
    })
    .await
    .map_err(|err| {
        ResetError::HeadUpdate(format!("failed to join branch-attach lock worker: {err}"))
    })?
    .map_err(|err| ResetError::HeadUpdate(format!("failed to acquire branch-attach lock: {err}")))
}

async fn acquire_reset_branch_attach_lock() -> Result<ResetBranchAttachLock, ResetError> {
    if let Some(pinned) = crate::internal::worktree_scope::WorktreeScope::request_scope() {
        return acquire_branch_attach_lock_in_storage(pinned.storage.clone()).await;
    }
    util::try_get_storage_path(None).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            ResetError::NotInRepo
        } else {
            ResetError::HeadUpdate(format!("failed to locate repository storage: {source}"))
        }
    })?;
    tokio::task::spawn_blocking(|| {
        crate::utils::util::acquire_branch_attach_lock().map(ResetBranchAttachLock::Repo)
    })
    .await
    .map_err(|err| {
        ResetError::HeadUpdate(format!("failed to join branch-attach lock worker: {err}"))
    })?
    .map_err(|err| ResetError::HeadUpdate(format!("failed to acquire branch-attach lock: {err}")))
}

/// Fail closed before mutating the worktree or recovery manifests when an
/// external Git `<index>.lock` already exists, strictly preserving the
/// `IndexTxLock -> GitIndexLockGuard` lock hierarchy.
fn preflight_git_index_lock(index_path: &Path) -> Result<(), ResetError> {
    let index_lock = crate::utils::index_tx::acquire_lock(index_path)
        .map_err(|err| ResetError::IndexSave(err.to_string()))?;
    let git_lock = crate::utils::index_tx::acquire_git_index_lock(index_path)
        .map_err(|err| ResetError::IndexSave(err.to_string()))?;
    drop(git_lock);
    drop(index_lock);
    Ok(())
}

/// Publish `index` to `index_path` under `IndexTxLock -> GitIndexLockGuard`,
/// updating `*index_written` ONLY if `index_path` was replaced on disk so a
/// pre-replace failure (such as a pre-existing `<index>.lock`) never triggers
/// a doomed index rollback write.
fn publish_index_tracking_replace(
    index: &Index,
    index_path: &Path,
    index_written: &mut bool,
) -> Result<(), ResetError> {
    let lock = crate::utils::index_tx::acquire_lock(index_path)
        .map_err(|err| ResetError::IndexSave(err.to_string()))?;
    match crate::utils::index_tx::publish_with_resolve_undo_locked_detailed(
        &lock,
        index,
        index_path,
        &[],
    ) {
        Ok(_) => {
            *index_written = true;
            Ok(())
        }
        Err(crate::utils::index_tx::LockedPublishError::BeforeReplace(err)) => {
            Err(ResetError::IndexSave(err.to_string()))
        }
        Err(crate::utils::index_tx::LockedPublishError::AfterReplace(err)) => {
            *index_written = true;
            Err(ResetError::IndexSave(err.to_string()))
        }
    }
}

/// Pre-operation-boundary `core.bare` validation for `libra reset` (RS-02 /
/// ADR-RS-03). Wired into `src/cli.rs` before the Operation v2 middleware so
/// an unparseable `core.bare` reports `LBR-CLI-002` (exit 129) instead of
/// tripping Operation v2's `snapshot.rs` working-copy scan (`LBR-INTERNAL-001`).
pub(crate) async fn validate_core_bare_preflight(args: &ResetArgs) -> CliResult<()> {
    if args.recover {
        return Ok(());
    }
    if util::try_get_storage_path(None).is_err() {
        return Ok(());
    }
    if !(args.soft || args.patch) {
        is_bare_repository()
            .await
            .map(|_| ())
            .map_err(CliError::from)?;
    }

    // I670-01 / ADR-I670-02 / GAW-02: fail closed on symlink, non-regular
    // (e.g. FIFO/directory), or oversized `.libra/index` before Operation v2's
    // pre-command snapshot can follow a symlink or block opening a FIFO.
    validate_index_path_is_regular_or_missing(&path::index()).map_err(CliError::from)?;

    Ok(())
}

#[cfg(target_os = "linux")]
async fn get_request_scoped_config(key: &str) -> Result<Option<String>, String> {
    if let Some(entry) = crate::internal::config::current_cli_config_override_last(key) {
        return Ok(Some(entry.value));
    }
    match crate::storage::runtime::detect_current_repo_backend().map_err(|err| err.to_string())? {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|err| err.to_string())?;
            crate::internal::config::ConfigKv::get_with_conn(&db, key)
                .await
                .map(|opt| opt.map(|entry| entry.value))
                .map_err(|err| err.to_string())
        }
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|err| err.to_string())?;
            crate::internal::config::ConfigKv::get_with_store(store.as_ref(), key)
                .await
                .map(|opt| opt.map(|entry| entry.value))
                .map_err(|err| err.to_string())
        }
    }
}

#[cfg(target_os = "linux")]
async fn current_head_commit_for_request_scope()
-> Result<Option<ObjectHash>, crate::internal::branch::BranchStoreError> {
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| crate::internal::branch::BranchStoreError::Query(err.to_string()))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|err| crate::internal::branch::BranchStoreError::Query(err.to_string()))?;
            match Head::current_for_scope_result_with_conn(&db, &scope).await? {
                Head::Branch(name) => Ok(Branch::find_branch_result_with_conn(&db, &name, None)
                    .await?
                    .map(|branch| branch.commit)),
                Head::Detached(commit_hash) => Ok(Some(commit_hash)),
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| crate::internal::branch::BranchStoreError::Query(err.to_string()))?;
            Head::current_commit_for_scope_result_with_store(store.as_ref(), &scope).await
        }
    }
}

async fn is_bare_repository() -> Result<bool, ResetError> {
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_RESET_FAIL_CORE_BARE_READ").is_ok_and(|value| value == "1")
    {
        return Err(ResetError::CoreBareRead(
            "test-injected core.bare read failure".to_string(),
        ));
    }

    util::is_effective_bare_repository()
        .await
        .map_err(|err| match err {
            util::BareClassificationError::InvalidCoreBare(value) => {
                ResetError::InvalidCoreBare(value)
            }
            util::BareClassificationError::ReadFailed(error) => ResetError::CoreBareRead(error),
        })
}

async fn reject_bare_repository_for_mode(mode: ResetMode) -> Result<(), ResetError> {
    if matches!(mode, ResetMode::Soft) {
        return Ok(());
    }
    if !is_bare_repository().await? {
        return Ok(());
    }
    match mode {
        ResetMode::Soft => Ok(()),
        ResetMode::Mixed => Err(ResetError::MixedInBare),
        ResetMode::Hard | ResetMode::Merge | ResetMode::Keep => Err(ResetError::WorkTreeRequired),
    }
}

struct ResetRequest {
    target: String,
    implicit_target: bool,
    pathspecs: Vec<String>,
}

async fn resolve_recurse_submodules(explicit: Option<bool>) -> Result<bool, ResetError> {
    if let Some(flag) = explicit {
        return Ok(flag);
    }
    match crate::internal::config::ConfigKv::get("submodule.recurse").await {
        Ok(Some(entry)) => crate::internal::config::parse_git_bool(&entry.value).ok_or_else(|| {
            ResetError::Config(
                CliError::fatal(format!(
                    "bad boolean config value '{}' for 'submodule.recurse'",
                    entry.value
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            )
        }),
        Ok(None) => Ok(false),
        Err(error) => Err(ResetError::Config(
            CliError::fatal(format!("failed to read submodule.recurse: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )),
    }
}

async fn run_reset(
    args: ResetArgs,
    extra: ResetExtraOptions,
    conclude_sequences: bool,
) -> Result<ResetExecution, ResetError> {
    util::require_repo().map_err(|_| ResetError::NotInRepo)?;
    let recurse_submodules = resolve_recurse_submodules(extra.recurse_submodules).await?;
    let request = normalize_reset_request(&args).await?;

    // Refuse to reset onto a Libra-managed AI branch (`intent`, `traces`,
    // `agent-traces`). `is_ai_managed_revision` strips `~` / `^` / `@`
    // suffixes so attempts like `traces~1` or `intent^` are still rejected,
    // while ordinary branches such as `main` remain valid reset targets.
    if branch::is_ai_managed_revision(&request.target) {
        return Err(ResetError::LockedTarget(request.target.clone()));
    }

    let refresh = args.refresh();
    let mode = if args.soft {
        ResetMode::Soft
    } else if args.hard {
        ResetMode::Hard
    } else if args.merge {
        ResetMode::Merge
    } else if args.keep {
        ResetMode::Keep
    } else {
        ResetMode::Mixed
    };

    if !request.pathspecs.is_empty() {
        if matches!(mode, ResetMode::Soft) {
            return Err(ResetError::PathspecWithSoft);
        }
        if matches!(mode, ResetMode::Hard) {
            return Err(ResetError::PathspecWithHard);
        }
        if matches!(mode, ResetMode::Merge | ResetMode::Keep) {
            return Err(ResetError::PathspecWithPreservingMode(mode.as_str()));
        }

        let _branch_attach_lock = acquire_reset_branch_attach_lock().await?;
        let target = resolve_pathspec_target(&request.target).await?;
        reject_bare_repository_for_mode(mode).await?;
        let changed_paths =
            reset_pathspecs(&request.pathspecs, &target, refresh, extra.intent_to_add).await?;
        let (target_kind, commit, subject) = match target {
            PathspecTarget::Commit(commit_id) => (
                "commit",
                commit_id.to_string(),
                load_commit_summary_or_warn(&commit_id),
            ),
            PathspecTarget::Tree(tree_id) => ("tree", tree_id.to_string(), String::new()),
        };

        // Pathspec resets do not move HEAD, so the user-contract JSON schema
        // (docs/commands/reset.md) promises `previous_commit: null` to signal
        // "HEAD is unchanged". Drop the captured HEAD here so machine
        // consumers can tell pathspec resets apart from full resets without
        // having to compare `commit` against `previous_commit`.
        return Ok(ResetExecution {
            output: ResetOutput {
                mode: mode.as_str().to_string(),
                target_kind: target_kind.to_string(),
                short_commit: short_display_hash(&commit).to_string(),
                commit,
                subject,
                previous_commit: None,
                files_unstaged: changed_paths.len(),
                files_restored: 0,
                pathspecs: changed_paths,
            },
            notices: Vec::new(),
            warnings: Vec::new(),
        });
    }

    // Codex R8 P2 #3: serialize whole-tree reset mutations under the shared
    // repository-wide `branch-attach.lock`, held continuously across HEAD/ref
    // checks, index/worktree mutations, HEAD/branch ref updates, and submodule
    // recursion (strictly preserving `branch-attach.lock -> IndexTxLock ->
    // GitIndexLockGuard -> DB txn`), then released before sequencer conclusion.
    let branch_attach_lock = acquire_reset_branch_attach_lock().await?;

    reject_reset_on_ai_managed_current_branch().await?;

    // I670-01 (ADR-I670-01 / ADR-I670-02 / ADR-I670-03): when HEAD is unborn
    // and no explicit target was supplied, `reset` (default `--mixed`) and
    // `reset --hard` clear the index atomically while leaving working-tree
    // files untouched and keeping HEAD unborn. `--soft` and explicit targets
    // (including explicit `HEAD`) fall through to `resolve_commit` and keep
    // rejecting unborn HEAD with `LBR-REPO-003`.
    if request.implicit_target && matches!(mode, ResetMode::Mixed | ResetMode::Hard) {
        let head_commit = Head::current_commit_result()
            .await
            .map_err(map_reset_head_commit_error)?;
        if head_commit.is_none() {
            reject_bare_repository_for_mode(mode).await?;
            let files_unstaged = clear_index_for_unborn_head(
                extra.intent_to_add && matches!(mode, ResetMode::Mixed),
            )?;
            return Ok(ResetExecution {
                output: ResetOutput {
                    mode: mode.as_str().to_string(),
                    target_kind: "commit".to_string(),
                    commit: String::new(),
                    short_commit: String::new(),
                    subject: String::new(),
                    previous_commit: None,
                    files_unstaged,
                    files_restored: 0,
                    pathspecs: Vec::new(),
                },
                notices: Vec::new(),
                warnings: Vec::new(),
            });
        }
    }

    let previous_commit = Head::current_commit().await.map(|hash| hash.to_string());
    let target_commit_id = resolve_commit(&request.target).await?;
    reject_bare_repository_for_mode(mode).await?;
    reject_middle_of_merge_for_mode(mode)?;

    // ADR-HF-03 items 1, 4 and 5 (#477 HF-01): a user-invoked reset without
    // pathspecs concludes a stopped cherry-pick/revert. The state is snapshotted
    // BEFORE the reset moves the tree (Codex R6) so the conclusion can only ever
    // end the stop this reset actually observed — a sequence started after the
    // reset finished belongs to someone else and is left alone.
    let stopped = if conclude_sequences {
        snapshot_stopped_sequences().await
    } else {
        StoppedSequences::default()
    };
    let stopped_merge = if conclude_sequences {
        crate::command::merge::snapshot_stopped_merge()
    } else {
        Ok(None)
    };
    let mut reset_stats = perform_reset(
        target_commit_id,
        mode,
        &request.target,
        refresh,
        extra.intent_to_add,
        recurse_submodules,
    )
    .await?;
    drop(branch_attach_lock);

    // The reset itself is already durable, so a bookkeeping failure only adds a
    // warning (exit 0) naming the command that finishes the leftover state.
    // Resets run as an internal step of cherry-pick/am keep their caller's
    // sequence intact.
    //
    // ADR-HF-03 item 5 (#477 HF-26): promote/clear an in-progress merge first.
    // A merge-autostash promotion failure leaves both merge sidecars and must
    // not touch cherry-pick/revert state.
    let mut skip_sequence_conclusion = false;
    let mut reset_notices = Vec::new();
    if conclude_sequences {
        match stopped_merge {
            Ok(None) => {}
            Ok(Some(snapshot)) => {
                match crate::command::merge::conclude_stopped_merge(snapshot).await {
                    Ok(concluded) => {
                        reset_notices.extend(concluded.notices);
                        reset_stats.warnings.extend(concluded.warnings);
                    }
                    Err(warning) => {
                        reset_stats.warnings.push(warning);
                        skip_sequence_conclusion = true;
                    }
                }
            }
            Err(error) => {
                reset_stats.warnings.push(format!(
                    "reset completed, but the in-progress merge state could not be read: {error}; \
                     finish or abort it with `libra merge --abort`"
                ));
                skip_sequence_conclusion = true;
            }
        }
    }
    if conclude_sequences
        && !skip_sequence_conclusion
        && (!matches!(&stopped.cherry_pick, Ok(None)) || !matches!(&stopped.revert, Ok(None)))
    {
        // No snapshot means no recovery state to conclude or warn about. A
        // snapshot read error still needs a warning, so only Ok(None) is absent.
        // Soft reset leaves the index untouched, and merge reset carries its
        // unmerged stages. Keep recovery metadata until the conflict is gone.
        // This check follows a durable reset: a read failure must warn without
        // turning the already-completed ref/worktree change into a failure.
        match load_existing_index_or_empty(&path::index()) {
            Ok(index) if unmerged_paths(&index).is_empty() => {
                started_after_reset_seam().await?;
                reset_stats
                    .warnings
                    .extend(conclude_stopped_sequences(stopped).await);
            }
            Ok(_) => reset_stats.warnings.push(
                "reset completed, but the index still has unresolved conflicts; stopped sequences were preserved. Inspect 'libra status', then resolve and continue the existing operation or abort it to restore its saved state".to_string(),
            ),
            Err(error) => reset_stats.warnings.push(format!(
                "reset completed, but the index could not be read: {error}; stopped sequences were preserved. Restore or repair this worktree's index before continuing or aborting the existing operation"
            )),
        }
    }

    let subject = load_commit_summary_or_warn(&target_commit_id);
    let commit = target_commit_id.to_string();
    Ok(ResetExecution {
        output: ResetOutput {
            mode: mode.as_str().to_string(),
            target_kind: "commit".to_string(),
            short_commit: short_display_hash(&commit).to_string(),
            commit,
            subject,
            previous_commit,
            files_unstaged: 0,
            files_restored: reset_stats.files_restored,
            pathspecs: Vec::new(),
        },
        notices: reset_notices,
        warnings: reset_stats.warnings,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathspecTarget {
    Commit(ObjectHash),
    Tree(ObjectHash),
}

async fn resolve_pathspec_target(reference: &str) -> Result<PathspecTarget, ResetError> {
    match resolve_commit(reference).await {
        Ok(commit_id) => Ok(PathspecTarget::Commit(commit_id)),
        Err(commit_err @ ResetError::InvalidRevision(_)) => {
            match util::resolve_tree_ish_typed(reference).await {
                Ok(tree_id) => Ok(PathspecTarget::Tree(tree_id)),
                Err(util::CommitBaseError::ReadFailure(message)) => {
                    Err(ResetError::RevisionRead(message))
                }
                Err(util::CommitBaseError::CorruptReference(message)) => {
                    Err(ResetError::RevisionCorrupt(message))
                }
                Err(_) => Err(commit_err),
            }
        }
        Err(error) => Err(error),
    }
}

async fn normalize_reset_request(args: &ResetArgs) -> Result<ResetRequest, ResetError> {
    // Effective pathspecs may come from the command line or from
    // `--pathspec-from-file` (mutually exclusive; `-` reads stdin). Both
    // sources flow through the same `reset_pathspecs` execution and
    // containment checks below.
    let mut pathspecs = resolve_effective_pathspecs(args)?;
    let implicit_target = args.target.is_none() && !args.pathspec_separator;
    let target = args
        .target
        .as_deref()
        .unwrap_or(DEFAULT_RESET_TARGET)
        .to_string();

    if args.pathspec_separator || args.target.is_none() || args.pathspec_from_file.is_some() {
        return Ok(ResetRequest {
            target,
            implicit_target,
            pathspecs,
        });
    }

    let Some(target_arg) = args.target.as_deref() else {
        return Ok(ResetRequest {
            target,
            implicit_target,
            pathspecs,
        });
    };
    let resolves_as_revision =
        target_resolves_as_revision(target_arg, !pathspecs.is_empty()).await?;
    if resolves_as_revision {
        if pathspec_exists_in_worktree(target_arg) {
            return Err(ResetError::AmbiguousRevisionPath(target_arg.to_string()));
        }
        return Ok(ResetRequest {
            target,
            implicit_target: false,
            pathspecs,
        });
    }

    if pathspec_matches_known_path(target_arg).await? {
        pathspecs.insert(0, target_arg.to_string());
        return Ok(ResetRequest {
            target: DEFAULT_RESET_TARGET.to_string(),
            implicit_target: true,
            pathspecs,
        });
    }

    Ok(ResetRequest {
        target,
        implicit_target: false,
        pathspecs,
    })
}

async fn target_resolves_as_revision(
    target: &str,
    allow_tree_ish: bool,
) -> Result<bool, ResetError> {
    if allow_tree_ish {
        match resolve_pathspec_target(target).await {
            Ok(_) => Ok(true),
            Err(ResetError::InvalidRevision(_)) | Err(ResetError::HeadUnborn) => Ok(false),
            Err(error) => Err(error),
        }
    } else {
        match resolve_commit(target).await {
            Ok(_) => Ok(true),
            Err(ResetError::InvalidRevision(_)) | Err(ResetError::HeadUnborn) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

async fn pathspec_matches_known_path(pathspec: &str) -> Result<bool, ResetError> {
    let absolute = util::workdir_to_absolute(PathBuf::from(pathspec));
    if absolute.symlink_metadata().is_ok() {
        return Ok(true);
    }
    if !util::is_sub_path(&absolute, util::working_dir()) {
        return Ok(false);
    }

    let relative_path = util::workdir_to_current(PathBuf::from(pathspec));
    let path_str = relative_path
        .to_str()
        .ok_or_else(|| ResetError::InvalidPathspecEncoding(relative_path.display().to_string()))?;

    let index = load_existing_index_or_empty(&path::index())?;
    let all_paths = all_index_paths(&index);
    let dir_prefix = format!("{path_str}/");
    if all_paths
        .iter()
        .any(|entry_path| entry_path == path_str || entry_path.starts_with(&dir_prefix))
    {
        return Ok(true);
    }

    let Some(head_commit_id) = Head::current_commit_result()
        .await
        .map_err(map_reset_head_commit_error)?
    else {
        return Ok(false);
    };
    let commit: Commit = load_object(&head_commit_id)
        .map_err(|e| object_load_error("commit", head_commit_id.to_string(), e.to_string()))?;
    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;
    find_tree_item(&tree, path_str).map(|item| item.is_some())
}

fn pathspec_exists_in_worktree(pathspec: &str) -> bool {
    let absolute = util::workdir_to_absolute(PathBuf::from(pathspec));
    absolute.symlink_metadata().is_ok() && util::is_sub_path(&absolute, util::working_dir())
}

fn all_index_paths(index: &Index) -> BTreeSet<String> {
    (0..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| entry.name.clone())
        .collect()
}

fn make_intent_to_add_entry(path: String, mode: u32) -> IndexEntry {
    let mut entry = IndexEntry::new_from_blob(path, Blob::from_content_bytes(Vec::new()).id, 0);
    entry.mode = if mode == 0 { 0o100644 } else { mode };
    entry.flags.intent_to_add = true;
    entry.flags.extended = entry.flags.extended_word().is_some();
    entry
}

fn has_index_df_conflict(index: &Index, path_str: &str) -> bool {
    let mut prefix_end = 0;
    while let Some(slash_offset) = path_str[prefix_end..].find('/') {
        let ancestor = &path_str[..prefix_end + slash_offset];
        if index.get(ancestor, 0).is_some() {
            return true;
        }
        prefix_end += slash_offset + 1;
    }
    let child_prefix = format!("{path_str}/");
    index
        .tracked_entries(0)
        .into_iter()
        .any(|entry| entry.name.starts_with(&child_prefix))
}

fn preserve_removed_entries_as_intent_to_add(previous: &Index, rebuilt: &mut Index) {
    let mut prev_entries: std::collections::BTreeMap<String, u32> =
        std::collections::BTreeMap::new();
    for stage in 0..=3 {
        for entry in previous.tracked_entries(stage) {
            prev_entries.entry(entry.name.clone()).or_insert(entry.mode);
        }
    }
    for (name, mode) in prev_entries {
        if rebuilt.get(&name, 0).is_none() && !has_index_df_conflict(rebuilt, &name) {
            rebuilt.add(make_intent_to_add_entry(name, mode));
        }
    }
}

fn clear_index_for_unborn_head(intent_to_add: bool) -> Result<usize, ResetError> {
    let index_path = path::index();
    let existing = load_existing_index_or_empty(&index_path)?;
    let existing_entries = all_index_paths(&existing).len();

    let parent = index_path.parent().ok_or_else(|| {
        ResetError::IndexSave(format!(
            "index path '{}' has no parent",
            index_path.display()
        ))
    })?;
    let mut new_index = Index::new();
    if intent_to_add && existing_entries > 0 {
        preserve_removed_entries_as_intent_to_add(&existing, &mut new_index);
    }
    crate::utils::index_tx::publish(&new_index, &index_path)
        .map_err(|err| ResetError::IndexSave(err.to_string()))?;

    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL")
            .is_ok_and(|value| value == "1")
    {
        return Err(ResetError::IndexSave(
            "test-injected post-replace directory fsync failure".to_string(),
        ));
    }

    crate::internal::worktree_io::recovery::fsync_dir(parent)
        .map_err(|err| ResetError::IndexSave(format!("failed to fsync index directory: {err}")))?;
    Ok(existing_entries)
}

/// Reset specific files in the index to their state in the target commit or tree.
/// This function only affects the index, not the working directory.
async fn reset_pathspecs(
    pathspecs: &[String],
    target: &PathspecTarget,
    refresh: bool,
    intent_to_add: bool,
) -> Result<Vec<String>, ResetError> {
    // Rebuild the target index before applying pathspecs. Besides providing
    // the exact target entries, this validates every traversed subtree. A
    // corrupt nested tree must be reported as repository corruption rather
    // than being mistaken for a path that should simply be removed from the
    // current index.
    let target_index = match target {
        PathspecTarget::Commit(commit_id) => index_for_commit(commit_id)?,
        PathspecTarget::Tree(tree_id) => index_for_tree(tree_id)?,
    };

    let index_file = path::index();
    let mut index = load_existing_index_or_empty(&index_file)?;
    let index_file_mtime = index_file_mtime_nofollow(&index_file);

    // Containment and parsing (RS-11 / ADR-RS-13 / GAW-02): compile the whole
    // pathspec list against the current working directory and repository
    // worktree so plain names match files and directory prefixes (including
    // `.`, `./`, and subdir-relative paths), wildcards/`:(magic)` keep their
    // shared-engine semantics, and escaping paths (`..`) fail closed with
    // `LBR-CLI-002`. Matching Git (`builtin/reset.c` / TC-2605 / t7107#9),
    // positive pathspecs that match no entry succeed as a no-op (exit 0).
    let set = reset_pathspec_set(pathspecs)?;

    let mut all_candidates = all_index_paths(&target_index);
    all_candidates.extend(all_index_paths(&index));

    let selected_paths: Vec<String> = all_candidates
        .into_iter()
        .filter(|path_str| set.matches_path(Path::new(path_str)))
        .collect();

    let mut changed = false;
    let mut changed_paths = Vec::new();

    for path_str in &selected_paths {
        // ADR-RS-13: remove all stages (0..=3) for every selected path before
        // installing the target stage-0 entry (if present in target).
        let mut had_any_stage = false;
        let mut prev_mode: Option<u32> = None;
        for stage in 0..=3 {
            if let Some(removed) = index.remove(path_str, stage) {
                if prev_mode.is_none() {
                    prev_mode = Some(removed.mode);
                }
                had_any_stage = true;
            }
        }

        if let Some(target_entry) = target_index.get(path_str, 0) {
            // File/directory conflict cleanup (ADR-RS-13 / Git `read-cache.c`):
            // when installing a stage-0 entry, remove conflicting stage-0 file
            // ancestors and stage-0 descendant entries even if outside the
            // selected set, while preserving unselected stage 1..=3 conflicts.
            let mut prefix_end = 0;
            while let Some(slash_offset) = path_str[prefix_end..].find('/') {
                let ancestor = &path_str[..prefix_end + slash_offset];
                let _ = index.remove(ancestor, 0);
                prefix_end += slash_offset + 1;
            }
            let child_prefix = format!("{path_str}/");
            let conflicting_children: Vec<String> = index
                .tracked_entries(0)
                .into_iter()
                .filter(|entry| entry.name.starts_with(&child_prefix))
                .map(|entry| entry.name.clone())
                .collect();
            for child in conflicting_children {
                let _ = index.remove(&child, 0);
            }

            let blob: git_internal::internal::object::blob::Blob = load_object(&target_entry.hash)
                .map_err(|e| {
                    object_load_error("blob", target_entry.hash.to_string(), e.to_string())
                })?;
            let mut entry = IndexEntry::new_from_blob(
                path_str.clone(),
                target_entry.hash,
                blob.data.len() as u32,
            );
            entry.mode = target_entry.mode;
            index.add(entry);
            changed = true;
            changed_paths.push(path_str.clone());
        } else if had_any_stage {
            if intent_to_add && !has_index_df_conflict(&index, path_str) {
                index.add(make_intent_to_add_entry(
                    path_str.clone(),
                    prev_mode.unwrap_or(0o100644),
                ));
            }
            changed = true;
            changed_paths.push(path_str.clone());
        }
    }

    let mut index_dirty = changed;
    if !selected_paths.is_empty() && refresh {
        let file_mode = crate::internal::config::core_file_mode()
            .await
            .map_err(ResetError::Config)?;
        let refresh_outcome = refresh_reset_index_stat(
            &mut index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
        if refresh_outcome.index_changed {
            index_dirty = true;
        }
    }

    if index_dirty {
        crate::utils::index_tx::publish(&index, &index_file)
            .map_err(|e| ResetError::IndexSave(e.to_string()))?;
    }
    Ok(changed_paths)
}

/// Upper bound on `--pathspec-from-file` input (file or stdin) to guard against
/// OOM / DoS from a pathological input. Matches `libra add`'s limit so both
/// commands share one ceiling.
const MAX_PATHSPEC_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// Build a shared-engine pathspec set for `reset`, resolving relative paths
/// against the current directory when inside the repository worktree.
fn reset_pathspec_set(raw: &[String]) -> Result<PathspecSet, ResetError> {
    let workdir = util::working_dir();
    let current_dir = std::env::current_dir().map_err(|error| {
        ResetError::PathspecOutsideWorkdir(format!("failed to resolve current directory: {error}"))
    })?;
    let canonical_workdir = fs::canonicalize(&workdir).unwrap_or_else(|_| workdir.clone());
    let canonical_cwd = fs::canonicalize(&current_dir).unwrap_or_else(|_| current_dir.clone());
    let base_dir = if util::is_sub_path(&canonical_cwd, &canonical_workdir) {
        canonical_cwd
    } else {
        canonical_workdir.clone()
    };
    PathspecSet::from_workdir(raw, &base_dir, &canonical_workdir).map_err(|error| match error {
        PathspecError::OutsideRepository { spec, .. } => ResetError::PathspecOutsideWorkdir(spec),
        other => ResetError::PathspecNotMatched(other.to_string()),
    })
}

/// Resolve the pathspecs the reset should operate on.
///
/// Pathspecs come from exactly one source: the command line, or
/// `--pathspec-from-file` (`-` reads stdin). Supplying both is a fatal conflict
/// ([`ResetError::PathspecSourceConflict`], exit 128), and `--pathspec-file-nul`
/// requires `--pathspec-from-file` ([`ResetError::PathspecFileNulRequiresFromFile`],
/// exit 128), matching Git.
fn resolve_effective_pathspecs(args: &ResetArgs) -> Result<Vec<String>, ResetError> {
    match args.pathspec_from_file.as_deref() {
        Some(file) => {
            if !args.pathspecs.is_empty() {
                return Err(ResetError::PathspecSourceConflict);
            }
            read_pathspec_from_file(file, args.pathspec_file_nul)
        }
        None => {
            if args.pathspec_file_nul {
                return Err(ResetError::PathspecFileNulRequiresFromFile);
            }
            if args.pathspecs.iter().any(|p| p.is_empty()) {
                return Err(ResetError::EmptyPathspec);
            }
            Ok(args.pathspecs.clone())
        }
    }
}

/// Read pathspecs from `path` (a file, or `-` for stdin), streaming.
///
/// Items are separated by NUL when `nul` is set (`--pathspec-file-nul`),
/// otherwise by newline (a trailing `\r` is stripped so CRLF files work). Raw
/// empty items are dropped. In newline mode, items starting with `"` are
/// decoded via [`crate::utils::text::decode_c_quoted`]; malformed quotes fail
/// with [`ResetError::BadlyQuotedPathspec`] (`LBR-IO-001`, exit 128), and an
/// item that decodes to the empty string (`""`) fails with
/// [`ResetError::EmptyPathspec`] (`LBR-CLI-003`, exit 129) so an empty-quoted
/// list never falls through to a whole-tree reset. NUL mode does not decode
/// quotes. Input is read incrementally via [`BufRead::read_until`] and bounded
/// at [`MAX_PATHSPEC_FILE_BYTES`].
fn read_pathspec_from_file(path: &str, nul: bool) -> Result<Vec<String>, ResetError> {
    let separator = if nul { b'\0' } else { b'\n' };
    let (label, reader): (String, Box<dyn Read>) = if path == "-" {
        ("<stdin>".to_string(), Box::new(io::stdin().lock()))
    } else {
        // Fail fast on an oversized file without opening/reading it.
        let meta = fs::metadata(path).map_err(|source| ResetError::PathspecFileRead {
            path: path.to_string(),
            source,
        })?;
        if meta.len() > MAX_PATHSPEC_FILE_BYTES {
            return Err(ResetError::PathspecFileRead {
                path: path.to_string(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pathspec file exceeds the 128 MiB limit",
                ),
            });
        }
        let file = fs::File::open(path).map_err(|source| ResetError::PathspecFileRead {
            path: path.to_string(),
            source,
        })?;
        (path.to_string(), Box::new(file))
    };

    // `take` bounds the total read so an unbounded stdin pipe cannot exhaust
    // memory; `total` enforces the cap precisely as bytes are consumed.
    let mut reader = io::BufReader::new(reader.take(MAX_PATHSPEC_FILE_BYTES + 1));
    let mut items = Vec::new();
    let mut chunk = Vec::new();
    let mut total: u64 = 0;
    loop {
        chunk.clear();
        let read = reader.read_until(separator, &mut chunk).map_err(|source| {
            ResetError::PathspecFileRead {
                path: label.clone(),
                source,
            }
        })?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_PATHSPEC_FILE_BYTES {
            return Err(ResetError::PathspecFileRead {
                path: label.clone(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pathspec input exceeds the 128 MiB limit",
                ),
            });
        }
        if chunk.last() == Some(&separator) {
            chunk.pop();
        }
        if !nul && chunk.last() == Some(&b'\r') {
            chunk.pop();
        }
        if chunk.is_empty() {
            continue;
        }
        let item = std::str::from_utf8(&chunk)
            .map_err(|_| ResetError::InvalidPathspecEncoding(label.clone()))?;
        if nul {
            items.push(item.to_string());
        } else {
            match crate::utils::text::decode_c_quoted(item) {
                Ok(Some(decoded)) => {
                    if decoded.is_empty() {
                        return Err(ResetError::EmptyPathspec);
                    }
                    items.push(decoded);
                }
                Ok(None) => items.push(item.to_string()),
                Err(reason) => {
                    return Err(ResetError::BadlyQuotedPathspec {
                        reason,
                        line: item.to_string(),
                    });
                }
            }
        }
    }
    Ok(items)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResetIndexValue {
    hash: ObjectHash,
    mode: u32,
}

struct GuardedResetPlan {
    target_index: Index,
    worktree_updates: Vec<(PathBuf, Option<ResetIndexValue>)>,
}

#[derive(Debug)]
struct IndexSnapshot {
    existed: bool,
    bytes: Vec<u8>,
}

fn merge_state_probe_failpoint() -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var_os("LIBRA_TEST").is_some()
            && std::env::var_os("LIBRA_TEST_RESET_FAIL_MERGE_STATE_PROBE").is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

/// Refuse whole-tree `--soft` and `--keep` resets while a merge is in progress
/// or the index contains unmerged entries (RS-03 / ADR-RS-04 / Git
/// `die_if_unmerged_cache`).
fn reject_middle_of_merge_for_mode(mode: ResetMode) -> Result<(), ResetError> {
    if !matches!(mode, ResetMode::Soft | ResetMode::Keep) {
        return Ok(());
    }
    if merge_state_probe_failpoint() {
        return Err(ResetError::WorktreeRead(
            "test-injected merge-state probe failure".to_string(),
        ));
    }
    let in_merge = crate::command::merge::merge_in_progress().map_err(ResetError::WorktreeRead)?;
    if in_merge {
        return Err(ResetError::MiddleOfMerge(mode.as_str()));
    }
    let index = load_existing_index_or_empty(&path::index())?;
    if !unmerged_paths(&index).is_empty() {
        return Err(ResetError::MiddleOfMerge(mode.as_str()));
    }
    Ok(())
}

#[cfg(test)]
#[derive(Debug)]
enum WorktreeSnapshotKind {
    Missing,
    Directory,
    /// Guarded modes only replace paths whose worktree entry matches stage 0,
    /// so the existing object is an exact, bounded rollback source. Keeping its
    /// object reference avoids buffering arbitrarily large tracked files in RAM.
    Tracked(ResetIndexValue),
}

#[cfg(test)]
#[derive(Debug)]
struct WorktreePathSnapshot {
    path: PathBuf,
    kind: WorktreeSnapshotKind,
}

fn validate_guarded_relative_path(path: &Path) -> Result<(), ResetError> {
    let mut components = path.components();
    let first = components.next();
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || !matches!(first, Some(Component::Normal(_)))
        || components.any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ResetError::RevisionCorrupt(format!(
            "unsafe path '{}' in reset index/tree",
            path.display()
        )));
    }
    if matches!(
        first,
        Some(Component::Normal(name)) if name.to_string_lossy().eq_ignore_ascii_case(".libra")
    ) {
        return Err(ResetError::RevisionCorrupt(format!(
            "reset index/tree path '{}' targets repository metadata",
            path.display()
        )));
    }
    Ok(())
}

fn reset_guard_error(error: crate::utils::error::CliError) -> ResetError {
    let mut message = error.message().to_string();
    if let Some(hint) = error.hints().first()
        && !hint.as_str().trim().is_empty()
    {
        message.push_str("\nHint: ");
        message.push_str(hint.as_str().trim());
    }
    ResetError::RevisionCorrupt(message)
}

/// Collect every tree entry path (including directories and gitlinks) as a
/// canonical `/`-separated key after validating each single entry name.
fn collect_tree_worktree_keys(
    tree: &Tree,
    prefix: &str,
    keys: &mut Vec<String>,
) -> Result<(), ResetError> {
    for item in &tree.tree_items {
        libra_core::utils::path_ntfs::validate_tree_entry_name(&item.name).map_err(
            |violation| {
                ResetError::RevisionCorrupt(format!(
                    "unsafe tree entry name {:?} in reset target: {violation}",
                    item.name
                ))
            },
        )?;
        let key = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        keys.push(key.clone());
        if item.mode == TreeItemMode::Tree {
            let subtree: Tree = load_object(&item.id)
                .map_err(|e| object_load_error("tree", item.id.to_string(), e.to_string()))?;
            collect_tree_worktree_keys(&subtree, &key, keys)?;
        }
    }
    Ok(())
}

pub(crate) async fn preflight_tree_worktree_entries<I>(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
    extra_paths: I,
) -> Result<Vec<String>, ResetError>
where
    I: IntoIterator<Item = String>,
{
    let mut keys = Vec::new();
    collect_tree_worktree_keys(tree, prefix, &mut keys)?;
    keys.extend(extra_paths);
    libra_core::utils::path_ntfs::guard_worktree_paths(workdir, &keys)
        .await
        .map_err(reset_guard_error)?;
    Ok(keys)
}

/// Return the worktree-relative path of the first existing non-directory or
/// symlink ancestor beneath `workdir` without ever following symlinks.
/// A missing ancestor is safe: writes may create it.
fn blocking_worktree_ancestor_rel(
    workdir: &Path,
    relative_path: &Path,
) -> Result<Option<PathBuf>, ResetError> {
    validate_guarded_relative_path(relative_path)?;
    let mut abs_cursor = workdir.to_path_buf();
    let mut rel_cursor = PathBuf::new();
    let component_count = relative_path.components().count();
    for component in relative_path
        .components()
        .take(component_count.saturating_sub(1))
    {
        abs_cursor.push(component.as_os_str());
        rel_cursor.push(component.as_os_str());
        match fs::symlink_metadata(&abs_cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Ok(Some(rel_cursor));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect ancestor {}: {error}",
                    abs_cursor.display()
                )));
            }
        }
    }
    Ok(None)
}

/// Return the first existing non-directory or symlink ancestor without ever
/// following it. A missing ancestor is safe: guarded writes may create it.
fn blocking_worktree_ancestor(relative_path: &Path) -> Result<Option<PathBuf>, ResetError> {
    let workdir = util::request_working_dir();
    Ok(blocking_worktree_ancestor_rel(&workdir, relative_path)?.map(|rel| workdir.join(rel)))
}

/// Capture physical identity of `rel_path` beneath `workdir`, treating any path
/// whose leading ancestor is a symlink or non-directory as physically absent
/// (never traversing leading symlinks or hitting `ELOOP`).
fn capture_worktree_physical_identity(
    workdir: &Path,
    rel_path: &Path,
    context: &str,
) -> Result<Option<crate::internal::worktree_io::recovery::FilePhysicalIdentity>, ResetError> {
    if blocking_worktree_ancestor_rel(workdir, rel_path)?.is_some() {
        return Ok(None);
    }
    crate::internal::worktree_io::recovery::capture_physical_identity(workdir, rel_path)
        .map_err(|e| ResetError::WorktreeRead(format!("{context} {}: {e}", rel_path.display())))
}

/// Check whether `rel_path` beneath `workdir` matches the expected tree entry
/// without traversing any leading symlink or non-directory ancestor.
fn worktree_entry_matches_beneath(
    workdir: &Path,
    rel_path: &Path,
    mode: TreeItemMode,
    expected: &[u8],
    symlinks_enabled: bool,
) -> Result<bool, ResetError> {
    if blocking_worktree_ancestor_rel(workdir, rel_path)?.is_some() {
        return Ok(false);
    }
    worktree_entry_matches(&workdir.join(rel_path), mode, expected, symlinks_enabled)
}

/// Whether `path` is a regular file containing the exact raw LFS pointer text
/// from `expected`. Hard reset uses this to re-run smudging even though a raw
/// pointer also compares equal as a fallback content form for `--merge`/`--keep`.
fn worktree_file_is_raw_lfs_pointer(path: &Path, expected: &[u8]) -> Result<bool, ResetError> {
    if crate::utils::lfs::parse_pointer_data(expected).is_none() {
        return Ok(false);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect file {}: {}",
                path.display(),
                error
            )));
        }
    };
    if !metadata.file_type().is_file() {
        return Ok(false);
    }
    let mut file = fs::File::open(path).map_err(|error| {
        ResetError::WorktreeRead(format!("failed to read file {}: {}", path.display(), error))
    })?;
    let mut existing = Vec::new();
    (&mut file)
        .take((expected.len() as u64).saturating_add(1))
        .read_to_end(&mut existing)
        .map_err(|error| {
            ResetError::WorktreeRead(format!("failed to read file {}: {}", path.display(), error))
        })?;
    Ok(existing == expected)
}

fn index_for_commit(commit_id: &ObjectHash) -> Result<Index, ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|error| object_load_error("commit", commit_id.to_string(), error.to_string()))?;
    let tree: Tree = load_object(&commit.tree_id).map_err(|error| {
        object_load_error("tree", commit.tree_id.to_string(), error.to_string())
    })?;
    let mut index = Index::new();
    rebuild_index_from_tree_typed(&tree, &mut index, "")?;
    Ok(index)
}

fn stage_zero_values(index: &Index) -> Result<HashMap<PathBuf, ResetIndexValue>, ResetError> {
    let mut values = HashMap::new();
    for path in index.tracked_files() {
        validate_guarded_relative_path(&path)?;
        let path_str = path
            .to_str()
            .ok_or_else(|| ResetError::InvalidPathspecEncoding(path.display().to_string()))?;
        let entry = index.get(path_str, 0).ok_or_else(|| {
            ResetError::IndexLoad(format!(
                "stage-0 entry disappeared for '{}'",
                path.display()
            ))
        })?;
        values.insert(
            path,
            ResetIndexValue {
                hash: entry.hash,
                mode: entry.mode,
            },
        );
    }
    Ok(values)
}

fn index_mode_to_tree_mode(mode: u32) -> Result<TreeItemMode, ResetError> {
    match mode & 0o170000 {
        0o100000 if mode & 0o111 != 0 => Ok(TreeItemMode::BlobExecutable),
        0o100000 => Ok(TreeItemMode::Blob),
        0o120000 => Ok(TreeItemMode::Link),
        0o160000 => Ok(TreeItemMode::Commit),
        _ => Err(ResetError::RevisionCorrupt(format!(
            "unsupported index mode {mode:o}"
        ))),
    }
}

fn worktree_matches_value(
    relative_path: &Path,
    value: Option<ResetIndexValue>,
    symlinks_enabled: bool,
) -> Result<bool, ResetError> {
    if blocking_worktree_ancestor(relative_path)?.is_some() {
        return Ok(value.is_none());
    }
    let full_path = util::request_working_dir().join(relative_path);
    let Some(value) = value else {
        return match fs::symlink_metadata(&full_path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
            Ok(_) => Ok(false),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(true)
            }
            Err(error) => Err(ResetError::WorktreeRead(format!(
                "failed to inspect {}: {error}",
                full_path.display()
            ))),
        };
    };
    if (value.mode & 0o170000) == 0o160000 {
        return Err(ResetError::WorktreeRead(format!(
            "submodule worktree entry '{}' is not supported by reset --merge/--keep",
            relative_path.display()
        )));
    }
    let blob: git_internal::internal::object::blob::Blob = load_object(&value.hash)
        .map_err(|error| object_load_error("blob", value.hash.to_string(), error.to_string()))?;
    worktree_entry_matches(
        &full_path,
        index_mode_to_tree_mode(value.mode)?,
        &blob.data,
        symlinks_enabled,
    )
}

fn unmerged_paths(index: &Index) -> HashSet<PathBuf> {
    (1..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| PathBuf::from(&entry.name))
        .collect()
}

#[allow(dead_code)]
fn build_guarded_reset_plan(
    mode: ResetMode,
    current_index: &Index,
    head_index: &Index,
    target_index: Index,
) -> Result<GuardedResetPlan, ResetError> {
    build_guarded_reset_plan_with_recurse(
        mode,
        current_index,
        head_index,
        target_index,
        false,
        crate::internal::config::default_core_symlinks(),
    )
}

fn build_guarded_reset_plan_with_recurse(
    mode: ResetMode,
    current_index: &Index,
    head_index: &Index,
    target_index: Index,
    recurse_submodules: bool,
    symlinks_enabled: bool,
) -> Result<GuardedResetPlan, ResetError> {
    let current = stage_zero_values(current_index)?;
    let head = stage_zero_values(head_index)?;
    let target = stage_zero_values(&target_index)?;
    let unmerged = unmerged_paths(current_index);
    for path in &unmerged {
        validate_guarded_relative_path(path)?;
    }
    let mut paths = BTreeSet::new();
    paths.extend(current.keys().cloned());
    paths.extend(head.keys().cloned());
    paths.extend(target.keys().cloned());
    if matches!(mode, ResetMode::Merge) {
        paths.extend(unmerged.iter().cloned());
    }

    let untracked =
        worktree::untracked_workdir_paths(current_index).map_err(ResetError::WorktreeRead)?;
    let mut worktree_updates = Vec::new();
    for path in paths {
        if matches!(mode, ResetMode::Merge) && unmerged.contains(&path) {
            let target_value = target.get(&path).copied();
            if let Some(value) = target_value {
                if (value.mode & 0o170000) == 0o160000 {
                    if recurse_submodules {
                        continue;
                    }
                    return Err(ResetError::WorktreeRead(format!(
                        "submodule worktree entry '{}' is not supported by reset --merge/--keep",
                        path.display()
                    )));
                }
                let _: git_internal::internal::object::blob::Blob = load_object(&value.hash)
                    .map_err(|error| {
                        object_load_error("blob", value.hash.to_string(), error.to_string())
                    })?;
            }
            worktree_updates.push((path, target_value));
            continue;
        }
        let current_value = current.get(&path).copied();
        let head_value = head.get(&path).copied();
        let target_value = target.get(&path).copied();
        let is_gitlink =
            |value: Option<ResetIndexValue>| value.is_some_and(|v| (v.mode & 0o170000) == 0o160000);
        if recurse_submodules
            && (is_gitlink(current_value) || is_gitlink(head_value) || is_gitlink(target_value))
        {
            let any_non_gitlink = [current_value, head_value, target_value]
                .into_iter()
                .flatten()
                .any(|v| (v.mode & 0o170000) != 0o160000);
            if any_non_gitlink {
                return Err(ResetError::Submodule {
                    path: path.display().to_string(),
                    detail: format!(
                        "cannot switch between file and submodule at '{}' during reset --{}",
                        path.display(),
                        mode.as_str()
                    ),
                });
            }
            // Gitlink entries are validated and updated by the submodule
            // recursion pass rather than treated as parent blob files.
            continue;
        }
        if let Some(blocker) = blocking_worktree_ancestor(&path)? {
            let blocker_path =
                blocker
                    .strip_prefix(util::request_working_dir())
                    .map_err(|error| {
                        ResetError::WorktreeRead(format!(
                            "failed to normalize blocking ancestor {}: {error}",
                            blocker.display()
                        ))
                    })?;
            let blocker_current = current.get(blocker_path).copied();
            let tracked_blocker_is_safely_removed = blocker_current.is_some()
                && !target.contains_key(blocker_path)
                && worktree_matches_value(blocker_path, blocker_current, symlinks_enabled)?;
            if !tracked_blocker_is_safely_removed {
                return Err(ResetError::LocalChangesWouldBeOverwritten {
                    mode: mode.as_str(),
                    path: blocker_path.display().to_string(),
                });
            }
        }
        let worktree_matches_index =
            worktree_matches_value(&path, current_value, symlinks_enabled)?;
        let target_changes_head = target_value != head_value;
        let should_update = match mode {
            ResetMode::Merge => {
                if target_value != current_value && !worktree_matches_index {
                    return Err(ResetError::LocalChangesWouldBeOverwritten {
                        mode: mode.as_str(),
                        path: path.display().to_string(),
                    });
                }
                target_value != current_value && worktree_matches_index
            }
            ResetMode::Keep => {
                let has_local_changes = current_value != head_value || !worktree_matches_index;
                if target_changes_head && has_local_changes {
                    return Err(ResetError::LocalChangesWouldBeOverwritten {
                        mode: mode.as_str(),
                        path: path.display().to_string(),
                    });
                }
                target_changes_head
            }
            _ => false,
        };
        if should_update {
            if target_value.is_some()
                && let Some(conflict) = untracked
                    .iter()
                    .find(|untracked_path| worktree::paths_conflict(untracked_path, &path))
            {
                return Err(ResetError::LocalChangesWouldBeOverwritten {
                    mode: mode.as_str(),
                    path: conflict.display().to_string(),
                });
            }
            if let Some(value) = target_value {
                let _: git_internal::internal::object::blob::Blob = load_object(&value.hash)
                    .map_err(|error| {
                        object_load_error("blob", value.hash.to_string(), error.to_string())
                    })?;
            }
            worktree_updates.push((path, target_value));
        }
    }

    Ok(GuardedResetPlan {
        target_index,
        worktree_updates,
    })
}

fn capture_index_snapshot() -> Result<IndexSnapshot, ResetError> {
    capture_index_snapshot_at(&path::index())
}

#[cfg(test)]
fn capture_worktree_snapshot(
    relative_path: &Path,
    original_value: Option<ResetIndexValue>,
) -> Result<WorktreePathSnapshot, ResetError> {
    if let Some(blocker) = blocking_worktree_ancestor(relative_path)? {
        if original_value.is_none() {
            return Ok(WorktreePathSnapshot {
                path: relative_path.to_path_buf(),
                kind: WorktreeSnapshotKind::Missing,
            });
        }
        return Err(ResetError::WorktreeRead(format!(
            "tracked path '{}' is blocked by ancestor '{}'",
            relative_path.display(),
            blocker.display()
        )));
    }
    let full_path = util::working_dir().join(relative_path);
    let kind = match fs::symlink_metadata(&full_path) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            WorktreeSnapshotKind::Missing
        }
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect {}: {error}",
                full_path.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => WorktreeSnapshotKind::Directory,
        Ok(_) => WorktreeSnapshotKind::Tracked(original_value.ok_or_else(|| {
            ResetError::WorktreeRead(format!(
                "cannot snapshot untracked path '{}' for guarded reset",
                relative_path.display()
            ))
        })?),
    };
    Ok(WorktreePathSnapshot {
        path: relative_path.to_path_buf(),
        kind,
    })
}

fn remove_worktree_path(relative_path: &Path) -> Result<(), ResetError> {
    let full_path = util::request_working_dir().join(relative_path);
    match fs::symlink_metadata(&full_path) {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata) =>
        {
            Ok(())
        }
        Ok(_) => crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to remove {}: {error}",
                full_path.display()
            ))
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ResetError::WorktreeRead(format!(
            "failed to inspect {}: {error}",
            full_path.display()
        ))),
    }
}

async fn write_guarded_worktree_value(
    relative_path: &Path,
    value: ResetIndexValue,
    symlinks_enabled: bool,
) -> Result<(), ResetError> {
    if let Some(blocker) = blocking_worktree_ancestor(relative_path)? {
        return Err(ResetError::WorktreeRestore(format!(
            "refusing to write '{}' through non-directory or symlink ancestor '{}'",
            relative_path.display(),
            blocker.display()
        )));
    }
    let full_path = util::request_working_dir().join(relative_path);
    let blob: git_internal::internal::object::blob::Blob = load_object(&value.hash)
        .map_err(|error| object_load_error("blob", value.hash.to_string(), error.to_string()))?;
    if let Some(parent) = full_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to create directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    match fs::symlink_metadata(&full_path) {
        Ok(metadata)
            if metadata.file_type().is_symlink()
                || crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata) =>
        {
            crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to replace symlink {}: {error}",
                    full_path.display()
                ))
            })?;
        }
        Ok(metadata) if metadata.is_dir() => {
            let workdir = util::request_working_dir();
            remove_non_submodule_dir_nofollow(&workdir, relative_path)?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect {}: {error}",
                full_path.display()
            )));
        }
    }
    let mode = index_mode_to_tree_mode(value.mode)?;
    write_worktree_entry(&full_path, mode, &blob.data, symlinks_enabled).await
}

async fn apply_guarded_worktree_updates_with_snapshot(
    updates: &[(PathBuf, Option<ResetIndexValue>)],
    snapshot: Option<&mut HardWorktreeSnapshot>,
    symlinks_enabled: bool,
) -> Result<ResetStats, ResetError> {
    let mut deletions: Vec<_> = updates
        .iter()
        .filter(|(_, value)| value.is_none())
        .map(|(path, _)| path)
        .collect();
    deletions.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in &deletions {
        remove_worktree_path(path)?;
    }
    let warnings = remove_empty_parents_after_guarded_delete(&deletions, snapshot);

    let mut writes: Vec<_> = updates
        .iter()
        .filter_map(|(path, value)| value.map(|value| (path, value)))
        .collect();
    writes.sort_by_key(|(path, _)| path.components().count());
    for (path, value) in writes {
        write_guarded_worktree_value(path, value, symlinks_enabled).await?;
    }
    Ok(ResetStats {
        files_restored: updates.len(),
        warnings,
    })
}

fn remove_empty_parents_after_guarded_delete(
    paths: &[&PathBuf],
    mut snapshot: Option<&mut HardWorktreeSnapshot>,
) -> Vec<String> {
    let workdir = util::request_working_dir();
    let mut parents: Vec<PathBuf> = paths
        .iter()
        .filter_map(|path| workdir.join(path).parent().map(Path::to_path_buf))
        .collect();
    parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    parents.dedup();

    let mut warnings = Vec::new();
    for mut parent in parents {
        while parent != workdir && parent.starts_with(&workdir) {
            if parent.file_name().and_then(|name| name.to_str()) == Some(".libra")
                || util::check_gitignore(&workdir, &parent)
            {
                break;
            }
            let dir_snapshot = snapshot.as_ref().and_then(|_| {
                let rel_path = parent.strip_prefix(&workdir).ok()?.to_path_buf();
                #[cfg(unix)]
                let unix_mode = {
                    use std::os::unix::fs::PermissionsExt;
                    fs::symlink_metadata(&parent).ok()?.permissions().mode() & 0o7777
                };
                Some(RemovedDirectorySnapshot {
                    path: rel_path,
                    #[cfg(unix)]
                    unix_mode,
                })
            });
            match fs::remove_dir(&parent) {
                Ok(()) => {
                    if let (Some(snapshot), Some(dir_snapshot)) =
                        (snapshot.as_deref_mut(), dir_snapshot)
                    {
                        snapshot.removed_empty_dirs.push(dir_snapshot);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    break;
                }
                Err(error) => {
                    warnings.push(format!(
                        "failed to remove empty directory {}: {error}",
                        parent.display()
                    ));
                    break;
                }
            }
            let Some(next) = parent.parent() else {
                break;
            };
            parent = next.to_path_buf();
        }
    }
    warnings
}

fn restore_index_snapshot(snapshot: &IndexSnapshot) -> Result<(), ResetError> {
    let index_path = path::index();
    if snapshot.existed {
        crate::utils::index_tx::publish_raw_bytes(&snapshot.bytes, &index_path)
            .map(|_| ())
            .map_err(|error| ResetError::IndexSave(error.to_string()))
    } else if index_path.exists() {
        crate::utils::index_tx::remove_index(&index_path)
            .map(|_| ())
            .map_err(|error| ResetError::IndexSave(error.to_string()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
async fn restore_worktree_snapshots(
    snapshots: &[WorktreePathSnapshot],
    symlinks_enabled: bool,
) -> Result<(), ResetError> {
    let mut ordered: Vec<_> = snapshots.iter().collect();
    ordered.sort_by_key(|snapshot| std::cmp::Reverse(snapshot.path.components().count()));
    for snapshot in &ordered {
        if blocking_worktree_ancestor(&snapshot.path)?.is_some() {
            // The path cannot exist without following the blocker. A shallower
            // snapshot will clear/restore that ancestor before the write pass.
            continue;
        }
        let full_path = util::working_dir().join(&snapshot.path);
        match fs::symlink_metadata(&full_path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if !matches!(snapshot.kind, WorktreeSnapshotKind::Directory) {
                    fs::remove_dir(&full_path).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to clear directory {} during rollback: {error}",
                            full_path.display()
                        ))
                    })?;
                }
            }
            Ok(_) => fs::remove_file(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to clear {} during rollback: {error}",
                    full_path.display()
                ))
            })?,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect {} during rollback: {error}",
                    full_path.display()
                )));
            }
        }
    }
    ordered.sort_by_key(|snapshot| snapshot.path.components().count());
    for snapshot in ordered {
        if let Some(blocker) = blocking_worktree_ancestor(&snapshot.path)? {
            if matches!(snapshot.kind, WorktreeSnapshotKind::Missing) {
                continue;
            }
            return Err(ResetError::WorktreeRestore(format!(
                "refusing to restore '{}' through non-directory or symlink ancestor '{}'",
                snapshot.path.display(),
                blocker.display()
            )));
        }
        let full_path = util::working_dir().join(&snapshot.path);
        match &snapshot.kind {
            WorktreeSnapshotKind::Missing => {}
            WorktreeSnapshotKind::Directory => fs::create_dir_all(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to restore directory {}: {error}",
                    full_path.display()
                ))
            })?,
            WorktreeSnapshotKind::Tracked(value) => {
                if let Some(parent) = full_path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to restore directory {}: {error}",
                            parent.display()
                        ))
                    })?;
                }
                let blob: git_internal::internal::object::blob::Blob = load_object(&value.hash)
                    .map_err(|error| {
                        object_load_error("blob", value.hash.to_string(), error.to_string())
                    })?;
                let mode = index_mode_to_tree_mode(value.mode)?;
                write_worktree_entry(&full_path, mode, &blob.data, symlinks_enabled).await?;
            }
        }
    }
    Ok(())
}

fn maybe_inject_rollback_failure(mode: ResetMode) -> Result<(), ResetError> {
    #[cfg(debug_assertions)]
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var("LIBRA_TEST_RESET_FAIL_ROLLBACK")
            .ok()
            .as_deref()
            == Some(mode.as_str())
    {
        return Err(ResetError::WorktreeRestore(format!(
            "test-injected {} rollback failure",
            mode.as_str()
        )));
    }
    #[cfg(not(debug_assertions))]
    let _ = mode;
    Ok(())
}

fn maybe_inject_after_guarded_worktree_failure(updates: usize) -> Result<(), ResetError> {
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_RESET_FAIL_AFTER_GUARDED_WORKTREE")
            .is_ok_and(|value| value == "1")
    {
        return Err(ResetError::WorktreeRestore(format!(
            "test-injected failure after {updates} guarded worktree update(s)"
        )));
    }
    #[cfg(not(debug_assertions))]
    let _ = updates;
    Ok(())
}

fn maybe_inject_merge_apply_failure() -> Result<(), ResetError> {
    #[cfg(debug_assertions)]
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_RESET_FAIL_AFTER_MERGE_WORKTREE").is_some()
    {
        return Err(ResetError::WorktreeRestore(
            "test-injected merge failure after worktree updates".to_string(),
        ));
    }
    Ok(())
}

fn maybe_inject_keep_apply_failure() -> Result<(), ResetError> {
    #[cfg(debug_assertions)]
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_RESET_FAIL_AFTER_KEEP_WORKTREE").is_some()
    {
        return Err(ResetError::WorktreeRestore(
            "test-injected keep failure after worktree updates".to_string(),
        ));
    }
    Ok(())
}

fn rollback_guarded_side_effects(
    mode: ResetMode,
    worktree_snapshot: &HardWorktreeSnapshot,
    index_snapshot: &IndexSnapshot,
    index_written: bool,
) -> Result<(), ResetError> {
    maybe_inject_rollback_failure(mode)?;
    let worktree_rollback = worktree_snapshot.restore();
    let index_rollback = if index_written {
        restore_index_snapshot(index_snapshot)
    } else {
        Ok(())
    };
    worktree_rollback.and(index_rollback)
}

#[cfg_attr(not(test), allow(dead_code))]
async fn perform_merge_reset_with_hook<F>(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    target_ref_str: &str,
    post_worktree_check: F,
) -> Result<ResetStats, ResetError>
where
    F: FnOnce() -> Result<(), ResetError>,
{
    perform_merge_reset_with_hook_and_recurse(
        target_commit_id,
        old_oid,
        current_head_state,
        target_ref_str,
        false,
        post_worktree_check,
    )
    .await
}

async fn perform_merge_reset_with_hook_and_recurse<F>(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    target_ref_str: &str,
    recurse_submodules: bool,
    post_worktree_check: F,
) -> Result<ResetStats, ResetError>
where
    F: FnOnce() -> Result<(), ResetError>,
{
    let current_index = load_existing_index_or_empty(&path::index())?;
    let head_index = index_for_commit(&old_oid)?;
    let target_index = index_for_commit(&target_commit_id)?;
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(ResetError::Config)?;
    let mut plan = build_guarded_reset_plan_with_recurse(
        ResetMode::Merge,
        &current_index,
        &head_index,
        target_index,
        recurse_submodules,
        symlinks_enabled,
    )?;
    let index_snapshot = capture_index_snapshot()?;
    let index_file_mtime = index_file_mtime_nofollow(&path::index());
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(ResetError::Config)?;
    let mut worktree_snapshot =
        HardWorktreeSnapshot::capture_guarded_updates(&plan.worktree_updates)?;
    let index_path = path::index();
    preflight_git_index_lock(&index_path)?;

    let mut index_written = false;
    let apply_result = async {
        let stats = apply_guarded_worktree_updates_with_snapshot(
            &plan.worktree_updates,
            Some(&mut worktree_snapshot),
            symlinks_enabled,
        )
        .await?;
        refresh_reset_index_stat(
            &mut plan.target_index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
        maybe_inject_after_guarded_worktree_failure(stats.files_restored)?;
        post_worktree_check()?;
        publish_index_tracking_replace(&plan.target_index, &index_path, &mut index_written)?;
        Ok(stats)
    }
    .await;
    let stats = match apply_result {
        Ok(stats) => stats,
        Err(error) => {
            let rollback = rollback_guarded_side_effects(
                ResetMode::Merge,
                &worktree_snapshot,
                &index_snapshot,
                index_written,
            );
            return Err(merge_reset_failure(error, rollback));
        }
    };

    if let Some(current_head_state) = current_head_state
        && let Err(error) = update_reset_reference(
            current_head_state,
            old_oid,
            target_commit_id,
            target_ref_str,
        )
        .await
    {
        let rollback = rollback_guarded_side_effects(
            ResetMode::Merge,
            &worktree_snapshot,
            &index_snapshot,
            true,
        );
        return Err(merge_reset_failure(error, rollback));
    }
    Ok(stats)
}

#[cfg_attr(not(test), allow(dead_code))]
async fn perform_keep_reset_with_hook<F>(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    target_ref_str: &str,
    post_worktree_check: F,
) -> Result<ResetStats, ResetError>
where
    F: FnOnce() -> Result<(), ResetError>,
{
    perform_keep_reset_with_hook_and_recurse(
        target_commit_id,
        old_oid,
        current_head_state,
        target_ref_str,
        false,
        post_worktree_check,
    )
    .await
}

async fn perform_keep_reset_with_hook_and_recurse<F>(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    target_ref_str: &str,
    recurse_submodules: bool,
    post_worktree_check: F,
) -> Result<ResetStats, ResetError>
where
    F: FnOnce() -> Result<(), ResetError>,
{
    let current_index = load_existing_index_or_empty(&path::index())?;
    let head_index = index_for_commit(&old_oid)?;
    let target_index = index_for_commit(&target_commit_id)?;
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(ResetError::Config)?;
    let mut plan = build_guarded_reset_plan_with_recurse(
        ResetMode::Keep,
        &current_index,
        &head_index,
        target_index,
        recurse_submodules,
        symlinks_enabled,
    )?;
    let index_snapshot = capture_index_snapshot()?;
    let index_file_mtime = index_file_mtime_nofollow(&path::index());
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(ResetError::Config)?;
    let mut worktree_snapshot =
        HardWorktreeSnapshot::capture_guarded_updates(&plan.worktree_updates)?;
    let index_path = path::index();
    preflight_git_index_lock(&index_path)?;

    let mut index_written = false;
    let apply_result = async {
        let stats = apply_guarded_worktree_updates_with_snapshot(
            &plan.worktree_updates,
            Some(&mut worktree_snapshot),
            symlinks_enabled,
        )
        .await?;
        refresh_reset_index_stat(
            &mut plan.target_index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
        post_worktree_check()?;
        publish_index_tracking_replace(&plan.target_index, &index_path, &mut index_written)?;
        Ok(stats)
    }
    .await;
    let stats = match apply_result {
        Ok(stats) => stats,
        Err(error) => {
            let rollback = rollback_guarded_side_effects(
                ResetMode::Keep,
                &worktree_snapshot,
                &index_snapshot,
                index_written,
            );
            return Err(merge_reset_failure(error, rollback));
        }
    };

    if let Some(current_head_state) = current_head_state
        && let Err(error) = update_reset_reference(
            current_head_state,
            old_oid,
            target_commit_id,
            target_ref_str,
        )
        .await
    {
        let rollback = rollback_guarded_side_effects(
            ResetMode::Keep,
            &worktree_snapshot,
            &index_snapshot,
            true,
        );
        return Err(merge_reset_failure(error, rollback));
    }
    Ok(stats)
}

#[cfg_attr(not(test), allow(dead_code))]
async fn perform_guarded_reset(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    mode: ResetMode,
    target_ref_str: &str,
) -> Result<ResetStats, ResetError> {
    perform_guarded_reset_with_recurse(
        target_commit_id,
        old_oid,
        current_head_state,
        mode,
        target_ref_str,
        false,
    )
    .await
}

async fn perform_guarded_reset_with_recurse(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    mode: ResetMode,
    target_ref_str: &str,
    recurse_submodules: bool,
) -> Result<ResetStats, ResetError> {
    if matches!(mode, ResetMode::Merge) {
        return perform_merge_reset_with_hook_and_recurse(
            target_commit_id,
            old_oid,
            current_head_state,
            target_ref_str,
            recurse_submodules,
            maybe_inject_merge_apply_failure,
        )
        .await;
    }
    perform_keep_reset_with_hook_and_recurse(
        target_commit_id,
        old_oid,
        current_head_state,
        target_ref_str,
        recurse_submodules,
        maybe_inject_keep_apply_failure,
    )
    .await
}

/// Perform the actual reset operation based on the specified mode.
/// Updates HEAD pointer and optionally resets index and working directory.
/// Conclude a stopped cherry-pick/revert item after a successful whole-tree
/// reset (ADR-HF-03 items 1 and 4). Single-item sequences are cleared; a
/// multi-commit sequence keeps its remaining work and records that the stopped
/// item was concluded from outside (#477 HF-01).
///
/// Never fails the reset: a failure becomes a warning naming the command that
/// finishes the leftover state, and STOPS the remaining cleanup steps, so the
/// state a later step would have touched is left exactly as it was
/// (ADR-HF-03 item 5, ordered contract).
async fn conclude_stopped_sequences(stopped: StoppedSequences) -> Vec<String> {
    let mut warnings = Vec::new();
    let cherry_pick = match stopped.cherry_pick {
        Ok(snapshot) => snapshot,
        Err(error) => {
            warnings.push(format!(
                "reset completed, but the stopped cherry-pick state could not be read: {error}; finish it with 'libra cherry-pick --quit'"
            ));
            // Ordered contract: stop here, leaving any revert state untouched.
            return warnings;
        }
    };
    if let Err(error) = conclude_cherry_pick_with_seam(cherry_pick).await {
        warnings.push(format!(
            "reset completed, but the stopped cherry-pick state could not be updated: {error}; finish it with 'libra cherry-pick --quit'"
        ));
        // Ordered contract: stop here, leaving any revert state untouched.
        return warnings;
    }
    let revert_snapshot = match stopped.revert {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return warnings,
        Err(error) => {
            warnings.push(format!(
                "reset completed, but the stopped revert state could not be read: {error}; inspect the leftover state with 'libra worktree doctor'; after confirming ownership and repairing the state, 'libra revert --abort' restores the pre-revert state and discards later tracked changes"
            ));
            return warnings;
        }
    };
    if let Err(error) = crate::command::revert::conclude_stopped_revert(revert_snapshot).await {
        warnings.push(format!(
            "reset completed, but the stopped revert state could not be updated: {error}; inspect the leftover state with 'libra worktree doctor'; after confirming ownership and repairing the state, 'libra revert --abort' restores the pre-revert state and discards later tracked changes"
        ));
    }
    warnings
}

/// The cherry-pick half of the conclusion, behind a `LIBRA_TEST`-gated seam so
/// the ordered-contract failure path is testable (#477 HF-01, ADR-HF-03 item 5).
async fn conclude_cherry_pick_with_seam(
    snapshot: Option<crate::internal::sequencer::SequenceState>,
) -> Result<(), String> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_RESET_FAIL_CONCLUDE_CHERRY_PICK").is_some()
    {
        return Err("test-injected failure concluding the stopped cherry-pick".to_string());
    }
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    crate::command::cherry_pick::conclude_stopped_cherry_pick(snapshot)
        .await
        .map(|_| ())
}

/// `LIBRA_TEST`-gated seam that starts a brand-new sequence in the window
/// between a successful reset and its conclusion, so "a sequence started after
/// the reset is never concluded by it" is a deterministic regression rather
/// than a timing hope (#477 HF-01, Codex R6).
async fn started_after_reset_seam() -> Result<(), ResetError> {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return Ok(());
    }
    let Some(tag) = std::env::var_os("LIBRA_TEST_RESET_START_SEQUENCE_AFTER_RESET") else {
        return Ok(());
    };
    // A seam that cannot set its state up would silently weaken its own test,
    // so both writes surface through the reset's existing state-save error.
    let tag = tag.to_string_lossy().into_owned();
    crate::internal::sequencer::save(&crate::internal::sequencer::SequenceState {
        kind: crate::internal::sequencer::SequenceKind::CherryPick,
        head_name: "master".to_string(),
        head_orig: "1".repeat(40),
        current_oid: "2".repeat(40),
        todo: vec!["3".repeat(40)],
        payload: tag.clone(),
    })
    .await
    .map_err(ResetError::IndexSave)?;
    crate::command::revert::write_state_for_test(tag.as_bytes()).map_err(ResetError::IndexSave)?;
    Ok(())
}

/// What a whole-tree reset saw stopped BEFORE it moved the tree.
///
/// Each half keeps its `Result`: a state that could not even be READ is
/// leftover state the user must finish by hand, so it owes them the ADR-HF-03
/// item 5 warning naming the recovery command — never a silent "nothing to
/// conclude" (Codex R7).
struct StoppedSequences {
    cherry_pick: Result<Option<crate::internal::sequencer::SequenceState>, String>,
    revert: Result<Option<Vec<u8>>, String>,
}

impl Default for StoppedSequences {
    fn default() -> Self {
        Self {
            cherry_pick: Ok(None),
            revert: Ok(None),
        }
    }
}

/// Read both stopped states before the reset runs.
async fn snapshot_stopped_sequences() -> StoppedSequences {
    StoppedSequences {
        cherry_pick: snapshot_cherry_pick_with_seam().await,
        revert: snapshot_revert_with_seam(),
    }
}

/// `LIBRA_TEST`-gated seams making each snapshot read fail, so the warning path
/// for an unreadable stopped state is a regression rather than a claim.
async fn snapshot_cherry_pick_with_seam()
-> Result<Option<crate::internal::sequencer::SequenceState>, String> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_RESET_FAIL_SNAPSHOT_CHERRY_PICK").is_some()
    {
        return Err("test-injected failure reading the stopped cherry-pick".to_string());
    }
    crate::command::cherry_pick::snapshot_stopped_cherry_pick().await
}

fn snapshot_revert_with_seam() -> Result<Option<Vec<u8>>, String> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_RESET_FAIL_SNAPSHOT_REVERT").is_some()
    {
        return Err("test-injected failure reading the stopped revert".to_string());
    }
    crate::command::revert::snapshot_stopped_revert()
}

const SNAPSHOT_STREAM_BUF_SIZE: usize = 64 * 1024;
/// Maximum blob size eligible for in-memory rollback when the object is not
/// stored as a streamable loose object file (e.g., packed/remote). Larger
/// non-loose files fall back to a streaming `0o700` disk snapshot so rollback
/// never buffers an unbounded blob in memory.
const MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
enum StreamingWorktreeEntryKind {
    Missing,
    /// Clean non-LFS/non-filtered regular file whose worktree bytes match the
    /// object-store blob byte-for-byte; reuses the OID without copying bytes to
    /// the snapshot directory while still preserving exact Unix permissions.
    ObjectBlob {
        oid: ObjectHash,
        #[cfg(unix)]
        unix_mode: u32,
    },
    File {
        backup_path: PathBuf,
        #[cfg(unix)]
        unix_mode: u32,
    },
    Symlink {
        target: PathBuf,
    },
    Directory {
        #[cfg(unix)]
        unix_mode: u32,
    },
}

#[derive(Debug)]
struct StreamingWorktreeEntry {
    path: PathBuf,
    kind: StreamingWorktreeEntryKind,
}

#[derive(Debug, Clone)]
struct RemovedDirectorySnapshot {
    path: PathBuf,
    #[cfg(unix)]
    unix_mode: u32,
}

/// Optional test-only quota injection for streaming reset snapshots
/// (`LIBRA_TEST` + `LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES`). Production never
/// imposes an artificial byte truncation cap.
fn snapshot_quota_max_bytes() -> Option<u64> {
    std::env::var_os("LIBRA_TEST")?;
    let raw = std::env::var_os("LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES")?;
    raw.to_string_lossy().trim().parse::<u64>().ok()
}

/// Pre-mutation streaming `0o700` worktree snapshot for `reset --hard` and
/// guarded resets (`--merge`/`--keep`).
///
/// Captures the union of target-tree write paths and deletion paths (including
/// any untracked blocking files, symlinks, or permissions sitting on target
/// paths) before any mutation occurs, and records non-ignored empty directories
/// removed during empty-directory cleanup so failure rollback restores them
/// along with their Unix permissions. Clean non-LFS/non-filtered files whose
/// bytes match the object store reuse their OID; dirty, LFS/filtered, and
/// untracked files stream in fixed O(1) chunks to `0o600` `O_NOFOLLOW` files
/// inside a `0o700` temporary directory with no artificial byte cap. Dropping
/// the snapshot cleans up its `0o700` temporary directory automatically.
#[derive(Debug)]
struct HardWorktreeSnapshot {
    temp_dir: tempfile::TempDir,
    next_backup_id: u64,
    copied_bytes: u64,
    max_chunk_bytes: usize,
    entries: Vec<StreamingWorktreeEntry>,
    missing_ancestors: BTreeSet<PathBuf>,
    removed_empty_dirs: Vec<RemovedDirectorySnapshot>,
}

impl HardWorktreeSnapshot {
    fn new_temp_dir() -> Result<tempfile::TempDir, ResetError> {
        let storage_path = util::try_request_storage_path().map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                ResetError::NotInRepo
            } else {
                ResetError::WorktreeRead(format!("failed to locate repository storage: {source}"))
            }
        })?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("reset-snapshot-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp_dir = builder.tempdir_in(&storage_path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to create reset snapshot directory: {error}"
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(temp_dir.path(), fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    ResetError::WorktreeRestore(format!(
                        "failed to restrict reset snapshot directory permissions: {error}"
                    ))
                },
            )?;
        }
        Ok(temp_dir)
    }

    fn capture(
        target_commit_id: &ObjectHash,
        previously_tracked_paths: &HashSet<PathBuf>,
    ) -> Result<Self, ResetError> {
        let commit: Commit = load_object(target_commit_id).map_err(|error| {
            object_load_error("commit", target_commit_id.to_string(), error.to_string())
        })?;
        let tree: Tree = load_object(&commit.tree_id).map_err(|error| {
            object_load_error("tree", commit.tree_id.to_string(), error.to_string())
        })?;

        let target_paths: Vec<PathBuf> = tree
            .get_plain_items_with_mode()?
            .into_iter()
            .filter(|(_, _, mode)| *mode != TreeItemMode::Commit)
            .map(|(path, _, _)| path)
            .collect();
        let target_path_set: HashSet<PathBuf> = target_paths.iter().cloned().collect();

        let mut snapshot_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for path in previously_tracked_paths {
            snapshot_paths.insert(path.clone());
        }
        for path in &target_paths {
            snapshot_paths.insert(path.clone());
        }

        Self::capture_path_sets(snapshot_paths, &target_path_set)
    }

    fn capture_guarded_updates(
        updates: &[(PathBuf, Option<ResetIndexValue>)],
    ) -> Result<Self, ResetError> {
        let mut snapshot_paths: BTreeSet<PathBuf> = BTreeSet::new();
        let mut write_target_paths: HashSet<PathBuf> = HashSet::new();
        for (path, value) in updates {
            snapshot_paths.insert(path.clone());
            if value.is_some() {
                write_target_paths.insert(path.clone());
            }
        }
        Self::capture_path_sets(snapshot_paths, &write_target_paths)
    }

    fn capture_path_sets(
        mut snapshot_paths: BTreeSet<PathBuf>,
        target_path_set: &HashSet<PathBuf>,
    ) -> Result<Self, ResetError> {
        let workdir = util::request_working_dir();
        let workdir_fd = crate::utils::beneath::open_root(&workdir).map_err(|error| {
            ResetError::WorktreeRead(format!("failed to open working directory: {error}"))
        })?;
        let current_index = load_existing_index_or_empty(&path::index()).ok();
        let storage =
            crate::utils::client_storage::ClientStorage::init_local_existing(path::objects());
        let quota_max_bytes = snapshot_quota_max_bytes();

        let mut blocking_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
        let mut missing_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
        for rel_path in &snapshot_paths {
            let is_target_path = target_path_set.contains(rel_path);
            let mut rel_cursor = PathBuf::new();
            let component_count = rel_path.components().count();
            for component in rel_path
                .components()
                .take(component_count.saturating_sub(1))
            {
                rel_cursor.push(component.as_os_str());
                let full_cursor = workdir.join(&rel_cursor);
                match fs::symlink_metadata(&full_cursor) {
                    Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                        blocking_ancestors.insert(rel_cursor.clone());
                        break;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        if is_target_path {
                            missing_ancestors.insert(rel_cursor.clone());
                        }
                    }
                    Err(error) => {
                        return Err(ResetError::WorktreeRead(format!(
                            "failed to inspect ancestor {}: {error}",
                            rel_cursor.display()
                        )));
                    }
                }
            }
        }
        snapshot_paths.extend(blocking_ancestors);

        let mut snapshot = Self {
            temp_dir: Self::new_temp_dir()?,
            next_backup_id: 0,
            copied_bytes: 0,
            max_chunk_bytes: 0,
            entries: Vec::with_capacity(snapshot_paths.len()),
            missing_ancestors,
            removed_empty_dirs: Vec::new(),
        };

        for rel_path in snapshot_paths {
            let entry = snapshot.capture_entry(
                &workdir,
                &workdir_fd,
                current_index.as_ref(),
                &storage,
                quota_max_bytes,
                &rel_path,
            )?;
            snapshot.entries.push(entry);
        }

        Ok(snapshot)
    }

    fn capture_entry(
        &mut self,
        workdir: &Path,
        workdir_fd: &fs::File,
        current_index: Option<&Index>,
        storage: &crate::utils::client_storage::ClientStorage,
        quota_max_bytes: Option<u64>,
        rel_path: &Path,
    ) -> Result<StreamingWorktreeEntry, ResetError> {
        if relative_blocking_ancestor(workdir, rel_path)?.is_some() {
            return Ok(StreamingWorktreeEntry {
                path: rel_path.to_path_buf(),
                kind: StreamingWorktreeEntryKind::Missing,
            });
        }
        let full_path = workdir.join(rel_path);
        let metadata = match fs::symlink_metadata(&full_path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(StreamingWorktreeEntry {
                    path: rel_path.to_path_buf(),
                    kind: StreamingWorktreeEntryKind::Missing,
                });
            }
            Err(error) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect {}: {error}",
                    rel_path.display()
                )));
            }
        };

        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&full_path).map_err(|error| {
                ResetError::WorktreeRead(format!(
                    "failed to read symlink {}: {error}",
                    rel_path.display()
                ))
            })?;
            return Ok(StreamingWorktreeEntry {
                path: rel_path.to_path_buf(),
                kind: StreamingWorktreeEntryKind::Symlink { target },
            });
        }

        if metadata.is_dir() {
            #[cfg(unix)]
            let unix_mode = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o7777
            };
            return Ok(StreamingWorktreeEntry {
                path: rel_path.to_path_buf(),
                kind: StreamingWorktreeEntryKind::Directory {
                    #[cfg(unix)]
                    unix_mode,
                },
            });
        }

        let mut src_file = crate::utils::beneath::open_file_beneath_nonblocking(
            workdir_fd, rel_path,
        )
        .map_err(|error| {
            ResetError::WorktreeRead(format!("failed to open {}: {error}", rel_path.display()))
        })?;
        let file_meta = src_file.metadata().map_err(|error| {
            ResetError::WorktreeRead(format!(
                "failed to stat opened file {}: {error}",
                rel_path.display()
            ))
        })?;
        if !file_meta.is_file() {
            return Err(ResetError::WorktreeRead(format!(
                "refusing to snapshot non-regular file {}",
                rel_path.display()
            )));
        }
        #[cfg(unix)]
        let unix_mode = {
            use std::os::unix::fs::PermissionsExt;
            file_meta.permissions().mode() & 0o7777
        };
        let file_len = file_meta.len();

        // Reuse the object-store OID ONLY when the path is tracked as a regular
        // blob in the current index, has no LFS/filter attribute, the blob
        // exists in object storage, rollback can restore it with bounded memory
        // (either as a streamable loose object or <= MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES),
        // and the worktree file's raw bytes match the blob byte-for-byte
        // (verified via O(1) streaming hash).
        let index_key = rel_path.to_string_lossy().replace('\\', "/");
        if let Some(entry) = current_index.and_then(|idx| idx.get(&index_key, 0))
            && entry.mode != 0o120000
            && entry.mode != 0o160000
            && !path_has_filter_attribute(workdir, workdir_fd, rel_path)
            && can_reuse_object_blob_for_rollback(file_len, loose_object_exists(&entry.hash))
            && matches!(
                storage.get_object_type_bounded(&entry.hash),
                Ok(git_internal::internal::object::types::ObjectType::Blob)
            )
        {
            let (computed_oid, chunk_max) =
                stream_hash_blob_file(&mut src_file, file_len, rel_path)?;
            self.max_chunk_bytes = self.max_chunk_bytes.max(chunk_max);
            if computed_oid == Some(entry.hash) {
                return Ok(StreamingWorktreeEntry {
                    path: rel_path.to_path_buf(),
                    kind: StreamingWorktreeEntryKind::ObjectBlob {
                        oid: entry.hash,
                        #[cfg(unix)]
                        unix_mode,
                    },
                });
            }
        }

        let backup_path = self
            .temp_dir
            .path()
            .join(format!("entry-{}", self.next_backup_id));
        self.next_backup_id += 1;
        let mut dst = create_snapshot_backup_file(&backup_path, rel_path)?;
        stream_copy_file_to_writer(
            &mut src_file,
            &mut dst,
            rel_path,
            quota_max_bytes,
            &mut self.copied_bytes,
            &mut self.max_chunk_bytes,
        )?;
        Ok(StreamingWorktreeEntry {
            path: rel_path.to_path_buf(),
            kind: StreamingWorktreeEntryKind::File {
                backup_path,
                #[cfg(unix)]
                unix_mode,
            },
        })
    }

    fn restore(&self) -> Result<(), ResetError> {
        let workdir = util::request_working_dir();
        let removed_dir_set: HashSet<&Path> = self
            .removed_empty_dirs
            .iter()
            .map(|dir| dir.path.as_path())
            .collect();

        // Pass 1a: remove files/symlinks for entries that were missing,
        // directories, or symlinks (deepest-first).
        let mut entries_by_depth: Vec<&StreamingWorktreeEntry> = self.entries.iter().collect();
        entries_by_depth.sort_by_key(|entry| std::cmp::Reverse(entry.path.components().count()));
        for entry in &entries_by_depth {
            if relative_blocking_ancestor(&workdir, &entry.path)?.is_some() {
                continue;
            }
            if !matches!(
                entry.kind,
                StreamingWorktreeEntryKind::Missing
                    | StreamingWorktreeEntryKind::Directory { .. }
                    | StreamingWorktreeEntryKind::Symlink { .. }
            ) {
                continue;
            }
            let full_path = workdir.join(&entry.path);
            match fs::symlink_metadata(&full_path) {
                Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                    crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(
                        |error| {
                            ResetError::WorktreeRestore(format!(
                                "failed to clear {} during rollback: {error}",
                                entry.path.display()
                            ))
                        },
                    )?;
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(ResetError::WorktreeRead(format!(
                        "failed to inspect {} during rollback: {error}",
                        entry.path.display()
                    )));
                }
            }
        }

        // Pass 1b: remove empty ancestor directories newly created during the
        // failed reset (deepest-first), never touching pre-existing dirs.
        let mut missing_ancestors: Vec<&PathBuf> = self.missing_ancestors.iter().collect();
        missing_ancestors.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        for ancestor in missing_ancestors {
            if removed_dir_set.contains(ancestor.as_path()) {
                continue;
            }
            if relative_blocking_ancestor(&workdir, ancestor)?.is_some() {
                continue;
            }
            let full_path = workdir.join(ancestor);
            match fs::symlink_metadata(&full_path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    match fs::remove_dir(&full_path) {
                        Ok(()) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                            ) => {}
                        Err(error) => {
                            return Err(ResetError::WorktreeRestore(format!(
                                "failed to remove newly created directory {} during rollback: {error}",
                                ancestor.display()
                            )));
                        }
                    }
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(ResetError::WorktreeRead(format!(
                        "failed to inspect directory {} during rollback: {error}",
                        ancestor.display()
                    )));
                }
            }
        }

        // Pass 1c: remove directories where the pre-mutation snapshot expects
        // a non-directory (deepest-first).
        for entry in &entries_by_depth {
            if matches!(entry.kind, StreamingWorktreeEntryKind::Directory { .. }) {
                continue;
            }
            if relative_blocking_ancestor(&workdir, &entry.path)?.is_some() {
                continue;
            }
            let full_path = workdir.join(&entry.path);
            match fs::symlink_metadata(&full_path) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    fs::remove_dir(&full_path).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to clear directory {} during rollback: {error}",
                            entry.path.display()
                        ))
                    })?;
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => {
                    return Err(ResetError::WorktreeRead(format!(
                        "failed to inspect {} during rollback: {error}",
                        entry.path.display()
                    )));
                }
            }
        }

        // Pass 2: recreate removed empty directories and snapshotted
        // directories (shallowest-first) before restoring file entries inside.
        let mut dirs_to_create: Vec<&Path> = self
            .removed_empty_dirs
            .iter()
            .map(|dir| dir.path.as_path())
            .chain(self.entries.iter().filter_map(|entry| {
                matches!(entry.kind, StreamingWorktreeEntryKind::Directory { .. })
                    .then_some(entry.path.as_path())
            }))
            .collect();
        dirs_to_create.sort_by_key(|path| path.components().count());
        dirs_to_create.dedup();
        for dir_path in dirs_to_create {
            let full_path = workdir.join(dir_path);
            fs::create_dir_all(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to restore directory {}: {error}",
                    dir_path.display()
                ))
            })?;
        }

        // Pass 3: restore files (streaming with exact Unix permissions) and
        // symlinks (shallowest-first).
        entries_by_depth.sort_by_key(|entry| entry.path.components().count());
        for entry in entries_by_depth {
            if matches!(
                entry.kind,
                StreamingWorktreeEntryKind::Missing | StreamingWorktreeEntryKind::Directory { .. }
            ) {
                continue;
            }
            if let Some(blocker) = relative_blocking_ancestor(&workdir, &entry.path)? {
                return Err(ResetError::WorktreeRestore(format!(
                    "refusing to restore '{}' through non-directory or symlink ancestor '{}'",
                    entry.path.display(),
                    blocker.display()
                )));
            }
            let full_path = workdir.join(&entry.path);
            if let Some(parent) = full_path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    ResetError::WorktreeRestore(format!(
                        "failed to restore parent directory for {}: {error}",
                        entry.path.display()
                    ))
                })?;
            }
            match &entry.kind {
                StreamingWorktreeEntryKind::Missing
                | StreamingWorktreeEntryKind::Directory { .. } => {}
                StreamingWorktreeEntryKind::ObjectBlob {
                    oid,
                    #[cfg(unix)]
                    unix_mode,
                } => {
                    let parent = full_path.parent().ok_or_else(|| {
                        ResetError::WorktreeRestore(format!(
                            "cannot restore file with no parent: {}",
                            entry.path.display()
                        ))
                    })?;
                    let mut writer =
                        crate::utils::atomic_stream::StreamingAtomicFile::new_in(parent, false)
                            .map_err(|error| {
                                ResetError::WorktreeRestore(format!(
                                    "failed to stage rollback file for {}: {error}",
                                    entry.path.display()
                                ))
                            })?;
                    let _ = restore_object_blob_to_writer(oid, &mut writer, &entry.path)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        writer
                            .set_permissions(fs::Permissions::from_mode(*unix_mode))
                            .map_err(|error| {
                                ResetError::WorktreeRestore(format!(
                                    "failed to restore permissions for {}: {error}",
                                    entry.path.display()
                                ))
                            })?;
                    }
                    writer.persist(&full_path).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to restore file {}: {error}",
                            entry.path.display()
                        ))
                    })?;
                }
                StreamingWorktreeEntryKind::File {
                    backup_path,
                    #[cfg(unix)]
                    unix_mode,
                } => {
                    let parent = full_path.parent().ok_or_else(|| {
                        ResetError::WorktreeRestore(format!(
                            "cannot restore file with no parent: {}",
                            entry.path.display()
                        ))
                    })?;
                    let mut writer =
                        crate::utils::atomic_stream::StreamingAtomicFile::new_in(parent, false)
                            .map_err(|error| {
                                ResetError::WorktreeRestore(format!(
                                    "failed to stage rollback file for {}: {error}",
                                    entry.path.display()
                                ))
                            })?;
                    let mut backup_file =
                        open_snapshot_backup_file_for_read(backup_path, &entry.path)?;
                    let mut ignored_copied = 0u64;
                    let mut ignored_chunk = 0usize;
                    stream_copy_file_to_writer(
                        &mut backup_file,
                        &mut writer,
                        &entry.path,
                        None,
                        &mut ignored_copied,
                        &mut ignored_chunk,
                    )?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        writer
                            .set_permissions(fs::Permissions::from_mode(*unix_mode))
                            .map_err(|error| {
                                ResetError::WorktreeRestore(format!(
                                    "failed to restore permissions for {}: {error}",
                                    entry.path.display()
                                ))
                            })?;
                    }
                    writer.persist(&full_path).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to restore file {}: {error}",
                            entry.path.display()
                        ))
                    })?;
                }
                StreamingWorktreeEntryKind::Symlink { target } => {
                    restore_snapshot_symlink(&full_path, &entry.path, target)?;
                }
            }
        }

        // Pass 4: restore exact Unix permissions on removed empty directories
        // and snapshotted directories (deepest-first so restrictive parent
        // modes never block child restoration).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut dir_modes: HashMap<&Path, u32> = HashMap::new();
            for dir in &self.removed_empty_dirs {
                dir_modes.insert(dir.path.as_path(), dir.unix_mode);
            }
            for entry in &self.entries {
                if let StreamingWorktreeEntryKind::Directory { unix_mode } = entry.kind {
                    dir_modes.entry(entry.path.as_path()).or_insert(unix_mode);
                }
            }
            let mut ordered_dirs: Vec<(&Path, u32)> = dir_modes.into_iter().collect();
            ordered_dirs.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
            for (rel_path, unix_mode) in ordered_dirs {
                let full_path = workdir.join(rel_path);
                fs::set_permissions(&full_path, fs::Permissions::from_mode(unix_mode)).map_err(
                    |error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to restore permissions for directory {}: {error}",
                            rel_path.display()
                        ))
                    },
                )?;
            }
        }

        Ok(())
    }
}

fn relative_blocking_ancestor(
    workdir: &Path,
    relative_path: &Path,
) -> Result<Option<PathBuf>, ResetError> {
    let mut rel_cursor = PathBuf::new();
    let component_count = relative_path.components().count();
    for component in relative_path
        .components()
        .take(component_count.saturating_sub(1))
    {
        rel_cursor.push(component.as_os_str());
        let full_cursor = workdir.join(&rel_cursor);
        match fs::symlink_metadata(&full_cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Ok(Some(rel_cursor));
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect ancestor {}: {error}",
                    rel_cursor.display()
                )));
            }
        }
    }
    Ok(None)
}

fn create_snapshot_backup_file(
    backup_path: &Path,
    rel_path: &Path,
) -> Result<fs::File, ResetError> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(backup_path).map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to create snapshot file for {}: {error}",
            rel_path.display()
        ))
    })
}

fn open_snapshot_backup_file_for_read(
    backup_path: &Path,
    rel_path: &Path,
) -> Result<fs::File, ResetError> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(backup_path).map_err(|error| {
        ResetError::WorktreeRead(format!(
            "failed to open snapshot backup for {}: {error}",
            rel_path.display()
        ))
    })
}

fn path_has_filter_attribute(workdir: &Path, workdir_fd: &fs::File, rel_path: &Path) -> bool {
    // Fail-closed: if LFS/attribute lookup errors, never reuse OID.
    if crate::utils::lfs::is_lfs_tracked_beneath(workdir, workdir_fd, rel_path).unwrap_or(true) {
        return true;
    }
    matches!(
        crate::utils::attributes::attribute_state_for_path("filter", &workdir.join(rel_path)),
        Some(
            crate::utils::attributes::AttributeState::Set
                | crate::utils::attributes::AttributeState::Value(_)
        )
    )
}

fn stream_hash_blob_file(
    src: &mut fs::File,
    expected_len: u64,
    rel_path: &Path,
) -> Result<(Option<ObjectHash>, usize), ResetError> {
    use std::io::Seek;

    src.seek(io::SeekFrom::Start(0)).map_err(|error| {
        ResetError::WorktreeRead(format!("failed to seek {}: {error}", rel_path.display()))
    })?;

    let header = format!("blob {expected_len}\0");
    let kind = git_internal::hash::get_hash_kind();
    let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(kind);
    hasher.update(header.as_bytes());
    let mut buf = vec![0u8; SNAPSHOT_STREAM_BUF_SIZE];
    let mut total_read: u64 = 0;
    let mut max_chunk: usize = 0;

    loop {
        let read = src.read(&mut buf).map_err(|error| {
            ResetError::WorktreeRead(format!("failed to read {}: {error}", rel_path.display()))
        })?;
        if read == 0 {
            break;
        }
        max_chunk = max_chunk.max(read);
        total_read = total_read.saturating_add(read as u64);
        if total_read > expected_len {
            return Ok((None, max_chunk));
        }
        hasher.update(&buf[..read]);
    }
    if total_read != expected_len {
        return Ok((None, max_chunk));
    }

    let computed = hasher.finalize_object_hash();
    Ok((Some(computed), max_chunk))
}

fn stream_copy_file_to_writer(
    src: &mut fs::File,
    dst: &mut impl Write,
    rel_path: &Path,
    quota_max_bytes: Option<u64>,
    copied_bytes: &mut u64,
    max_chunk_bytes: &mut usize,
) -> Result<(), ResetError> {
    use std::io::Seek;

    src.seek(io::SeekFrom::Start(0)).map_err(|error| {
        ResetError::WorktreeRead(format!("failed to seek {}: {error}", rel_path.display()))
    })?;
    let mut buf = vec![0u8; SNAPSHOT_STREAM_BUF_SIZE];
    loop {
        let read = src.read(&mut buf).map_err(|error| {
            ResetError::WorktreeRead(format!("failed to read {}: {error}", rel_path.display()))
        })?;
        if read == 0 {
            break;
        }
        *max_chunk_bytes = (*max_chunk_bytes).max(read);
        let next_total = copied_bytes.saturating_add(read as u64);
        if let Some(max_bytes) = quota_max_bytes
            && next_total > max_bytes
        {
            return Err(ResetError::WorktreeRestore(format!(
                "reset snapshot quota exceeded while capturing {} ({next_total} > {max_bytes} bytes)",
                rel_path.display()
            )));
        }
        dst.write_all(&buf[..read]).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to copy snapshot data for {}: {error}",
                rel_path.display()
            ))
        })?;
        *copied_bytes = next_total;
    }
    Ok(())
}

fn can_reuse_object_blob_for_rollback(file_len: u64, is_loose: bool) -> bool {
    is_loose || file_len <= MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES
}

fn loose_object_path(oid: &ObjectHash) -> Option<PathBuf> {
    let hex = oid.to_string();
    let shard = hex.get(..2)?;
    let rest = hex.get(2..)?;
    if rest.is_empty() {
        return None;
    }
    Some(path::objects().join(shard).join(rest))
}

fn loose_object_exists(oid: &ObjectHash) -> bool {
    loose_object_path(oid)
        .and_then(|loose| fs::symlink_metadata(loose).ok())
        .is_some_and(|meta| meta.is_file())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
enum BlobRestorePath {
    StreamedLoose { max_chunk_bytes: usize },
    BoundedInMemory,
}

/// Stream a loose Git blob directly from `.libra/objects/xx/yyyy...` into `dst`
/// using fixed `SNAPSHOT_STREAM_BUF_SIZE` chunks without materializing the full
/// blob in memory. Returns `Ok(None)` when no loose object file exists at the
/// local objects path (e.g., packed or remote object).
fn stream_restore_loose_blob(
    oid: &ObjectHash,
    dst: &mut impl Write,
    rel_path: &Path,
) -> Result<Option<usize>, ResetError> {
    let Some(loose_path) = loose_object_path(oid) else {
        return Ok(None);
    };
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(&loose_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ResetError::WorktreeRestore(format!(
                "failed to open loose object {} for {}: {error}",
                oid,
                rel_path.display()
            )));
        }
    };
    let meta = file.metadata().map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to stat loose object {} for {}: {error}",
            oid,
            rel_path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(ResetError::WorktreeRestore(format!(
            "loose object {} for {} is not a regular file",
            oid,
            rel_path.display()
        )));
    }

    let mut decoder = flate2::read::ZlibDecoder::new(file);
    let mut buf = vec![0u8; SNAPSHOT_STREAM_BUF_SIZE];
    let mut filled = 0usize;
    let mut header_end = None;
    const MAX_LOOSE_HEADER_BYTES: usize = 64;

    while filled < MAX_LOOSE_HEADER_BYTES {
        match decoder.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(read) => {
                let prev = filled;
                filled += read;
                let scan_end = filled.min(MAX_LOOSE_HEADER_BYTES);
                if let Some(rel_nul) = buf[prev..scan_end].iter().position(|&b| b == 0) {
                    header_end = Some(prev + rel_nul);
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ResetError::WorktreeRestore(format!(
                    "failed to decode loose blob header {} for {}: {error}",
                    oid,
                    rel_path.display()
                )));
            }
        }
    }

    let nul_pos = header_end.ok_or_else(|| {
        ResetError::WorktreeRestore(format!(
            "corrupt loose blob header for {} ({oid})",
            rel_path.display()
        ))
    })?;
    let header_str = std::str::from_utf8(&buf[..nul_pos]).map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "invalid UTF-8 in loose blob header {oid} for {}: {error}",
            rel_path.display()
        ))
    })?;
    let size_str = header_str.strip_prefix("blob ").ok_or_else(|| {
        ResetError::WorktreeRestore(format!(
            "object {oid} for {} is not a blob (header: {header_str})",
            rel_path.display()
        ))
    })?;
    let expected_size = size_str.parse::<u64>().map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "invalid size in loose blob header {oid} for {}: {error}",
            rel_path.display()
        ))
    })?;

    let mut hasher =
        git_internal::utils::HashAlgorithm::new_for_kind(git_internal::hash::get_hash_kind());
    hasher.update(&buf[..=nul_pos]);

    let mut written: u64 = 0;
    let mut max_chunk: usize = 0;

    let initial_payload = &buf[nul_pos + 1..filled];
    if !initial_payload.is_empty() {
        max_chunk = max_chunk.max(initial_payload.len());
        written = written.saturating_add(initial_payload.len() as u64);
        if written > expected_size {
            return Err(ResetError::WorktreeRestore(format!(
                "loose blob {oid} for {} exceeds declared size ({written} > {expected_size})",
                rel_path.display()
            )));
        }
        hasher.update(initial_payload);
        dst.write_all(initial_payload).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to write rollback blob data for {}: {error}",
                rel_path.display()
            ))
        })?;
    }

    loop {
        match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                max_chunk = max_chunk.max(read);
                written = written.saturating_add(read as u64);
                if written > expected_size {
                    return Err(ResetError::WorktreeRestore(format!(
                        "loose blob {oid} for {} exceeds declared size ({written} > {expected_size})",
                        rel_path.display()
                    )));
                }
                hasher.update(&buf[..read]);
                dst.write_all(&buf[..read]).map_err(|error| {
                    ResetError::WorktreeRestore(format!(
                        "failed to write rollback blob data for {}: {error}",
                        rel_path.display()
                    ))
                })?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(ResetError::WorktreeRestore(format!(
                    "failed to decode loose blob {oid} for {}: {error}",
                    rel_path.display()
                )));
            }
        }
    }

    if written != expected_size {
        return Err(ResetError::WorktreeRestore(format!(
            "loose blob {oid} for {} truncated ({written} != {expected_size})",
            rel_path.display()
        )));
    }

    let actual = hasher.finalize_object_hash();
    if actual != *oid {
        return Err(ResetError::WorktreeRestore(format!(
            "loose blob {oid} hash mismatch during rollback (computed {actual})"
        )));
    }

    Ok(Some(max_chunk))
}

fn restore_object_blob_to_writer(
    oid: &ObjectHash,
    dst: &mut impl Write,
    rel_path: &Path,
) -> Result<BlobRestorePath, ResetError> {
    if let Some(max_chunk_bytes) = stream_restore_loose_blob(oid, dst, rel_path)? {
        return Ok(BlobRestorePath::StreamedLoose { max_chunk_bytes });
    }
    let blob: Blob = load_object(oid)
        .map_err(|error| object_load_error("blob", oid.to_string(), error.to_string()))?;
    dst.write_all(&blob.data).map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to write rollback blob data for {}: {error}",
            rel_path.display()
        ))
    })?;
    Ok(BlobRestorePath::BoundedInMemory)
}

#[cfg(unix)]
fn restore_snapshot_symlink(
    full_path: &Path,
    relative_path: &Path,
    target: &Path,
) -> Result<(), ResetError> {
    use std::os::unix::fs::symlink;

    match fs::symlink_metadata(full_path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            return Err(ResetError::WorktreeRestore(format!(
                "cannot replace directory {} with symlink during rollback",
                relative_path.display()
            )));
        }
        Ok(_) => fs::remove_file(full_path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to clear {} before restoring symlink: {error}",
                relative_path.display()
            ))
        })?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect {} during rollback: {error}",
                relative_path.display()
            )));
        }
    }

    symlink(target, full_path).map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to restore symlink {}: {error}",
            relative_path.display()
        ))
    })
}

#[cfg(not(unix))]
fn restore_snapshot_symlink(
    _full_path: &Path,
    relative_path: &Path,
    _target: &Path,
) -> Result<(), ResetError> {
    Err(ResetError::WorktreeRestore(format!(
        "symlink rollback is not supported on this platform: {}",
        relative_path.display()
    )))
}

const MAX_SUBMODULE_RECURSION_DEPTH: usize = 32;

#[cfg(target_os = "linux")]
fn submodule_cwd_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DirIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(target_os = "linux")]
type HeldStorageIdentities = HashSet<DirIdentity>;
#[cfg(not(target_os = "linux"))]
type HeldStorageIdentities = ();

#[cfg(unix)]
struct PinnedWorkdir {
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    identity: DirIdentity,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    parent_identity: DirIdentity,
}

#[cfg(target_os = "linux")]
struct PinnedSubmoduleDir {
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
    identity: DirIdentity,
    parent_identity: DirIdentity,
    libra_fd: std::os::fd::OwnedFd,
    libra_identity: DirIdentity,
    parent_storage_identity: DirIdentity,
    scope_storage: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for PinnedSubmoduleDir {
    fn drop(&mut self) {
        // Evict process-wide caches keyed by `/proc/self/fd/<N>` BEFORE `self.libra_fd`
        // closes, so a later kernel fd reuse can never observe stale storage or shared-mode
        // entries belonging to this submodule.
        let pinned_libra = self.pinned_libra_path();
        util::reset_objects_storage_cache_for_path(&pinned_libra.join("objects"));
        crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&pinned_libra));
    }
}

#[cfg(target_os = "linux")]
impl PinnedSubmoduleDir {
    fn pinned_libra_path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.libra_fd.as_raw_fd()))
    }

    async fn evict_db_conn_cache(&self) {
        let pinned_db = self.pinned_libra_path().join(util::DATABASE);
        crate::internal::db::reset_db_conn_instance_for_path(&pinned_db).await;
    }

    fn open_index_file_nofollow(&self) -> Result<Option<fs::File>, ResetError> {
        use std::os::fd::{AsRawFd, FromRawFd};

        // SAFETY: `self.libra_fd` is a live open directory descriptor and `c"index"` is a
        // NUL-terminated single filename component; `openat` reads no mode without `O_CREAT`.
        let fd = unsafe {
            libc::openat(
                self.libra_fd.as_raw_fd(),
                c"index".as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(ResetError::SymlinkIndexUnsupported);
            }
            return Err(ResetError::IndexLoad(err.to_string()));
        }
        // SAFETY: `fd` was freshly returned by `openat` and ownership transfers here.
        Ok(Some(unsafe { fs::File::from_raw_fd(fd) }))
    }

    fn load_index_or_empty(&self) -> Result<Index, ResetError> {
        let Some(mut file) = self.open_index_file_nofollow()? else {
            return Ok(Index::new());
        };
        crate::utils::index_tx::load_index_from_open_file_bounded(&mut file)
            .map_err(map_safe_index_load_error)
    }

    fn capture_index_snapshot(&self) -> Result<IndexSnapshot, ResetError> {
        let Some(file) = self.open_index_file_nofollow()? else {
            return Ok(IndexSnapshot {
                existed: false,
                bytes: Vec::new(),
            });
        };
        capture_index_snapshot_from_file(file)
    }

    fn index_mtime(&self) -> Option<std::time::SystemTime> {
        self.open_index_file_nofollow()
            .ok()
            .flatten()
            .and_then(|file| file.metadata().ok())
            .and_then(|meta| meta.modified().ok())
    }

    fn verify_pinned_libra_unchanged(&self, display_rel: &Path) -> Result<(), ResetError> {
        use std::{ffi::OsStr, os::fd::AsRawFd};

        let fd_identity =
            fstat_dir_identity(self.fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to inspect pinned submodule directory: {err}"),
            })?;
        if fd_identity != self.identity || fd_identity == self.parent_identity {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "pinned submodule directory identity changed or matches parent root"
                    .to_string(),
            });
        }

        let reopened_libra_fd =
            match open_dir_at_nofollow(self.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
                Ok(fd) => fd,
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!(
                            "refusing to traverse symlink '{}' in submodule",
                            self.path.join(util::ROOT_DIR).display()
                        ),
                    });
                }
                Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
                    if is_symlink_at(self.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
                        return Err(ResetError::Submodule {
                            path: display_rel.display().to_string(),
                            detail: format!(
                                "refusing to traverse symlink '{}' in submodule",
                                self.path.join(util::ROOT_DIR).display()
                            ),
                        });
                    }
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: "submodule '.libra' is no longer a directory".to_string(),
                    });
                }
                Err(err) => {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!("failed to re-open pinned submodule '.libra': {err}"),
                    });
                }
            };

        let reopened_identity =
            fstat_dir_identity(reopened_libra_fd.as_raw_fd()).map_err(|err| {
                ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to stat re-opened submodule '.libra': {err}"),
                }
            })?;
        let held_libra_identity =
            fstat_dir_identity(self.libra_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to stat held submodule '.libra' descriptor: {err}"),
            })?;
        // `self.scope_storage` is `/proc/self/fd/<libra_fd>`, a procfs magic link pointing
        // directly to the kernel-pinned directory inode held by `self.libra_fd`.
        let scope_storage_identity =
            stat_dir_identity(&self.scope_storage, false).map_err(|err| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "failed to verify pinned submodule storage '{}': {err}",
                    self.scope_storage.display()
                ),
            })?;

        if reopened_identity != self.libra_identity
            || reopened_identity == self.parent_storage_identity
            || held_libra_identity != self.libra_identity
            || scope_storage_identity != self.libra_identity
            || scope_storage_identity == self.parent_storage_identity
        {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "submodule '.libra' identity changed or aliases parent storage".to_string(),
            });
        }

        Ok(())
    }

    /// Acquire the submodule's own `branch-attach.lock` directly inside the
    /// kernel-pinned `libra_fd` directory (`O_NOFOLLOW`), after verifying the
    /// submodule's `(st_dev, st_ino)` does not alias any already-held ancestor
    /// repository storage so recursive reset can never deadlock on itself.
    async fn acquire_branch_attach_lock(
        &self,
        display_rel: &Path,
        held_storage_identities: &HashSet<DirIdentity>,
    ) -> Result<(ResetBranchAttachLock, DirIdentity), ResetError> {
        use std::os::fd::{AsRawFd, FromRawFd};

        self.verify_pinned_libra_unchanged(display_rel)?;
        let libra_identity =
            fstat_dir_identity(self.libra_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to stat pinned submodule '.libra': {err}"),
            })?;
        if libra_identity != self.libra_identity
            || libra_identity == self.parent_storage_identity
            || held_storage_identities.contains(&libra_identity)
        {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "submodule '.libra' aliases an ancestor repository storage directory (self-recursion refused)"
                    .to_string(),
            });
        }

        // SAFETY: `self.libra_fd` is a live open directory descriptor and
        // `c"branch-attach.lock"` is a NUL-terminated single filename component.
        let fd = unsafe {
            libc::openat(
                self.libra_fd.as_raw_fd(),
                c"branch-attach.lock".as_ptr(),
                libc::O_CREAT | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666 as libc::c_uint,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to acquire branch-attach lock: {err}"),
            });
        }
        // SAFETY: `fd` was freshly returned by `openat` and ownership transfers here.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let locked_file = tokio::task::spawn_blocking(move || {
            file.lock()?;
            Ok::<fs::File, io::Error>(file)
        })
        .await
        .map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to join branch-attach lock worker: {err}"),
        })?
        .map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to acquire branch-attach lock: {err}"),
        })?;

        Ok((ResetBranchAttachLock::Scoped(locked_file), libra_identity))
    }
}

#[cfg(unix)]
fn fstat_dir_identity(fd: std::os::fd::RawFd) -> io::Result<DirIdentity> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is an open directory descriptor and `stat` is valid writable storage.
    let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    // Cross-platform Unix `st_dev`/`st_ino` widths differ (u64 on Linux x86_64, i32/u64 on macOS).
    #[allow(clippy::unnecessary_cast)]
    Ok(DirIdentity {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    })
}

#[cfg(unix)]
fn open_dir_fd(path: &Path, nofollow: bool) -> io::Result<std::os::fd::OwnedFd> {
    use std::{
        ffi::CString,
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in directory path",
        )
    })?;
    let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    if nofollow {
        flags |= libc::O_NOFOLLOW;
    }
    // SAFETY: `c_path` is a valid NUL-terminated string and `open` reads no mode without `O_CREAT`.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened valid descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn stat_dir_identity(path: &Path, nofollow: bool) -> io::Result<DirIdentity> {
    use std::os::fd::AsRawFd;
    let fd = open_dir_fd(path, nofollow)?;
    fstat_dir_identity(fd.as_raw_fd())
}

#[cfg(unix)]
fn open_dir_at_nofollow(
    parent_fd: std::os::fd::RawFd,
    name: &std::ffi::OsStr,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::{
        ffi::CString,
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in path component",
        )
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid open directory fd, `c_name` is a NUL-terminated component,
    // and `openat` reads no mode without `O_CREAT`.
    let fd = unsafe { libc::openat(parent_fd, c_name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened valid descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn is_symlink_at(parent_fd: std::os::fd::RawFd, name: &std::ffi::OsStr) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let Ok(c_name) = CString::new(name.as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `parent_fd` is a valid directory fd, `c_name` is NUL-terminated, and `stat` is valid.
    let rc = unsafe {
        libc::fstatat(
            parent_fd,
            c_name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return false;
    }
    // SAFETY: `fstatat` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK
}

#[cfg(unix)]
fn fstatat_exists_nofollow(
    parent_fd: std::os::fd::RawFd,
    name: &std::ffi::OsStr,
) -> io::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in path component",
        )
    })?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `parent_fd` is a valid directory fd, `c_name` is NUL-terminated, and `stat` is valid.
    let rc = unsafe {
        libc::fstatat(
            parent_fd,
            c_name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(target_os = "linux")]
struct SubmoduleDirGuard {
    orig_dir_fd: std::os::fd::OwnedFd,
    _pinned: Arc<PinnedSubmoduleDir>,
    fallback_dir: PathBuf,
}

#[cfg(target_os = "linux")]
impl SubmoduleDirGuard {
    fn enter_pinned(
        pinned: Arc<PinnedSubmoduleDir>,
        fallback_dir: &Path,
        display_rel: &Path,
    ) -> Result<Self, ResetError> {
        use std::os::fd::AsRawFd;

        let orig_dir_fd = open_dir_fd(Path::new("."), false)
            .or_else(|_| open_dir_fd(fallback_dir, false))
            .map_err(|error| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to capture original working directory descriptor: {error}"),
            })?;

        pinned.verify_pinned_libra_unchanged(display_rel)?;

        // SAFETY: `pinned.fd` is a live open directory descriptor verified above.
        let rc = unsafe { libc::fchdir(pinned.fd.as_raw_fd()) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "failed to enter pinned submodule directory '{}': {error}",
                    pinned.path.display()
                ),
            });
        }

        let expected_identity = pinned.identity;
        let parent_identity = pinned.parent_identity;
        let guard = Self {
            orig_dir_fd,
            _pinned: pinned,
            fallback_dir: fallback_dir.to_path_buf(),
        };

        let cwd_identity =
            stat_dir_identity(Path::new("."), false).map_err(|error| ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to verify entered submodule directory: {error}"),
            })?;
        if cwd_identity != expected_identity || cwd_identity == parent_identity {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "entered submodule working directory identity mismatch".to_string(),
            });
        }

        guard._pinned.verify_pinned_libra_unchanged(display_rel)?;
        Ok(guard)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SubmoduleDirGuard {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.orig_dir_fd` is a live open directory descriptor owned by `self`.
        let rc = unsafe { libc::fchdir(self.orig_dir_fd.as_raw_fd()) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            if let Err(fallback_err) = std::env::set_current_dir(&self.fallback_dir) {
                tracing::error!(
                    fallback_dir = %self.fallback_dir.display(),
                    error = %error,
                    fallback_error = %fallback_err,
                    "failed to restore working directory after submodule reset"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct SubmoduleHashKindGuard {
    previous: git_internal::hash::HashKind,
}

#[cfg(target_os = "linux")]
impl SubmoduleHashKindGuard {
    fn switch_to(kind: git_internal::hash::HashKind) -> Self {
        let previous = git_internal::hash::get_hash_kind();
        git_internal::hash::set_hash_kind(kind);
        Self { previous }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SubmoduleHashKindGuard {
    fn drop(&mut self) {
        git_internal::hash::set_hash_kind(self.previous);
    }
}

enum SubmoduleKind {
    Uninitialized,
    GitOnly,
    #[cfg(target_os = "linux")]
    ActiveLibra {
        workdir: PathBuf,
        scope: Box<crate::internal::worktree_scope::RequestScope>,
        pinned: Arc<PinnedSubmoduleDir>,
    },
}

#[cfg(target_os = "linux")]
struct PreparedActiveSubmodule {
    display_rel: PathBuf,
    target_hex: String,
    scope: Box<crate::internal::worktree_scope::RequestScope>,
    pinned: Arc<PinnedSubmoduleDir>,
    nested_plan: Option<PreparedSubmoduleResetPlan>,
}

struct PreparedSubmoduleResetPlan {
    parent_workdir: PathBuf,
    #[cfg(target_os = "linux")]
    active: Vec<PreparedActiveSubmodule>,
    removed_gitlinks: Vec<(PathBuf, PathBuf)>,
}

fn collect_tree_gitlinks(
    commit_id: &ObjectHash,
) -> Result<BTreeMap<PathBuf, ObjectHash>, ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;
    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;
    let mut gitlinks = BTreeMap::new();
    for (rel_path, oid, mode) in tree.get_plain_items_with_mode()? {
        if mode == TreeItemMode::Commit {
            gitlinks.insert(rel_path, oid);
        }
    }
    Ok(gitlinks)
}

fn format_submodule_display_path(prefix: Option<&Path>, rel_path: &Path) -> PathBuf {
    match prefix {
        Some(base) => base.join(rel_path),
        None => rel_path.to_path_buf(),
    }
}

#[cfg(unix)]
fn open_submodule_dir_pinned(
    parent_workdir: &Path,
    rel_path: &Path,
    display_rel: &Path,
) -> Result<Option<PinnedWorkdir>, ResetError> {
    use std::os::fd::AsRawFd;

    validate_guarded_relative_path(rel_path)?;
    let parent_fd = open_dir_fd(parent_workdir, true).map_err(|err| ResetError::Submodule {
        path: display_rel.display().to_string(),
        detail: format!(
            "failed to open parent worktree '{}': {err}",
            parent_workdir.display()
        ),
    })?;
    let parent_identity =
        fstat_dir_identity(parent_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to stat parent worktree: {err}"),
        })?;

    let mut current_fd = parent_fd;
    let mut cursor = parent_workdir.to_path_buf();
    let mut rel_cursor = PathBuf::new();
    for component in rel_path.components() {
        let name = component.as_os_str();
        rel_cursor.push(name);
        cursor.push(name);
        match open_dir_at_nofollow(current_fd.as_raw_fd(), name) {
            Ok(next_fd) => current_fd = next_fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' while recursing into submodule",
                        rel_cursor.display()
                    ),
                });
            }
            Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
                if is_symlink_at(current_fd.as_raw_fd(), name) {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!(
                            "refusing to traverse symlink '{}' while recursing into submodule",
                            rel_cursor.display()
                        ),
                    });
                }
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("path '{}' is not a directory", rel_cursor.display()),
                });
            }
            Err(err) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to inspect '{}': {err}", rel_cursor.display()),
                });
            }
        }
    }

    let identity =
        fstat_dir_identity(current_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to stat submodule directory: {err}"),
        })?;
    if identity == parent_identity {
        return Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: "submodule directory resolves to parent worktree root".to_string(),
        });
    }

    Ok(Some(PinnedWorkdir {
        path: cursor,
        fd: current_fd,
        identity,
        parent_identity,
    }))
}

#[cfg(unix)]
fn remove_empty_submodule_dir_pinned(
    parent_workdir: &Path,
    rel_path: &Path,
    display_rel: &Path,
    warnings: &mut Vec<String>,
) -> Result<(), ResetError> {
    use std::{
        ffi::CString,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };

    validate_guarded_relative_path(rel_path)?;
    let components: Vec<&std::ffi::OsStr> = rel_path.components().map(|c| c.as_os_str()).collect();
    let Some((leaf, ancestors)) = components.split_last() else {
        return Ok(());
    };

    let parent_fd = open_dir_fd(parent_workdir, true).map_err(|err| ResetError::Submodule {
        path: display_rel.display().to_string(),
        detail: format!(
            "failed to open parent worktree '{}': {err}",
            parent_workdir.display()
        ),
    })?;
    let parent_identity =
        fstat_dir_identity(parent_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to stat parent worktree: {err}"),
        })?;

    let mut current_fd = parent_fd;
    let mut rel_cursor = PathBuf::new();
    for name in ancestors {
        rel_cursor.push(name);
        match open_dir_at_nofollow(current_fd.as_raw_fd(), name) {
            Ok(next_fd) => current_fd = next_fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' while recursing into submodule",
                        rel_cursor.display()
                    ),
                });
            }
            Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
                if is_symlink_at(current_fd.as_raw_fd(), name) {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!(
                            "refusing to traverse symlink '{}' while recursing into submodule",
                            rel_cursor.display()
                        ),
                    });
                }
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("path '{}' is not a directory", rel_cursor.display()),
                });
            }
            Err(err) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to inspect '{}': {err}", rel_cursor.display()),
                });
            }
        }
    }

    rel_cursor.push(leaf);
    let leaf_fd = match open_dir_at_nofollow(current_fd.as_raw_fd(), leaf) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "refusing to traverse symlink '{}' while recursing into submodule",
                    rel_cursor.display()
                ),
            });
        }
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
            if is_symlink_at(current_fd.as_raw_fd(), leaf) {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' while recursing into submodule",
                        rel_cursor.display()
                    ),
                });
            }
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("path '{}' is not a directory", rel_cursor.display()),
            });
        }
        Err(err) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to inspect '{}': {err}", rel_cursor.display()),
            });
        }
    };
    let leaf_identity =
        fstat_dir_identity(leaf_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to stat submodule directory: {err}"),
        })?;
    drop(leaf_fd);
    if leaf_identity == parent_identity {
        return Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: "submodule directory resolves to parent worktree root".to_string(),
        });
    }

    let c_leaf = CString::new(leaf.as_bytes()).map_err(|_| ResetError::Submodule {
        path: display_rel.display().to_string(),
        detail: "interior NUL in submodule path component".to_string(),
    })?;
    // SAFETY: `current_fd` is a verified pinned parent directory fd, `c_leaf` is NUL-terminated,
    // and `AT_REMOVEDIR` removes only an empty directory without following symlinks.
    let rc = unsafe { libc::unlinkat(current_fd.as_raw_fd(), c_leaf.as_ptr(), libc::AT_REMOVEDIR) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            // Already removed concurrently.
        } else if err.kind() == io::ErrorKind::DirectoryNotEmpty
            || err.raw_os_error() == Some(libc::ENOTEMPTY)
            || err.raw_os_error() == Some(libc::EEXIST)
        {
            warnings.push(format!(
                "unable to rmdir '{}': directory is not empty",
                display_rel.display()
            ));
        } else {
            warnings.push(format!(
                "unable to rmdir '{}': {err}",
                display_rel.display()
            ));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_submodule_path_no_symlink(
    parent_workdir: &Path,
    rel_path: &Path,
    display_rel: &Path,
) -> Result<Option<PathBuf>, ResetError> {
    validate_guarded_relative_path(rel_path)?;
    let mut cursor = parent_workdir.to_path_buf();
    let mut rel_cursor = PathBuf::new();
    for component in rel_path.components() {
        rel_cursor.push(component.as_os_str());
        cursor.push(component.as_os_str());
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' while recursing into submodule",
                        rel_cursor.display()
                    ),
                });
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("path '{}' is not a directory", rel_cursor.display()),
                });
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(err) => {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to inspect '{}': {err}", rel_cursor.display()),
                });
            }
        }
    }
    Ok(Some(cursor))
}

#[cfg(target_os = "linux")]
fn classify_submodule_dir(
    parent_workdir: &Path,
    parent_storage: &Path,
    rel_path: &Path,
    display_rel: &Path,
) -> Result<SubmoduleKind, ResetError> {
    use std::{ffi::OsStr, os::fd::AsRawFd};

    let Some(pinned_dir) = open_submodule_dir_pinned(parent_workdir, rel_path, display_rel)? else {
        return Ok(SubmoduleKind::Uninitialized);
    };
    let sub_dir = pinned_dir.path.clone();

    match open_dir_at_nofollow(pinned_dir.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
        Ok(libra_fd) => {
            let libra_identity =
                fstat_dir_identity(libra_fd.as_raw_fd()).map_err(|err| ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to stat submodule '.libra': {err}"),
                })?;
            let parent_storage_identity =
                stat_dir_identity(parent_storage, false).map_err(|err| ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("failed to stat parent storage directory: {err}"),
                })?;
            if libra_identity == parent_storage_identity {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: "submodule '.libra' aliases parent storage directory".to_string(),
                });
            }

            // Linked worktrees carry `commondir`/`detached_from_registry`/`worktree_id`
            // pointers and are not isolated standalone submodule repositories.
            for marker in ["commondir", "detached_from_registry", "worktree_id"] {
                if fstatat_exists_nofollow(libra_fd.as_raw_fd(), OsStr::new(marker)).map_err(
                    |err| ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!("failed to inspect submodule '.libra/{marker}': {err}"),
                    },
                )? {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail:
                            "submodule '.libra' does not resolve to an isolated repository root"
                                .to_string(),
                    });
                }
            }

            // Anchor BOTH `scope.gitdir` and `scope.storage` directly on the kernel-pinned
            // directory descriptor (`/proc/self/fd/<libra_fd>`) so every subsequent index,
            // object, config, SQLite, and Redb operation resolves exclusively against the
            // verified directory inode even if `<sub_dir>/.libra` is swapped concurrently.
            let pinned_libra_path =
                PathBuf::from(format!("/proc/self/fd/{}", libra_fd.as_raw_fd()));
            util::reset_objects_storage_cache_for_path(&pinned_libra_path.join("objects"));
            crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&pinned_libra_path));

            if util::is_global_libra_home(&pinned_libra_path) {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: "submodule '.libra' is not a valid Libra repository".to_string(),
                });
            }

            match crate::storage::manifest::detect_storage_authority(&pinned_libra_path) {
                Ok(
                    crate::storage::manifest::StorageAuthority::Manifest(_)
                    | crate::storage::manifest::StorageAuthority::LegacySqlite { .. },
                ) => {}
                Ok(crate::storage::manifest::StorageAuthority::FreshEmpty) => {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: "submodule '.libra' is not a valid Libra repository".to_string(),
                    });
                }
                Err(err) => {
                    return Err(ResetError::Submodule {
                        path: display_rel.display().to_string(),
                        detail: format!("failed to resolve submodule repository: {err}"),
                    });
                }
            }

            let scope = crate::internal::worktree_scope::RequestScope {
                scope: crate::internal::worktree_scope::WorktreeScope::Main,
                workdir: sub_dir.clone(),
                gitdir: pinned_libra_path.clone(),
                storage: pinned_libra_path.clone(),
                worktree_root: sub_dir.clone(),
            };

            let pinned = Arc::new(PinnedSubmoduleDir {
                path: pinned_dir.path,
                fd: pinned_dir.fd,
                identity: pinned_dir.identity,
                parent_identity: pinned_dir.parent_identity,
                libra_fd,
                libra_identity,
                parent_storage_identity,
                scope_storage: pinned_libra_path,
            });
            pinned.verify_pinned_libra_unchanged(display_rel)?;

            return Ok(SubmoduleKind::ActiveLibra {
                workdir: sub_dir,
                scope: Box::new(scope),
                pinned,
            });
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "refusing to traverse symlink '{}' in submodule",
                    sub_dir.join(util::ROOT_DIR).display()
                ),
            });
        }
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
            if is_symlink_at(pinned_dir.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' in submodule",
                        sub_dir.join(util::ROOT_DIR).display()
                    ),
                });
            }
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "submodule '.libra' is not a directory".to_string(),
            });
        }
        Err(err) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to inspect submodule '.libra': {err}"),
            });
        }
    }

    match fstatat_exists_nofollow(pinned_dir.fd.as_raw_fd(), OsStr::new(".git")) {
        Ok(true) => Ok(SubmoduleKind::GitOnly),
        Ok(false) => Ok(SubmoduleKind::Uninitialized),
        Err(err) => Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to inspect submodule '.git': {err}"),
        }),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn classify_submodule_dir(
    parent_workdir: &Path,
    _parent_storage: &Path,
    rel_path: &Path,
    display_rel: &Path,
) -> Result<SubmoduleKind, ResetError> {
    use std::{ffi::OsStr, os::fd::AsRawFd};

    let Some(pinned_dir) = open_submodule_dir_pinned(parent_workdir, rel_path, display_rel)? else {
        return Ok(SubmoduleKind::Uninitialized);
    };
    let sub_dir = pinned_dir.path.clone();

    match open_dir_at_nofollow(pinned_dir.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
        Ok(_libra_fd) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail:
                    "handle-anchored submodule storage recursion is not supported on this platform"
                        .to_string(),
            });
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "refusing to traverse symlink '{}' in submodule",
                    sub_dir.join(util::ROOT_DIR).display()
                ),
            });
        }
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {
            if is_symlink_at(pinned_dir.fd.as_raw_fd(), OsStr::new(util::ROOT_DIR)) {
                return Err(ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!(
                        "refusing to traverse symlink '{}' in submodule",
                        sub_dir.join(util::ROOT_DIR).display()
                    ),
                });
            }
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "submodule '.libra' is not a directory".to_string(),
            });
        }
        Err(err) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to inspect submodule '.libra': {err}"),
            });
        }
    }

    match fstatat_exists_nofollow(pinned_dir.fd.as_raw_fd(), OsStr::new(".git")) {
        Ok(true) => Ok(SubmoduleKind::GitOnly),
        Ok(false) => Ok(SubmoduleKind::Uninitialized),
        Err(err) => Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to inspect submodule '.git': {err}"),
        }),
    }
}

#[cfg(not(unix))]
fn classify_submodule_dir(
    parent_workdir: &Path,
    _parent_storage: &Path,
    rel_path: &Path,
    display_rel: &Path,
) -> Result<SubmoduleKind, ResetError> {
    let Some(sub_dir) = validate_submodule_path_no_symlink(parent_workdir, rel_path, display_rel)?
    else {
        return Ok(SubmoduleKind::Uninitialized);
    };

    let libra_marker = sub_dir.join(util::ROOT_DIR);
    match fs::symlink_metadata(&libra_marker) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!(
                    "refusing to traverse symlink '{}' in submodule",
                    libra_marker.display()
                ),
            });
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: "submodule '.libra' is not a directory".to_string(),
            });
        }
        Ok(_) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail:
                    "handle-anchored submodule storage recursion is not supported on this platform"
                        .to_string(),
            });
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ResetError::Submodule {
                path: display_rel.display().to_string(),
                detail: format!("failed to inspect submodule '.libra': {err}"),
            });
        }
    }

    let git_marker = sub_dir.join(".git");
    match fs::symlink_metadata(&git_marker) {
        Ok(_) => Ok(SubmoduleKind::GitOnly),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SubmoduleKind::Uninitialized),
        Err(err) => Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to inspect submodule '.git': {err}"),
        }),
    }
}

#[cfg(target_os = "linux")]
async fn detect_current_repo_hash_kind(
    display_rel: &Path,
) -> Result<git_internal::hash::HashKind, ResetError> {
    match get_request_scoped_config("core.objectformat").await {
        Ok(Some(value)) => {
            crate::internal::object_format::parse_config_value(&value).map_err(|err| {
                ResetError::Submodule {
                    path: display_rel.display().to_string(),
                    detail: format!("invalid core.objectformat '{value}': {err}"),
                }
            })
        }
        Ok(None) => Ok(git_internal::hash::HashKind::Sha1),
        Err(err) => Err(ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: format!("failed to read core.objectformat: {err}"),
        }),
    }
}

#[cfg(target_os = "linux")]
async fn detach_submodule_head_with_reflog(
    old_oid: Option<ObjectHash>,
    target_commit_id: ObjectHash,
) -> Result<(), ResetError> {
    let old_oid_str = old_oid
        .map(|h| h.to_string())
        .unwrap_or_else(|| ObjectHash::zero_str(git_internal::hash::get_hash_kind()));
    let context = ReflogContext {
        old_oid: old_oid_str,
        new_oid: target_commit_id.to_string(),
        action: ReflogAction::Reset {
            target: target_commit_id.to_string(),
        },
    };

    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*config_store,
                &context,
                crate::internal::reflog::HEAD,
            )
            .await
            .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            drop(config_store);
            let worktree_id = scope.worktree_id().map(ToOwned::to_owned);
            let key = crate::storage::git_store::RefKey::LocalHead { worktree_id };
            let existing = git_store
                .get_ref(&key)
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let new_target =
                crate::storage::git_store::RefTarget::Direct(target_commit_id.to_string());
            let outcome = git_store
                .update_ref_cas(&key, existing.as_ref(), Some(&new_target), &[head_reflog])
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            if !matches!(
                outcome,
                crate::storage::git_store::RefCasOutcome::Applied { .. }
            ) {
                return Err(ResetError::HeadUpdate(
                    "concurrent ref update while detaching submodule HEAD".to_string(),
                ));
            }
            Ok(())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let result: Result<(), ResetError> = async {
                Head::update_for_scope_result_with_conn(
                    &txn,
                    Head::Detached(target_commit_id),
                    None,
                    &scope,
                )
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                crate::internal::reflog::Reflog::insert_single_entry_for_scope(
                    &txn,
                    &context,
                    crate::internal::reflog::HEAD,
                    &scope,
                )
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                Ok(())
            }
            .await;
            match result {
                Ok(()) => txn
                    .commit()
                    .await
                    .map_err(|error| ResetError::HeadUpdate(error.to_string())),
                Err(error) => {
                    let _ = txn.rollback().await;
                    Err(error)
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn map_submodule_inner_error(display_rel: &Path, err: ResetError) -> ResetError {
    match err {
        ResetError::Submodule { .. } | ResetError::UnsupportedGitOnlySubmodule(_) => err,
        ResetError::LocalChangesWouldBeOverwritten { mode, path } => {
            ResetError::LocalChangesWouldBeOverwritten {
                mode,
                path: format!("{}/{path}", display_rel.display()),
            }
        }
        other => ResetError::Submodule {
            path: display_rel.display().to_string(),
            detail: other.to_string(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn preflight_submodules_for_reset<'a>(
    parent_workdir: &'a Path,
    parent_storage: &'a Path,
    old_gitlinks: &'a BTreeMap<PathBuf, ObjectHash>,
    target_gitlinks: &'a BTreeMap<PathBuf, ObjectHash>,
    mode: ResetMode,
    prefix: Option<&'a Path>,
    depth: usize,
    held_storage_identities: &'a HeldStorageIdentities,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<PreparedSubmoduleResetPlan, ResetError>>
            + Send
            + 'a,
    >,
> {
    Box::pin(async move {
        if depth > MAX_SUBMODULE_RECURSION_DEPTH {
            return Err(ResetError::Submodule {
                path: prefix
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| ".".to_string()),
                detail: format!(
                    "submodule recursion depth exceeded maximum ({MAX_SUBMODULE_RECURSION_DEPTH})"
                ),
            });
        }

        #[cfg(not(target_os = "linux"))]
        let _ = held_storage_identities;

        #[cfg(target_os = "linux")]
        let _cwd_lock = if depth == 0 {
            Some(submodule_cwd_lock().lock().await)
        } else {
            None
        };

        #[cfg(target_os = "linux")]
        let mut active = Vec::new();
        for (rel_path, target_oid) in target_gitlinks {
            if matches!(mode, ResetMode::Keep) && old_gitlinks.get(rel_path) == Some(target_oid) {
                continue;
            }
            let display_rel = format_submodule_display_path(prefix, rel_path);
            match classify_submodule_dir(parent_workdir, parent_storage, rel_path, &display_rel)? {
                SubmoduleKind::Uninitialized => continue,
                SubmoduleKind::GitOnly => {
                    return Err(ResetError::UnsupportedGitOnlySubmodule(
                        display_rel.display().to_string(),
                    ));
                }
                #[cfg(target_os = "linux")]
                SubmoduleKind::ActiveLibra {
                    workdir,
                    scope,
                    pinned,
                } => {
                    if held_storage_identities.contains(&pinned.libra_identity) {
                        return Err(ResetError::Submodule {
                            path: display_rel.display().to_string(),
                            detail: "submodule '.libra' aliases an ancestor repository storage directory (self-recursion refused)"
                                .to_string(),
                        });
                    }
                    let mut child_held_identities = held_storage_identities.clone();
                    child_held_identities.insert(pinned.libra_identity);

                    let target_hex = target_oid.to_string();
                    let _dir_guard = SubmoduleDirGuard::enter_pinned(
                        Arc::clone(&pinned),
                        parent_workdir,
                        &display_rel,
                    )?;
                    pinned.evict_db_conn_cache().await;
                    let sub_storage = scope.storage.clone();
                    let display_rel_inner = display_rel.clone();
                    let sub_workdir_inner = workdir.clone();
                    let target_hex_inner = target_hex.clone();
                    let pinned_inner = Arc::clone(&pinned);
                    let nested_plan_res = crate::internal::worktree_scope::with_request_scope(
                        Some((*scope).clone()),
                        async move {
                            pinned_inner.verify_pinned_libra_unchanged(&display_rel_inner)?;

                            let sub_hash_kind =
                                detect_current_repo_hash_kind(&display_rel_inner).await?;
                            let _hash_guard = SubmoduleHashKindGuard::switch_to(sub_hash_kind);

                            let current_index = pinned_inner
                                .load_index_or_empty()
                                .map_err(|err| {
                                    map_submodule_inner_error(&display_rel_inner, err)
                                })?;

                            reject_bare_repository_for_mode(mode)
                                .await
                                .map_err(|err| map_submodule_inner_error(&display_rel_inner, err))?;

                            let sub_target_oid =
                                crate::internal::object_format::parse_hex_for_kind(
                                    sub_hash_kind,
                                    &target_hex_inner,
                                )
                                .map_err(|err| ResetError::Submodule {
                                    path: display_rel_inner.display().to_string(),
                                    detail: format!(
                                        "incompatible gitlink object id '{target_hex_inner}': {err}"
                                    ),
                                })?;

                            let sub_commit: Commit = load_object(&sub_target_oid).map_err(|err| {
                                ResetError::Submodule {
                                    path: display_rel_inner.display().to_string(),
                                    detail: format!(
                                        "submodule does not contain target commit '{sub_target_oid}': {err}"
                                    ),
                                }
                            })?;
                            let _: Tree = load_object(&sub_commit.tree_id).map_err(|err| {
                                ResetError::Submodule {
                                    path: display_rel_inner.display().to_string(),
                                    detail: format!(
                                        "failed to load tree '{}' for commit '{sub_target_oid}': {err}",
                                        sub_commit.tree_id
                                    ),
                                }
                            })?;

                            let sub_old_oid = current_head_commit_for_request_scope()
                                .await
                                .map_err(|err| {
                                    map_submodule_inner_error(
                                        &display_rel_inner,
                                        map_reset_head_commit_error(err),
                                    )
                                })?;

                            if matches!(mode, ResetMode::Merge | ResetMode::Keep) {
                                let head_index = match sub_old_oid {
                                    Some(oid) => index_for_commit(&oid).map_err(|err| {
                                        map_submodule_inner_error(&display_rel_inner, err)
                                    })?,
                                    None => Index::new(),
                                };
                                let target_index =
                                    index_for_commit(&sub_target_oid).map_err(|err| {
                                        map_submodule_inner_error(&display_rel_inner, err)
                                    })?;
                                let symlinks_enabled = crate::internal::config::core_symlinks()
                                    .await
                                    .map_err(|err| {
                                        map_submodule_inner_error(
                                            &display_rel_inner,
                                            ResetError::Config(err),
                                        )
                                    })?;
                                let _ = build_guarded_reset_plan_with_recurse(
                                    mode,
                                    &current_index,
                                    &head_index,
                                    target_index,
                                    true,
                                    symlinks_enabled,
                                )
                                .map_err(|err| map_submodule_inner_error(&display_rel_inner, err))?;
                            }

                            let nested_old = match sub_old_oid {
                                Some(oid) => collect_tree_gitlinks(&oid).map_err(|err| {
                                    map_submodule_inner_error(&display_rel_inner, err)
                                })?,
                                None => BTreeMap::new(),
                            };
                            let nested_target =
                                collect_tree_gitlinks(&sub_target_oid).map_err(|err| {
                                    map_submodule_inner_error(&display_rel_inner, err)
                                })?;
                            let nested_plan =
                                if !nested_old.is_empty() || !nested_target.is_empty() {
                                    Some(
                                        preflight_submodules_for_reset(
                                            &sub_workdir_inner,
                                            &sub_storage,
                                            &nested_old,
                                            &nested_target,
                                            mode,
                                            Some(&display_rel_inner),
                                            depth + 1,
                                            &child_held_identities,
                                        )
                                        .await?,
                                    )
                                } else {
                                    None
                                };
                            Ok::<Option<PreparedSubmoduleResetPlan>, ResetError>(nested_plan)
                        },
                    )
                    .await;
                    pinned.evict_db_conn_cache().await;
                    drop(_dir_guard);
                    let nested_plan = nested_plan_res?;
                    active.push(PreparedActiveSubmodule {
                        display_rel,
                        target_hex,
                        scope,
                        pinned,
                        nested_plan,
                    });
                }
            }
        }

        // Also validate path safety on removed gitlinks (never follow symlinks).
        let mut removed_gitlinks = Vec::new();
        for rel_path in old_gitlinks.keys() {
            if target_gitlinks.contains_key(rel_path) {
                continue;
            }
            let display_rel = format_submodule_display_path(prefix, rel_path);
            #[cfg(unix)]
            let _ = open_submodule_dir_pinned(parent_workdir, rel_path, &display_rel)?;
            #[cfg(not(unix))]
            let _ = validate_submodule_path_no_symlink(parent_workdir, rel_path, &display_rel)?;
            removed_gitlinks.push((rel_path.clone(), display_rel));
        }

        Ok(PreparedSubmoduleResetPlan {
            parent_workdir: parent_workdir.to_path_buf(),
            #[cfg(target_os = "linux")]
            active,
            removed_gitlinks,
        })
    })
}

#[cfg(target_os = "linux")]
async fn apply_active_submodule_reset(
    sub_target_oid: ObjectHash,
    sub_old_oid: Option<ObjectHash>,
    mode: ResetMode,
    display_rel: &Path,
    pinned: &PinnedSubmoduleDir,
) -> Result<Vec<String>, ResetError> {
    pinned.verify_pinned_libra_unchanged(display_rel)?;
    match mode {
        ResetMode::Hard => {
            let initial_index = pinned
                .load_index_or_empty()
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let mut previously_tracked_paths = tracked_paths_from_loaded_index(&initial_index);
            if let Some(old) = sub_old_oid {
                previously_tracked_paths.extend(
                    tracked_paths_from_commit(&old)
                        .map_err(|err| map_submodule_inner_error(display_rel, err))?,
                );
            }
            let index_snapshot = pinned
                .capture_index_snapshot()
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let mut hard_snapshot =
                HardWorktreeSnapshot::capture(&sub_target_oid, &previously_tracked_paths)
                    .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let index_path = path::index();
            preflight_git_index_lock(&index_path)
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;

            let mut index_written = false;
            let apply_res: Result<Vec<String>, ResetError> = async {
                pinned.verify_pinned_libra_unchanged(display_rel)?;
                let worktree_stats = reset_working_directory_to_commit(
                    &sub_target_oid,
                    &previously_tracked_paths,
                    Some(&mut hard_snapshot),
                )
                .await?;
                pinned.verify_pinned_libra_unchanged(display_rel)?;
                let previous_index = pinned.load_index_or_empty()?;
                let mut new_index = index_for_commit(&sub_target_oid)?;
                crate::utils::index_ext::preserve_skip_worktree_from(
                    &previous_index,
                    &mut new_index,
                );
                let index_file_mtime = pinned.index_mtime();
                let file_mode = crate::internal::config::core_file_mode()
                    .await
                    .map_err(ResetError::Config)?;
                refresh_reset_index_stat(
                    &mut new_index,
                    &util::request_working_dir(),
                    file_mode,
                    index_file_mtime,
                )?;
                pinned.verify_pinned_libra_unchanged(display_rel)?;
                publish_index_tracking_replace(&new_index, &index_path, &mut index_written)?;
                Ok(worktree_stats.warnings)
            }
            .await;

            let warnings = match apply_res {
                Ok(warnings) => warnings,
                Err(error) => {
                    let rollback = rollback_reset_side_effects(
                        ResetMode::Hard,
                        Some(&index_snapshot),
                        Some(&hard_snapshot),
                        index_written,
                    );
                    return Err(map_submodule_inner_error(
                        display_rel,
                        merge_reset_failure(error, rollback),
                    ));
                }
            };

            if let Err(error) = pinned.verify_pinned_libra_unchanged(display_rel) {
                let rollback = rollback_reset_side_effects(
                    ResetMode::Hard,
                    Some(&index_snapshot),
                    Some(&hard_snapshot),
                    true,
                );
                return Err(map_submodule_inner_error(
                    display_rel,
                    merge_reset_failure(error, rollback),
                ));
            }
            if let Err(error) = detach_submodule_head_with_reflog(sub_old_oid, sub_target_oid).await
            {
                let rollback = rollback_reset_side_effects(
                    ResetMode::Hard,
                    Some(&index_snapshot),
                    Some(&hard_snapshot),
                    true,
                );
                return Err(map_submodule_inner_error(
                    display_rel,
                    merge_reset_failure(error, rollback),
                ));
            }

            Ok(warnings)
        }
        ResetMode::Merge | ResetMode::Keep => {
            let current_index = pinned
                .load_index_or_empty()
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let head_index = match sub_old_oid {
                Some(oid) => index_for_commit(&oid)
                    .map_err(|err| map_submodule_inner_error(display_rel, err))?,
                None => Index::new(),
            };
            let target_index = index_for_commit(&sub_target_oid)
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let symlinks_enabled = crate::internal::config::core_symlinks()
                .await
                .map_err(|err| map_submodule_inner_error(display_rel, ResetError::Config(err)))?;
            let mut plan = build_guarded_reset_plan_with_recurse(
                mode,
                &current_index,
                &head_index,
                target_index,
                true,
                symlinks_enabled,
            )
            .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let index_snapshot = pinned
                .capture_index_snapshot()
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let index_file_mtime = pinned.index_mtime();
            let file_mode = crate::internal::config::core_file_mode()
                .await
                .map_err(|err| map_submodule_inner_error(display_rel, ResetError::Config(err)))?;
            let mut worktree_snapshot =
                HardWorktreeSnapshot::capture_guarded_updates(&plan.worktree_updates)
                    .map_err(|err| map_submodule_inner_error(display_rel, err))?;
            let index_path = path::index();
            preflight_git_index_lock(&index_path)
                .map_err(|err| map_submodule_inner_error(display_rel, err))?;

            let mut index_written = false;
            let apply_res: Result<ResetStats, ResetError> = async {
                pinned.verify_pinned_libra_unchanged(display_rel)?;
                let stats = apply_guarded_worktree_updates_with_snapshot(
                    &plan.worktree_updates,
                    Some(&mut worktree_snapshot),
                    symlinks_enabled,
                )
                .await?;
                refresh_reset_index_stat(
                    &mut plan.target_index,
                    &util::request_working_dir(),
                    file_mode,
                    index_file_mtime,
                )?;
                pinned.verify_pinned_libra_unchanged(display_rel)?;
                publish_index_tracking_replace(
                    &plan.target_index,
                    &index_path,
                    &mut index_written,
                )?;
                Ok(stats)
            }
            .await;
            let stats = match apply_res {
                Ok(stats) => stats,
                Err(error) => {
                    let rollback = rollback_guarded_side_effects(
                        mode,
                        &worktree_snapshot,
                        &index_snapshot,
                        index_written,
                    );
                    return Err(map_submodule_inner_error(
                        display_rel,
                        merge_reset_failure(error, rollback),
                    ));
                }
            };

            if let Err(error) = pinned.verify_pinned_libra_unchanged(display_rel) {
                let rollback =
                    rollback_guarded_side_effects(mode, &worktree_snapshot, &index_snapshot, true);
                return Err(map_submodule_inner_error(
                    display_rel,
                    merge_reset_failure(error, rollback),
                ));
            }
            if let Err(error) = detach_submodule_head_with_reflog(sub_old_oid, sub_target_oid).await
            {
                let rollback =
                    rollback_guarded_side_effects(mode, &worktree_snapshot, &index_snapshot, true);
                return Err(map_submodule_inner_error(
                    display_rel,
                    merge_reset_failure(error, rollback),
                ));
            }

            Ok(stats.warnings)
        }
        ResetMode::Soft | ResetMode::Mixed => Ok(Vec::new()),
    }
}

fn update_submodules_after_reset(
    plan: PreparedSubmoduleResetPlan,
    mode: ResetMode,
    depth: usize,
    held_storage_identities: HeldStorageIdentities,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<String>, ResetError>> + Send>> {
    Box::pin(async move {
        if depth > MAX_SUBMODULE_RECURSION_DEPTH {
            return Err(ResetError::Submodule {
                path: ".".to_string(),
                detail: format!(
                    "submodule recursion depth exceeded maximum ({MAX_SUBMODULE_RECURSION_DEPTH})"
                ),
            });
        }

        #[cfg(not(target_os = "linux"))]
        let _ = (mode, held_storage_identities);

        #[cfg(target_os = "linux")]
        let _cwd_lock = if depth == 0 {
            Some(submodule_cwd_lock().lock().await)
        } else {
            None
        };

        let mut warnings = Vec::new();
        let PreparedSubmoduleResetPlan {
            parent_workdir,
            #[cfg(target_os = "linux")]
            active,
            removed_gitlinks,
        } = plan;

        #[cfg(target_os = "linux")]
        for sub in active {
            let PreparedActiveSubmodule {
                display_rel,
                target_hex,
                scope,
                pinned,
                nested_plan,
            } = sub;
            let _dir_guard = SubmoduleDirGuard::enter_pinned(
                Arc::clone(&pinned),
                &parent_workdir,
                &display_rel,
            )?;
            pinned.evict_db_conn_cache().await;
            let display_rel_inner = display_rel.clone();
            let pinned_inner = Arc::clone(&pinned);
            let held_identities_inner = held_storage_identities.clone();
            let sub_res =
                crate::internal::worktree_scope::with_request_scope(Some(*scope), async move {
                    // Codex R8 P2 #3: acquire the submodule's own `branch-attach.lock`
                    // under its pinned `libra_fd` after checking `(st_dev, st_ino)`
                    // against all held ancestor storage identities to prevent deadlock.
                    let (_sub_attach_lock, sub_libra_identity) = pinned_inner
                        .acquire_branch_attach_lock(&display_rel_inner, &held_identities_inner)
                        .await?;
                    let mut child_held_identities = held_identities_inner;
                    child_held_identities.insert(sub_libra_identity);

                    let sub_hash_kind = detect_current_repo_hash_kind(&display_rel_inner).await?;
                    let _hash_guard = SubmoduleHashKindGuard::switch_to(sub_hash_kind);

                    let sub_target_oid = crate::internal::object_format::parse_hex_for_kind(
                        sub_hash_kind,
                        &target_hex,
                    )
                    .map_err(|err| ResetError::Submodule {
                        path: display_rel_inner.display().to_string(),
                        detail: format!("incompatible gitlink object id '{target_hex}': {err}"),
                    })?;

                    pinned_inner.verify_pinned_libra_unchanged(&display_rel_inner)?;
                    let sub_old_oid =
                        current_head_commit_for_request_scope()
                            .await
                            .map_err(|err| {
                                map_submodule_inner_error(
                                    &display_rel_inner,
                                    map_reset_head_commit_error(err),
                                )
                            })?;

                    let mut local_warnings = apply_active_submodule_reset(
                        sub_target_oid,
                        sub_old_oid,
                        mode,
                        &display_rel_inner,
                        &pinned_inner,
                    )
                    .await?;

                    if let Some(nested_plan) = nested_plan {
                        pinned_inner.verify_pinned_libra_unchanged(&display_rel_inner)?;
                        let nested_warnings = update_submodules_after_reset(
                            nested_plan,
                            mode,
                            depth + 1,
                            child_held_identities,
                        )
                        .await?;
                        local_warnings.extend(nested_warnings);
                    }

                    Ok::<Vec<String>, ResetError>(local_warnings)
                })
                .await;
            pinned.evict_db_conn_cache().await;
            drop(_dir_guard);
            warnings.extend(sub_res?);
        }

        // For gitlinks present in old tree but removed in target tree: remove
        // empty uninitialized directories, and leave non-empty standalone
        // submodule repositories intact with a warning (matching Git).
        for (rel_path, display_rel) in removed_gitlinks {
            #[cfg(unix)]
            remove_empty_submodule_dir_pinned(
                &parent_workdir,
                &rel_path,
                &display_rel,
                &mut warnings,
            )?;
            #[cfg(not(unix))]
            {
                let Some(sub_dir) =
                    validate_submodule_path_no_symlink(&parent_workdir, &rel_path, &display_rel)?
                else {
                    continue;
                };
                match fs::remove_dir(&sub_dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                        warnings.push(format!(
                            "unable to rmdir '{}': directory is not empty",
                            display_rel.display()
                        ));
                    }
                    Err(err) => {
                        warnings.push(format!(
                            "unable to rmdir '{}': {err}",
                            display_rel.display()
                        ));
                    }
                }
            }
        }

        Ok(warnings)
    })
}

async fn perform_reset(
    target_commit_id: ObjectHash,
    mode: ResetMode,
    target_ref_str: &str, // e.g, "HEAD~2"
    refresh: bool,
    intent_to_add: bool,
    recurse_submodules: bool,
) -> Result<ResetStats, ResetError> {
    // avoids holding the transaction open while doing read-only preparations.
    let need_head_state = matches!(mode, ResetMode::Hard);
    let (old_oid, current_head_state) = match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
            let old_oid = Head::current_commit_for_scope_result_with_store(&*store, &scope)
                .await
                .map_err(map_reset_head_commit_error)?
                .ok_or(ResetError::HeadUnborn)?;
            let current_head_state = if need_head_state || old_oid != target_commit_id {
                Some(
                    Head::current_for_scope_result_with_store(&*store, &scope)
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?,
                )
            } else {
                None
            };
            (old_oid, current_head_state)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let old_oid = Head::current_commit_result_with_conn(&db)
                .await
                .map_err(map_reset_head_commit_error)?
                .ok_or(ResetError::HeadUnborn)?;
            let current_head_state = if need_head_state || old_oid != target_commit_id {
                Some(Head::current_with_conn(&db).await)
            } else {
                None
            };
            (old_oid, current_head_state)
        }
    };

    let submodule_plan = if recurse_submodules
        && matches!(mode, ResetMode::Hard | ResetMode::Merge | ResetMode::Keep)
    {
        let old_gitlinks = collect_tree_gitlinks(&old_oid)?;
        let target_gitlinks = collect_tree_gitlinks(&target_commit_id)?;
        if !old_gitlinks.is_empty() || !target_gitlinks.is_empty() {
            let parent_workdir = util::request_working_dir();
            let parent_storage = util::try_request_storage_path().map_err(|source| {
                if source.kind() == io::ErrorKind::NotFound {
                    ResetError::NotInRepo
                } else {
                    ResetError::WorktreeRead(format!(
                        "failed to locate repository storage: {source}"
                    ))
                }
            })?;
            #[cfg(target_os = "linux")]
            let held_storage_identities: HeldStorageIdentities = {
                let parent_storage_identity =
                    stat_dir_identity(&parent_storage, false).map_err(|err| {
                        ResetError::WorktreeRead(format!(
                            "failed to stat repository storage: {err}"
                        ))
                    })?;
                HashSet::from([parent_storage_identity])
            };
            #[cfg(not(target_os = "linux"))]
            let held_storage_identities: HeldStorageIdentities = ();
            let plan = preflight_submodules_for_reset(
                &parent_workdir,
                &parent_storage,
                &old_gitlinks,
                &target_gitlinks,
                mode,
                None,
                0,
                &held_storage_identities,
            )
            .await?;
            Some((plan, held_storage_identities))
        } else {
            None
        }
    } else {
        None
    };

    if matches!(mode, ResetMode::Merge | ResetMode::Keep) {
        let mut stats = perform_guarded_reset_with_recurse(
            target_commit_id,
            old_oid,
            current_head_state,
            mode,
            target_ref_str,
            recurse_submodules,
        )
        .await?;
        if let Some((plan, held_storage_identities)) = submodule_plan {
            let sub_warnings =
                update_submodules_after_reset(plan, mode, 0, held_storage_identities).await?;
            stats.warnings.extend(sub_warnings);
        }
        return Ok(stats);
    }
    if matches!(mode, ResetMode::Hard) {
        let head_state = current_head_state
            .ok_or_else(|| ResetError::HeadUpdate("missing HEAD state for reset --hard".into()))?;
        let mut stats =
            perform_hard_reset_durable(target_commit_id, old_oid, head_state, target_ref_str)
                .await?;
        if let Some((plan, held_storage_identities)) = submodule_plan {
            let sub_warnings =
                update_submodules_after_reset(plan, mode, 0, held_storage_identities).await?;
            stats.warnings.extend(sub_warnings);
        }
        return Ok(stats);
    }
    let index_snapshot = if matches!(mode, ResetMode::Mixed | ResetMode::Hard) {
        Some(capture_index_snapshot()?)
    } else {
        None
    };
    let (previously_tracked_paths, mut hard_snapshot) = if matches!(mode, ResetMode::Hard) {
        let tracked = tracked_paths_for_hard_reset(&old_oid)?;
        let snapshot = HardWorktreeSnapshot::capture(&target_commit_id, &tracked)?;
        (tracked, Some(snapshot))
    } else {
        (HashSet::new(), None)
    };
    // INVARIANT: apply index/worktree changes before moving HEAD. If a
    // filesystem write fails, rollback restores the pre-mutation index/worktree
    // snapshot while refs continue to point at the previous commit.
    let mut index_written = false;
    let stats = match apply_reset_side_effects(
        mode,
        &target_commit_id,
        &previously_tracked_paths,
        hard_snapshot.as_mut(),
        refresh,
        intent_to_add,
        &mut index_written,
    )
    .await
    {
        Ok(stats) => stats,
        Err(error) => {
            let rollback = rollback_reset_side_effects(
                mode,
                index_snapshot.as_ref(),
                hard_snapshot.as_ref(),
                index_written,
            );
            return Err(merge_reset_failure(error, rollback));
        }
    };

    if let Some(current_head_state) = current_head_state
        && let Err(error) = update_reset_reference(
            current_head_state,
            old_oid,
            target_commit_id,
            target_ref_str,
        )
        .await
    {
        // INVARIANT: if the final ref move fails after side effects, restore the
        // pre-mutation index/worktree snapshot so the visible checkout does not
        // diverge from HEAD.
        let rollback = rollback_reset_side_effects(
            mode,
            index_snapshot.as_ref(),
            hard_snapshot.as_ref(),
            index_written,
        );
        return Err(merge_reset_failure(error, rollback));
    }

    Ok(stats)
}

async fn apply_reset_side_effects(
    mode: ResetMode,
    target_commit_id: &ObjectHash,
    previously_tracked_paths: &HashSet<PathBuf>,
    hard_snapshot: Option<&mut HardWorktreeSnapshot>,
    refresh: bool,
    intent_to_add: bool,
    index_written: &mut bool,
) -> Result<ResetStats, ResetError> {
    let mut stats = ResetStats::default();
    match mode {
        ResetMode::Soft => {}
        ResetMode::Mixed => {
            let file_mode = if refresh {
                Some(
                    crate::internal::config::core_file_mode()
                        .await
                        .map_err(ResetError::Config)?,
                )
            } else {
                None
            };
            let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
                .await
                .map_err(|e| ResetError::WorktreeRead(e.to_string()))?;
            reset_index_to_commit_and_refresh_typed_with_sparse(
                target_commit_id,
                file_mode,
                intent_to_add,
                index_written,
                sparse_rules.as_ref(),
            )?;
        }
        ResetMode::Hard => {
            let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
                .await
                .map_err(|e| ResetError::WorktreeRead(e.to_string()))?;
            reset_index_to_commit_typed_with_sparse(
                target_commit_id,
                index_written,
                sparse_rules.as_ref(),
            )?;
            let worktree_stats = reset_working_directory_to_commit(
                target_commit_id,
                previously_tracked_paths,
                hard_snapshot,
            )
            .await?;
            stats.files_restored = worktree_stats.files_restored;
            stats.warnings = worktree_stats.warnings;
        }
        ResetMode::Merge | ResetMode::Keep => {
            return Err(ResetError::WorktreeRestore(
                "internal reset mode dispatch failure".to_string(),
            ));
        }
    }
    Ok(stats)
}

fn rollback_reset_side_effects(
    mode: ResetMode,
    index_snapshot: Option<&IndexSnapshot>,
    hard_snapshot: Option<&HardWorktreeSnapshot>,
    index_written: bool,
) -> Result<(), ResetError> {
    match mode {
        ResetMode::Soft => Ok(()),
        ResetMode::Mixed => {
            if !index_written {
                return Ok(());
            }
            let snapshot = index_snapshot.ok_or_else(|| {
                ResetError::IndexSave("missing pre-mutation index snapshot for rollback".into())
            })?;
            restore_index_snapshot(snapshot)
        }
        ResetMode::Hard => {
            let worktree_rollback = match hard_snapshot {
                Some(snapshot) => snapshot.restore(),
                None => Err(ResetError::WorktreeRestore(
                    "missing pre-mutation worktree snapshot for rollback".into(),
                )),
            };
            let index_rollback = if !index_written {
                Ok(())
            } else {
                match index_snapshot {
                    Some(snapshot) => restore_index_snapshot(snapshot),
                    None => Err(ResetError::IndexSave(
                        "missing pre-mutation index snapshot for rollback".into(),
                    )),
                }
            };
            worktree_rollback.and(index_rollback)
        }
        ResetMode::Merge | ResetMode::Keep => Err(ResetError::WorktreeRestore(
            "internal reset rollback mode dispatch failure".to_string(),
        )),
    }
}

fn load_commit_summary_or_warn(commit_id: &ObjectHash) -> String {
    get_commit_summary(commit_id).unwrap_or_else(|error| {
        tracing::warn!("failed to load commit summary for {commit_id}: {error}");
        String::new()
    })
}

async fn update_reset_reference(
    current_head_state: Head,
    old_oid: ObjectHash,
    target_commit_id: ObjectHash,
    target_ref_str: &str,
) -> Result<(), ResetError> {
    let action = ReflogAction::Reset {
        target: target_ref_str.to_string(),
    };
    let context = ReflogContext {
        old_oid: old_oid.to_string(),
        new_oid: target_commit_id.to_string(),
        action,
    };

    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*config_store,
                &context,
                crate::internal::reflog::HEAD,
            )
            .await
            .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            match &current_head_state {
                Head::Branch(branch_name) => {
                    let branch_reflog =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*config_store,
                            &context,
                            &format!("refs/heads/{branch_name}"),
                        )
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    let key = crate::storage::git_store::RefKey::LocalBranch {
                        name: branch_name.clone(),
                    };
                    let existing = git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    let new_target =
                        crate::storage::git_store::RefTarget::Direct(target_commit_id.to_string());
                    let outcome = git_store
                        .update_ref_cas(
                            &key,
                            existing.as_ref(),
                            Some(&new_target),
                            &[head_reflog, branch_reflog],
                        )
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    if !matches!(
                        outcome,
                        crate::storage::git_store::RefCasOutcome::Applied { .. }
                    ) {
                        return Err(ResetError::HeadUpdate(format!(
                            "concurrent ref update while resetting branch '{branch_name}'"
                        )));
                    }
                }
                Head::Detached(_) => {
                    let key = crate::storage::git_store::RefKey::LocalHead {
                        worktree_id: crate::utils::util::current_worktree_id(),
                    };
                    let existing = git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    let new_target =
                        crate::storage::git_store::RefTarget::Direct(target_commit_id.to_string());
                    let outcome = git_store
                        .update_ref_cas(&key, existing.as_ref(), Some(&new_target), &[head_reflog])
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    if !matches!(
                        outcome,
                        crate::storage::git_store::RefCasOutcome::Applied { .. }
                    ) {
                        return Err(ResetError::HeadUpdate(
                            "concurrent ref update while resetting detached HEAD".to_string(),
                        ));
                    }
                }
            }
            Ok(())
        }
        crate::storage::StorageBackendKind::Sqlite => with_reflog(
            context,
            move |txn| {
                Box::pin(async move {
                    match &current_head_state {
                        Head::Branch(branch_name) => {
                            Branch::update_branch_with_conn(
                                txn,
                                branch_name,
                                &target_commit_id.to_string(),
                                None,
                            )
                            .await?;
                        }
                        Head::Detached(_) => {
                            let new_head = Head::Detached(target_commit_id);
                            // Propagated, not logged-and-dropped: a HEAD write
                            // that fails while the surrounding work commits
                            // leaves the repository pointing at the wrong commit
                            // and reports success.
                            Head::update_result_with_conn(txn, new_head, None)
                                .await
                                .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
                        }
                    }
                    Ok(())
                })
            },
            true,
        )
        .await
        .map_err(|e| ResetError::HeadUpdate(e.to_string())),
    }
}

fn merge_reset_failure(error: ResetError, rollback: Result<(), ResetError>) -> ResetError {
    match rollback {
        Ok(()) => error,
        Err(rollback_error) => ResetError::Rollback {
            primary: Box::new(error),
            rollback: Box::new(rollback_error),
        },
    }
}

#[cfg(debug_assertions)]
fn simulate_reset_hard_crash(stage: &str, op_uuid: &str) -> ! {
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr(),
        "fatal: simulated crash at reset failpoint '{stage}' (uuid={op_uuid})"
    );
    let _ = std::io::stderr().flush();
    std::process::exit(137);
}

#[cfg(not(debug_assertions))]
fn simulate_reset_hard_crash(_stage: &str, _op_uuid: &str) {}

fn tree_mode_to_u32(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        _ => 0o100644,
    }
}

fn save_index_atomic_fsync(index: &Index, index_path: &Path) -> Result<(), ResetError> {
    let parent = index_path.parent().ok_or_else(|| {
        ResetError::IndexSave(format!(
            "index path '{}' has no parent",
            index_path.display()
        ))
    })?;
    crate::utils::index_tx::publish(index, index_path)
        .map_err(|err| ResetError::IndexSave(err.to_string()))?;
    crate::internal::worktree_io::recovery::fsync_dir(parent)
        .map_err(|err| ResetError::IndexSave(format!("failed to fsync index dir: {err}")))?;
    Ok(())
}

fn map_recovery_err(err: crate::internal::worktree_io::recovery::ResetRecoveryError) -> ResetError {
    use crate::internal::worktree_io::recovery::ResetRecoveryError;
    match err {
        ResetRecoveryError::Unsupported(msg) => ResetError::UnsupportedAtomicNoReplace(msg),
        ResetRecoveryError::CorruptManifest { path, detail } => {
            ResetError::RecoveryCorrupt(format!("{}: {detail}", path.display()))
        }
        ResetRecoveryError::ExternalRefConflict { .. } => {
            ResetError::ExternalRefConflict(err.to_string())
        }
        other => ResetError::WorktreeRestore(other.to_string()),
    }
}

async fn install_target_entry_noreplace(
    workdir: &Path,
    full_path: &Path,
    rel_path: &Path,
    blob_oid: &ObjectHash,
    target_mode: u32,
    symlinks_enabled: bool,
    created_parent_dirs: &mut Vec<String>,
) -> Result<(), ResetError> {
    use crate::internal::worktree_io::recovery;
    let blob: git_internal::internal::object::blob::Blob = load_object(blob_oid)
        .map_err(|e| object_load_error("blob", blob_oid.to_string(), e.to_string()))?;
    if let Some(rel_parent) = rel_path.parent()
        && !rel_parent.as_os_str().is_empty()
    {
        let mut cur_rel = PathBuf::new();
        let mut cur_abs = workdir.to_path_buf();
        for comp in rel_parent.components() {
            cur_rel.push(comp.as_os_str());
            cur_abs.push(comp.as_os_str());
            match fs::symlink_metadata(&cur_abs) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ResetError::WorktreeRestore(format!(
                        "refusing to traverse symlink parent '{}' while installing '{}'",
                        cur_rel.display(),
                        rel_path.display()
                    )));
                }
                Ok(_) => {
                    return Err(ResetError::WorktreeRestore(format!(
                        "non-directory parent '{}' blocks installing '{}'",
                        cur_rel.display(),
                        rel_path.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cur_abs).map_err(|err| {
                        ResetError::WorktreeRestore(format!(
                            "failed to create directory {}: {err}",
                            cur_abs.display()
                        ))
                    })?;
                    created_parent_dirs.push(
                        crate::utils::index_path::normalize(&cur_rel.to_string_lossy())
                            .into_owned(),
                    );
                }
                Err(e) => {
                    return Err(ResetError::WorktreeRestore(format!(
                        "failed to inspect parent directory {}: {e}",
                        cur_abs.display()
                    )));
                }
            }
        }
    }
    if let Ok(meta) = fs::symlink_metadata(full_path)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        let mut discarded = Vec::new();
        remove_empty_dir_tree_recording_nofollow(workdir, rel_path, &mut discarded)?;
    }
    if target_mode == 0o120000 && symlinks_enabled {
        #[cfg(unix)]
        {
            use std::{
                ffi::OsStr,
                os::unix::{ffi::OsStrExt, fs::symlink},
            };
            let target = Path::new(OsStr::from_bytes(&blob.data));
            symlink(target, full_path).map_err(|e| {
                ResetError::WorktreeRestore(format!(
                    "failed to create symlink {}: {e}",
                    rel_path.display()
                ))
            })?;
            if let Some(parent) = full_path.parent() {
                recovery::fsync_dir(parent).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "failed to fsync parent dir for {}: {e}",
                        rel_path.display()
                    ))
                })?;
            }
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            return Err(ResetError::WorktreeRestore(format!(
                "symlink materialization is not supported on this platform: {}",
                rel_path.display()
            )));
        }
    }
    let executable = target_mode == 0o100755;
    if target_mode != 0o120000 && crate::utils::lfs::parse_pointer_data(&blob.data).is_some() {
        let parent = full_path.parent().ok_or_else(|| {
            ResetError::WorktreeRestore(format!(
                "target path '{}' has no parent directory",
                full_path.display()
            ))
        })?;
        let staged = tempfile::Builder::new()
            .prefix(".libra-reset-lfs-")
            .tempfile_in(parent)
            .map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to create staged LFS worktree entry for {}: {error}",
                    rel_path.display()
                ))
            })?
            .into_temp_path();
        crate::utils::lfs_smudge::write_worktree_entry(staged.as_ref(), &blob.data, executable)
            .await
            .map_err(ResetError::WorktreeRestore)?;
        recovery::copy_file_noreplace_fsync(staged.as_ref(), full_path).map_err(|error| {
            if error.kind() == io::ErrorKind::Unsupported {
                ResetError::UnsupportedAtomicNoReplace(error.to_string())
            } else {
                ResetError::WorktreeRestore(format!(
                    "failed to install {}: {error}",
                    rel_path.display()
                ))
            }
        })?;
        return Ok(());
    }
    recovery::install_bytes_noreplace_fsync(
        full_path,
        &blob.data,
        recovery::InstallFileMode::Umask { executable },
    )
    .map_err(|err| {
        if err.kind() == io::ErrorKind::Unsupported {
            ResetError::UnsupportedAtomicNoReplace(err.to_string())
        } else {
            ResetError::WorktreeRestore(format!("failed to install {}: {err}", rel_path.display()))
        }
    })
}

fn restore_resource_from_backup(
    workdir: &Path,
    gitdir: &Path,
    op_uuid: &str,
    res: &mut crate::internal::worktree_io::recovery::ResetResourceRecord,
) -> Result<(), ResetError> {
    use crate::{
        internal::worktree_io::recovery::{self, ResourceRecoveryOutcome},
        utils::beneath::EntryKind,
    };

    let rel_path = Path::new(&res.path);
    let full_path = workdir.join(rel_path);
    let current_id = capture_worktree_physical_identity(workdir, rel_path, "inspect")?;

    // Already matches pre-reset state (idempotent).
    if current_id == res.pre_identity {
        res.outcome = ResourceRecoveryOutcome::RolledBack;
        return Ok(());
    }

    // If something currently exists at the path, ONLY remove it if it matches
    // what we installed (never overwrite post-install user edits!).
    if current_id.is_some() {
        let matches_installed = res
            .installed_identity
            .as_ref()
            .is_some_and(|installed| current_id.as_ref() == Some(installed));
        if !matches_installed {
            res.outcome = ResourceRecoveryOutcome::Unreconciled;
            res.conflict_detail = Some(
                "worktree entry modified externally after reset installation; preserving current content and backup"
                    .to_string(),
            );
            return Ok(());
        }
        match fs::symlink_metadata(&full_path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                fs::remove_dir(&full_path).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "remove installed dir {} during rollback: {e}",
                        res.path
                    ))
                })?;
            }
            Ok(_) => {
                crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "remove installed file {} during rollback: {e}",
                        res.path
                    ))
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ResetError::WorktreeRead(format!(
                    "inspect {} during rollback: {e}",
                    res.path
                )));
            }
        }
    }

    // Restore pre-existing entry from backup without deleting the backup (AC5).
    if res.pre_existed {
        let Some(pre_id) = res.pre_identity.as_ref() else {
            res.outcome = ResourceRecoveryOutcome::Unreconciled;
            return Ok(());
        };
        match pre_id.kind {
            EntryKind::Symlink =>
            {
                #[cfg(unix)]
                if let Some(target) = pre_id.symlink_target.as_deref() {
                    if let Some(parent) = full_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    std::os::unix::fs::symlink(target, &full_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "restore symlink {} during rollback: {e}",
                            res.path
                        ))
                    })?;
                    if let Some(parent) = full_path.parent() {
                        let _ = recovery::fsync_dir(parent);
                    }
                }
            }
            EntryKind::Directory => {
                fs::create_dir_all(&full_path).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "restore directory {} during rollback: {e}",
                        res.path
                    ))
                })?;
            }
            EntryKind::File | EntryKind::Other => {
                if let Some(backup_rel) = res.backup_rel_path.as_deref() {
                    let bytes = recovery::read_backup_file_nofollow(gitdir, op_uuid, backup_rel)
                        .map_err(|e| {
                            ResetError::WorktreeRestore(format!(
                                "read backup {} for {}: {e}",
                                backup_rel, res.path
                            ))
                        })?;
                    recovery::install_bytes_noreplace_fsync(
                        &full_path,
                        &bytes,
                        recovery::InstallFileMode::Exact(pre_id.mode),
                    )
                    .map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "restore {} from backup: {e}",
                            res.path
                        ))
                    })?;
                }
            }
        }
    }
    res.outcome = ResourceRecoveryOutcome::RolledBack;
    Ok(())
}

fn rollback_hard_reset_from_manifest(
    workdir: &Path,
    gitdir: &Path,
    manifest: &mut crate::internal::worktree_io::recovery::ResetRecoveryManifest,
) -> Result<(), ResetError> {
    use crate::internal::worktree_io::recovery::{self, ResetRecoveryPhase};

    // Restore index from backup if it was modified by us (without clobbering
    // external edits), routing through `index_tx` so `IndexTxLock`, Git's
    // `<index>.lock`, and resolve-undo epochs stay synchronized (Codex R8 P1).
    let index_path = gitdir.join("index");
    if let Some(backup_rel) = manifest.index_backup.backup_rel_path.as_deref() {
        let current_idx = recovery::capture_file_identity(&index_path)
            .map_err(|e| ResetError::IndexLoad(e.to_string()))?;
        let should_restore_idx = current_idx != manifest.index_backup.pre_identity
            && (manifest.index_backup.post_identity.is_none()
                || current_idx == manifest.index_backup.post_identity);
        if should_restore_idx {
            match recovery::read_backup_file_nofollow(gitdir, &manifest.op_uuid, backup_rel) {
                Ok(bytes) => {
                    crate::utils::index_tx::publish_raw_bytes(&bytes, &index_path)
                        .map_err(|e| ResetError::IndexSave(format!("restore index backup: {e}")))?;
                    if let Some(parent) = index_path.parent() {
                        recovery::fsync_dir(parent).map_err(|e| {
                            ResetError::IndexSave(format!("fsync index dir after restore: {e}"))
                        })?;
                    }
                }
                Err(recovery::ResetRecoveryError::NotFound(_)) => {}
                Err(e) => {
                    return Err(ResetError::IndexSave(format!(
                        "read index backup {backup_rel}: {e}"
                    )));
                }
            }
        }
    } else if !manifest.index_backup.existed && manifest.index_backup.post_identity.is_some() {
        let current_idx = recovery::capture_file_identity(&index_path)
            .map_err(|e| ResetError::IndexLoad(e.to_string()))?;
        if current_idx == manifest.index_backup.post_identity {
            crate::utils::index_tx::remove_index(&index_path)
                .map_err(|e| ResetError::IndexSave(format!("remove index during rollback: {e}")))?;
            if let Some(parent) = index_path.parent() {
                recovery::fsync_dir(parent).map_err(|e| {
                    ResetError::IndexSave(format!("fsync index dir after remove: {e}"))
                })?;
            }
        }
    }

    // Pass 1 (CSR2-14): if Phase 3 installed a regular file or symlink over a
    // pre-existing directory (e.g. `hello/` replaced by file `hello`), remove
    // that installed entry and recreate the directory FIRST so nested removed
    // subdirectories and backed-up child files inside `hello/` can restore.
    let mut dir_replacement_indices: Vec<usize> = manifest
        .resources
        .iter()
        .enumerate()
        .filter(|(_, res)| {
            !matches!(
                res.outcome,
                recovery::ResourceRecoveryOutcome::Unreconciled
                    | recovery::ResourceRecoveryOutcome::RolledBack
            ) && res
                .pre_identity
                .as_ref()
                .is_some_and(|id| id.kind == crate::utils::beneath::EntryKind::Directory)
                && res.installed_identity.is_some()
        })
        .map(|(idx, _)| idx)
        .collect();
    dir_replacement_indices.sort_by_key(|&idx| {
        std::cmp::Reverse(
            Path::new(&manifest.resources[idx].path)
                .components()
                .count(),
        )
    });
    for idx in dir_replacement_indices {
        restore_resource_from_backup(
            workdir,
            gitdir,
            &manifest.op_uuid,
            &mut manifest.resources[idx],
        )?;
    }

    // Recreate any empty directories removed during Phase 2 shallowest-first
    // before restoring files inside them.
    let mut dirs_to_create: Vec<&Path> = manifest
        .removed_empty_dirs
        .iter()
        .map(|d| Path::new(d.path.as_str()))
        .collect();
    dirs_to_create.sort_by_key(|p| p.components().count());
    dirs_to_create.dedup();
    for rel_dir in dirs_to_create {
        validate_guarded_relative_path(rel_dir)?;
        let mut cursor = workdir.to_path_buf();
        for comp in rel_dir.components() {
            cursor.push(comp.as_os_str());
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ResetError::WorktreeRestore(format!(
                        "refusing to traverse symlink '{}' during rollback directory restore",
                        cursor.display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cursor).map_err(|err| {
                        ResetError::WorktreeRestore(format!(
                            "restore removed directory {} during rollback: {err}",
                            rel_dir.display()
                        ))
                    })?;
                }
                Err(e) => {
                    return Err(ResetError::WorktreeRestore(format!(
                        "inspect directory {} during rollback: {e}",
                        cursor.display()
                    )));
                }
            }
        }
    }

    // Restore worktree resources deepest-first (to clear nested files first)
    // then shallowest-first; since our restore handles each file individually,
    // restoring in reverse path order handles dir/file transitions cleanly.
    for idx in (0..manifest.resources.len()).rev() {
        if matches!(
            manifest.resources[idx].outcome,
            recovery::ResourceRecoveryOutcome::Unreconciled
        ) {
            continue;
        }
        restore_resource_from_backup(
            workdir,
            gitdir,
            &manifest.op_uuid,
            &mut manifest.resources[idx],
        )?;
    }

    // Remove only empty parent directories that Phase 3 actually created
    // (deepest-first), never pre-existing empty directories (including those
    // temporarily removed during Phase 2 and recreated above).
    let removed_preexisting_dirs: HashSet<&str> = manifest
        .removed_empty_dirs
        .iter()
        .map(|d| d.path.as_str())
        .collect();
    let mut created_dirs: Vec<&Path> = manifest
        .resources
        .iter()
        .flat_map(|res| res.created_parent_dirs.iter().map(String::as_str))
        .filter(|dir| !removed_preexisting_dirs.contains(*dir))
        .map(Path::new)
        .collect();
    created_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    created_dirs.dedup();
    for rel_dir in created_dirs {
        if validate_guarded_relative_path(rel_dir).is_err() {
            continue;
        }
        let dir = workdir.join(rel_dir);
        if dir != workdir {
            let _ = fs::remove_dir(&dir);
        }
    }

    // Restore exact Unix permissions on removed empty directories deepest-first
    // so restrictive parent modes never block restoring children.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut dir_modes: Vec<(&Path, u32)> = manifest
            .removed_empty_dirs
            .iter()
            .map(|d| (Path::new(d.path.as_str()), d.unix_mode))
            .collect();
        dir_modes.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
        for (rel_dir, unix_mode) in dir_modes {
            validate_guarded_relative_path(rel_dir)?;
            let mut cursor = workdir.to_path_buf();
            let mut valid_target = true;
            for comp in rel_dir.components() {
                cursor.push(comp.as_os_str());
                match fs::symlink_metadata(&cursor) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(ResetError::WorktreeRestore(format!(
                            "refusing to set permissions through symlink '{}'",
                            cursor.display()
                        )));
                    }
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => {
                        valid_target = false;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        valid_target = false;
                        break;
                    }
                    Err(e) => {
                        return Err(ResetError::WorktreeRestore(format!(
                            "inspect directory {} during rollback: {e}",
                            cursor.display()
                        )));
                    }
                }
            }
            if valid_target {
                fs::set_permissions(&cursor, fs::Permissions::from_mode(unix_mode)).map_err(
                    |e| {
                        ResetError::WorktreeRestore(format!(
                            "restore permissions for directory {} during rollback: {e}",
                            rel_dir.display()
                        ))
                    },
                )?;
            }
        }
    }

    manifest.phase = ResetRecoveryPhase::RolledBack;
    manifest.updated_at_ms = recovery::now_millis();
    recovery::write_manifest_atomic_fsync(gitdir, manifest).map_err(map_recovery_err)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn commit_reset_hard_txn(
    common_storage: &Path,
    current_head_state: &Head,
    old_oid: ObjectHash,
    target_commit_id: ObjectHash,
    target_ref_str: &str,
    op_uuid: &str,
    outer_op_id: Option<&str>,
    workspace_id: &str,
) -> Result<(), ResetError> {
    use crate::internal::{
        operation::{JournalEntry, JournalPhase, OperationStoreV2},
        worktree_io::recovery,
    };

    let inject_stale_ref = recovery::check_reset_failpoint("stale_ref");
    let inject_reflog_fail = recovery::check_reset_failpoint("reflog_write_fail");
    let inject_journal_fail = recovery::check_reset_failpoint("journal_write_fail");

    let ref_key_str = match current_head_state {
        Head::Branch(name) => format!("refs/heads/{name}"),
        Head::Detached(_) => "HEAD".to_string(),
    };
    let journal_id = recovery::reset_commit_journal_id(op_uuid);
    let op_id = outer_op_id
        .map(ToString::to_string)
        .unwrap_or_else(|| op_uuid.to_string());
    let now_ms = recovery::now_millis();
    let payload = serde_json::json!({
        "kind": "reset_hard_commit",
        "reset_uuid": op_uuid,
        "workspace_id": workspace_id,
        "ref_key": ref_key_str,
        "old_oid": old_oid.to_string(),
        "target_oid": target_commit_id.to_string(),
    })
    .to_string();

    let action = ReflogAction::Reset {
        target: target_ref_str.to_string(),
    };
    let context = ReflogContext {
        old_oid: old_oid.to_string(),
        new_oid: target_commit_id.to_string(),
        action,
    };

    let backend = crate::storage::runtime::detect_repo_backend(common_storage)
        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let mut reflogs = Vec::new();
                if old_oid != target_commit_id {
                    let config_store =
                        crate::storage::runtime::open_repo_config_store_read_only(common_storage)
                            .await
                            .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    let head_reflog =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*config_store,
                            &context,
                            crate::internal::reflog::HEAD,
                        )
                        .await
                        .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                    reflogs.push(head_reflog);
                    if let Head::Branch(branch_name) = current_head_state {
                        let branch_reflog =
                            crate::internal::reflog::Reflog::build_reflog_write_with_store(
                                &*config_store,
                                &context,
                                &format!("refs/heads/{branch_name}"),
                            )
                            .await
                            .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                        reflogs.push(branch_reflog);
                    }
                    drop(config_store);
                }

                let state_store =
                    crate::storage::RedbGitStateStore::open_for_common_storage_read_write(
                        common_storage,
                    )
                    .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;

                let key = match current_head_state {
                    Head::Branch(branch_name) => crate::storage::git_store::RefKey::LocalBranch {
                        name: branch_name.clone(),
                    },
                    Head::Detached(_) => crate::storage::git_store::RefKey::LocalHead {
                        worktree_id: crate::utils::util::current_worktree_id(),
                    },
                };
                let expected_oid_str = if inject_stale_ref {
                    "0".repeat(old_oid.to_string().len())
                } else {
                    old_oid.to_string()
                };
                let expected = crate::storage::git_store::RefTarget::Direct(expected_oid_str);
                let new_target =
                    crate::storage::git_store::RefTarget::Direct(target_commit_id.to_string());
                let jrn = crate::storage::git_state_store::OperationJournalRecord {
                    journal_id,
                    op_id,
                    phase: JournalPhase::Publish.to_string(),
                    pre_view_oid: None,
                    target_view_oid: None,
                    owner: format!("reset-hard:{op_uuid}"),
                    updated_at: now_ms,
                    recovery_payload: Some(payload),
                };

                let outcome = state_store
                    .commit_reset_hard_ref_cas_and_journal(
                        &key,
                        Some(&expected),
                        Some(&new_target),
                        &reflogs,
                        &jrn,
                        inject_reflog_fail,
                        inject_journal_fail,
                    )
                    .await
                    .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
                if !matches!(
                    outcome,
                    crate::storage::git_store::RefCasOutcome::Applied { .. }
                ) {
                    return Err(ResetError::HeadUpdate(format!(
                        "concurrent ref update while committing reset --hard on '{ref_key_str}'"
                    )));
                }
                Ok(())
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (
                    inject_stale_ref,
                    inject_reflog_fail,
                    inject_journal_fail,
                    journal_id,
                    op_id,
                    now_ms,
                    payload,
                    context,
                );
                Err(ResetError::HeadUpdate(
                    "this binary was compiled without storage-redb".to_string(),
                ))
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|error| ResetError::HeadUpdate(error.to_string()))?;

            let txn_result: Result<(), ResetError> = async {
                // Step 1: CAS verify expected ref inside the single write transaction.
                if inject_stale_ref {
                    return Err(ResetError::HeadUpdate(format!(
                        "test-injected stale ref CAS failure on '{ref_key_str}'"
                    )));
                }
                let actual_head = Head::current_with_conn(&txn).await;
                match (current_head_state, &actual_head) {
                    (Head::Branch(expected_branch), Head::Branch(actual_branch))
                        if expected_branch == actual_branch =>
                    {
                        let actual_oid = Head::current_commit_result_with_conn(&txn)
                            .await
                            .map_err(map_reset_head_commit_error)?;
                        if actual_oid != Some(old_oid) {
                            return Err(ResetError::HeadUpdate(format!(
                                "concurrent ref update while resetting branch '{expected_branch}'"
                            )));
                        }
                    }
                    (Head::Detached(_), Head::Detached(actual_oid)) if *actual_oid == old_oid => {}
                    _ => {
                        return Err(ResetError::HeadUpdate(format!(
                            "concurrent HEAD change while committing reset --hard on '{ref_key_str}'"
                        )));
                    }
                }

                // Step 2: Update ref & insert reflog when ref moves.
                if old_oid != target_commit_id {
                    match current_head_state {
                        Head::Branch(branch_name) => {
                            Branch::update_branch_with_conn(
                                &txn,
                                branch_name,
                                &target_commit_id.to_string(),
                                None,
                            )
                            .await
                            .map_err(|e| ResetError::HeadUpdate(e.to_string()))?;
                        }
                        Head::Detached(_) => {
                            Head::update_result_with_conn(
                                &txn,
                                Head::Detached(target_commit_id),
                                None,
                            )
                            .await
                            .map_err(|e| ResetError::HeadUpdate(e.to_string()))?;
                        }
                    }
                    if inject_reflog_fail {
                        return Err(ResetError::HeadUpdate(
                            "test-injected reflog write failure in reset --hard transaction"
                                .to_string(),
                        ));
                    }
                    crate::internal::reflog::Reflog::insert(&txn, context, true)
                        .await
                        .map_err(|e| ResetError::HeadUpdate(e.to_string()))?;
                } else if inject_reflog_fail {
                    return Err(ResetError::HeadUpdate(
                        "test-injected reflog write failure in reset --hard transaction"
                            .to_string(),
                    ));
                }

                // Step 3: Write authoritative `operation_journal` receipt in the SAME txn.
                if inject_journal_fail {
                    return Err(ResetError::HeadUpdate(
                        "test-injected journal write failure in reset --hard transaction"
                            .to_string(),
                    ));
                }
                let entry = JournalEntry {
                    journal_id,
                    op_id,
                    phase: JournalPhase::Publish,
                    pre_view_oid: None,
                    target_view_oid: None,
                    owner: format!("reset-hard:{op_uuid}"),
                    updated_at: now_ms,
                    recovery_payload: Some(payload),
                };
                OperationStoreV2::append_journal_with_txn(&txn, &entry)
                    .await
                    .map_err(|e| ResetError::HeadUpdate(e.to_string()))?;
                Ok(())
            }
            .await;

            match txn_result {
                Ok(()) => txn
                    .commit()
                    .await
                    .map_err(|e| ResetError::HeadUpdate(e.to_string())),
                Err(err) => {
                    let _ = txn.rollback().await;
                    Err(err)
                }
            }
        }
    }
}

async fn perform_hard_reset_durable(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Head,
    target_ref_str: &str,
) -> Result<ResetStats, ResetError> {
    use crate::{
        internal::worktree_io::recovery::{
            self, IndexBackupRecord, ResetRecoveryManifest, ResetRecoveryPhase,
            ResetResourceRecord, ResourceRecoveryOutcome,
        },
        utils::beneath::EntryKind,
    };

    let workdir = util::working_dir();
    let gitdir = util::request_worktree_gitdir_strict();
    let common_storage = util::try_get_storage_path(None).map_err(|source| {
        if source.kind() == io::ErrorKind::NotFound {
            ResetError::NotInRepo
        } else {
            ResetError::WorktreeRead(format!("failed to locate repository storage: {source}"))
        }
    })?;
    let workspace_id = util::current_worktree_id().unwrap_or_else(|| "main".to_string());

    let target_commit: Commit = load_object(&target_commit_id)
        .map_err(|e| object_load_error("commit", target_commit_id.to_string(), e.to_string()))?;
    let target_tree: Tree = load_object(&target_commit.tree_id)
        .map_err(|e| object_load_error("tree", target_commit.tree_id.to_string(), e.to_string()))?;
    let previously_tracked = tracked_paths_for_hard_reset(&old_oid)?;
    let old_guard_keys = previously_tracked
        .iter()
        .map(|path| libra_core::utils::path_ntfs::relative_path_to_slash_key(path));
    preflight_tree_worktree_entries(&target_tree, &workdir, "", old_guard_keys).await?;

    // Fail-closed before any mutation if atomic no-replace rename is unsupported.
    recovery::check_atomic_noreplace_supported(&recovery::recovery_dir(&gitdir))
        .map_err(map_recovery_err)?;

    let target_items = target_tree.get_plain_items_with_mode()?;
    let target_set_with_gitlinks: HashSet<PathBuf> =
        target_items.iter().map(|(p, _, _)| p.clone()).collect();
    let mut target_map: HashMap<PathBuf, (ObjectHash, TreeItemMode)> = HashMap::new();
    for (rel, oid, mode) in target_items {
        if mode != TreeItemMode::Commit {
            target_map.insert(rel, (oid, mode));
        }
    }
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(ResetError::Config)?;

    let unmerged_set = unmerged_paths(&load_existing_index_or_empty(&path::index())?);

    // Determine exact set of worktree paths that need removal or re-materialization.
    let mut candidate_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in &previously_tracked {
        if !target_set_with_gitlinks.contains(rel) {
            candidate_paths.insert(rel.clone());
        }
    }
    for (rel, (oid, mode)) in &target_map {
        if let Some(blocker) = blocking_worktree_ancestor_rel(&workdir, rel)? {
            candidate_paths.insert(blocker);
            candidate_paths.insert(rel.clone());
            continue;
        }
        // CSR2-14 (`t7104#2`): if a target file or symlink must replace a
        // non-empty real directory (e.g. `hello/`), enumerate every descendant
        // without following symlinks (refusing nested `.git`/`.libra`
        // submodules) so Phase 2 backs up and removes children deepest-first
        // before removing the directory and installing `rel`.
        if let Ok(meta) = fs::symlink_metadata(workdir.join(rel))
            && meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            for child in collect_blocking_dir_descendants_nofollow(&workdir, rel)? {
                candidate_paths.insert(child);
            }
            candidate_paths.insert(rel.clone());
            continue;
        }
        let blob: git_internal::internal::object::blob::Blob = load_object(oid)
            .map_err(|e| object_load_error("blob", oid.to_string(), e.to_string()))?;
        let matches =
            worktree_entry_matches_beneath(&workdir, rel, *mode, &blob.data, symlinks_enabled)?;
        let raw_pointer = matches
            && *mode != TreeItemMode::Link
            && worktree_file_is_raw_lfs_pointer(&workdir.join(rel), &blob.data)?;
        if !matches || raw_pointer || unmerged_set.contains(rel) {
            candidate_paths.insert(rel.clone());
        }
    }

    let mut resources = Vec::with_capacity(candidate_paths.len());
    for rel in &candidate_paths {
        validate_guarded_relative_path(rel)?;
        let pre_identity = capture_worktree_physical_identity(&workdir, rel, "inspect")?;
        if let Some(pre) = pre_identity.as_ref()
            && pre.kind == EntryKind::Other
        {
            return Err(ResetError::WorktreeRead(format!(
                "refusing to reset non-regular file {}",
                rel.display()
            )));
        }
        let (target_blob_oid, target_mode) = match target_map.get(rel) {
            Some((oid, mode)) => (Some(oid.to_string()), Some(tree_mode_to_u32(*mode))),
            None => (None, None),
        };
        resources.push(ResetResourceRecord {
            path: rel.to_string_lossy().into_owned(),
            backup_rel_path: None,
            pre_existed: pre_identity.is_some(),
            pre_identity,
            target_blob_oid,
            target_mode,
            installed_identity: None,
            created_parent_dirs: Vec::new(),
            outcome: ResourceRecoveryOutcome::Pending,
            conflict_detail: None,
        });
    }

    if let Some(max_bytes) = snapshot_quota_max_bytes() {
        let mut planned_backup_bytes: u64 = 0;
        for res in &resources {
            if let Some(pre) = res.pre_identity.as_ref()
                && pre.kind == EntryKind::File
            {
                let file_len = fs::symlink_metadata(workdir.join(&res.path))
                    .map(|meta| meta.len())
                    .unwrap_or(0);
                planned_backup_bytes = planned_backup_bytes.saturating_add(file_len);
                if planned_backup_bytes > max_bytes {
                    return Err(ResetError::WorktreeRestore(format!(
                        "reset snapshot quota exceeded while planning {} ({planned_backup_bytes} > {max_bytes} bytes)",
                        res.path
                    )));
                }
            }
        }
    }

    let index_path = path::index();
    let pre_index_identity = recovery::capture_file_identity(&index_path)
        .map_err(|e| ResetError::IndexLoad(e.to_string()))?;
    // Preflight Git `<index>.lock` (Codex R8 P1): fail closed before writing
    // recovery manifests or touching the worktree if another git/libra process
    // already holds `.libra/index.lock`. `save_index_atomic_fsync` still
    // acquires `IndexTxLock -> GitIndexLockGuard` around the actual publish so
    // any concurrent lock created mid-reset is also caught cleanly.
    preflight_git_index_lock(&index_path)?;
    let op_uuid = uuid::Uuid::new_v4().to_string();
    let outer_op_id = crate::internal::operation::current_operation_id();
    let (ref_kind, branch_name) = match &current_head_state {
        Head::Branch(name) => ("branch".to_string(), Some(name.clone())),
        Head::Detached(_) => ("detached".to_string(), None),
    };
    let now = recovery::now_millis();
    let mut manifest = ResetRecoveryManifest {
        version: recovery::RESET_RECOVERY_MANIFEST_VERSION,
        op_uuid: op_uuid.clone(),
        outer_op_id,
        workspace_id,
        phase: ResetRecoveryPhase::Intent,
        external_ref_conflict: false,
        ref_kind,
        branch_name,
        old_oid: old_oid.to_string(),
        target_oid: target_commit_id.to_string(),
        target_ref_str: target_ref_str.to_string(),
        index_backup: IndexBackupRecord {
            existed: pre_index_identity.is_some(),
            backup_rel_path: None,
            pre_identity: pre_index_identity,
            post_identity: None,
        },
        resources,
        removed_empty_dirs: Vec::new(),
        created_at_ms: now,
        updated_at_ms: now,
    };

    // Phase 1: persist & fsync INTENT manifest before any disk mutation.
    recovery::write_manifest_atomic_fsync(&gitdir, &manifest).map_err(map_recovery_err)?;
    if recovery::check_reset_failpoint("intent") {
        simulate_reset_hard_crash("intent", &manifest.op_uuid);
    }

    // Phase 2: backup index & quarantine/back up pre-existing worktree entries (BACKED_UP).
    let bdir = recovery::backups_dir(&gitdir, &manifest.op_uuid);
    fs::create_dir_all(&bdir).map_err(|e| {
        ResetError::WorktreeRestore(format!("create backups dir {}: {e}", bdir.display()))
    })?;
    if let Some(parent) = bdir.parent() {
        let _ = recovery::fsync_dir(parent);
    }
    if manifest.index_backup.existed {
        let idx_bak = bdir.join("index.bak");
        recovery::copy_file_noreplace_fsync(&index_path, &idx_bak).map_err(|e| {
            ResetError::IndexSave(format!("backup index to {}: {e}", idx_bak.display()))
        })?;
        manifest.index_backup.backup_rel_path = Some("index.bak".to_string());
    }

    // Pick a deterministic target index for debug-only concurrency failpoints
    // (preferring an unmerged existing file when present).
    let failpoint_target_idx = manifest
        .resources
        .iter()
        .enumerate()
        .find(|(_, r)| {
            r.pre_existed
                && r.pre_identity
                    .as_ref()
                    .is_some_and(|id| id.kind == EntryKind::File)
                && unmerged_set.contains(Path::new(&r.path))
        })
        .or_else(|| {
            manifest.resources.iter().enumerate().find(|(_, r)| {
                r.pre_existed
                    && r.pre_identity
                        .as_ref()
                        .is_some_and(|id| id.kind == EntryKind::File)
            })
        })
        .map(|(i, _)| i);

    let mut fd_post_write_handle: Option<(usize, PathBuf, fs::File)> = None;
    let mut files_restored = 0usize;
    let mut blocking_removed_dirs: Vec<recovery::RemovedEmptyDirRecord> = Vec::new();

    // Remove deepest paths before their ancestor directories (CSR2-14) so a
    // non-empty directory `hello/` has all its backed-up descendants removed
    // before `hello/` itself is emptied and unlinked.
    let mut phase2_order: Vec<usize> = (0..manifest.resources.len()).collect();
    phase2_order.sort_by(|&a, &b| {
        let depth_a = Path::new(&manifest.resources[a].path).components().count();
        let depth_b = Path::new(&manifest.resources[b].path).components().count();
        depth_b.cmp(&depth_a).then_with(|| a.cmp(&b))
    });

    for idx in phase2_order {
        let rel_path = PathBuf::from(&manifest.resources[idx].path);
        let full_path = workdir.join(&rel_path);
        let pre_existed = manifest.resources[idx].pre_existed;
        let pre_kind = manifest.resources[idx]
            .pre_identity
            .as_ref()
            .map(|id| id.kind);

        if pre_existed {
            let backup_rel = format!("res-{idx}.bak");
            let backup_path = bdir.join(&backup_rel);

            let is_fd_target = failpoint_target_idx == Some(idx)
                && recovery::check_reset_failpoint("fd_post_write");

            if is_fd_target && pre_kind == Some(EntryKind::File) {
                // Open a writable FD on the original inode BEFORE atomic no-replace
                // quarantine so the FD follows the quarantined inode into backups/.
                let held = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&full_path)
                    .map_err(|e| {
                        ResetError::WorktreeRead(format!(
                            "open {} for fd_post_write test seam: {e}",
                            rel_path.display()
                        ))
                    })?;
                recovery::quarantine_entry_noreplace_fsync(&full_path, &backup_path).map_err(
                    |e| {
                        ResetError::WorktreeRestore(format!(
                            "quarantine {} to {}: {e}",
                            rel_path.display(),
                            backup_path.display()
                        ))
                    },
                )?;
                manifest.resources[idx].backup_rel_path = Some(backup_rel);
                manifest.resources[idx].outcome = ResourceRecoveryOutcome::BackedUp;
                fd_post_write_handle = Some((idx, backup_path, held));
                if manifest.resources[idx].target_blob_oid.is_none() {
                    files_restored += 1;
                }
                continue;
            }

            // Copy original file bytes into backups/ before re-verifying identity
            // so even if a concurrent writer mutates the worktree file in-place,
            // both the original bytes and the concurrent edit are preserved.
            if pre_kind == Some(EntryKind::File) {
                recovery::copy_file_noreplace_fsync(&full_path, &backup_path).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "back up {} to {}: {e}",
                        rel_path.display(),
                        backup_path.display()
                    ))
                })?;
                manifest.resources[idx].backup_rel_path = Some(backup_rel.clone());
            }

            // Debug-only concurrency fault injection (AC1 / AC2).
            #[cfg(debug_assertions)]
            if failpoint_target_idx == Some(idx) {
                if recovery::check_reset_failpoint("concurrent_edit") {
                    let mut f = fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&full_path)
                        .map_err(|e| {
                            ResetError::WorktreeRestore(format!(
                                "inject concurrent_edit on {}: {e}",
                                rel_path.display()
                            ))
                        })?;
                    f.write_all(b"concurrent-in-place-edit\n").map_err(|e| {
                        ResetError::WorktreeRestore(format!("write concurrent_edit: {e}"))
                    })?;
                    let _ = f.sync_all();
                } else if recovery::check_reset_failpoint("path_recreate") {
                    let _ = fs::remove_file(&full_path);
                    let mut f = fs::File::create(&full_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "inject path_recreate on {}: {e}",
                            rel_path.display()
                        ))
                    })?;
                    f.write_all(b"recreated-path-content\n").map_err(|e| {
                        ResetError::WorktreeRestore(format!("write path_recreate: {e}"))
                    })?;
                    let _ = f.sync_all();
                }
            }

            // Re-verify physical identity (dev/ino/nlink/mode/kind/sha256).
            // For directories whose descendants were legitimately removed earlier
            // in Phase 2, `nlink` may decrement when nested subdirs are pruned,
            // so compare `(dev, ino, mode, kind)` for directories while keeping
            // full equality for files and symlinks.
            let now_id = capture_worktree_physical_identity(&workdir, &rel_path, "re-inspect")?;
            let identity_matches = match (&manifest.resources[idx].pre_identity, &now_id) {
                (Some(pre), Some(cur)) if pre.kind == EntryKind::Directory => {
                    pre.dev == cur.dev
                        && pre.ino == cur.ino
                        && pre.mode == cur.mode
                        && pre.kind == cur.kind
                }
                _ => now_id == manifest.resources[idx].pre_identity,
            };
            if !identity_matches {
                let detail = match (&manifest.resources[idx].pre_identity, &now_id) {
                    (Some(pre), Some(cur)) if pre.dev == cur.dev && pre.ino == cur.ino => {
                        "concurrent in-place write on same inode".to_string()
                    }
                    (Some(_), Some(_)) => "path was deleted and recreated concurrently".to_string(),
                    _ => "entry changed concurrently before quarantine".to_string(),
                };
                manifest.resources[idx].outcome = ResourceRecoveryOutcome::Unreconciled;
                manifest.resources[idx].conflict_detail = Some(detail.clone());
                let _ = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
                return Err(ResetError::ConcurrentWorktreeChange {
                    path: manifest.resources[idx].path.clone(),
                    backup_path: backup_path.display().to_string(),
                    detail,
                });
            }

            // Remove the verified entry from the worktree so the install pass
            // can place the target atomically with no-replace.
            match pre_kind {
                Some(EntryKind::Directory) => {
                    if let Err(err) = remove_empty_dir_tree_recording_nofollow(
                        &workdir,
                        &rel_path,
                        &mut blocking_removed_dirs,
                    ) {
                        manifest.removed_empty_dirs.extend(blocking_removed_dirs);
                        let _ = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
                        return Err(err);
                    }
                }
                Some(_) => {
                    crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(
                        |e| {
                            ResetError::WorktreeRestore(format!(
                                "remove {} after backup: {e}",
                                rel_path.display()
                            ))
                        },
                    )?;
                    if let Some(parent) = full_path.parent() {
                        let _ = recovery::fsync_dir(parent);
                    }
                }
                None => {}
            }
            manifest.resources[idx].outcome = ResourceRecoveryOutcome::BackedUp;
            if manifest.resources[idx].target_blob_oid.is_none() {
                files_restored += 1;
            }
        } else {
            manifest.resources[idx].outcome = ResourceRecoveryOutcome::BackedUp;
        }
    }

    let mut removed_empty_dirs = Vec::new();
    let warnings =
        remove_empty_directories_with_warnings_recording(&workdir, Some(&mut removed_empty_dirs))?;
    manifest.removed_empty_dirs = blocking_removed_dirs;
    manifest
        .removed_empty_dirs
        .extend(
            removed_empty_dirs
                .into_iter()
                .map(|d| recovery::RemovedEmptyDirRecord {
                    path: d.path.to_string_lossy().into_owned(),
                    #[cfg(unix)]
                    unix_mode: d.unix_mode,
                    #[cfg(not(unix))]
                    unix_mode: 0o755,
                }),
        );

    manifest.phase = ResetRecoveryPhase::BackedUp;
    manifest.updated_at_ms = recovery::now_millis();
    recovery::write_manifest_atomic_fsync(&gitdir, &manifest).map_err(map_recovery_err)?;
    if recovery::check_reset_failpoint("backed_up") {
        simulate_reset_hard_crash("backed_up", &manifest.op_uuid);
    }

    // Phase 3: install target files atomically with no-replace & write new index (INSTALLED).
    for idx in 0..manifest.resources.len() {
        let Some(blob_oid_str) = manifest.resources[idx].target_blob_oid.clone() else {
            continue;
        };
        let target_mode = manifest.resources[idx].target_mode.unwrap_or(0o100644);
        let rel_path = PathBuf::from(&manifest.resources[idx].path);
        let full_path = workdir.join(&rel_path);
        let blob_oid = crate::internal::object_format::parse_repo_oid(&blob_oid_str)
            .map_err(|e| object_load_error("blob", blob_oid_str.clone(), e.to_string()))?;
        if let Err(err) = install_target_entry_noreplace(
            &workdir,
            &full_path,
            &rel_path,
            &blob_oid,
            target_mode,
            symlinks_enabled,
            &mut manifest.resources[idx].created_parent_dirs,
        )
        .await
        {
            let _ = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
            return Err(err);
        }
        manifest.resources[idx].installed_identity =
            recovery::capture_physical_identity(&workdir, &rel_path).map_err(|e| {
                ResetError::WorktreeRead(format!("inspect installed {}: {e}", rel_path.display()))
            })?;
        manifest.resources[idx].outcome = ResourceRecoveryOutcome::Installed;
        files_restored += 1;
    }

    // Stage & atomically fsync the new index, preserving skip-worktree bits
    // across the rebuild (matching Git's `unpack_trees(reset)`) and refreshing
    // unchanged entries' stat metadata to exact Git index encoding (I660-04).
    let previous_index = match load_existing_index_or_empty(&index_path) {
        Ok(idx) => idx,
        Err(err) => {
            let rollback = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
            return Err(merge_reset_failure(err, rollback));
        }
    };
    let mut new_index = index_for_commit(&target_commit_id)?;
    crate::utils::index_ext::preserve_skip_worktree_from(&previous_index, &mut new_index);
    let index_file_mtime = index_file_mtime_nofollow(&index_path);
    let file_mode = match crate::internal::config::core_file_mode().await {
        Ok(file_mode) => file_mode,
        Err(err) => {
            let rollback = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
            return Err(merge_reset_failure(ResetError::Config(err), rollback));
        }
    };
    if let Err(err) =
        refresh_reset_index_stat(&mut new_index, &workdir, file_mode, index_file_mtime)
    {
        let rollback = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
        return Err(merge_reset_failure(err, rollback));
    }
    if let Err(err) = save_index_atomic_fsync(&new_index, &index_path) {
        let _ = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
        return Err(err);
    }
    manifest.index_backup.post_identity = recovery::capture_file_identity(&index_path)
        .map_err(|e| ResetError::IndexLoad(e.to_string()))?;

    manifest.phase = ResetRecoveryPhase::Installed;
    manifest.updated_at_ms = recovery::now_millis();
    recovery::write_manifest_atomic_fsync(&gitdir, &manifest).map_err(map_recovery_err)?;
    if recovery::check_reset_failpoint("installed") {
        simulate_reset_hard_crash("installed", &manifest.op_uuid);
    }

    // Re-check index before committing ref transaction (detect out-of-band edit).
    let index_before_txn = recovery::capture_file_identity(&index_path)
        .map_err(|e| ResetError::IndexLoad(e.to_string()))?;
    if index_before_txn != manifest.index_backup.post_identity {
        let backup_path = bdir.join(
            manifest
                .index_backup
                .backup_rel_path
                .as_deref()
                .unwrap_or("index.bak"),
        );
        return Err(ResetError::ConcurrentWorktreeChange {
            path: ".libra/index".to_string(),
            backup_path: backup_path.display().to_string(),
            detail: "index was modified out-of-band before ref transaction commit".to_string(),
        });
    }

    // AC6: if an old open FD continues writing to the quarantined inode after
    // final comparison, re-read the quarantined backup inode; keep BOTH the
    // backup (with the FD's write) and the newly installed worktree content.
    #[cfg(debug_assertions)]
    if let Some((res_idx, backup_path, mut held_fd)) = fd_post_write_handle {
        use std::io::Seek;
        let _ = held_fd.seek(io::SeekFrom::End(0));
        let _ = held_fd.write_all(b"\nlate-fd-write-after-compare\n");
        let _ = held_fd.sync_all();
        drop(held_fd);
        let reread_sha = recovery::sha256_file(&backup_path).ok();
        let orig_sha = manifest.resources[res_idx]
            .pre_identity
            .as_ref()
            .and_then(|id| id.sha256.clone());
        if reread_sha != orig_sha {
            manifest.resources[res_idx].conflict_detail = Some(format!(
                "quarantined inode modified via open FD after isolation; preserved backup at '{}'",
                backup_path.display()
            ));
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = fd_post_write_handle;

    if recovery::check_reset_failpoint("before_txn_commit") {
        simulate_reset_hard_crash("before_txn_commit", &manifest.op_uuid);
    }

    // Phase 4: single-transaction atomic ref CAS + reflog + operation_journal commit.
    if let Err(err) = commit_reset_hard_txn(
        &common_storage,
        &current_head_state,
        old_oid,
        target_commit_id,
        target_ref_str,
        &manifest.op_uuid,
        manifest.outer_op_id.as_deref(),
        &manifest.workspace_id,
    )
    .await
    {
        let rollback = rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest);
        return Err(merge_reset_failure(err, rollback));
    }

    if recovery::check_reset_failpoint("after_txn_commit") {
        simulate_reset_hard_crash("after_txn_commit", &manifest.op_uuid);
    }

    // Phase 5: persist & fsync COMMITTED manifest (backups stay intact until --confirm).
    manifest.phase = ResetRecoveryPhase::Committed;
    for res in &mut manifest.resources {
        if !matches!(res.outcome, ResourceRecoveryOutcome::Unreconciled) {
            res.outcome = ResourceRecoveryOutcome::Committed;
        }
    }
    manifest.updated_at_ms = recovery::now_millis();
    recovery::write_manifest_atomic_fsync(&gitdir, &manifest).map_err(map_recovery_err)?;
    if recovery::check_reset_failpoint("committed") {
        simulate_reset_hard_crash("committed", &manifest.op_uuid);
    }

    Ok(ResetStats {
        files_restored,
        warnings,
    })
}

async fn read_current_oid_for_manifest(
    scope: &crate::internal::operation::PinnedRequestScope,
    manifest: &crate::internal::worktree_io::recovery::ResetRecoveryManifest,
) -> Result<Option<String>, CliError> {
    let backend = crate::storage::runtime::detect_repo_backend(&scope.storage).map_err(|e| {
        CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                .await
                .map_err(|e| {
                    CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            let key = if manifest.ref_kind == "branch" {
                let name = manifest.branch_name.clone().ok_or_else(|| {
                    CliError::fatal("corrupt reset manifest: missing branch_name")
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                crate::storage::git_store::RefKey::LocalBranch { name }
            } else {
                crate::storage::git_store::RefKey::LocalHead {
                    worktree_id: scope.scope.worktree_id().map(ToString::to_string),
                }
            };
            let target = store.get_ref(&key).await.map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            Ok(match target {
                Some(crate::storage::git_store::RefTarget::Direct(oid)) => Some(oid),
                _ => None,
            })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = scope.storage.join(util::DATABASE);
            let db = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            if manifest.ref_kind == "branch" {
                let name = manifest.branch_name.as_deref().ok_or_else(|| {
                    CliError::fatal("corrupt reset manifest: missing branch_name")
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                let branch = Branch::find_branch_result_with_conn(&db, name, None)
                    .await
                    .map_err(|e| {
                        CliError::fatal(e.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                Ok(branch.map(|b| b.commit.to_string()))
            } else {
                let oid = Head::current_commit_result_with_conn(&db)
                    .await
                    .map_err(|e| {
                        CliError::fatal(e.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                Ok(oid.map(|o| o.to_string()))
            }
        }
    }
}

async fn run_reset_recover(args: &ResetArgs, output: &OutputConfig) -> CliResult<()> {
    use crate::internal::{
        operation::{PinnedRequestScope, ScopeLease},
        worktree_io::recovery,
    };

    if args.soft
        || args.mixed
        || args.hard
        || args.merge
        || args.keep
        || args.patch
        || args.auto_advance
        || args.no_auto_advance
        || args.pathspec_from_file.is_some()
        || args.pathspec_file_nul
        || !args.pathspecs.is_empty()
    {
        return Err(CliError::command_usage(
            "option '--recover' cannot be combined with reset mode, patch, or pathspec options",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.list && (args.target.is_some() || args.confirm.is_some()) {
        return Err(CliError::command_usage(
            "option '--recover --list' does not accept an operation UUID or '--confirm'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let cwd = std::env::current_dir().map_err(|e| {
        CliError::fatal(format!("failed to determine current directory: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let scope = PinnedRequestScope::try_resolve(cwd)
        .map_err(|e| {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .ok_or_else(CliError::repo_not_found)?;

    if args.list {
        let manifests = recovery::list_manifests(&scope.gitdir).map_err(|e| match e {
            recovery::ResetRecoveryError::CorruptManifest { .. } => {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
            }
            other => {
                CliError::fatal(other.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
        })?;
        if output.is_json() {
            let items: Vec<serde_json::Value> = manifests
                .iter()
                .map(|(path, manifest)| {
                    let backups: Vec<serde_json::Value> =
                        recovery::remaining_backups(&scope.gitdir, manifest)
                            .into_iter()
                            .map(|(logical_path, backup_path)| {
                                serde_json::json!({
                                    "path": logical_path,
                                    "backup_path": backup_path.display().to_string(),
                                })
                            })
                            .collect();
                    serde_json::json!({
                        "op_uuid": manifest.op_uuid,
                        "status": manifest.phase,
                        "phase": manifest.phase,
                        "incomplete": recovery::is_manifest_incomplete(manifest),
                        "external_ref_conflict": manifest.external_ref_conflict,
                        "target_oid": manifest.target_oid,
                        "manifest_path": path.display().to_string(),
                        "backups": backups,
                    })
                })
                .collect();
            emit_json_data("reset", &serde_json::json!({ "recoveries": items }), output)?;
        } else if !output.quiet {
            for (path, manifest) in &manifests {
                let backups = recovery::remaining_backups(&scope.gitdir, manifest);
                println!(
                    "{}\t{:?}\t{}",
                    manifest.op_uuid,
                    manifest.phase,
                    path.display()
                );
                for (logical_path, backup_path) in backups {
                    println!("  backup: {logical_path}\t{}", backup_path.display());
                }
            }
        }
        return Ok(());
    }

    let op_uuid = args.target.as_deref().ok_or_else(|| {
        CliError::command_usage("option '--recover' requires an operation UUID or '--list'")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;

    if let Some(confirm_path) = args.confirm.as_deref() {
        let repo_id = recovery::resolve_repo_id_for_scope(&scope)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let _lease = ScopeLease::acquire_for_reset_recovery(&scope, &repo_id)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string())
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            })?;
        let removed = recovery::confirm_delete_backup(&scope.gitdir, op_uuid, confirm_path)
            .map_err(|e| match e {
                recovery::ResetRecoveryError::InvalidPath(_) => {
                    CliError::command_usage(e.to_string())
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                }
                recovery::ResetRecoveryError::NotFound(_) => CliError::fatal(e.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
                recovery::ResetRecoveryError::CorruptManifest { .. } => {
                    CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
                }
                other => CliError::fatal(other.to_string())
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            })?;
        if output.is_json() {
            emit_json_data(
                "reset",
                &serde_json::json!({
                    "op_uuid": op_uuid,
                    "confirmed_path": confirm_path,
                    "removed_backup": removed.display().to_string(),
                }),
                output,
            )?;
        } else if !output.quiet {
            println!("Removed backup '{}'", removed.display());
        }
        return Ok(());
    }

    let report = recover_reset_hard_operation(&scope, op_uuid).await?;
    if output.is_json() {
        emit_json_data(
            "reset",
            &serde_json::json!({
                "op_uuid": report.op_uuid,
                "outcome": format!("{:?}", report.outcome).to_lowercase(),
                "manifest_path": report.manifest_path.display().to_string(),
                "unreconciled_paths": report.unreconciled_paths,
                "backups_preserved": report.backups_preserved,
                "outer_op_converged": report.outer_op_converged,
            }),
            output,
        )?;
    } else if !output.quiet {
        println!(
            "Recovered reset '{}' ({:?}); {} backup(s) preserved",
            report.op_uuid, report.outcome, report.backups_preserved
        );
    }
    Ok(())
}

/// Idempotently recover an interrupted `reset --hard` operation identified by
/// `op_uuid` under `ScopeLease::acquire_for_reset_recovery` (ADR-WC-02 /
/// WC-11a, reused by `WC-11b`'s `libra reset --recover <uuid>`).
pub async fn recover_reset_hard_operation(
    scope: &crate::internal::operation::PinnedRequestScope,
    op_uuid: &str,
) -> CliResult<crate::internal::worktree_io::recovery::RecoveryReport> {
    use crate::internal::{
        operation::{OperationStatusV2, ScopeLease},
        worktree_io::recovery::{
            self, RecoveryOutcomeKind, RecoveryReport, ResetRecoveryPhase, ResourceRecoveryOutcome,
        },
    };

    let scope_clone = scope.clone();
    let op_uuid_owned = op_uuid.to_string();
    crate::internal::worktree_scope::with_request_scope(Some(scope_clone.clone()), async move {
        let repo_id = recovery::resolve_repo_id_for_scope(&scope_clone)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let _lease = ScopeLease::acquire_for_reset_recovery(&scope_clone, &repo_id)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string())
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            })?;
        // Codex R8 P2 #3: serialize recovery index/worktree reconciliation and
        // rollback under `branch-attach.lock`, strictly after `ScopeLease` and
        // before `IndexTxLock -> GitIndexLockGuard -> DB txn`.
        let _branch_attach_lock =
            acquire_branch_attach_lock_in_storage(scope_clone.storage.clone())
                .await
                .map_err(CliError::from)?;

        if !recovery::validate_op_uuid(&op_uuid_owned) {
            return Err(CliError::fatal(format!(
                "invalid reset recovery operation id '{op_uuid_owned}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        let mpath = recovery::manifest_path(&scope_clone.gitdir, &op_uuid_owned);
        let mut manifest = recovery::read_manifest(&mpath).map_err(|e| match e {
            recovery::ResetRecoveryError::NotFound(_) => {
                CliError::fatal(format!("reset recovery '{op_uuid_owned}' was not found"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            recovery::ResetRecoveryError::CorruptManifest { .. } => CliError::fatal(e.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt),
            other => {
                CliError::fatal(other.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
        })?;
        if manifest.op_uuid != op_uuid_owned {
            return Err(CliError::fatal(format!(
                "corrupt reset recovery manifest {}: op_uuid '{}' does not match requested '{}'",
                mpath.display(),
                manifest.op_uuid,
                op_uuid_owned
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }

        let receipt = recovery::check_commit_journal_receipt(&scope_clone, &op_uuid_owned)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;

        let workdir = &scope_clone.worktree_root;
        let gitdir = &scope_clone.gitdir;
        let bdir = recovery::backups_dir(gitdir, &op_uuid_owned);
        let symlinks_enabled = crate::internal::config::core_symlinks().await?;

        let count_backups = || -> usize {
            fs::read_dir(&bdir)
                .map(|entries| entries.filter_map(Result::ok).count())
                .unwrap_or(0)
        };

        if receipt.is_some() {
            // Authoritative journal receipt proves the reset COMMITTED.
            let actual_oid = read_current_oid_for_manifest(&scope_clone, &manifest).await?;
            if actual_oid.as_deref() != Some(manifest.target_oid.as_str()) {
                // AC8: ref was moved externally after commit — never roll back
                // or overwrite the new ref; preserve backups and report conflict.
                manifest.phase = ResetRecoveryPhase::Committed;
                manifest.external_ref_conflict = true;
                manifest.updated_at_ms = recovery::now_millis();
                recovery::write_manifest_atomic_fsync(gitdir, &manifest).map_err(|e| {
                    CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                if let Some(outer_id) = manifest.outer_op_id.as_deref() {
                    let _ = recovery::converge_outer_operation_status(
                        &scope_clone,
                        outer_id,
                        OperationStatusV2::Partial,
                    )
                    .await;
                }
                return Err(CliError::fatal(format!(
                    "reset recovery '{op_uuid_owned}' already committed to {}, but ref moved externally to {}; preserving current ref and backups at '{}'",
                    manifest.target_oid,
                    actual_oid.unwrap_or_else(|| "<missing>".to_string()),
                    mpath.display()
                ))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_detail("operation_id", op_uuid_owned)
                .with_detail("manifest_path", mpath.display().to_string()));
            }

            // Reconcile index & worktree idempotently to committed target without
            // clobbering post-install user edits. Fail closed on index errors so
            // recovery cannot mark COMMITTED with an unreconciled index.
            let target_oid = crate::internal::object_format::parse_repo_oid(&manifest.target_oid)
                .map_err(|e| {
                    CliError::fatal(format!("invalid target_oid in manifest: {e}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let index_path = gitdir.join("index");
            let current_idx = recovery::capture_file_identity(&index_path).map_err(|e| {
                CliError::fatal(format!(
                    "failed to inspect index '{}': {e}",
                    index_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let mut unreconciled_paths = Vec::new();
            if manifest.index_backup.post_identity.is_some()
                && current_idx == manifest.index_backup.post_identity
            {
                // Index already matches the committed reset target; leave untouched.
            } else if current_idx.is_none()
                || (manifest.index_backup.pre_identity.is_some()
                    && current_idx == manifest.index_backup.pre_identity)
            {
                // Crash occurred before index install or index is missing; rebuild
                // the committed target index fail-closed without discarding
                // skip-worktree metadata from an existing readable index.
                let previous_idx =
                    load_existing_index_or_empty(&index_path).map_err(CliError::from)?;
                let mut target_idx = index_for_commit(&target_oid).map_err(CliError::from)?;
                crate::utils::index_ext::preserve_skip_worktree_from(
                    &previous_idx,
                    &mut target_idx,
                );
                save_index_atomic_fsync(&target_idx, &index_path).map_err(CliError::from)?;
                manifest.index_backup.post_identity =
                    recovery::capture_file_identity(&index_path).map_err(|e| {
                        CliError::fatal(format!(
                            "failed to verify rebuilt index '{}': {e}",
                            index_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
            } else {
                // Index exists and matches neither pre_identity nor post_identity:
                // the user staged or edited the index after the reset committed.
                // Preserve it untouched and report it in `unreconciled_paths`.
                unreconciled_paths.push(".libra/index".to_string());
            }
            for res in &mut manifest.resources {
                if matches!(res.outcome, ResourceRecoveryOutcome::Unreconciled) {
                    unreconciled_paths.push(res.path.clone());
                    continue;
                }
                let rel_path = Path::new(&res.path);
                let full_path = workdir.join(rel_path);
                let current_id = recovery::capture_physical_identity(workdir, rel_path)
                    .map_err(|e| {
                        CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                if let Some(blob_oid_str) = res.target_blob_oid.as_deref() {
                    if res.installed_identity.is_some() && current_id == res.installed_identity {
                        res.outcome = ResourceRecoveryOutcome::Committed;
                    } else if current_id.is_none() {
                        let blob_oid =
                            crate::internal::object_format::parse_repo_oid(blob_oid_str).map_err(
                                |e| {
                                    CliError::fatal(e.to_string())
                                        .with_stable_code(StableErrorCode::RepoCorrupt)
                                },
                            )?;
                        install_target_entry_noreplace(
                            workdir,
                            &full_path,
                            rel_path,
                            &blob_oid,
                            res.target_mode.unwrap_or(0o100644),
                            symlinks_enabled,
                            &mut res.created_parent_dirs,
                        )
                        .await
                        .map_err(CliError::from)?;
                        res.installed_identity =
                            recovery::capture_physical_identity(workdir, rel_path).map_err(|e| {
                                CliError::fatal(format!(
                                    "failed to verify restored path '{}': {e}",
                                    full_path.display()
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed)
                            })?;
                        res.outcome = ResourceRecoveryOutcome::Committed;
                    } else {
                        res.outcome = ResourceRecoveryOutcome::Unreconciled;
                        unreconciled_paths.push(res.path.clone());
                    }
                } else if current_id.is_none() {
                    res.outcome = ResourceRecoveryOutcome::Committed;
                } else {
                    res.outcome = ResourceRecoveryOutcome::Unreconciled;
                    unreconciled_paths.push(res.path.clone());
                }
            }

            manifest.phase = ResetRecoveryPhase::Committed;
            manifest.external_ref_conflict = false;
            manifest.updated_at_ms = recovery::now_millis();
            recovery::write_manifest_atomic_fsync(gitdir, &manifest).map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            let outer_op_converged = if let Some(outer_id) = manifest.outer_op_id.as_deref() {
                recovery::converge_outer_operation_status(
                    &scope_clone,
                    outer_id,
                    OperationStatusV2::Success,
                )
                .await
                .unwrap_or(false)
            } else {
                false
            };
            return Ok(RecoveryReport {
                op_uuid: op_uuid_owned,
                outcome: RecoveryOutcomeKind::Committed,
                manifest_path: mpath,
                unreconciled_paths,
                backups_preserved: count_backups(),
                outer_op_converged,
            });
        }

        // No authoritative commit receipt -> roll back idempotently to pre-reset state.
        rollback_hard_reset_from_manifest(workdir, gitdir, &mut manifest)
            .map_err(CliError::from)?;
        if recovery::check_reset_failpoint("rolled_back") {
            simulate_reset_hard_crash("rolled_back", &manifest.op_uuid);
        }
        let unreconciled_paths = manifest
            .resources
            .iter()
            .filter(|r| matches!(r.outcome, ResourceRecoveryOutcome::Unreconciled))
            .map(|r| r.path.clone())
            .collect();
        let outer_op_converged = if let Some(outer_id) = manifest.outer_op_id.as_deref() {
            recovery::converge_outer_operation_status(
                &scope_clone,
                outer_id,
                OperationStatusV2::Failed,
            )
            .await
            .unwrap_or(false)
        } else {
            false
        };
        Ok(RecoveryReport {
            op_uuid: op_uuid_owned,
            outcome: RecoveryOutcomeKind::RolledBack,
            manifest_path: mpath,
            unreconciled_paths,
            backups_preserved: count_backups(),
            outer_op_converged,
        })
    })
    .await
}

/// Explicitly delete one confirmed backup belonging to `op_uuid` under
/// `ScopeLease::acquire_for_reset_recovery`.
pub async fn confirm_reset_hard_backup(
    scope: &crate::internal::operation::PinnedRequestScope,
    op_uuid: &str,
    rel_path: &str,
) -> CliResult<PathBuf> {
    use crate::internal::{operation::ScopeLease, worktree_io::recovery};
    let repo_id = recovery::resolve_repo_id_for_scope(scope)
        .await
        .map_err(|e| {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let _lease = ScopeLease::acquire_for_reset_recovery(scope, &repo_id)
        .await
        .map_err(|e| {
            CliError::fatal(e.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        })?;
    recovery::confirm_delete_backup(&scope.gitdir, op_uuid, rel_path).map_err(|e| match e {
        recovery::ResetRecoveryError::InvalidPath(_) => CliError::command_usage(e.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        recovery::ResetRecoveryError::NotFound(_) => {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        other => {
            CliError::fatal(other.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
        }
    })
}

/// Reset the index to match the specified commit's tree.
/// Clears the current index and rebuilds it from the commit's tree structure.
pub(crate) fn reset_index_to_commit(commit_id: &ObjectHash) -> Result<(), String> {
    let mut index_written = false;
    reset_index_to_commit_typed(commit_id, &mut index_written).map_err(|e| e.to_string())
}

/// Reset the working directory to match the specified commit.
/// Removes files that exist in the original commit but not in the target commit,
/// and restores files from the target commit's tree.
async fn reset_working_directory_to_commit(
    commit_id: &ObjectHash,
    previously_tracked_paths: &HashSet<PathBuf>,
    hard_snapshot: Option<&mut HardWorktreeSnapshot>,
) -> Result<ResetStats, ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;

    let workdir = util::request_working_dir();
    let old_guard_keys = previously_tracked_paths
        .iter()
        .map(|path| libra_core::utils::path_ntfs::relative_path_to_slash_key(path));
    preflight_tree_worktree_entries(&tree, &workdir, "", old_guard_keys).await?;
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(ResetError::Config)?;
    // `get_plain_items` omits `160000` gitlinks, so the target set must be
    // taken with modes: otherwise a submodule the target tree still declares
    // would look "removed" and the loop below would try to `remove_file` the
    // submodule DIRECTORY (ADR-MG-01: submodule working trees are not Libra's
    // to delete).
    let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
        .await
        .map_err(|e| ResetError::WorktreeRead(e.to_string()))?;

    let target_files = tree.get_plain_items_with_mode()?;
    let target_files_set: HashSet<_> = target_files
        .iter()
        .filter(|(path, _, _)| {
            sparse_rules
                .as_ref()
                .is_none_or(|rules| rules.matches_path(&util::path_to_string(path)))
        })
        .map(|(path, _, _)| path.clone())
        .collect();
    let mut files_restored = 0;

    // Batch-prefetch any missing blobs for in-cone target files in partial clones.
    if let Ok(storage) = util::try_objects_storage() {
        let mut missing = std::collections::BTreeSet::new();
        for (path, hash, mode) in &target_files {
            if matches!(mode, TreeItemMode::Commit) {
                continue;
            }
            if !target_files_set.contains(path) {
                continue;
            }
            if storage.get_object_type(hash).is_err() {
                missing.insert(*hash);
            }
        }
        if !missing.is_empty() {
            let missing_vec: Vec<ObjectHash> = missing.into_iter().collect();
            crate::command::fetch::lazy_fetch_objects(&missing_vec)
                .await
                .map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "failed to lazy-fetch {} missing blob(s) during reset: {e}",
                        missing_vec.len()
                    ))
                })?;
        }
    }

    // Remove tracked files that should not exist in the target tree (or moved out of sparse cone).
    for file_path in previously_tracked_paths {
        if !target_files_set.contains(file_path) {
            if blocking_worktree_ancestor_rel(&workdir, file_path)?.is_some() {
                continue;
            }
            let full_path = workdir.join(file_path);
            match fs::symlink_metadata(&full_path) {
                Ok(_) => {
                    crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(
                        |e| {
                            ResetError::WorktreeRestore(format!(
                                "failed to remove file {}: {}",
                                file_path.display(),
                                e
                            ))
                        },
                    )?;
                    files_restored += 1;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(e) => {
                    return Err(ResetError::WorktreeRead(format!(
                        "failed to inspect file {}: {}",
                        file_path.display(),
                        e
                    )));
                }
            }
        }
    }

    // Remove empty directories, recording removed non-ignored empty directories
    // and their Unix permissions in the rollback snapshot when available.
    let warnings = remove_empty_directories_with_warnings_recording(
        &workdir,
        hard_snapshot.map(|snapshot| &mut snapshot.removed_empty_dirs),
    )?;

    // Restore files from target tree (only in-cone files when sparse-checkout is active).
    files_restored += restore_working_directory_from_tree_counted_typed_with_sparse(
        &tree,
        &workdir,
        "",
        sparse_rules.as_ref(),
        symlinks_enabled,
    )
    .await?;

    Ok(ResetStats {
        files_restored,
        warnings,
    })
}

/// Recursively rebuild the index from a tree structure.
/// Traverses the tree and adds all files to the index with their blob hashes.
pub(crate) fn rebuild_index_from_tree(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
) -> Result<(), String> {
    rebuild_index_from_tree_typed(tree, index, prefix).map_err(|e| e.to_string())
}

pub(crate) fn rebuild_index_from_tree_with_sparse(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<(), String> {
    rebuild_index_from_tree_typed_with_sparse(tree, index, prefix, sparse_rules)
        .map_err(|e| e.to_string())
}

fn maybe_inject_stat_refresh_failure() -> Result<(), ResetError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && let Some(mode) = std::env::var_os("LIBRA_TEST_RESET_FAIL_STAT_REFRESH")
    {
        let mode = mode.to_string_lossy();
        if !mode.is_empty() && mode != "0" {
            return Err(ResetError::WorktreeRead(format!(
                "injected stat refresh failure ({mode})"
            )));
        }
    }
    Ok(())
}

/// Refresh stat metadata of unchanged tracked entries in `index` after a
/// reset, failing closed with [`ResetError::WorktreeRead`] on non-`NotFound`
/// worktree stat/read errors (or the `LIBRA_TEST_RESET_FAIL_STAT_REFRESH`
/// test hook) while preserving existing `assume_valid` (`CE_VALID`) bits.
fn refresh_reset_index_stat(
    index: &mut Index,
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<std::time::SystemTime>,
) -> Result<crate::command::refresh::UnchangedRefresh, ResetError> {
    let outcome = crate::command::refresh::try_refresh_unchanged_tracked(
        index,
        None,
        &[],
        workdir,
        file_mode,
        index_file_mtime,
        true,
    )
    .map_err(|err| ResetError::WorktreeRead(err.to_string()))?;

    maybe_inject_stat_refresh_failure()?;

    Ok(outcome)
}

/// Carry stat metadata and flags from `previous` onto entries in `rebuilt` that
/// were NOT replaced by the target tree (matching Git `read_from_tree` /
/// `unpack_trees`: identical stage-0 `(hash, mode)`, no unmerged stages 1–3,
/// and not intent-to-add). Entries replaced by the target tree keep their
/// zeroed stat until refreshed (or stay zero under `reset --mixed --no-refresh`).
fn preserve_unreplaced_entries_from(previous: &Index, rebuilt: &mut Index) {
    let candidates: Vec<String> = rebuilt
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();
    for name in candidates {
        if [1u8, 2, 3]
            .iter()
            .any(|stage| previous.get(&name, *stage).is_some())
        {
            continue;
        }
        let Some(prev) = previous.get(&name, 0) else {
            continue;
        };
        if prev.flags.intent_to_add {
            continue;
        }
        let Some(target) = rebuilt.get(&name, 0) else {
            continue;
        };
        if prev.hash != target.hash || prev.mode != target.mode {
            continue;
        }
        let mut preserved = IndexEntry {
            ctime: prev.ctime.clone(),
            mtime: prev.mtime.clone(),
            dev: prev.dev,
            ino: prev.ino,
            mode: target.mode,
            uid: prev.uid,
            gid: prev.gid,
            size: prev.size,
            hash: target.hash,
            flags: git_internal::internal::index::Flags {
                assume_valid: prev.flags.assume_valid,
                extended: false,
                stage: 0,
                name_length: target.flags.name_length,
                skip_worktree: prev.flags.skip_worktree,
                intent_to_add: false,
            },
            name: target.name.clone(),
        };
        preserved.flags.extended = preserved.flags.extended_word().is_some();
        rebuilt.update(preserved);
    }
}

fn map_safe_index_load_error(err: crate::utils::index_tx::SafeIndexLoadError) -> ResetError {
    match err {
        crate::utils::index_tx::SafeIndexLoadError::Symlink => ResetError::SymlinkIndexUnsupported,
        other => ResetError::IndexLoad(other.to_string()),
    }
}

fn open_index_file_nofollow(index_file: &Path) -> Result<Option<fs::File>, ResetError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(index_file)
        {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                Err(ResetError::SymlinkIndexUnsupported)
            }
            Err(err) => Err(ResetError::IndexLoad(err.to_string())),
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(index_file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(ResetError::IndexLoad(err.to_string())),
        };
        let meta = file
            .metadata()
            .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(ResetError::SymlinkIndexUnsupported);
        }
        if !meta.is_file() {
            return Err(ResetError::IndexLoad(
                "index path is not a regular file".to_string(),
            ));
        }
        Ok(Some(file))
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = index_file;
        Err(ResetError::IndexLoad(
            "safe no-follow index loading is unsupported on this platform".to_string(),
        ))
    }
}

fn validate_index_path_is_regular_or_missing(index_file: &Path) -> Result<(), ResetError> {
    let Some(file) = open_index_file_nofollow(index_file)? else {
        return Ok(());
    };
    let meta = file
        .metadata()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    if !meta.is_file() {
        return Err(ResetError::IndexLoad(
            "index path is not a regular file".to_string(),
        ));
    }
    if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(ResetError::IndexLoad(format!(
            "index file exceeds maximum size limit ({} bytes)",
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        )));
    }
    Ok(())
}

fn capture_index_snapshot_from_file(file: fs::File) -> Result<IndexSnapshot, ResetError> {
    let meta = file
        .metadata()
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    if !meta.is_file() {
        return Err(ResetError::IndexLoad(
            "index path is not a regular file".to_string(),
        ));
    }
    if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(ResetError::IndexLoad(format!(
            "index file exceeds maximum size limit ({} bytes)",
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        )));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(crate::utils::index_tx::MAX_INDEX_LOAD_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| ResetError::IndexLoad(err.to_string()))?;
    if bytes.len() as u64 > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(ResetError::IndexLoad(format!(
            "index file exceeds maximum size limit ({} bytes)",
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        )));
    }
    Ok(IndexSnapshot {
        existed: true,
        bytes,
    })
}

fn capture_index_snapshot_at(index_file: &Path) -> Result<IndexSnapshot, ResetError> {
    let Some(file) = open_index_file_nofollow(index_file)? else {
        return Ok(IndexSnapshot {
            existed: false,
            bytes: Vec::new(),
        });
    };
    capture_index_snapshot_from_file(file)
}

fn index_file_mtime_nofollow(index_file: &Path) -> Option<std::time::SystemTime> {
    fs::symlink_metadata(index_file)
        .ok()
        .filter(|meta| meta.is_file())
        .and_then(|meta| meta.modified().ok())
}

fn load_existing_index_or_empty(index_file: &Path) -> Result<Index, ResetError> {
    crate::utils::index_tx::load_index_nofollow_bounded(index_file)
        .map_err(map_safe_index_load_error)
}

fn reset_index_to_commit_and_refresh_typed_with_sparse(
    commit_id: &ObjectHash,
    refresh_file_mode: Option<bool>,
    intent_to_add: bool,
    index_written: &mut bool,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<(), ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;

    let index_file = path::index();
    let previous = load_existing_index_or_empty(&index_file)?;
    let index_file_mtime = index_file_mtime_nofollow(&index_file);
    let mut index = Index::new();

    rebuild_index_from_tree_typed_with_sparse(&tree, &mut index, "", sparse_rules)?;
    if sparse_rules.is_none() {
        crate::utils::index_ext::preserve_skip_worktree_from(&previous, &mut index);
    }
    preserve_unreplaced_entries_from(&previous, &mut index);
    if let Some(rules) = sparse_rules {
        apply_sparse_bits_to_index(&mut index, rules);
    }
    if intent_to_add {
        preserve_removed_entries_as_intent_to_add(&previous, &mut index);
    }
    if let Some(file_mode) = refresh_file_mode {
        let _ = refresh_reset_index_stat(
            &mut index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
    }

    publish_index_tracking_replace(&index, &index_file, index_written)?;

    Ok(())
}

fn reset_index_to_commit_typed(
    commit_id: &ObjectHash,
    index_written: &mut bool,
) -> Result<(), ResetError> {
    reset_index_to_commit_typed_with_sparse(commit_id, index_written, None)
}

fn reset_index_to_commit_typed_with_sparse(
    commit_id: &ObjectHash,
    index_written: &mut bool,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<(), ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;

    let index_file = path::index();
    let previous = load_existing_index_or_empty(&index_file)?;
    let mut index = Index::new();

    rebuild_index_from_tree_typed_with_sparse(&tree, &mut index, "", sparse_rules)?;
    if let Some(rules) = sparse_rules {
        apply_sparse_bits_to_index(&mut index, rules);
    } else {
        // Git's `unpack_trees(reset)` preserves skip-worktree across the rebuild
        // (intent-to-add is not preserved: the path now has tree content).
        crate::utils::index_ext::preserve_skip_worktree_from(&previous, &mut index);
    }

    publish_index_tracking_replace(&index, &index_file, index_written)?;

    Ok(())
}

fn apply_sparse_bits_to_index(
    index: &mut Index,
    rules: &crate::internal::sparse_checkout::SparseCheckoutRules,
) {
    let names: Vec<String> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();
    for name in names {
        let out_of_cone = !rules.matches_path(&name);
        crate::utils::index_ext::set_skip_worktree(index, &name, out_of_cone);
    }
}

fn rebuild_index_from_tree_typed(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
) -> Result<(), ResetError> {
    rebuild_index_from_tree_typed_with_sparse(tree, index, prefix, None)
}

fn rebuild_index_from_tree_typed_with_sparse(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<(), ResetError> {
    for item in &tree.tree_items {
        let full_path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{}/{}", prefix, item.name)
        };

        match item.mode {
            TreeItemMode::Tree => {
                let subtree: Tree = load_object(&item.id)
                    .map_err(|e| object_load_error("tree", item.id.to_string(), e.to_string()))?;
                rebuild_index_from_tree_typed_with_sparse(
                    &subtree,
                    index,
                    &full_path,
                    sparse_rules,
                )?;
            }
            TreeItemMode::Commit => {
                let mut entry = IndexEntry::new_from_blob(full_path, item.id, 0);
                entry.mode = tree_item_mode_to_index_mode(item.mode)?;
                index.add(entry);
            }
            _ => {
                let out_of_cone = sparse_rules.is_some_and(|rules| !rules.matches_path(&full_path));
                let size = if out_of_cone {
                    util::objects_storage()
                        .ok()
                        .and_then(|s| s.decoded_object_sizes(&[item.id]).ok())
                        .and_then(|v| v.into_iter().next().flatten())
                        .and_then(|sz| u32::try_from(sz).ok())
                        .unwrap_or(0)
                } else if let Some(sz) = util::objects_storage()
                    .ok()
                    .and_then(|s| s.decoded_object_sizes(&[item.id]).ok())
                    .and_then(|v| v.into_iter().next().flatten())
                    .and_then(|sz| u32::try_from(sz).ok())
                {
                    sz
                } else {
                    let blob = git_internal::internal::object::blob::Blob::load(&item.id)?;
                    blob.data.len() as u32
                };

                let mut entry = IndexEntry::new_from_blob(full_path, item.id, size);
                entry.mode = tree_item_mode_to_index_mode(item.mode)?;
                if out_of_cone {
                    entry.flags.skip_worktree = true;
                    entry.flags.extended = true;
                }
                index.add(entry);
            }
        }
    }
    Ok(())
}

fn tree_item_mode_to_index_mode(mode: TreeItemMode) -> Result<u32, ResetError> {
    match mode {
        TreeItemMode::Blob => Ok(0o100644),
        TreeItemMode::BlobExecutable => Ok(0o100755),
        TreeItemMode::Link => Ok(0o120000),
        TreeItemMode::Commit => Ok(0o160000),
        TreeItemMode::Tree => Err(ResetError::RevisionCorrupt(
            "tree entry cannot be stored directly in index".to_string(),
        )),
    }
}

/// Restore the working directory from a tree structure.
/// Recursively creates directories and writes files from the tree's blob objects.
pub(crate) async fn restore_working_directory_from_tree(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
) -> Result<(), String> {
    restore_working_directory_from_tree_counted_typed(tree, workdir, prefix)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn restore_working_directory_from_tree_counted_typed(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
) -> Result<usize, ResetError> {
    restore_working_directory_from_tree_counted_typed_with_sparse(
        tree,
        workdir,
        prefix,
        None,
        crate::internal::config::default_core_symlinks(),
    )
    .await
}

async fn restore_working_directory_from_tree_counted_typed_with_sparse(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
    symlinks_enabled: bool,
) -> Result<usize, ResetError> {
    if prefix.is_empty() {
        preflight_tree_worktree_entries(tree, workdir, "", std::iter::empty()).await?;
    }
    let mut files_restored = 0;
    for item in &tree.tree_items {
        let full_path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{}/{}", prefix, item.name)
        };

        let file_path = workdir.join(&full_path);

        match item.mode {
            TreeItemMode::Tree => {
                let subtree: Tree = load_object(&item.id)
                    .map_err(|e| object_load_error("tree", item.id.to_string(), e.to_string()))?;
                if sparse_rules.is_none() {
                    if let Ok(meta) = fs::symlink_metadata(&file_path)
                        && (meta.file_type().is_symlink() || !meta.is_dir())
                    {
                        crate::utils::worktree_blob::remove_worktree_entry(&file_path).map_err(
                            |e| {
                                ResetError::WorktreeRestore(format!(
                                    "failed to replace non-directory {} with directory: {}",
                                    file_path.display(),
                                    e
                                ))
                            },
                        )?;
                    }
                    fs::create_dir_all(&file_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "failed to create directory {}: {}",
                            file_path.display(),
                            e
                        ))
                    })?;
                }
                files_restored += Box::pin(
                    restore_working_directory_from_tree_counted_typed_with_sparse(
                        &subtree,
                        workdir,
                        &full_path,
                        sparse_rules,
                        symlinks_enabled,
                    ),
                )
                .await?;
            }
            TreeItemMode::Commit => {}
            _ => {
                if sparse_rules.is_some_and(|rules| !rules.matches_path(&full_path)) {
                    continue;
                }
                let blob = load_object::<git_internal::internal::object::blob::Blob>(&item.id)
                    .map_err(|e| object_load_error("blob", item.id.to_string(), e.to_string()))?;

                let rel_item = Path::new(&full_path);
                if let Some(blocker) = blocking_worktree_ancestor_rel(workdir, rel_item)? {
                    let blocker_abs = workdir.join(&blocker);
                    crate::utils::worktree_blob::remove_worktree_entry(&blocker_abs).map_err(
                        |e| {
                            ResetError::WorktreeRestore(format!(
                                "failed to replace non-directory {} with directory: {}",
                                blocker_abs.display(),
                                e
                            ))
                        },
                    )?;
                }

                // Create parent directory if needed
                if let Some(parent) = file_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "failed to create directory {}: {}",
                            parent.display(),
                            e
                        ))
                    })?;
                }

                let needs_write = !worktree_entry_matches_beneath(
                    workdir,
                    rel_item,
                    item.mode,
                    &blob.data,
                    symlinks_enabled,
                )? || (item.mode != TreeItemMode::Link
                    && worktree_file_is_raw_lfs_pointer(&file_path, &blob.data)?);

                if needs_write {
                    write_worktree_entry(&file_path, item.mode, &blob.data, symlinks_enabled)
                        .await?;
                    files_restored += 1;
                }
            }
        }
    }
    Ok(files_restored)
}

fn worktree_entry_matches(
    path: &Path,
    mode: TreeItemMode,
    expected: &[u8],
    symlinks_enabled: bool,
) -> Result<bool, ResetError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect file {}: {}",
                path.display(),
                error
            )));
        }
    };

    if metadata.file_type().is_symlink() {
        if mode != TreeItemMode::Link || !symlinks_enabled {
            return Ok(false);
        }
        let target = fs::read_link(path).map_err(|error| {
            ResetError::WorktreeRead(format!(
                "failed to read symlink {}: {}",
                path.display(),
                error
            ))
        })?;
        return Ok(symlink_target_blob_bytes(&target) == expected);
    }

    if mode == TreeItemMode::Link {
        if symlinks_enabled || metadata.is_dir() || !metadata.is_file() {
            return Ok(false);
        }
        // `core.symlinks=false`: a regular file containing the target bytes is
        // the expected worktree representation of a `120000` entry.
    } else if metadata.is_dir() {
        return Ok(false);
    } else if !metadata.is_file() {
        return Err(ResetError::WorktreeRead(format!(
            "refusing to read non-regular file {}",
            path.display()
        )));
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).map_err(|error| {
        ResetError::WorktreeRead(format!("failed to read file {}: {}", path.display(), error))
    })?;
    let opened_meta = file.metadata().map_err(|error| {
        ResetError::WorktreeRead(format!(
            "failed to inspect file {}: {}",
            path.display(),
            error
        ))
    })?;
    if opened_meta.is_dir() {
        return Ok(false);
    }
    if !opened_meta.is_file() {
        return Err(ResetError::WorktreeRead(format!(
            "refusing to read non-regular file {}",
            path.display()
        )));
    }

    #[cfg(unix)]
    if matches!(mode, TreeItemMode::Blob | TreeItemMode::BlobExecutable) {
        use std::os::unix::fs::PermissionsExt;
        let actual_executable = opened_meta.permissions().mode() & 0o111 != 0;
        let expected_executable = mode == TreeItemMode::BlobExecutable;
        if actual_executable != expected_executable {
            return Ok(false);
        }
    }

    if mode != TreeItemMode::Link
        && crate::utils::lfs::is_lfs_tracked(path)
        && crate::utils::lfs::parse_pointer_data(expected).is_some()
    {
        let (pointer, _) =
            crate::utils::lfs::generate_pointer_from_file(&mut file).map_err(|error| {
                ResetError::WorktreeRead(format!(
                    "failed to read file {}: {}",
                    path.display(),
                    error
                ))
            })?;
        if pointer.as_bytes() == expected {
            return Ok(true);
        }
        use std::io::Seek;
        file.seek(io::SeekFrom::Start(0)).map_err(|error| {
            ResetError::WorktreeRead(format!("failed to seek file {}: {}", path.display(), error))
        })?;
    }

    let mut existing = Vec::new();
    (&mut file)
        .take((expected.len() as u64).saturating_add(1))
        .read_to_end(&mut existing)
        .map_err(|error| {
            ResetError::WorktreeRead(format!("failed to read file {}: {}", path.display(), error))
        })?;
    Ok(existing == expected)
}

fn remove_existing_directory_for_regular_link_write(path: &Path) -> Result<(), ResetError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect file {}: {}",
                path.display(),
                error
            )));
        }
    };
    let directory_reparse = crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata);
    if metadata.is_dir() && !metadata.file_type().is_symlink() && !directory_reparse {
        let workdir = util::request_working_dir();
        if let Ok(relative) = path.strip_prefix(&workdir) {
            return remove_non_submodule_dir_nofollow(&workdir, relative);
        }
        return fs::remove_dir(path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to replace directory {}: {}",
                path.display(),
                error
            ))
        });
    }
    if directory_reparse {
        crate::utils::worktree_blob::remove_worktree_entry(path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to remove directory reparse point {}: {}",
                path.display(),
                error
            ))
        })?;
    }
    Ok(())
}

async fn write_worktree_entry(
    path: &Path,
    mode: TreeItemMode,
    content: &[u8],
    symlinks_enabled: bool,
) -> Result<(), ResetError> {
    if mode == TreeItemMode::Link {
        if symlinks_enabled {
            return write_worktree_symlink(path, content);
        }
        remove_existing_directory_for_regular_link_write(path)?;
        return crate::utils::worktree_blob::write_worktree_blob(path, content, false).map_err(
            |error| {
                ResetError::WorktreeRestore(format!(
                    "failed to write link target file {}: {}",
                    path.display(),
                    error
                ))
            },
        );
    }

    // Windows cannot atomically rename a regular file over a directory
    // symlink or junction; unlink only the reparse point first.
    if fs::symlink_metadata(path)
        .is_ok_and(|metadata| crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata))
    {
        crate::utils::worktree_blob::remove_worktree_entry(path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to replace directory reparse point {}: {}",
                path.display(),
                error
            ))
        })?;
    }

    let executable = mode == TreeItemMode::BlobExecutable;
    if crate::utils::lfs::parse_pointer_data(content).is_none() {
        // Replace atomically with the entry-mode permissions (ADR-FM-02/03).
        return crate::utils::worktree_blob::write_worktree_blob(path, content, executable)
            .map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to write file {}: {}",
                    path.display(),
                    error
                ))
            });
    }

    // The shared helper smudges LFS pointers and replaces a symlink leaf.
    crate::utils::lfs_smudge::write_worktree_entry(path, content, executable)
        .await
        .map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to write file {}: {}",
                path.display(),
                error
            ))
        })
}

/// Enumerate every non-directory descendant inside a real worktree directory
/// `dir_rel` without ever following symbolic links (`CSR2-14` / `t7104#2`).
/// Refuses directories containing nested `.git` or `.libra` repository
/// metadata so submodules / nested repos are never taken over.
fn collect_blocking_dir_descendants_nofollow(
    workdir: &Path,
    dir_rel: &Path,
) -> Result<Vec<PathBuf>, ResetError> {
    validate_guarded_relative_path(dir_rel)?;
    let mut descendants = Vec::new();

    #[cfg(unix)]
    {
        let root_fd = crate::utils::beneath::open_root(workdir).map_err(|e| {
            ResetError::WorktreeRead(format!("open worktree root {}: {e}", workdir.display()))
        })?;
        let start_fd = crate::utils::beneath::open_beneath(&root_fd, dir_rel).map_err(|e| {
            ResetError::WorktreeRead(format!("open directory {}: {e}", dir_rel.display()))
        })?;
        let mut stack = vec![(dir_rel.to_path_buf(), start_fd)];
        while let Some((cur_rel, cur_fd)) = stack.pop() {
            let dup = cur_fd.try_clone().map_err(|e| {
                ResetError::WorktreeRead(format!("clone fd for {}: {e}", cur_rel.display()))
            })?;
            for entry in crate::utils::beneath::read_dir_fd(dup).map_err(|e| {
                ResetError::WorktreeRead(format!("read directory {}: {e}", cur_rel.display()))
            })? {
                let entry = entry.map_err(|e| {
                    ResetError::WorktreeRead(format!(
                        "read directory entry in {}: {e}",
                        cur_rel.display()
                    ))
                })?;
                if entry.name == ".git" || entry.name == ".libra" {
                    return Err(ResetError::WorktreeRestore(format!(
                        "refusing to replace directory '{}' containing nested repository metadata '{}'",
                        dir_rel.display(),
                        cur_rel.join(&entry.name).display()
                    )));
                }
                let child_rel = cur_rel.join(&entry.name);
                let meta = crate::utils::beneath::lstat_beneath(&cur_fd, Path::new(&entry.name))
                    .map_err(|e| {
                        ResetError::WorktreeRead(format!("inspect {}: {e}", child_rel.display()))
                    })?;
                if meta.is_dir && !meta.is_symlink {
                    let sub_fd =
                        crate::utils::beneath::open_beneath(&cur_fd, Path::new(&entry.name))
                            .map_err(|e| {
                                ResetError::WorktreeRead(format!(
                                    "open directory {}: {e}",
                                    child_rel.display()
                                ))
                            })?;
                    stack.push((child_rel, sub_fd));
                } else {
                    descendants.push(child_rel);
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        let mut stack = vec![dir_rel.to_path_buf()];
        while let Some(cur_rel) = stack.pop() {
            let cur_abs = workdir.join(&cur_rel);
            for entry in fs::read_dir(&cur_abs).map_err(|e| {
                ResetError::WorktreeRead(format!("read directory {}: {e}", cur_rel.display()))
            })? {
                let entry = entry.map_err(|e| {
                    ResetError::WorktreeRead(format!(
                        "read directory entry in {}: {e}",
                        cur_rel.display()
                    ))
                })?;
                let name = entry.file_name();
                if name == ".git" || name == ".libra" {
                    return Err(ResetError::WorktreeRestore(format!(
                        "refusing to replace directory '{}' containing nested repository metadata",
                        dir_rel.display()
                    )));
                }
                let child_rel = cur_rel.join(&name);
                let meta = fs::symlink_metadata(entry.path()).map_err(|e| {
                    ResetError::WorktreeRead(format!("inspect {}: {e}", child_rel.display()))
                })?;
                if meta.is_dir()
                    && !meta.file_type().is_symlink()
                    && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
                {
                    stack.push(child_rel);
                } else {
                    descendants.push(child_rel);
                }
            }
        }
    }

    Ok(descendants)
}

/// Remove a real directory `dir_rel` and any nested empty subdirectories beneath
/// it deepest-first without following symlinks, recording each removed directory
/// and its Unix permissions so rollback can restore them cleanly (`CSR2-14`).
fn remove_empty_dir_tree_recording_nofollow(
    workdir: &Path,
    dir_rel: &Path,
    recorded: &mut Vec<crate::internal::worktree_io::recovery::RemovedEmptyDirRecord>,
) -> Result<(), ResetError> {
    use crate::internal::worktree_io::recovery::{self, RemovedEmptyDirRecord};

    validate_guarded_relative_path(dir_rel)?;
    let full = workdir.join(dir_rel);
    match fs::symlink_metadata(&full) {
        Ok(meta)
            if meta.is_dir()
                && !meta.file_type().is_symlink()
                && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta) => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(ResetError::WorktreeRead(format!(
                "inspect directory {}: {e}",
                dir_rel.display()
            )));
        }
    }

    // Walk nested directories without following symlinks and collect post-order
    // (deepest-first) removal list. Any non-directory entry still inside fails
    // closed instead of silently deleting concurrent writes.
    let mut post_order: Vec<(PathBuf, u32)> = Vec::new();
    let mut stack: Vec<(PathBuf, bool)> = vec![(dir_rel.to_path_buf(), false)];
    while let Some((cur_rel, visited)) = stack.pop() {
        let cur_abs = workdir.join(&cur_rel);
        let meta = match fs::symlink_metadata(&cur_abs) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(ResetError::WorktreeRead(format!(
                    "inspect directory {}: {e}",
                    cur_rel.display()
                )));
            }
        };
        if !meta.is_dir()
            || meta.file_type().is_symlink()
            || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
        {
            return Err(ResetError::WorktreeRestore(format!(
                "unexpected non-directory '{}' inside blocking directory '{}'",
                cur_rel.display(),
                dir_rel.display()
            )));
        }
        #[cfg(unix)]
        let unix_mode = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o7777
        };
        #[cfg(not(unix))]
        let unix_mode = 0o755u32;

        if visited {
            post_order.push((cur_rel, unix_mode));
            continue;
        }
        stack.push((cur_rel.clone(), true));
        for entry in fs::read_dir(&cur_abs).map_err(|e| {
            ResetError::WorktreeRead(format!("read directory {}: {e}", cur_rel.display()))
        })? {
            let entry = entry.map_err(|e| {
                ResetError::WorktreeRead(format!("read entry in {}: {e}", cur_rel.display()))
            })?;
            let child_rel = cur_rel.join(entry.file_name());
            let child_meta = fs::symlink_metadata(entry.path()).map_err(|e| {
                ResetError::WorktreeRead(format!("inspect {}: {e}", child_rel.display()))
            })?;
            if child_meta.is_dir() && !child_meta.file_type().is_symlink() {
                stack.push((child_rel, false));
            } else {
                return Err(ResetError::WorktreeRestore(format!(
                    "blocking directory '{}' still contains '{}'",
                    dir_rel.display(),
                    child_rel.display()
                )));
            }
        }
    }

    for (rel, unix_mode) in post_order {
        let abs = workdir.join(&rel);
        fs::remove_dir(&abs).map_err(|e| {
            ResetError::WorktreeRestore(format!(
                "failed to remove directory {}: {e}",
                rel.display()
            ))
        })?;
        recorded.push(RemovedEmptyDirRecord {
            path: rel.to_string_lossy().into_owned(),
            unix_mode,
        });
    }
    if let Some(parent) = full.parent() {
        let _ = recovery::fsync_dir(parent);
    }
    Ok(())
}

/// Recursively delete a real non-submodule worktree directory at `dir_rel`
/// without ever following symbolic links (`CSR2-14`), refusing any directory
/// containing `.git` or `.libra`.
fn remove_non_submodule_dir_nofollow(workdir: &Path, dir_rel: &Path) -> Result<(), ResetError> {
    let descendants = collect_blocking_dir_descendants_nofollow(workdir, dir_rel)?;
    for rel in descendants {
        let abs = workdir.join(&rel);
        match fs::symlink_metadata(&abs) {
            Ok(meta)
                if !meta.is_dir()
                    || meta.file_type().is_symlink()
                    || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta) =>
            {
                crate::utils::worktree_blob::remove_worktree_entry(&abs).map_err(|e| {
                    ResetError::WorktreeRestore(format!("failed to remove {}: {e}", rel.display()))
                })?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect {}: {e}",
                    rel.display()
                )));
            }
        }
    }
    let mut discarded = Vec::new();
    remove_empty_dir_tree_recording_nofollow(workdir, dir_rel, &mut discarded)
}

#[cfg(unix)]
fn write_worktree_symlink(path: &Path, target: &[u8]) -> Result<(), ResetError> {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let workdir = util::request_working_dir();
            if let Ok(rel) = path.strip_prefix(&workdir) {
                remove_non_submodule_dir_nofollow(&workdir, rel)?;
            } else {
                fs::remove_dir(path).map_err(|error| {
                    ResetError::WorktreeRestore(format!(
                        "failed to replace directory {} with symlink: {}",
                        path.display(),
                        error
                    ))
                })?;
            }
        }
        Ok(_) => fs::remove_file(path).map_err(|error| {
            ResetError::WorktreeRestore(format!(
                "failed to replace path {} with symlink: {}",
                path.display(),
                error
            ))
        })?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ResetError::WorktreeRead(format!(
                "failed to inspect file {}: {}",
                path.display(),
                error
            )));
        }
    }

    let target = Path::new(OsStr::from_bytes(target));
    symlink(target, path).map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to create symlink {}: {}",
            path.display(),
            error
        ))
    })
}

#[cfg(not(unix))]
fn write_worktree_symlink(path: &Path, _target: &[u8]) -> Result<(), ResetError> {
    Err(ResetError::WorktreeRestore(format!(
        "symlink checkout is not supported on this platform: {}",
        path.display()
    )))
}

/// Remove empty directories from the working directory.
/// Recursively traverses the directory tree and removes any empty directories,
/// except for the .libra directory and the working directory root.
///
/// This is a backward-compatible shim for callers (e.g. `stash.rs`) that do
/// not have a warning pipeline.  Non-fatal directory-removal warnings are
/// intentionally dropped here; the typed reset path collects them via
/// [`remove_empty_directories_with_warnings`] and routes them through
/// `emit_post_envelope_warning()`.
pub(crate) fn remove_empty_directories(workdir: &Path) -> Result<(), String> {
    remove_empty_directories_with_warnings(workdir)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn remove_empty_directories_with_warnings(workdir: &Path) -> Result<Vec<String>, ResetError> {
    remove_empty_directories_with_warnings_recording(workdir, None)
}

fn remove_empty_directories_with_warnings_recording(
    workdir: &Path,
    mut removed_dirs: Option<&mut Vec<RemovedDirectorySnapshot>>,
) -> Result<Vec<String>, ResetError> {
    let workdir_buf = workdir.to_path_buf();
    fn remove_empty_dirs_recursive(
        dir: &Path,
        workdir: &Path,
        workdir_buf: &PathBuf,
        warnings: &mut Vec<String>,
        mut removed_dirs: Option<&mut Vec<RemovedDirectorySnapshot>>,
    ) -> Result<bool, ResetError> {
        let dir_meta = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(ResetError::WorktreeRead(format!(
                    "failed to inspect directory {}: {}",
                    dir.display(),
                    e
                )));
            }
        };
        if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() || dir == workdir {
            return Ok(true);
        }

        let entries = fs::read_dir(dir).map_err(|e| {
            ResetError::WorktreeRead(format!("failed to read directory {}: {}", dir.display(), e))
        })?;

        let mut has_files = false;

        for entry in entries {
            let entry = entry.map_err(|e| {
                ResetError::WorktreeRead(format!("failed to read directory entry: {e}"))
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| {
                ResetError::WorktreeRead(format!("failed to read directory entry type: {e}"))
            })?;

            if file_type.is_dir() {
                // Don't remove .libra directory or ignored directories
                if path.file_name().and_then(|n| n.to_str()) == Some(".libra")
                    || util::check_gitignore_as_dir(workdir_buf, &path, true)
                {
                    has_files = true;
                } else {
                    has_files |= remove_empty_dirs_recursive(
                        &path,
                        workdir,
                        workdir_buf,
                        warnings,
                        removed_dirs.as_deref_mut(),
                    )?;
                }
            } else {
                has_files = true;
            }
        }

        // Remove this directory if it's empty and not the working directory
        if !has_files && dir != workdir {
            let snapshot_entry = if removed_dirs.is_some() {
                let rel_path = dir.strip_prefix(workdir).map_err(|e| {
                    ResetError::WorktreeRead(format!(
                        "failed to normalize empty directory path: {e}"
                    ))
                })?;
                #[cfg(unix)]
                let unix_mode = {
                    use std::os::unix::fs::PermissionsExt;
                    dir_meta.permissions().mode() & 0o7777
                };
                Some(RemovedDirectorySnapshot {
                    path: rel_path.to_path_buf(),
                    #[cfg(unix)]
                    unix_mode,
                })
            } else {
                None
            };
            if let Err(e) = fs::remove_dir(dir) {
                warnings.push(format!(
                    "failed to remove empty directory {}: {}",
                    dir.display(),
                    e
                ));
                return Ok(true);
            }
            if let (Some(removals), Some(entry)) = (removed_dirs, snapshot_entry) {
                removals.push(entry);
            }
            return Ok(false);
        }

        Ok(has_files)
    }

    // Start from working directory and process all subdirectories
    let entries = fs::read_dir(workdir)
        .map_err(|e| ResetError::WorktreeRead(format!("failed to read working directory: {e}")))?;
    let mut warnings = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|e| {
            ResetError::WorktreeRead(format!("failed to read directory entry: {e}"))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| {
            ResetError::WorktreeRead(format!("failed to read directory entry type: {e}"))
        })?;

        if file_type.is_dir()
            && path.file_name().and_then(|n| n.to_str()) != Some(".libra")
            && !util::check_gitignore_as_dir(&workdir_buf, &path, true)
        {
            let _ = remove_empty_dirs_recursive(
                &path,
                workdir,
                &workdir_buf,
                &mut warnings,
                removed_dirs.as_deref_mut(),
            )?;
        }
    }

    Ok(warnings)
}

/// Resolve a reference string to a commit ObjectHash.
/// Accepts commit hashes, branch names, or HEAD references.
async fn resolve_commit(reference: &str) -> Result<ObjectHash, ResetError> {
    util::get_commit_base_typed(reference)
        .await
        .map_err(map_commit_base_error)
}

fn map_commit_base_error(error: util::CommitBaseError) -> ResetError {
    match error {
        util::CommitBaseError::HeadUnborn => ResetError::HeadUnborn,
        util::CommitBaseError::InvalidReference(message) => ResetError::InvalidRevision(message),
        error @ util::CommitBaseError::Ambiguous { .. } => {
            ResetError::InvalidRevision(error.to_string())
        }
        util::CommitBaseError::ReadFailure(message) => ResetError::RevisionRead(message),
        util::CommitBaseError::CorruptReference(message) => ResetError::RevisionCorrupt(message),
    }
}

/// Get the first line of a commit's message for display purposes.
fn get_commit_summary(commit_id: &ObjectHash) -> Result<String, ResetError> {
    crate::command::ensure_lazy_fetch_port_registered();
    let commit: Commit = libra_core::utils::i18n::load_commit_decoded(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let first_line = parse_commit_msg(&commit.message)
        .0
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok(first_line)
}

fn tracked_paths_from_loaded_index(index: &Index) -> HashSet<PathBuf> {
    // `160000` gitlinks are excluded on purpose. Libra never materializes a
    // submodule working tree (ADR-MG-01), so whatever sits at that path was not
    // written by Libra and is not Libra's to remove — deleting it would destroy
    // either the user's submodule checkout or an unrelated file they left
    // there. (`tracked_paths_from_commit` gets this for free: `get_plain_items`
    // already skips gitlinks.)
    // Include stages 0..=3 so unmerged paths (stage 1/2/3, e.g. modify/delete
    // conflicts) are removed from the working tree when absent from the target
    // commit (#1012).
    (0..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .filter(|entry| entry.mode & 0o170000 != 0o160000)
        .map(|entry| PathBuf::from(&entry.name))
        .collect()
}

fn tracked_paths_from_index() -> Result<HashSet<PathBuf>, ResetError> {
    let index = load_existing_index_or_empty(&path::index())?;
    Ok(tracked_paths_from_loaded_index(&index))
}

fn tracked_paths_from_commit(commit_id: &ObjectHash) -> Result<HashSet<PathBuf>, ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;
    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;
    Ok(tree
        .get_plain_items()?
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

fn tracked_paths_for_hard_reset(
    current_commit_id: &ObjectHash,
) -> Result<HashSet<PathBuf>, ResetError> {
    // `reset --hard` must remove paths that are tracked either by the current HEAD
    // tree or by the staged index, otherwise cached removals can leave stale files
    // behind when the target commit does not contain them.
    let mut tracked_paths = tracked_paths_from_commit(current_commit_id)?;
    tracked_paths.extend(tracked_paths_from_index()?);
    Ok(tracked_paths)
}

fn render_reset_output(result: &ResetOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("reset", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    if result.pathspecs.is_empty() {
        if result.commit.is_empty() || matches!(result.mode.as_str(), "mixed" | "soft") {
            return Ok(());
        }
        if result.subject.is_empty() {
            println!("HEAD is now at {}", result.short_commit);
        } else {
            println!("HEAD is now at {} {}", result.short_commit, result.subject);
        }
    } else {
        println!("Unstaged changes after reset:");
        for path in &result.pathspecs {
            println!("M\t{path}");
        }
    }

    Ok(())
}

/// Find a specific file or directory in a tree by path.
/// Returns the tree item if found, None otherwise.
fn find_tree_item(
    tree: &Tree,
    path: &str,
) -> Result<Option<git_internal::internal::object::tree::TreeItem>, ResetError> {
    let parts: Vec<&str> = path.split('/').collect();
    find_tree_item_recursive(tree, &parts, 0)
}

/// Recursively search for a tree item by path components.
/// Helper function for find_tree_item that handles nested directory structures.
fn find_tree_item_recursive(
    tree: &Tree,
    parts: &[&str],
    index: usize,
) -> Result<Option<git_internal::internal::object::tree::TreeItem>, ResetError> {
    if index >= parts.len() {
        return Ok(None);
    }

    for item in &tree.tree_items {
        if item.name == parts[index] {
            if index == parts.len() - 1 {
                // Found the target
                return Ok(Some(item.clone()));
            } else if item.mode == TreeItemMode::Tree {
                // Continue searching in subtree
                let subtree = load_object::<Tree>(&item.id)
                    .map_err(|e| object_load_error("tree", item.id.to_string(), e.to_string()))?;
                if let Some(result) = find_tree_item_recursive(&subtree, parts, index + 1)? {
                    return Ok(Some(result));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn guarded_worktree_snapshots_restore_file_directory_transitions() {
        let temp = tempfile::tempdir().expect("create reset snapshot test directory");
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;

        let file_data = b"original file\n".to_vec();
        let file_blob =
            git_internal::internal::object::blob::Blob::from_content_bytes(file_data.clone());
        crate::command::save_object(&file_blob, &file_blob.id).expect("save rollback source blob");
        let file_value = ResetIndexValue {
            hash: file_blob.id,
            mode: 0o100644,
        };

        fs::write("node", &file_data).expect("write file-form snapshot source");
        let file_snapshots = vec![
            capture_worktree_snapshot(Path::new("node"), Some(file_value))
                .expect("capture tracked file"),
            capture_worktree_snapshot(Path::new("node/child"), None)
                .expect("a child below a file is missing, not an I/O failure"),
        ];
        fs::remove_file("node").expect("remove file-form source");
        fs::create_dir("node").expect("create replacement directory");
        fs::write("node/child", "replacement\n").expect("write replacement child");
        restore_worktree_snapshots(
            &file_snapshots,
            crate::internal::config::default_core_symlinks(),
        )
        .await
        .expect("roll back directory to file");
        assert_eq!(fs::read("node").expect("read restored file"), file_data);

        let child_data = b"original child\n".to_vec();
        let child_blob =
            git_internal::internal::object::blob::Blob::from_content_bytes(child_data.clone());
        crate::command::save_object(&child_blob, &child_blob.id)
            .expect("save child rollback source blob");
        let child_value = ResetIndexValue {
            hash: child_blob.id,
            mode: 0o100644,
        };

        fs::remove_file("node").expect("remove restored file");
        fs::create_dir("node").expect("create directory-form source");
        fs::write("node/child", &child_data).expect("write child-form snapshot source");
        let directory_snapshots = vec![
            capture_worktree_snapshot(Path::new("node"), None).expect("capture tracked directory"),
            capture_worktree_snapshot(Path::new("node/child"), Some(child_value))
                .expect("capture tracked child"),
        ];
        fs::remove_file("node/child").expect("remove child-form source");
        fs::remove_dir("node").expect("remove source directory");
        fs::write("node", "replacement file\n").expect("write replacement file");
        restore_worktree_snapshots(
            &directory_snapshots,
            crate::internal::config::default_core_symlinks(),
        )
        .await
        .expect("roll back file to directory");
        assert!(Path::new("node").is_dir());
        assert_eq!(
            fs::read("node/child").expect("read restored child"),
            child_data
        );
    }

    #[test]
    fn guarded_reset_rejects_escaping_and_metadata_paths() {
        assert!(validate_guarded_relative_path(Path::new("src/lib.rs")).is_ok());
        assert!(validate_guarded_relative_path(Path::new("../outside")).is_err());
        assert!(validate_guarded_relative_path(Path::new("./alias")).is_err());
        assert!(validate_guarded_relative_path(Path::new(".libra/index")).is_err());
        assert!(validate_guarded_relative_path(Path::new("/absolute")).is_err());
    }

    #[test]
    fn test_reset_args_parse() {
        let args = ResetArgs::try_parse_from(["reset", "--hard", "HEAD~1"]).unwrap();
        assert!(args.hard);
        assert_eq!(args.target.as_deref(), Some("HEAD~1"));
    }

    /// Pin the `Display` format contract for static-message and
    /// `{0}`-prefixed variants of [`ResetError`]. These strings are
    /// used directly as the CliError message in the `From<ResetError>
    /// for CliError` mapping, so they form part of the human +
    /// --json error envelope contract.
    ///
    /// Source-chained / wrapper variants whose Display body forwards
    /// to upstream error strings (HeadRead, HeadCorrupt, ObjectLoad,
    /// IndexLoad, IndexSave, HeadUpdate, WorktreeRead, WorktreeRestore)
    /// are intentionally skipped — their `{0}` slot is owned by the
    /// wrapped error type.
    #[test]
    fn reset_error_display_pins_static_message_variants() {
        assert_eq!(ResetError::NotInRepo.to_string(), "not a libra repository");
        assert_eq!(
            ResetError::HeadUnborn.to_string(),
            "Cannot reset: HEAD is unborn and points to no commit.",
        );
        assert_eq!(
            ResetError::PathspecWithHard.to_string(),
            "Cannot do hard reset with paths.",
        );
        assert_eq!(
            ResetError::PathspecWithPreservingMode("merge").to_string(),
            "Cannot do merge reset with paths.",
        );
        assert_eq!(
            ResetError::LocalChangesWouldBeOverwritten {
                mode: "keep",
                path: "tracked.txt".to_string(),
            }
            .to_string(),
            "local changes to 'tracked.txt' would be overwritten by reset --keep",
        );
        // {0}-prefixed variants where the inner string IS the message.
        assert_eq!(
            ResetError::InvalidRevision("ambiguous revision 'a'".to_string()).to_string(),
            "ambiguous revision 'a'",
        );
        assert_eq!(
            ResetError::AmbiguousRevisionPath("HEAD".to_string()).to_string(),
            "ambiguous argument 'HEAD': both revision and filename",
        );
        assert_eq!(
            ResetError::RevisionRead("io error".to_string()).to_string(),
            "io error",
        );
        // {0}-suffixed variants where the prefix is the user message.
        assert_eq!(
            ResetError::InvalidPathspecEncoding("src/\\xff".to_string()).to_string(),
            "path contains invalid UTF-8: src/\\xff",
        );
        assert_eq!(
            ResetError::PathspecWithSoft.to_string(),
            "Cannot do soft reset with paths.",
        );
        assert_eq!(
            ResetError::PathspecNotMatched("src/missing.rs".to_string()).to_string(),
            "pathspec 'src/missing.rs' did not match any file(s) known to libra",
        );
        assert_eq!(
            ResetError::PathspecSourceConflict.to_string(),
            "'--pathspec-from-file' and pathspec arguments cannot be used together",
        );
        assert_eq!(
            ResetError::PathspecFileNulRequiresFromFile.to_string(),
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        );
        assert_eq!(
            ResetError::BadlyQuotedPathspec {
                reason: "unterminated quoted path".to_string(),
                line: "\"bad".to_string(),
            }
            .to_string(),
            "line is badly quoted in --pathspec-from-file: unterminated quoted path: \"bad",
        );
        assert_eq!(
            ResetError::EmptyPathspec.to_string(),
            "empty string is not a valid pathspec. please use . instead if you meant to match all paths",
        );
        assert_eq!(
            ResetError::PathspecOutsideWorkdir("../escape.txt".to_string()).to_string(),
            "pathspec '../escape.txt' is outside the repository working directory",
        );
        assert_eq!(
            ResetError::LockedCurrentBranch("traces".to_string()).to_string(),
            "refusing to reset locked current branch 'traces'",
        );
        assert_eq!(
            ResetError::WorkTreeRequired.to_string(),
            "this operation must be run in a work tree",
        );
        assert_eq!(
            ResetError::MixedInBare.to_string(),
            "mixed reset is not allowed in a bare repository",
        );
        assert_eq!(
            ResetError::InvalidCoreBare("maybe".to_string()).to_string(),
            "invalid core.bare value 'maybe': expected true/false/yes/no/on/off/1/0",
        );
        assert_eq!(
            ResetError::CoreBareRead("io failure".to_string()).to_string(),
            "cannot read core.bare to classify this repository: io failure",
        );
        assert_eq!(
            ResetError::MiddleOfMerge("soft").to_string(),
            "Cannot do a soft reset in the middle of a merge.",
        );
        assert_eq!(
            ResetError::MiddleOfMerge("keep").to_string(),
            "Cannot do a keep reset in the middle of a merge.",
        );
        // ObjectLoad — three structured fields.
        assert_eq!(
            ResetError::ObjectLoad {
                kind: "tree",
                object_id: "deadbeef".to_string(),
                detail: "object not found".to_string(),
            }
            .to_string(),
            "failed to load tree 'deadbeef': object not found",
        );
    }

    /// Pin the `stable_code()` mapping for every variant of
    /// [`ResetError`]. The [`StableErrorCode`] is what `--json`
    /// consumers branch on; ResetError has 21 variants spread across
    /// repo-state (RepoNotFound / RepoStateInvalid / RepoCorrupt),
    /// I/O (IoReadFailed / IoWriteFailed), and CLI input
    /// (CliInvalidArguments / CliInvalidTarget) buckets. A future
    /// refactor that flips even a single mapping silently changes
    /// client retry classification.
    ///
    /// The existing scattered per-variant tests (HeadUnborn,
    /// HeadRead, WorktreeRead, RevisionRead, RevisionCorrupt) keep
    /// their narrative role of documenting one mapping at a time;
    /// this single test owns the exhaustive surface contract so
    /// adding a new variant trips both this list and the
    /// `stable_code()` impl's exhaustive match.
    #[test]
    fn reset_error_stable_code_pins_each_variant() {
        assert_eq!(
            ResetError::NotInRepo.stable_code(),
            StableErrorCode::RepoNotFound,
        );
        assert_eq!(
            ResetError::InvalidRevision("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            ResetError::AmbiguousRevisionPath("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::HeadUnborn.stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            ResetError::HeadRead("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::HeadCorrupt("ignored".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            ResetError::ObjectLoad {
                kind: "tree",
                object_id: "ignored".to_string(),
                detail: "ignored".to_string(),
            }
            .stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            ResetError::IndexLoad("ignored".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            ResetError::IndexSave("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            ResetError::HeadUpdate("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            ResetError::WorktreeRead("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::WorktreeRestore("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            ResetError::RevisionRead("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::RevisionCorrupt("ignored".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            ResetError::InvalidPathspecEncoding("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::PathspecWithSoft.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::PathspecWithHard.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::PathspecWithPreservingMode("merge").stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::LocalChangesWouldBeOverwritten {
                mode: "keep",
                path: "ignored".to_string(),
            }
            .stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            ResetError::PathspecNotMatched("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            ResetError::PathspecSourceConflict.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::PathspecFileNulRequiresFromFile.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::BadlyQuotedPathspec {
                reason: "unterminated quoted path".to_string(),
                line: "\"bad".to_string(),
            }
            .stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::EmptyPathspec.stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            ResetError::PathspecOutsideWorkdir("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::PathspecFileRead {
                path: "ignored".to_string(),
                source: io::Error::new(io::ErrorKind::NotFound, "ignored"),
            }
            .stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::LockedTarget("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            ResetError::LockedCurrentBranch("ignored".to_string()).stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            ResetError::WorkTreeRequired.stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            ResetError::MixedInBare.stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            ResetError::InvalidCoreBare("ignored".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            ResetError::CoreBareRead("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            ResetError::MiddleOfMerge("soft").stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            ResetError::ConcurrentWorktreeChange {
                path: "f".to_string(),
                backup_path: "b".to_string(),
                detail: "d".to_string(),
            }
            .stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            ResetError::UnsupportedAtomicNoReplace("no renameat2".to_string()).stable_code(),
            StableErrorCode::Unsupported,
        );
        assert_eq!(
            ResetError::ExternalRefConflict("moved".to_string()).stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            ResetError::RecoveryCorrupt("bad json".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            ResetError::SymlinkIndexUnsupported.stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            ResetError::SymlinkIndexUnsupported.to_string(),
            "refusing to reset index: index is a symbolic link",
        );
        // Rollback delegates to its primary error's stable_code via
        // recursion; pinning the delegation surfaces a future change
        // that would (e.g.) shadow the primary code with the rollback
        // code instead.
        let rollback = ResetError::Rollback {
            primary: Box::new(ResetError::HeadUnborn),
            rollback: Box::new(ResetError::IndexSave("ignored".to_string())),
        };
        assert_eq!(rollback.stable_code(), StableErrorCode::RepoStateInvalid);
    }

    #[test]
    fn test_reset_mode_detection() {
        let args = ResetArgs::try_parse_from(["reset", "--soft"]).unwrap();
        assert!(args.soft);

        let args = ResetArgs::try_parse_from(["reset"]).unwrap();
        assert!(!args.soft && !args.hard && !args.merge && !args.keep);

        let args = ResetArgs::try_parse_from(["reset", "--merge"]).unwrap();
        assert!(args.merge);

        let args = ResetArgs::try_parse_from(["reset", "--keep"]).unwrap();
        assert!(args.keep);
    }

    #[test]
    fn test_reset_error_maps_unborn_head_as_repo_state() {
        let error = CliError::from(ResetError::HeadUnborn);
        assert_eq!(error.stable_code(), StableErrorCode::RepoStateInvalid);
    }

    #[test]
    fn test_reset_error_maps_head_read_failures_as_io_read() {
        let error = CliError::from(ResetError::HeadRead("database is locked".into()));
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_reset_error_maps_file_read_failures_as_io_read() {
        let error = CliError::from(ResetError::WorktreeRead(
            "failed to read file /tmp/repo/tracked.txt: Permission denied".into(),
        ));
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_reset_error_maps_revision_read_failures_as_io_read() {
        let error = CliError::from(ResetError::RevisionRead(
            "failed to resolve branch 'main': failed to query branch storage: database is locked"
                .into(),
        ));
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_reset_error_maps_revision_corruption_as_repo_corrupt() {
        let error = CliError::from(ResetError::RevisionCorrupt(
            "failed to resolve branch 'main': stored branch reference 'main' is corrupt: invalid hash"
                .into(),
        ));
        assert_eq!(error.stable_code(), StableErrorCode::RepoCorrupt);
    }

    #[test]
    fn hard_rollback_failure_returns_rollback_error() {
        let merged = merge_reset_failure(
            ResetError::WorktreeRestore("injected hard apply failure".into()),
            Err(ResetError::WorktreeRestore(
                "injected hard rollback failure".into(),
            )),
        );
        assert!(matches!(merged, ResetError::Rollback { .. }));
    }

    #[test]
    fn mixed_rollback_failure_returns_rollback_error() {
        let merged = merge_reset_failure(
            ResetError::WorktreeRestore("injected mixed apply failure".into()),
            Err(ResetError::WorktreeRestore(
                "injected mixed rollback failure".into(),
            )),
        );
        assert!(matches!(merged, ResetError::Rollback { .. }));
    }

    #[test]
    fn test_merge_reset_failure_preserves_primary_error_category() {
        let merged = merge_reset_failure(
            ResetError::ObjectLoad {
                kind: "tree",
                object_id: "deadbeef".into(),
                detail: "corrupt object".into(),
            },
            Err(ResetError::WorktreeRestore(
                "failed to restore working tree".into(),
            )),
        );

        assert!(matches!(merged, ResetError::Rollback { .. }));
        let cli_error = CliError::from(merged);
        assert_eq!(cli_error.stable_code(), StableErrorCode::RepoCorrupt);
        assert!(cli_error.message().contains("rollback failed"));
        assert!(
            cli_error
                .message()
                .contains("failed to restore working tree")
        );
    }

    async fn commit_all_for_reset_test(message: &str) -> ObjectHash {
        let add_args =
            crate::command::add::AddArgs::try_parse_from(["add", "-A"]).expect("parse add -A args");
        crate::command::add::execute_safe(add_args, &OutputConfig::default())
            .await
            .expect("stage test files");
        let commit_args = crate::command::commit::CommitArgs::try_parse_from([
            "commit",
            "-m",
            message,
            "--no-verify",
        ])
        .expect("parse commit args");
        crate::command::commit::execute_safe(commit_args, &OutputConfig::default())
            .await
            .expect("create test commit");
        Head::current_commit()
            .await
            .expect("HEAD should point to new commit")
    }

    async fn setup_reset_snapshot_test_repo(dir: &Path) -> crate::utils::test::ChangeDirGuard {
        let guard = crate::utils::test::ChangeDirGuard::new(dir);
        crate::utils::test::setup_with_new_libra_in(dir).await;
        crate::internal::config::ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");
        guard
    }

    fn assert_no_lingering_snapshot_dirs(repo_root: &Path) {
        let libra_dir = repo_root.join(".libra");
        let lingering: Vec<_> = fs::read_dir(&libra_dir)
            .expect("read .libra directory")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("reset-snapshot-"))
            })
            .collect();
        assert!(
            lingering.is_empty(),
            "expected reset snapshot temp dirs to be cleaned up on drop, found: {lingering:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_untracked_blocker_bytes() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("base.txt", b"base\n").expect("write base.txt");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("a_blocker.txt", b"target commit blocker bytes\n")
            .expect("write target a_blocker.txt");
        fs::write("z_conflict", b"target conflict file\n").expect("write target z_conflict");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");

        let untracked_bytes = b"untracked blocker original bytes\n".to_vec();
        fs::write("a_blocker.txt", &untracked_bytes).expect("write untracked blocker");
        fs::create_dir("z_conflict").expect("create conflicting directory");
        fs::write("z_conflict/keep.txt", b"keep\n").expect("write keep.txt inside z_conflict");
        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
        let reset_forward =
            ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
        let err = execute_safe(reset_forward, &OutputConfig::default()).await;
        assert!(
            err.is_err(),
            "expected reset --hard to fail on injected stat-refresh error and roll back"
        );

        assert_eq!(Head::current_commit().await, Some(commit1));
        assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
        assert_eq!(
            fs::read("a_blocker.txt").expect("read restored untracked blocker"),
            untracked_bytes
        );
        assert_eq!(
            fs::read("z_conflict/keep.txt").expect("read preserved z_conflict/keep.txt"),
            b"keep\n"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_untracked_blocker_symlink() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("base.txt", b"base\n").expect("write base.txt");
            let commit1 = commit_all_for_reset_test("commit 1").await;

            fs::write("a_blocker_link", b"target regular file content\n")
                .expect("write target a_blocker_link");
            fs::write("z_conflict", b"target conflict file\n").expect("write target z_conflict");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let reset_back =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            execute_safe(reset_back, &OutputConfig::default())
                .await
                .expect("reset back to commit1");

            let original_target = PathBuf::from("dangling/untracked-symlink-target");
            symlink(&original_target, "a_blocker_link").expect("create untracked blocker symlink");
            fs::create_dir("z_conflict").expect("create conflicting directory");
            fs::write("z_conflict/keep.txt", b"keep\n").expect("write keep.txt inside z_conflict");
            let pre_index = fs::read(path::index()).expect("read pre-mutation index");

            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on injected stat-refresh error and roll back"
            );

            assert_eq!(Head::current_commit().await, Some(commit1));
            assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
            let meta = fs::symlink_metadata("a_blocker_link")
                .expect("inspect restored untracked blocker symlink");
            assert!(
                meta.file_type().is_symlink(),
                "expected a_blocker_link to be restored as a symlink"
            );
            assert_eq!(
                fs::read_link("a_blocker_link").expect("read restored symlink target"),
                original_target
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_untracked_blocker_perms() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("base.txt", b"base\n").expect("write base.txt");
            let commit1 = commit_all_for_reset_test("commit 1").await;

            fs::write("a_blocker_perms.sh", b"target non-exec content\n")
                .expect("write target a_blocker_perms.sh");
            fs::write("z_conflict", b"target conflict file\n").expect("write target z_conflict");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let reset_back =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            execute_safe(reset_back, &OutputConfig::default())
                .await
                .expect("reset back to commit1");

            let original_bytes = b"#!/bin/sh\necho untracked\n".to_vec();
            fs::write("a_blocker_perms.sh", &original_bytes)
                .expect("write untracked blocker script");
            fs::set_permissions("a_blocker_perms.sh", fs::Permissions::from_mode(0o750))
                .expect("set untracked blocker permissions to 0o750");
            fs::create_dir("z_conflict").expect("create conflicting directory");
            fs::write("z_conflict/keep.txt", b"keep\n").expect("write keep.txt inside z_conflict");
            let pre_index = fs::read(path::index()).expect("read pre-mutation index");

            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on injected stat-refresh error and roll back"
            );

            assert_eq!(Head::current_commit().await, Some(commit1));
            assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
            assert_eq!(
                fs::read("a_blocker_perms.sh").expect("read restored blocker bytes"),
                original_bytes
            );
            let restored_mode = fs::symlink_metadata("a_blocker_perms.sh")
                .expect("inspect restored blocker perms")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                restored_mode, 0o750,
                "expected untracked blocker Unix perms 0o750 to be restored, got {restored_mode:o}"
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_removed_empty_dir_and_perms() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("base.txt", b"base\n").expect("write base.txt");
            fs::create_dir("tracked_dir").expect("create tracked_dir");
            fs::write("tracked_dir/old.txt", b"old tracked content\n")
                .expect("write tracked_dir/old.txt");
            let commit1 = commit_all_for_reset_test("commit 1").await;

            fs::remove_file("tracked_dir/old.txt").expect("remove tracked_dir/old.txt");
            fs::remove_dir("tracked_dir").expect("remove empty tracked_dir");
            fs::write("z_conflict", b"target conflict file\n").expect("write target z_conflict");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let reset_back =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            execute_safe(reset_back, &OutputConfig::default())
                .await
                .expect("reset back to commit1");

            // Customize Unix perms on tracked_dir (emptied by deletion of old.txt),
            // a standalone non-ignored empty dir, and a nested non-ignored empty dir.
            fs::set_permissions("tracked_dir", fs::Permissions::from_mode(0o750))
                .expect("set tracked_dir perms");
            fs::create_dir("empty_orphan").expect("create empty_orphan");
            fs::set_permissions("empty_orphan", fs::Permissions::from_mode(0o700))
                .expect("set empty_orphan perms");
            fs::create_dir_all("nested_empty/leaf").expect("create nested_empty/leaf");
            fs::set_permissions("nested_empty/leaf", fs::Permissions::from_mode(0o700))
                .expect("set nested_empty/leaf perms");
            fs::set_permissions("nested_empty", fs::Permissions::from_mode(0o751))
                .expect("set nested_empty perms");
            fs::write(".gitignore", b"ignored_empty/\n").expect("write .gitignore");
            fs::create_dir("ignored_empty").expect("create ignored_empty");
            fs::set_permissions("ignored_empty", fs::Permissions::from_mode(0o750))
                .expect("set ignored_empty perms");

            fs::create_dir("z_conflict").expect("create conflicting directory");
            fs::write("z_conflict/keep.txt", b"keep\n").expect("write keep.txt inside z_conflict");
            let pre_index = fs::read(path::index()).expect("read pre-mutation index");

            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on injected stat-refresh error and roll back"
            );

            assert_eq!(Head::current_commit().await, Some(commit1));
            assert_eq!(fs::read(path::index()).expect("read index"), pre_index);

            let tracked_dir_meta =
                fs::symlink_metadata("tracked_dir").expect("tracked_dir should be restored");
            assert!(tracked_dir_meta.is_dir());
            assert_eq!(tracked_dir_meta.permissions().mode() & 0o777, 0o750);
            assert_eq!(
                fs::read("tracked_dir/old.txt").expect("tracked_dir/old.txt should be restored"),
                b"old tracked content\n"
            );

            let orphan_meta =
                fs::symlink_metadata("empty_orphan").expect("empty_orphan should be restored");
            assert!(orphan_meta.is_dir());
            assert_eq!(orphan_meta.permissions().mode() & 0o777, 0o700);

            let nested_parent_meta =
                fs::symlink_metadata("nested_empty").expect("nested_empty should be restored");
            assert!(nested_parent_meta.is_dir());
            assert_eq!(nested_parent_meta.permissions().mode() & 0o777, 0o751);

            let nested_leaf_meta = fs::symlink_metadata("nested_empty/leaf")
                .expect("nested_empty/leaf should be restored");
            assert!(nested_leaf_meta.is_dir());
            assert_eq!(nested_leaf_meta.permissions().mode() & 0o777, 0o700);

            let ignored_meta =
                fs::symlink_metadata("ignored_empty").expect("ignored_empty should remain intact");
            assert!(ignored_meta.is_dir());
            assert_eq!(ignored_meta.permissions().mode() & 0o777, 0o750);

            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: caller tests hold #[serial_test::serial(cwd, env)].
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: caller tests hold #[serial_test::serial(cwd, env)].
            unsafe {
                match self.previous.take() {
                    Some(val) => std::env::set_var(self.key, val),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn merge_defers_index_save_until_after_refresh() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("file.txt", b"v2\n").expect("write v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");

        let pre_index = fs::read(path::index()).expect("read pre-mutation index");
        let head_state = Some(Head::current().await);
        let mut saw_post_worktree_check = false;

        let stats = perform_merge_reset_with_hook(
            commit2,
            commit1,
            head_state,
            &commit2.to_string(),
            || {
                saw_post_worktree_check = true;
                // Worktree has already been updated, but index.save() must still be deferred.
                assert_eq!(
                    fs::read("file.txt").expect("read updated file.txt during check"),
                    b"v2\n"
                );
                assert_eq!(
                    fs::read(path::index()).expect("read index during post-worktree check"),
                    pre_index,
                    "Merge must defer index.save() until after worktree/refresh checks complete"
                );
                Ok(())
            },
        )
        .await
        .expect("merge reset should succeed");

        assert!(saw_post_worktree_check);
        assert_eq!(stats.files_restored, 1);
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_ne!(
            fs::read(path::index()).expect("read post-merge index"),
            pre_index,
            "index.save() should persist updated index after checks complete"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn merge_snapshot_restores_same_content_different_perms() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("perms.txt", b"same-content-v1\n").expect("write v1");
            let commit1 = commit_all_for_reset_test("commit 1").await;

            fs::write("perms.txt", b"changed-content-v2\n").expect("write v2");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let reset_back =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            execute_safe(reset_back, &OutputConfig::default())
                .await
                .expect("reset back to commit1");

            // Same content and non-executable bit as commit1, but custom 0o600 permissions.
            fs::set_permissions("perms.txt", fs::Permissions::from_mode(0o600))
                .expect("set perms.txt to 0o600");
            let pre_index = fs::read(path::index()).expect("read pre-mutation index");
            let head_state = Some(Head::current().await);

            let err = perform_merge_reset_with_hook(
                commit2,
                commit1,
                head_state,
                &commit2.to_string(),
                || {
                    assert_eq!(
                        fs::read("perms.txt").expect("read overwritten file"),
                        b"changed-content-v2\n"
                    );
                    Err(ResetError::WorktreeRestore(
                        "injected merge failure after worktree write".to_string(),
                    ))
                },
            )
            .await
            .expect_err("injected merge failure should return error");
            assert!(matches!(err, ResetError::WorktreeRestore(_)));

            assert_eq!(Head::current_commit().await, Some(commit1));
            assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
            assert_eq!(
                fs::read("perms.txt").expect("read restored perms.txt"),
                b"same-content-v1\n"
            );
            let restored_mode = fs::symlink_metadata("perms.txt")
                .expect("inspect restored perms.txt")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                restored_mode, 0o600,
                "expected Merge rollback to restore exact 0o600 permissions, got {restored_mode:o}"
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn merge_snapshot_restores_symlink_target() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            let original_target = PathBuf::from("targets/first-link-target");
            symlink(&original_target, "link_entry").expect("create commit1 symlink");
            let commit1 = commit_all_for_reset_test("commit 1").await;

            fs::remove_file("link_entry").expect("remove old symlink");
            symlink("targets/second-link-target", "link_entry").expect("create commit2 symlink");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let reset_back =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            execute_safe(reset_back, &OutputConfig::default())
                .await
                .expect("reset back to commit1");

            let pre_index = fs::read(path::index()).expect("read pre-mutation index");
            let head_state = Some(Head::current().await);

            let err = perform_merge_reset_with_hook(
                commit2,
                commit1,
                head_state,
                &commit2.to_string(),
                || {
                    assert_eq!(
                        fs::read_link("link_entry").expect("read updated symlink during check"),
                        PathBuf::from("targets/second-link-target")
                    );
                    Err(ResetError::WorktreeRestore(
                        "injected merge failure after symlink update".to_string(),
                    ))
                },
            )
            .await
            .expect_err("injected merge failure should return error");
            assert!(matches!(err, ResetError::WorktreeRestore(_)));

            assert_eq!(Head::current_commit().await, Some(commit1));
            assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
            let meta =
                fs::symlink_metadata("link_entry").expect("inspect restored link_entry symlink");
            assert!(meta.file_type().is_symlink());
            assert_eq!(
                fs::read_link("link_entry").expect("read restored symlink target"),
                original_target
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn merge_rollback_failure_returns_rollback_error() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("file.txt", b"v2\n").expect("write v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_rollback = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_ROLLBACK", "merge");
        let _env_apply = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_AFTER_MERGE_WORKTREE", "1");

        let head_state = Some(Head::current().await);
        let err = perform_guarded_reset(
            commit2,
            commit1,
            head_state,
            ResetMode::Merge,
            &commit2.to_string(),
        )
        .await
        .expect_err("merge rollback failure should return ResetError::Rollback");

        assert!(
            matches!(err, ResetError::Rollback { .. }),
            "expected ResetError::Rollback, got {err:?}"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_restores_clean_materialized_lfs_file_losslessly() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write(".gitattributes", b"*.bin filter=lfs\n").expect("write .gitattributes");
        let materialized_v1 = b"\x00\x01materialized-lfs-payload-v1\xff\xfe\n".to_vec();
        fs::write("asset.bin", &materialized_v1).expect("write materialized LFS file v1");
        assert!(
            crate::utils::lfs::is_lfs_tracked(temp.path().join("asset.bin")),
            "asset.bin should be tracked by LFS"
        );
        let commit1 = commit_all_for_reset_test("commit 1 with lfs v1").await;

        let materialized_v2 = b"\x02\x03materialized-lfs-payload-v2\xaa\xbb\n".to_vec();
        fs::write("asset.bin", &materialized_v2).expect("write materialized LFS file v2");
        let commit2 = commit_all_for_reset_test("commit 2 with lfs v2").await;

        // Reset index and HEAD to commit1, then ensure worktree has the clean
        // materialized LFS bytes (not the raw LFS pointer text).
        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");
        fs::write("asset.bin", &materialized_v1).expect("materialize LFS bytes for commit1");

        // Sanity check: index stores the LFS pointer, not raw bytes.
        let idx = Index::load(path::index()).expect("load index");
        let entry = idx.get("asset.bin", 0).expect("asset.bin in index");
        let blob: git_internal::internal::object::blob::Blob =
            load_object(&entry.hash).expect("load LFS pointer blob");
        assert!(
            crate::utils::lfs::parse_pointer_data(&blob.data).is_some(),
            "index blob for asset.bin should be an LFS pointer"
        );

        let pre_index = fs::read(path::index()).expect("read pre-mutation index");
        let head_state = Some(Head::current().await);

        let err = perform_merge_reset_with_hook(
            commit2,
            commit1,
            head_state,
            &commit2.to_string(),
            || {
                // Worktree asset.bin was overwritten during merge apply before failure.
                assert_ne!(
                    fs::read("asset.bin").expect("read overwritten asset.bin"),
                    materialized_v1
                );
                Err(ResetError::WorktreeRestore(
                    "injected merge failure after LFS file overwrite".to_string(),
                ))
            },
        )
        .await
        .expect_err("injected merge failure should return error");
        assert!(matches!(err, ResetError::WorktreeRestore(_)));

        assert_eq!(Head::current_commit().await, Some(commit1));
        assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
        assert_eq!(
            fs::read("asset.bin").expect("read restored materialized LFS asset.bin"),
            materialized_v1,
            "clean materialized LFS file must restore original worktree bytes, not LFS pointer"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn validate_core_bare_preflight_rejects_invalid_and_read_failure() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        let hard_args = ResetArgs::try_parse_from(["reset", "--hard", "HEAD^"]).unwrap();
        let soft_args = ResetArgs::try_parse_from(["reset", "--soft", "HEAD^"]).unwrap();

        // Valid default repo passes preflight.
        assert!(validate_core_bare_preflight(&hard_args).await.is_ok());

        // Invalid core.bare fails closed with LBR-CLI-002 (exit 128) and exact ADR-RS-03 message.
        crate::internal::config::ConfigKv::set("core.bare", "maybe", false)
            .await
            .expect("set core.bare=maybe");
        let err = validate_core_bare_preflight(&hard_args)
            .await
            .expect_err("invalid core.bare must fail preflight");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(err.exit_code(), 128);
        assert_eq!(
            err.message(),
            "invalid core.bare value 'maybe': expected true/false/yes/no/on/off/1/0"
        );
        assert!(err.hints().is_empty());

        // `--soft` bypasses bare-repo classification.
        assert!(validate_core_bare_preflight(&soft_args).await.is_ok());

        // Reset core.bare=false and exercise read-failure injection.
        crate::internal::config::ConfigKv::set("core.bare", "false", false)
            .await
            .expect("set core.bare=false");
        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_CORE_BARE_READ", "1");
        let read_err = validate_core_bare_preflight(&hard_args)
            .await
            .expect_err("injected core.bare read failure must fail preflight");
        assert_eq!(read_err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(read_err.exit_code(), 128);
        assert_eq!(
            read_err.message(),
            "cannot read core.bare to classify this repository: test-injected core.bare read failure"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn keep_defers_index_save_until_after_refresh() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("file.txt", b"v2\n").expect("write v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");

        let pre_index = fs::read(path::index()).expect("read pre-mutation index");
        let head_state = Some(Head::current().await);
        let mut saw_post_worktree_check = false;

        let stats = perform_keep_reset_with_hook(
            commit2,
            commit1,
            head_state,
            &commit2.to_string(),
            || {
                saw_post_worktree_check = true;
                // Worktree has already been updated, but index.save() must still be deferred.
                assert_eq!(
                    fs::read("file.txt").expect("read updated file.txt during check"),
                    b"v2\n"
                );
                assert_eq!(
                    fs::read(path::index()).expect("read index during post-worktree check"),
                    pre_index,
                    "Keep must defer index.save() until after worktree/refresh checks complete"
                );
                Ok(())
            },
        )
        .await
        .expect("keep reset should succeed");

        assert!(saw_post_worktree_check);
        assert_eq!(stats.files_restored, 1);
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_ne!(
            fs::read(path::index()).expect("read post-keep index"),
            pre_index,
            "index.save() should persist updated index after checks complete"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn keep_rollback_failure_returns_rollback_error() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("file.txt", b"v2\n").expect("write v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let reset_back =
            ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        execute_safe(reset_back, &OutputConfig::default())
            .await
            .expect("reset back to commit1");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_rollback = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_ROLLBACK", "keep");
        let _env_apply = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_AFTER_KEEP_WORKTREE", "1");

        let head_state = Some(Head::current().await);
        let err = perform_guarded_reset(
            commit2,
            commit1,
            head_state,
            ResetMode::Keep,
            &commit2.to_string(),
        )
        .await
        .expect_err("keep rollback failure should return ResetError::Rollback");

        assert!(
            matches!(err, ResetError::Rollback { .. }),
            "expected ResetError::Rollback, got {err:?}"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[test]
    fn rs06_refresh_default_is_true() {
        let args = ResetArgs::try_parse_from(["reset"]).unwrap();
        assert!(args.refresh());
    }

    #[test]
    fn rs06_refresh_last_no_refresh_wins() {
        let args = ResetArgs::try_parse_from(["reset", "--refresh", "--no-refresh"]).unwrap();
        assert!(!args.refresh());
    }

    #[test]
    fn rs06_refresh_last_refresh_wins() {
        let args = ResetArgs::try_parse_from(["reset", "--no-refresh", "--refresh"]).unwrap();
        assert!(args.refresh());
    }

    // -----------------------------------------------------------------------
    // I660-16: streaming `0o700` worktree snapshot (no artificial truncation)
    // -----------------------------------------------------------------------

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_streams_large_file_without_cap() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("large.bin", b"initial\n").expect("write initial large.bin");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        // Dirty large file well above multiple 64 KiB stream chunks (4 MiB + 777 bytes).
        let large_len = 4 * 1024 * 1024 + 777;
        let large_bytes: Vec<u8> = (0..large_len).map(|i| ((i * 31) & 0xff) as u8).collect();
        fs::write("large.bin", &large_bytes).expect("write dirty large.bin");

        let tracked = tracked_paths_for_hard_reset(&commit1).expect("tracked paths");
        let snapshot =
            HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture large file");
        assert_eq!(snapshot.copied_bytes, large_len as u64);

        let entry = snapshot
            .entries
            .iter()
            .find(|e| e.path == Path::new("large.bin"))
            .expect("large.bin captured");
        let backup_path = match &entry.kind {
            StreamingWorktreeEntryKind::File { backup_path, .. } => backup_path.clone(),
            other => panic!("expected streamed backup file for dirty large.bin, got {other:?}"),
        };
        assert_eq!(
            fs::metadata(&backup_path).expect("stat backup file").len(),
            large_len as u64
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&backup_path)
                .expect("stat backup file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "backup temp file must be 0o600");
        }

        // Mutate worktree and verify lossless streaming restore.
        fs::write("large.bin", b"overwritten\n").expect("overwrite large.bin");
        snapshot.restore().expect("restore large.bin");
        assert_eq!(
            fs::read("large.bin").expect("read restored large.bin"),
            large_bytes
        );

        drop(snapshot);
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_streams_aggregate_without_cap() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        let file_count = 6usize;
        let per_file_len = 1024 * 1024 + 513;
        for i in 0..file_count {
            fs::write(format!("part_{i}.bin"), format!("base-{i}\n")).expect("write base");
        }
        let commit1 = commit_all_for_reset_test("commit 1").await;

        let mut expected = Vec::with_capacity(file_count);
        for i in 0..file_count {
            let bytes: Vec<u8> = (0..per_file_len)
                .map(|j| (((j + i * 17) * 13) & 0xff) as u8)
                .collect();
            fs::write(format!("part_{i}.bin"), &bytes).expect("write dirty part");
            expected.push(bytes);
        }

        let tracked = tracked_paths_for_hard_reset(&commit1).expect("tracked paths");
        let snapshot =
            HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture aggregate files");
        assert_eq!(snapshot.copied_bytes, (file_count * per_file_len) as u64);

        for i in 0..file_count {
            fs::write(format!("part_{i}.bin"), b"clobbered").expect("clobber part");
        }
        snapshot.restore().expect("restore aggregate files");
        for (i, bytes) in expected.iter().enumerate() {
            assert_eq!(
                fs::read(format!("part_{i}.bin")).expect("read restored part"),
                *bytes
            );
        }

        drop(snapshot);
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_buffer_stays_bounded() {
        const {
            assert!(
                SNAPSHOT_STREAM_BUF_SIZE <= 64 * 1024,
                "streaming buffer must stay O(1) bounded (<= 64 KiB)"
            );
        }
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("chunked.bin", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        let size = SNAPSHOT_STREAM_BUF_SIZE * 16 + 12345;
        let payload = vec![0x5au8; size];
        fs::write("chunked.bin", &payload).expect("write multi-chunk dirty file");

        let tracked = tracked_paths_for_hard_reset(&commit1).expect("tracked paths");
        let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
        assert!(snapshot.max_chunk_bytes > 0);
        assert!(
            snapshot.max_chunk_bytes <= SNAPSHOT_STREAM_BUF_SIZE,
            "max chunk {} exceeded bounded buffer {}",
            snapshot.max_chunk_bytes,
            SNAPSHOT_STREAM_BUF_SIZE
        );
        assert_eq!(snapshot.copied_bytes, size as u64);

        drop(snapshot);
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_reuses_oid_only_when_bytes_match() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write(".gitattributes", b"*.lfs filter=lfs\n*.flt filter=custom\n")
            .expect("write .gitattributes");
        fs::write("clean.txt", b"clean blob bytes\n").expect("write clean.txt");
        fs::write("dirty.txt", b"original dirty bytes\n").expect("write dirty.txt");
        fs::write("filtered.flt", b"filtered bytes\n").expect("write filtered.flt");
        let lfs_bytes = b"materialized-lfs-payload-0123456789\n".to_vec();
        fs::write("asset.lfs", &lfs_bytes).expect("write asset.lfs");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        // Re-materialize asset.lfs raw bytes, modify dirty.txt, and add an untracked file.
        fs::write("asset.lfs", &lfs_bytes).expect("materialize lfs bytes");
        fs::write("dirty.txt", b"modified dirty bytes\n").expect("modify dirty.txt");
        fs::write("untracked.txt", b"untracked bytes\n").expect("write untracked.txt");

        let mut paths = BTreeSet::new();
        for name in [
            "clean.txt",
            "dirty.txt",
            "asset.lfs",
            "filtered.flt",
            "untracked.txt",
        ] {
            paths.insert(PathBuf::from(name));
        }
        let target_set: HashSet<PathBuf> = paths.iter().cloned().collect();
        let snapshot =
            HardWorktreeSnapshot::capture_path_sets(paths, &target_set).expect("capture");

        let kind_of = |name: &str| {
            &snapshot
                .entries
                .iter()
                .find(|e| e.path == Path::new(name))
                .expect("entry present")
                .kind
        };

        assert!(
            matches!(
                kind_of("clean.txt"),
                StreamingWorktreeEntryKind::ObjectBlob { .. }
            ),
            "clean non-LFS/non-filtered file must reuse object-store OID"
        );
        assert!(
            matches!(
                kind_of("dirty.txt"),
                StreamingWorktreeEntryKind::File { .. }
            ),
            "dirty file must stream to backup file instead of reusing OID"
        );
        assert!(
            matches!(
                kind_of("asset.lfs"),
                StreamingWorktreeEntryKind::File { .. }
            ),
            "LFS-tracked file must stream to backup file instead of reusing OID"
        );
        assert!(
            matches!(
                kind_of("filtered.flt"),
                StreamingWorktreeEntryKind::File { .. }
            ),
            "filter-attributed file must stream to backup file instead of reusing OID"
        );
        assert!(
            matches!(
                kind_of("untracked.txt"),
                StreamingWorktreeEntryKind::File { .. }
            ),
            "untracked file must stream to backup file instead of reusing OID"
        );

        // Overwrite all files and confirm restore reproduces exact original bytes.
        for name in [
            "clean.txt",
            "dirty.txt",
            "asset.lfs",
            "filtered.flt",
            "untracked.txt",
        ] {
            fs::write(name, b"clobbered\n").expect("clobber");
        }
        snapshot.restore().expect("restore all entries");
        assert_eq!(fs::read("clean.txt").unwrap(), b"clean blob bytes\n");
        assert_eq!(fs::read("dirty.txt").unwrap(), b"modified dirty bytes\n");
        assert_eq!(fs::read("asset.lfs").unwrap(), lfs_bytes);
        assert_eq!(fs::read("filtered.flt").unwrap(), b"filtered bytes\n");
        assert_eq!(fs::read("untracked.txt").unwrap(), b"untracked bytes\n");

        let _ = commit1;
        drop(snapshot);
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_ignores_artificial_byte_cap() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        // Even if LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES is set without LIBRA_TEST,
        // production must impose no artificial truncation cap.
        let prev_libra_test = std::env::var_os("LIBRA_TEST");
        // SAFETY: serialized via #[serial_test::serial(cwd, env)].
        unsafe {
            std::env::remove_var("LIBRA_TEST");
        }
        let _env_max = ScopedEnvVar::set("LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES", "16");
        assert!(
            snapshot_quota_max_bytes().is_none(),
            "production must not enforce any artificial snapshot byte cap"
        );

        fs::write("big.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        let dirty = vec![b'x'; 256 * 1024];
        fs::write("big.txt", &dirty).expect("write 256 KiB dirty file");

        let tracked = tracked_paths_for_hard_reset(&commit1).expect("tracked paths");
        let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked)
            .expect("snapshot must succeed without artificial byte cap");
        assert_eq!(snapshot.copied_bytes, dirty.len() as u64);

        drop(snapshot);
        drop(_env_max);
        if let Some(prev) = prev_libra_test {
            // SAFETY: serialized via #[serial_test::serial(cwd, env)].
            unsafe {
                std::env::set_var("LIBRA_TEST", prev);
            }
        }
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_io_failure_aborts_before_mutation() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("a.txt", b"commit1\n").expect("write commit1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("a.txt", b"commit2\n").expect("write commit2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let dirty_bytes = vec![b'D'; 8192];
        fs::write("a.txt", &dirty_bytes).expect("write dirty a.txt");
        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_quota = ScopedEnvVar::set("LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES", "1024");

        // Direct streaming snapshot capture aborts with quota error and cleans temp dir.
        let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked");
        let cap_err = HardWorktreeSnapshot::capture(&commit1, &tracked)
            .expect_err("capture must fail when quota exceeded");
        assert!(matches!(cap_err, ResetError::WorktreeRestore(_)));
        assert_no_lingering_snapshot_dirs(temp.path());

        // Full reset --hard aborts before mutating HEAD, index, or worktree.
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let err = execute_safe(args, &OutputConfig::default())
            .await
            .expect_err("reset --hard must abort before mutation on quota error");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_eq!(fs::read(path::index()).expect("read index"), pre_index);
        assert_eq!(fs::read("a.txt").expect("read a.txt"), dirty_bytes);
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_drop_guard_cleans_temp_dir() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("f.txt", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("f.txt", b"dirty-v2\n").expect("write dirty");

        let tracked = tracked_paths_for_hard_reset(&commit1).expect("tracked");
        let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
        let dir_path = snapshot.temp_dir.path().to_path_buf();
        assert!(dir_path.is_dir(), "snapshot temp dir must exist while live");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dir_path)
                .expect("stat snapshot dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "snapshot temp dir must have 0o700 permissions");
        }

        drop(snapshot);
        assert!(
            !dir_path.exists(),
            "Drop guard must remove snapshot temp dir"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    // -----------------------------------------------------------------------
    // I660-08: mixed/hard pre-mutation snapshot rollback unit tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn mixed_snapshot_restores_pre_mutation_index_bytes() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"commit1\n").expect("write commit1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("file.txt", b"commit2\n").expect("write commit2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        // Stage a distinct change so pre-mutation index differs from both commits.
        fs::write("file.txt", b"staged-before-mixed-rollback\n").expect("write staged");
        let add_args = crate::command::add::AddArgs::try_parse_from(["add", "file.txt"]).unwrap();
        crate::command::add::execute_safe(add_args, &OutputConfig::default())
            .await
            .expect("stage file.txt");
        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
        let args = ResetArgs::try_parse_from(["reset", "--mixed", &commit1.to_string()]).unwrap();
        let err = execute_safe(args, &OutputConfig::default()).await;
        assert!(err.is_err(), "reset --mixed must fail on injected error");
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_eq!(
            fs::read(path::index()).expect("read index after rollback"),
            pre_index,
            "mixed rollback must preserve/restore exact pre-mutation index bytes"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_pre_mutation_index_bytes() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"commit1\n").expect("write commit1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("file.txt", b"commit2\n").expect("write commit2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        // Stage a distinct change so pre-mutation index differs from both commits.
        fs::write("file.txt", b"staged-before-hard-rollback\n").expect("write staged");
        let add_args = crate::command::add::AddArgs::try_parse_from(["add", "file.txt"]).unwrap();
        crate::command::add::execute_safe(add_args, &OutputConfig::default())
            .await
            .expect("stage file.txt");
        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let err = execute_safe(args, &OutputConfig::default()).await;
        assert!(err.is_err(), "reset --hard must fail on injected error");
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_eq!(
            fs::read(path::index()).expect("read index after rollback"),
            pre_index,
            "hard rollback must restore exact pre-mutation index bytes"
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_dirty_file_bytes() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("file.txt", b"commit1\n").expect("write commit1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("file.txt", b"commit2\n").expect("write commit2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let dirty = b"dirty-worktree-bytes-distinct-from-both-commits\n".to_vec();
        fs::write("file.txt", &dirty).expect("write dirty bytes");

        // Verify HardWorktreeSnapshot restore directly AND full reset --hard failure rollback.
        let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked");
        let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
        fs::write("file.txt", b"mutated-during-reset\n").expect("mutate");
        snapshot.restore().expect("restore dirty bytes");
        assert_eq!(fs::read("file.txt").unwrap(), dirty);
        drop(snapshot);

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let err = execute_safe(args, &OutputConfig::default()).await;
        assert!(err.is_err(), "reset --hard must fail on injected error");
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_eq!(
            fs::read("file.txt").expect("read restored dirty file"),
            dirty
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_unix_permissions() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("script.sh", b"echo v1\n").expect("write v1");
            let commit1 = commit_all_for_reset_test("commit 1").await;
            fs::write("script.sh", b"echo v2\n").expect("write v2");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let dirty = b"#!/bin/sh\necho dirty\n".to_vec();
            fs::write("script.sh", &dirty).expect("write dirty script");
            fs::set_permissions("script.sh", fs::Permissions::from_mode(0o750))
                .expect("set mode 0o750");

            // Verify HardWorktreeSnapshot restores exact Unix mode.
            let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked");
            let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
            fs::write("script.sh", b"overwritten\n").expect("overwrite");
            fs::set_permissions("script.sh", fs::Permissions::from_mode(0o644))
                .expect("set mode 0o644");
            snapshot.restore().expect("restore permissions");
            assert_eq!(
                fs::symlink_metadata("script.sh")
                    .expect("stat restored")
                    .permissions()
                    .mode()
                    & 0o777,
                0o750
            );
            drop(snapshot);

            // Verify full reset --hard failure rollback also restores exact 0o750 mode.
            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
            let args =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            let err = execute_safe(args, &OutputConfig::default()).await;
            assert!(err.is_err(), "reset --hard must fail on injected error");
            assert_eq!(Head::current_commit().await, Some(commit2));
            assert_eq!(fs::read("script.sh").unwrap(), dirty);
            assert_eq!(
                fs::symlink_metadata("script.sh")
                    .expect("stat rolled back script.sh")
                    .permissions()
                    .mode()
                    & 0o777,
                0o750
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn hard_snapshot_restores_symlink_target() {
        #[cfg(not(unix))]
        {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp = tempfile::tempdir().expect("create temp repo");
            let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

            fs::write("entry", b"commit1-regular\n").expect("write commit1");
            let commit1 = commit_all_for_reset_test("commit 1").await;
            fs::write("entry", b"commit2-regular\n").expect("write commit2");
            let commit2 = commit_all_for_reset_test("commit 2").await;

            let custom_target = PathBuf::from("custom/dirty-symlink-target");
            fs::remove_file("entry").expect("remove regular entry");
            symlink(&custom_target, "entry").expect("create dirty symlink");

            // Verify HardWorktreeSnapshot restores exact symlink target.
            let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked");
            let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
            fs::remove_file("entry").expect("remove symlink");
            fs::write("entry", b"replaced-with-regular\n").expect("write regular");
            snapshot.restore().expect("restore symlink");
            assert!(
                fs::symlink_metadata("entry")
                    .expect("stat restored")
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link("entry").expect("readlink restored"),
                custom_target
            );
            drop(snapshot);

            // Verify full reset --hard failure rollback also restores exact symlink target.
            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
            let args =
                ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
            let err = execute_safe(args, &OutputConfig::default()).await;
            assert!(err.is_err(), "reset --hard must fail on injected error");
            assert_eq!(Head::current_commit().await, Some(commit2));
            assert!(
                fs::symlink_metadata("entry")
                    .expect("stat rolled back entry")
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link("entry").expect("readlink rolled back"),
                custom_target
            );
            assert_no_lingering_snapshot_dirs(temp.path());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn reset_hard_rejects_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, time::Duration};

        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("pipe.txt", b"commit1\n").expect("write commit1");
        let commit1 = commit_all_for_reset_test("commit 1").await;
        fs::write("pipe.txt", b"commit2\n").expect("write commit2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        fs::remove_file("pipe.txt").expect("remove tracked regular file");
        let fifo_path = temp.path().join("pipe.txt");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).expect("valid CString path");
        // SAFETY: `c_path` is a valid NUL-terminated path and `mkfifo` creates a FIFO node.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        // Verify HardWorktreeSnapshot::capture itself rejects the FIFO without blocking.
        let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked paths");
        let snap_err = HardWorktreeSnapshot::capture(&commit1, &tracked)
            .expect_err("HardWorktreeSnapshot::capture must reject a FIFO without blocking");
        assert!(matches!(snap_err, ResetError::WorktreeRead(_)));

        // Verify full `reset --hard` rejects the FIFO without blocking or mutating HEAD/index.
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let timed = tokio::time::timeout(
            Duration::from_secs(5),
            execute_safe(args, &OutputConfig::default()),
        )
        .await
        .expect("reset --hard must not block indefinitely on a FIFO at a tracked path");

        let err = timed.expect_err("reset --hard must fail closed on a FIFO at a tracked path");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(
            Head::current_commit().await,
            Some(commit2),
            "HEAD must remain unchanged when FIFO rejection aborts reset"
        );
        assert_eq!(
            fs::read(path::index()).expect("read index after FIFO rejection"),
            pre_index,
            "index must remain unchanged when FIFO rejection aborts reset"
        );
        assert!(
            !fs::symlink_metadata(&fifo_path)
                .expect("FIFO must remain intact")
                .is_file()
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn snapshot_rollback_streams_large_loose_blob_without_full_buffer() {
        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("large_clean.bin", b"v1\n").expect("write v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        // Clean tracked file > MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES (2 MiB + 333 bytes).
        let large_len = 2 * 1024 * 1024 + 333;
        let large_bytes: Vec<u8> = (0..large_len)
            .map(|i| ((i * 29 + 7) & 0xff) as u8)
            .collect();
        fs::write("large_clean.bin", &large_bytes).expect("write large_clean.bin");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let tracked = tracked_paths_for_hard_reset(&commit2).expect("tracked paths");
        let snapshot = HardWorktreeSnapshot::capture(&commit1, &tracked).expect("capture");
        assert_eq!(
            snapshot.copied_bytes, 0,
            "clean loose blob should reuse OID without copying to snapshot temp dir"
        );
        let entry = snapshot
            .entries
            .iter()
            .find(|e| e.path == Path::new("large_clean.bin"))
            .expect("large_clean.bin captured");
        let oid = match &entry.kind {
            StreamingWorktreeEntryKind::ObjectBlob { oid, .. } => *oid,
            other => panic!("expected ObjectBlob for clean loose large file, got {other:?}"),
        };

        // Verify direct streaming restore uses bounded chunks <= SNAPSHOT_STREAM_BUF_SIZE.
        let mut streamed_out = Vec::new();
        let path_used =
            restore_object_blob_to_writer(&oid, &mut streamed_out, Path::new("large_clean.bin"))
                .expect("stream restore loose blob");
        match path_used {
            BlobRestorePath::StreamedLoose { max_chunk_bytes } => {
                assert!(max_chunk_bytes > 0);
                assert!(
                    max_chunk_bytes <= SNAPSHOT_STREAM_BUF_SIZE,
                    "rollback chunk {max_chunk_bytes} exceeded bounded buffer {SNAPSHOT_STREAM_BUF_SIZE}"
                );
            }
            BlobRestorePath::BoundedInMemory => {
                panic!("expected StreamedLoose rollback path for loose blob");
            }
        }
        assert_eq!(streamed_out, large_bytes);

        // Verify snapshot.restore() restores exact bytes after worktree mutation.
        fs::write("large_clean.bin", b"clobbered\n").expect("clobber large_clean.bin");
        snapshot.restore().expect("restore large loose blob");
        assert_eq!(
            fs::read("large_clean.bin").expect("read restored large_clean.bin"),
            large_bytes
        );
        drop(snapshot);

        // Verify full reset --hard failure rollback restores the clean 2 MiB file.
        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let err = execute_safe(args, &OutputConfig::default()).await;
        assert!(err.is_err(), "reset --hard must fail on injected error");
        assert_eq!(Head::current_commit().await, Some(commit2));
        assert_eq!(
            fs::read("large_clean.bin").expect("read rolled-back large_clean.bin"),
            large_bytes
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    #[test]
    fn snapshot_large_non_loose_blob_falls_back_to_disk_backup() {
        assert!(can_reuse_object_blob_for_rollback(
            MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES * 8,
            true
        ));
        assert!(can_reuse_object_blob_for_rollback(
            MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES,
            false
        ));
        assert!(!can_reuse_object_blob_for_rollback(
            MAX_IN_MEMORY_ROLLBACK_BLOB_BYTES + 1,
            false
        ));
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn stream_restore_loose_blob_verifies_blake3_hash() {
        use flate2::{Compression, write::ZlibEncoder};
        use git_internal::{
            hash::{HashKind, set_hash_kind_for_test},
            internal::object::types::ObjectType,
        };

        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;
        let _hash_kind = set_hash_kind_for_test(HashKind::Blake3);

        let valid_payload = b"valid blake3 rollback blob payload\n";
        let expected_oid = ObjectHash::from_type_and_data(ObjectType::Blob, valid_payload);
        assert_eq!(expected_oid.kind(), HashKind::Blake3);

        let loose_path = loose_object_path(&expected_oid).expect("blake3 loose object path");
        fs::create_dir_all(loose_path.parent().expect("loose shard dir"))
            .expect("create loose shard dir");

        let write_loose = |payload: &[u8]| {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder
                .write_all(format!("blob {}\0", payload.len()).as_bytes())
                .expect("write loose header");
            encoder.write_all(payload).expect("write loose payload");
            let compressed = encoder.finish().expect("finish zlib stream");
            fs::write(&loose_path, compressed).expect("write loose blob file");
        };

        // Valid BLAKE3 loose blob verifies and restores exact bytes.
        write_loose(valid_payload);
        let mut out = Vec::new();
        let max_chunk = stream_restore_loose_blob(&expected_oid, &mut out, Path::new("data.bin"))
            .expect("valid blake3 loose blob should verify and stream")
            .expect("loose blob should be found");
        assert!(max_chunk > 0);
        assert_eq!(out, valid_payload);

        // Corrupted BLAKE3 loose blob with valid header and exact same size but
        // wrong payload bytes must fail hash verification.
        let mut corrupted_payload = valid_payload.to_vec();
        corrupted_payload[0] ^= 0xff;
        assert_eq!(corrupted_payload.len(), valid_payload.len());
        write_loose(&corrupted_payload);

        let mut corrupt_out = Vec::new();
        let err = stream_restore_loose_blob(&expected_oid, &mut corrupt_out, Path::new("data.bin"))
            .expect_err("corrupted blake3 loose blob must fail hash verification");
        match err {
            ResetError::WorktreeRestore(msg) => {
                assert!(
                    msg.contains("hash mismatch"),
                    "expected hash mismatch error, got: {msg}"
                );
            }
            other => panic!("expected WorktreeRestore hash mismatch error, got: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn reset_hard_rejects_lfs_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, time::Duration};

        let temp = tempfile::tempdir().expect("create temp repo");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write(".gitattributes", b"*.bin filter=lfs\n").expect("write .gitattributes");
        let payload_v1 = b"\x00\x01lfs-fifo-payload-v1\xff\xfe\n";
        let payload_v2 = b"\x02\x03lfs-fifo-payload-v2\xaa\xbb\n";
        fs::write("asset.bin", payload_v1).expect("write asset.bin v1");
        let asset_path = temp.path().join("asset.bin");
        assert!(
            crate::utils::lfs::is_lfs_tracked(&asset_path),
            "asset.bin must be LFS-tracked"
        );
        let commit1 = commit_all_for_reset_test("commit 1 lfs").await;

        fs::write("asset.bin", payload_v2).expect("write asset.bin v2");
        let commit2 = commit_all_for_reset_test("commit 2 lfs").await;

        let commit1_tree: Tree = load_object(&load_object::<Commit>(&commit1).unwrap().tree_id)
            .expect("load commit1 tree");
        let asset_blob_id = commit1_tree
            .tree_items
            .iter()
            .find(|item| item.name == "asset.bin")
            .expect("asset.bin in commit1 tree")
            .id;
        let pointer_blob: git_internal::internal::object::blob::Blob =
            load_object(&asset_blob_id).expect("load commit1 asset.bin pointer blob");
        assert!(
            crate::utils::lfs::parse_pointer_data(&pointer_blob.data).is_some(),
            "stored blob for asset.bin must be an LFS pointer"
        );

        // Sanity-check descriptor-based LFS matching on regular files before swapping to FIFO.
        fs::write(&asset_path, payload_v1).expect("write smudged v1");
        assert!(
            worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data, false)
                .expect("smudged v1 matches pointer")
        );
        fs::write(&asset_path, &pointer_blob.data).expect("write literal pointer v1");
        assert!(
            worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data, false)
                .expect("literal pointer matches pointer")
        );
        fs::write(&asset_path, payload_v2).expect("restore v2");
        assert!(
            !worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data, false)
                .expect("smudged v2 differs from v1 pointer")
        );

        // Replace the LFS-tracked file with a real FIFO (no writer).
        fs::remove_file(&asset_path).expect("remove tracked LFS regular file");
        let c_path = CString::new(asset_path.as_os_str().as_bytes()).expect("valid CString path");
        // SAFETY: `c_path` is a valid NUL-terminated path and `mkfifo` creates a FIFO node.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let pre_index = fs::read(path::index()).expect("read pre-mutation index");

        // Direct `worktree_entry_matches` check must reject the LFS FIFO without blocking.
        let match_err =
            worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data, false)
                .expect_err(
                    "worktree_entry_matches must reject an LFS-tracked FIFO without blocking",
                );
        assert!(matches!(match_err, ResetError::WorktreeRead(_)));

        // Full `reset --hard` must fail closed in <1s without blocking or mutating HEAD/index.
        let args = ResetArgs::try_parse_from(["reset", "--hard", &commit1.to_string()]).unwrap();
        let timed = tokio::time::timeout(
            Duration::from_secs(1),
            execute_safe(args, &OutputConfig::default()),
        )
        .await
        .expect("reset --hard must reject an LFS-tracked FIFO in <1s without blocking");

        let err = timed.expect_err("reset --hard must fail closed on an LFS-tracked FIFO");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(
            Head::current_commit().await,
            Some(commit2),
            "HEAD must remain unchanged when LFS FIFO rejection aborts reset"
        );
        assert_eq!(
            fs::read(path::index()).expect("read index after LFS FIFO rejection"),
            pre_index,
            "index must remain unchanged when LFS FIFO rejection aborts reset"
        );
        assert!(
            !fs::symlink_metadata(&asset_path)
                .expect("FIFO must remain intact")
                .is_file()
        );
        assert_no_lingering_snapshot_dirs(temp.path());
    }

    /// Wave AB Codex Round 4 P2: hard-reset rollback must remove only empty
    /// parent directories that Phase 3 actually created, preserving any
    /// pre-existing empty directory.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn reset_rollback_preserves_preexisting_empty_dir_and_prunes_created_dirs() {
        use crate::internal::worktree_io::recovery::{
            IndexBackupRecord, ResetRecoveryManifest, ResetRecoveryPhase, ResetResourceRecord,
            ResourceRecoveryOutcome,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        let workdir = temp.path().to_path_buf();
        let gitdir = workdir.join(".libra");

        // Store a blob in object storage for `install_target_entry_noreplace`.
        let blob = Blob::from_content("installed-by-reset\n");
        let blob_oid = blob.id;
        crate::command::save_object(&blob, &blob_oid).expect("save test blob");

        // Pre-existing empty directory that MUST survive rollback.
        let pre_empty = workdir.join("pre_empty");
        fs::create_dir(&pre_empty).expect("create pre_empty");

        let mut manifest = ResetRecoveryManifest {
            version: crate::internal::worktree_io::recovery::RESET_RECOVERY_MANIFEST_VERSION,
            op_uuid: "test-rollback-preexisting-empty-dir".to_string(),
            outer_op_id: None,
            workspace_id: "ws-test".to_string(),
            phase: ResetRecoveryPhase::BackedUp,
            external_ref_conflict: false,
            ref_kind: "branch".to_string(),
            branch_name: Some("main".to_string()),
            old_oid: "0".repeat(40),
            target_oid: "0".repeat(40),
            target_ref_str: "HEAD".to_string(),
            index_backup: IndexBackupRecord {
                existed: false,
                backup_rel_path: None,
                pre_identity: None,
                post_identity: None,
            },
            resources: vec![
                ResetResourceRecord {
                    path: "pre_empty/installed.txt".to_string(),
                    backup_rel_path: None,
                    pre_existed: false,
                    pre_identity: None,
                    target_blob_oid: Some(blob_oid.to_string()),
                    target_mode: Some(0o100644),
                    installed_identity: None,
                    created_parent_dirs: Vec::new(),
                    outcome: ResourceRecoveryOutcome::BackedUp,
                    conflict_detail: None,
                },
                ResetResourceRecord {
                    path: "fresh/sub/installed.txt".to_string(),
                    backup_rel_path: None,
                    pre_existed: false,
                    pre_identity: None,
                    target_blob_oid: Some(blob_oid.to_string()),
                    target_mode: Some(0o100644),
                    installed_identity: None,
                    created_parent_dirs: Vec::new(),
                    outcome: ResourceRecoveryOutcome::BackedUp,
                    conflict_detail: None,
                },
            ],
            removed_empty_dirs: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        for res in &mut manifest.resources {
            let rel = PathBuf::from(&res.path);
            let full = workdir.join(&rel);
            install_target_entry_noreplace(
                &workdir,
                &full,
                &rel,
                &blob_oid,
                0o100644,
                crate::internal::config::default_core_symlinks(),
                &mut res.created_parent_dirs,
            )
            .await
            .expect("install target entry");
            res.installed_identity =
                crate::internal::worktree_io::recovery::capture_physical_identity(&workdir, &rel)
                    .expect("capture installed identity");
            res.outcome = ResourceRecoveryOutcome::Installed;
        }

        assert!(
            manifest.resources[0].created_parent_dirs.is_empty(),
            "pre_empty already existed so created_parent_dirs must be empty"
        );
        assert_eq!(
            manifest.resources[1].created_parent_dirs,
            vec!["fresh".to_string(), "fresh/sub".to_string()],
            "fresh/sub was newly created and must be tracked"
        );

        rollback_hard_reset_from_manifest(&workdir, &gitdir, &mut manifest)
            .expect("rollback succeeds");

        assert!(
            !workdir.join("pre_empty/installed.txt").exists(),
            "installed file in pre_empty must be removed on rollback"
        );
        assert!(
            pre_empty.is_dir(),
            "pre-existing empty directory pre_empty must NOT be deleted on rollback"
        );
        assert!(
            !workdir.join("fresh/sub/installed.txt").exists(),
            "installed file in fresh/sub must be removed on rollback"
        );
        assert!(
            !workdir.join("fresh/sub").exists() && !workdir.join("fresh").exists(),
            "newly created parent directories fresh/sub and fresh must be pruned on rollback"
        );
    }

    /// GAW-02 (#536 / DEFER-RS-05): verify `-N` / `--intent-to-add` across
    /// mixed whole-tree reset, pathspec reset, unborn-HEAD reset, and mode
    /// rejection (`--soft`/`--hard`/`--merge`/`--keep` -> exit 128).
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_intent_to_add_mixed_pathspec_unborn_and_mode_rejection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init repo");
        crate::internal::config::ConfigKv::set("user.name", "Test", false)
            .await
            .expect("set user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        let empty_blob_id = Blob::from_content_bytes(Vec::new()).id;

        // 1. Unborn HEAD + staged file: `reset -N` keeps stage-0 empty-blob intent_to_add entry.
        fs::write(temp.path().join("unborn.txt"), "u\n").expect("write unborn.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "unborn.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add unborn.txt");
        execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset"]),
            ResetExtraOptions {
                intent_to_add: true,
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("unborn reset -N");
        let idx = Index::load(path::index()).expect("load unborn index");
        let u_entry = idx.get("unborn.txt", 0).expect("unborn.txt ITA entry");
        assert!(u_entry.flags.intent_to_add, "unborn.txt must be ITA");
        assert_eq!(u_entry.hash, empty_blob_id);

        // Create initial commit with `base.txt`.
        fs::write(temp.path().join("base.txt"), "base\n").expect("write base.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "base.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add base.txt");
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "base",
                "--no-verify",
            ])
            .expect("parse commit args"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        // 2. Mode rejections: `-N` with `--soft`, `--hard`, `--merge`, `--keep` -> exit 128.
        for flag in ["--soft", "--hard", "--merge", "--keep"] {
            let err = execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", flag, "HEAD"]),
                ResetExtraOptions {
                    intent_to_add: true,
                    ..ResetExtraOptions::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect_err("reset -N with non-mixed mode must fail");
            assert_eq!(err.exit_code(), 128, "flag {flag} must exit 128");
            assert!(
                err.message().contains("the option '-N' requires '--mixed'"),
                "unexpected message for {flag}: {}",
                err.message()
            );
        }

        // 3. Mixed whole-tree `reset -N HEAD` records newly staged file as intent_to_add.
        fs::write(temp.path().join("added.txt"), "new content\n").expect("write added.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "added.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add added.txt");
        execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset", "HEAD"]),
            ResetExtraOptions {
                intent_to_add: true,
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("reset -N HEAD");
        let idx = Index::load(path::index()).expect("load index after mixed reset -N");
        let a_entry = idx.get("added.txt", 0).expect("added.txt ITA entry");
        assert!(a_entry.flags.intent_to_add);
        assert_eq!(a_entry.hash, empty_blob_id);
        let b_entry = idx.get("base.txt", 0).expect("base.txt preserved");
        assert!(!b_entry.flags.intent_to_add);

        // 4. Pathspec `reset -N HEAD -- added2.txt` records removed path as intent_to_add.
        fs::write(temp.path().join("added2.txt"), "second\n").expect("write added2.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "added2.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add added2.txt");
        execute_safe_with_extra_options(
            ResetArgs::parse_from([
                "reset",
                "HEAD",
                "--__libra-reset-pathspec-separator",
                "--",
                "added2.txt",
            ]),
            ResetExtraOptions {
                intent_to_add: true,
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("pathspec reset -N");
        let idx = Index::load(path::index()).expect("load index after pathspec reset -N");
        let a2_entry = idx.get("added2.txt", 0).expect("added2.txt ITA entry");
        assert!(a2_entry.flags.intent_to_add);
        assert_eq!(a2_entry.hash, empty_blob_id);
    }

    /// GAW-02 (#536 / DEFER-RS-05): verify `-U`/`--unified` &
    /// `--inter-hunk-context` reject non-`-p` invocations with exit 128 and
    /// forward context/inter-hunk settings into patch hunk generation.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_patch_unified_and_inter_hunk_context_forwarding_and_validation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init repo");

        // 1. `--unified` and `--inter-hunk-context` require `--patch` (exit 128).
        let u_err = execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset", "HEAD"]),
            ResetExtraOptions {
                unified: Some(1),
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect_err("-U without -p must fail");
        assert_eq!(u_err.exit_code(), 128);
        assert!(
            u_err
                .message()
                .contains("the option '--unified' requires '--patch'"),
            "unexpected -U error: {}",
            u_err.message()
        );

        let ihc_err = execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset", "HEAD"]),
            ResetExtraOptions {
                inter_hunk_context: Some(2),
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect_err("--inter-hunk-context without -p must fail");
        assert_eq!(ihc_err.exit_code(), 128);
        assert!(
            ihc_err
                .message()
                .contains("the option '--inter-hunk-context' requires '--patch'"),
            "unexpected --inter-hunk-context error: {}",
            ihc_err.message()
        );

        // 2. Verify hunk generation forwards both `unified` and `inter_hunk_context`.
        let old_blob = Blob::from_content("L1\nL2\nL3\nL4\nL5\nL6\nL7\n");
        let new_blob = Blob::from_content("L1-mod\nL2\nL3\nL4\nL5\nL6\nL7-mod\n");
        old_blob.try_save().expect("save old_blob");
        new_blob.try_save().expect("save new_blob");
        let old_entry =
            IndexEntry::new_from_blob("f.txt".to_string(), old_blob.id, old_blob.data.len() as u32);
        let new_entry =
            IndexEntry::new_from_blob("f.txt".to_string(), new_blob.id, new_blob.data.len() as u32);

        // With -U1 and inter_hunk_context=0: two separate hunks (5 untouched lines between L1 and L7).
        let split =
            build_reset_patch_candidate("f.txt", Some(&new_entry), Some(&old_entry), true, 1, 0)
                .expect("build split candidate")
                .expect("split candidate present");
        assert_eq!(
            split.file.hunks.len(),
            2,
            "expected 2 hunks with -U1 --inter-hunk-context=0"
        );

        // With -U1 and inter_hunk_context=3: merged into 1 single hunk.
        let merged =
            build_reset_patch_candidate("f.txt", Some(&new_entry), Some(&old_entry), true, 1, 3)
                .expect("build merged candidate")
                .expect("merged candidate present");
        assert_eq!(
            merged.file.hunks.len(),
            1,
            "expected 1 merged hunk with -U1 --inter-hunk-context=3"
        );
    }

    /// GAW-02 (#536 / DEFER-RS-05): verify `--[no-]recurse-submodules` and
    /// `submodule.recurse` config resolution across SQLite & Redb.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_recurse_submodules_option_and_config_validation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init repo");
        crate::internal::config::ConfigKv::set("user.name", "Test", false)
            .await
            .expect("set user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");
        fs::write(temp.path().join("a.txt"), "a\n").expect("write a.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add a.txt");
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "init",
                "--no-verify",
            ])
            .expect("parse commit args"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit init");

        // Explicit --recurse-submodules and --no-recurse-submodules succeed cleanly.
        for val in [Some(true), Some(false)] {
            execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", "--hard", "HEAD"]),
                ResetExtraOptions {
                    recurse_submodules: val,
                    ..ResetExtraOptions::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect("reset with recurse_submodules flag");
        }

        // Invalid `submodule.recurse` config fails cleanly with exit 128 when flag is unset,
        // while explicit `--no-recurse-submodules` overrides config.
        crate::internal::config::ConfigKv::set("submodule.recurse", "notabool", false)
            .await
            .expect("set invalid submodule.recurse");
        let cfg_err = execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset", "HEAD"]),
            ResetExtraOptions::default(),
            &OutputConfig::default(),
        )
        .await
        .expect_err("invalid submodule.recurse must fail");
        assert_eq!(cfg_err.exit_code(), 128);
        execute_safe_with_extra_options(
            ResetArgs::parse_from(["reset", "HEAD"]),
            ResetExtraOptions {
                recurse_submodules: Some(false),
                ..ResetExtraOptions::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("explicit --no-recurse-submodules overrides invalid config");
    }

    /// GAW-02 (#536): verify in-process active Libra submodule recursion on
    /// `reset --hard --recurse-submodules` (works on both SQLite and pure Redb).
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_recurse_submodules_updates_active_libra_submodule_both_backends() {
        let temp = tempfile::tempdir().expect("tempdir");
        let parent_dir = temp.path().to_path_buf();
        let sub_dir = parent_dir.join("sub");

        // Initialize parent repo with an initial commit.
        let _guard = crate::utils::test::ChangeDirGuard::new(&parent_dir);
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init parent");
        crate::internal::config::ConfigKv::set("user.name", "Test", false)
            .await
            .expect("parent user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("parent user.email");
        fs::write(parent_dir.join("root.txt"), "root\n").expect("write root.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "root.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add root.txt");
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "base",
                "--no-verify",
            ])
            .expect("parse commit"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit base");

        // Initialize active Libra submodule in `sub/` with commits C1 and C2.
        fs::create_dir_all(&sub_dir).expect("create sub dir");
        let (c1, c2) = {
            let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
            crate::command::init::init(crate::command::init::InitArgs::parse_from([
                "init",
                "-q",
                "--initial-branch=main",
            ]))
            .await
            .expect("init sub");
            crate::internal::config::ConfigKv::set("user.name", "Sub", false)
                .await
                .expect("sub user.name");
            crate::internal::config::ConfigKv::set("user.email", "sub@example.com", false)
                .await
                .expect("sub user.email");
            fs::write(sub_dir.join("s.txt"), "v1\n").expect("write v1");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", "s.txt"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add v1");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::try_parse_from([
                    "commit",
                    "-m",
                    "c1",
                    "--no-verify",
                ])
                .expect("parse c1"),
                &OutputConfig::default(),
            )
            .await
            .expect("commit c1");
            let c1 = Head::current_commit().await.expect("c1 head");

            fs::write(sub_dir.join("s.txt"), "v2\n").expect("write v2");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", "s.txt"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add v2");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::try_parse_from([
                    "commit",
                    "-m",
                    "c2",
                    "--no-verify",
                ])
                .expect("parse c2"),
                &OutputConfig::default(),
            )
            .await
            .expect("commit c2");
            let c2 = Head::current_commit().await.expect("c2 head");
            (c1, c2)
        };

        // Stage gitlink C1 -> commit P1; stage gitlink C2 -> commit P2.
        let stage_gitlink = |oid: ObjectHash| {
            let index_path = path::index();
            let mut idx = Index::load(&index_path).expect("load parent index");
            let mut entry = IndexEntry::new_from_blob("sub".to_string(), oid, 0);
            entry.mode = 0o160000;
            idx.add(entry);
            idx.save(&index_path).expect("save parent index");
        };
        stage_gitlink(c1);
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "P1",
                "--no-verify",
            ])
            .expect("parse P1"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit P1");
        let p1 = Head::current_commit().await.expect("P1 head");

        stage_gitlink(c2);
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "P2",
                "--no-verify",
            ])
            .expect("parse P2"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit P2");
        let p2 = Head::current_commit().await.expect("P2 head");

        // `reset --hard --recurse-submodules P1` resets both parent and active submodule on Linux,
        // and fails closed on non-Linux platforms where handle-anchored storage recursion is unsupported.
        #[cfg(target_os = "linux")]
        {
            execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", "--hard", &p1.to_string()]),
                ResetExtraOptions {
                    recurse_submodules: Some(true),
                    ..ResetExtraOptions::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect("reset --hard --recurse-submodules P1");
            assert_eq!(Head::current_commit().await, Some(p1));
            assert_eq!(
                fs::read_to_string(sub_dir.join("s.txt")).expect("read sub s.txt"),
                "v1\n"
            );
            {
                let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
                assert!(matches!(Head::current().await, Head::Detached(oid) if oid == c1));
                let sub_main = Branch::find_branch_result("main", None)
                    .await
                    .expect("find sub main")
                    .expect("sub main exists");
                assert_eq!(sub_main.commit, c2);
            }

            // `reset --hard --no-recurse-submodules P2` moves parent only, leaving sub at C1.
            execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", "--hard", &p2.to_string()]),
                ResetExtraOptions {
                    recurse_submodules: Some(false),
                    ..ResetExtraOptions::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect("reset --hard --no-recurse-submodules P2");
            assert_eq!(Head::current_commit().await, Some(p2));
            assert_eq!(
                fs::read_to_string(sub_dir.join("s.txt")).expect("read sub s.txt"),
                "v1\n"
            );
            {
                let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
                assert!(matches!(Head::current().await, Head::Detached(oid) if oid == c1));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let err = execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", "--hard", &p1.to_string()]),
                ResetExtraOptions {
                    recurse_submodules: Some(true),
                    ..ResetExtraOptions::default()
                },
                &OutputConfig::default(),
            )
            .await
            .expect_err("non-Linux active submodule recursion must fail closed");
            assert!(
                err.to_string()
                    .contains("handle-anchored submodule storage recursion is not supported"),
                "unexpected non-Linux error: {err}"
            );
            assert_eq!(Head::current_commit().await, Some(p2));
            let _ = (c1, c2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn gaw02_pinned_submodule_opener_rejects_symlinks_and_pins_inode() {
        use std::os::fd::AsRawFd;

        let temp = tempfile::tempdir().expect("tempdir");
        let parent_dir = temp.path().join("parent");
        let parent_storage = parent_dir.join(util::ROOT_DIR);
        let outside_dir = temp.path().join("outside");
        let outside_libra = temp.path().join("outside_libra");
        fs::create_dir_all(parent_dir.join("nested/sub")).expect("create nested/sub");
        fs::create_dir_all(&parent_storage).expect("create parent .libra");
        fs::create_dir_all(outside_dir.join("child")).expect("create outside/child");
        fs::create_dir_all(&outside_libra).expect("create outside_libra");

        // 1. Pinned opener resolves genuine nested directories and keeps the
        //    descriptor pinned to the original inode even if the path is swapped
        //    to a symlink afterward (preventing TOCTOU symlink redirection).
        let pinned = open_submodule_dir_pinned(
            &parent_dir,
            Path::new("nested/sub"),
            Path::new("nested/sub"),
        )
        .expect("open genuine nested submodule")
        .expect("nested/sub exists");
        let outside_identity = stat_dir_identity(&outside_dir, false).expect("stat outside");
        assert_ne!(pinned.identity, pinned.parent_identity);
        assert_ne!(pinned.identity, outside_identity);

        fs::rename(parent_dir.join("nested/sub"), parent_dir.join("moved_sub"))
            .expect("move real sub");
        std::os::unix::fs::symlink(&outside_dir, parent_dir.join("nested/sub"))
            .expect("swap sub with symlink");
        let pinned_after_swap =
            fstat_dir_identity(pinned.fd.as_raw_fd()).expect("fstat pinned fd after swap");
        assert_eq!(
            pinned_after_swap, pinned.identity,
            "pinned fd must remain bound to the verified inode after path swap"
        );
        assert_ne!(
            pinned_after_swap, outside_identity,
            "pinned fd must never follow the swapped symlink target"
        );
        drop(pinned);

        // 2. Final component symlink is rejected.
        let final_link_err = open_submodule_dir_pinned(
            &parent_dir,
            Path::new("nested/sub"),
            Path::new("nested/sub"),
        )
        .err()
        .expect("symlink final component must fail");
        assert!(
            matches!(
                &final_link_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal for final component, got {final_link_err:?}"
        );

        // 3. Intermediate symlink component along the submodule path is rejected.
        std::os::unix::fs::symlink(&outside_dir, parent_dir.join("link_parent"))
            .expect("create intermediate symlink");
        let mid_link_err = open_submodule_dir_pinned(
            &parent_dir,
            Path::new("link_parent/child"),
            Path::new("link_parent/child"),
        )
        .err()
        .expect("symlink intermediate component must fail");
        assert!(
            matches!(
                &mid_link_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal for intermediate component, got {mid_link_err:?}"
        );

        // 4. Symlinked `.libra` inside a real submodule directory is rejected.
        let sym_libra_sub = parent_dir.join("sym_libra_sub");
        fs::create_dir_all(&sym_libra_sub).expect("create sym_libra_sub");
        std::os::unix::fs::symlink(&outside_libra, sym_libra_sub.join(util::ROOT_DIR))
            .expect("symlink .libra");
        let libra_link_err = classify_submodule_dir(
            &parent_dir,
            &parent_storage,
            Path::new("sym_libra_sub"),
            Path::new("sym_libra_sub"),
        )
        .err()
        .expect("symlinked .libra must fail");
        assert!(
            matches!(
                &libra_link_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal for .libra, got {libra_link_err:?}"
        );

        // 5. Non-directory component is rejected.
        fs::write(parent_dir.join("not_a_dir"), b"file\n").expect("write regular file");
        let file_err =
            open_submodule_dir_pinned(&parent_dir, Path::new("not_a_dir"), Path::new("not_a_dir"))
                .err()
                .expect("regular file component must fail");
        assert!(
            matches!(
                &file_err,
                ResetError::Submodule { detail, .. } if detail.contains("not a directory")
            ),
            "expected not-a-directory refusal, got {file_err:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gaw02_verify_pinned_libra_unchanged_rejects_replaced_or_symlinked_libra() {
        let temp = tempfile::tempdir().expect("tempdir");
        let parent_dir = temp.path().join("parent");
        let parent_storage = parent_dir.join(util::ROOT_DIR);
        let sub_dir = parent_dir.join("sub");
        let sub_libra = sub_dir.join(util::ROOT_DIR);
        let outside_libra = temp.path().join("outside_libra");
        let moved_libra = temp.path().join("moved_libra");

        fs::create_dir_all(&parent_storage).expect("create parent .libra");
        fs::create_dir_all(&sub_libra).expect("create sub .libra");
        fs::create_dir_all(&outside_libra).expect("create outside .libra");
        fs::write(parent_storage.join(util::DATABASE), b"").expect("parent db marker");
        fs::write(sub_libra.join(util::DATABASE), b"").expect("sub db marker");
        fs::write(outside_libra.join(util::DATABASE), b"").expect("outside db marker");

        let (scope, pinned) = match classify_submodule_dir(
            &parent_dir,
            &parent_storage,
            Path::new("sub"),
            Path::new("sub"),
        )
        .expect("classify genuine active submodule")
        {
            SubmoduleKind::ActiveLibra { scope, pinned, .. } => (scope, pinned),
            _ => panic!("expected SubmoduleKind::ActiveLibra"),
        };
        let expected_procfs = pinned.pinned_libra_path();
        assert_eq!(scope.gitdir, expected_procfs);
        assert_eq!(scope.storage, expected_procfs);

        // 1. Intact pinned `.libra` passes verification.
        pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect("unchanged pinned .libra must verify");

        // 2. Replacing `.libra` with a symlink to outside storage fails closed.
        fs::rename(&sub_libra, &moved_libra).expect("move original .libra");
        std::os::unix::fs::symlink(&outside_libra, &sub_libra).expect("symlink .libra -> outside");
        let sym_err = pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect_err("symlinked .libra after pinning must fail closed");
        assert!(
            matches!(
                &sym_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal, got {sym_err:?}"
        );

        // 3. Replacing `.libra` with a symlink pointing at parent storage fails closed.
        fs::remove_file(&sub_libra).expect("remove outside symlink");
        std::os::unix::fs::symlink(&parent_storage, &sub_libra).expect("symlink .libra -> parent");
        let parent_sym_err = pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect_err("symlinked .libra -> parent storage must fail closed");
        assert!(
            matches!(
                &parent_sym_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal for parent storage alias, got {parent_sym_err:?}"
        );

        // 4. Replacing `.libra` with a brand-new directory fails closed (inode cannot be
        //    recycled while `pinned.libra_fd` stays open).
        fs::remove_file(&sub_libra).expect("remove parent symlink");
        fs::create_dir_all(&sub_libra).expect("create replacement .libra dir");
        fs::write(sub_libra.join(util::DATABASE), b"").expect("replacement db marker");
        let dir_swap_err = pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect_err("swapped .libra directory must fail closed");
        assert!(
            matches!(
                &dir_swap_err,
                ResetError::Submodule { detail, .. } if detail.contains("identity changed")
            ),
            "expected identity-changed refusal, got {dir_swap_err:?}"
        );

        // 5. Restoring the exact original `.libra` inode passes again.
        fs::remove_dir_all(&sub_libra).expect("remove replacement .libra");
        fs::rename(&moved_libra, &sub_libra).expect("restore original .libra");
        pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect("restored original .libra inode must verify");
    }

    /// GAW-02 (#1): verify on Linux (for both SQLite and pure-Redb) that once a
    /// submodule `.libra` is pinned via `libra_fd`, `/proc/self/fd/<libra_fd>` +
    /// `openat(libra_fd, "index")` remain strictly bound to the original inode
    /// even if `<sub_dir>/.libra` is renamed aside and replaced with a symlink
    /// to another repository's `.libra`, while `verify_pinned_libra_unchanged`
    /// still fails closed on the swap.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_pinned_submodule_procfs_fd_isolation_after_libra_swap() {
        let temp = tempfile::tempdir().expect("tempdir");
        let parent_dir = temp.path().join("parent");
        let sub_dir = parent_dir.join("sub");
        let outside_dir = temp.path().join("outside");
        let moved_libra = temp.path().join("moved_sub_libra");
        fs::create_dir_all(&parent_dir).expect("create parent dir");
        fs::create_dir_all(&sub_dir).expect("create sub dir");
        fs::create_dir_all(&outside_dir).expect("create outside dir");

        // Initialize parent repo.
        let _parent_guard = crate::utils::test::ChangeDirGuard::new(&parent_dir);
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init parent");

        // Initialize submodule repo with commits C1 and C2.
        let (c1, c2) = {
            let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
            crate::command::init::init(crate::command::init::InitArgs::parse_from([
                "init",
                "-q",
                "--initial-branch=main",
            ]))
            .await
            .expect("init sub");
            crate::internal::config::ConfigKv::set("user.name", "Sub", false)
                .await
                .expect("sub user.name");
            crate::internal::config::ConfigKv::set("user.email", "sub@example.com", false)
                .await
                .expect("sub user.email");
            fs::write(sub_dir.join("s.txt"), "sub-v1\n").expect("write sub v1");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", "s.txt"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add sub v1");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::try_parse_from([
                    "commit",
                    "-m",
                    "c1",
                    "--no-verify",
                ])
                .expect("parse c1"),
                &OutputConfig::default(),
            )
            .await
            .expect("commit c1");
            let c1 = Head::current_commit().await.expect("c1 head");

            fs::write(sub_dir.join("s.txt"), "sub-v2\n").expect("write sub v2");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", "s.txt"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add sub v2");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::try_parse_from([
                    "commit",
                    "-m",
                    "c2",
                    "--no-verify",
                ])
                .expect("parse c2"),
                &OutputConfig::default(),
            )
            .await
            .expect("commit c2");
            let c2 = Head::current_commit().await.expect("c2 head");
            (c1, c2)
        };

        // Initialize an unrelated outside repo whose `.libra` an attacker attempts
        // to redirect submodule I/O into via a concurrent symlink swap.
        let outside_head = {
            let _out_guard = crate::utils::test::ChangeDirGuard::new(&outside_dir);
            crate::command::init::init(crate::command::init::InitArgs::parse_from([
                "init",
                "-q",
                "--initial-branch=main",
            ]))
            .await
            .expect("init outside");
            crate::internal::config::ConfigKv::set("user.name", "Out", false)
                .await
                .expect("outside user.name");
            crate::internal::config::ConfigKv::set("user.email", "out@example.com", false)
                .await
                .expect("outside user.email");
            fs::write(outside_dir.join("outside.txt"), "do-not-touch\n")
                .expect("write outside.txt");
            crate::command::add::execute_safe(
                crate::command::add::AddArgs::parse_from(["add", "outside.txt"]),
                &OutputConfig::default(),
            )
            .await
            .expect("add outside.txt");
            crate::command::commit::execute_safe(
                crate::command::commit::CommitArgs::try_parse_from([
                    "commit",
                    "-m",
                    "outside",
                    "--no-verify",
                ])
                .expect("parse outside commit"),
                &OutputConfig::default(),
            )
            .await
            .expect("commit outside");
            Head::current_commit().await.expect("outside head")
        };

        let outside_libra = outside_dir.join(util::ROOT_DIR);
        let outside_index_before =
            fs::read(outside_libra.join("index")).expect("read outside index before");

        // Pin `sub/` before the attacker swaps `sub/.libra`.
        let parent_storage = parent_dir.join(util::ROOT_DIR);
        let (scope, pinned) = match classify_submodule_dir(
            &parent_dir,
            &parent_storage,
            Path::new("sub"),
            Path::new("sub"),
        )
        .expect("classify active submodule")
        {
            SubmoduleKind::ActiveLibra { scope, pinned, .. } => (scope, pinned),
            _ => panic!("expected SubmoduleKind::ActiveLibra"),
        };
        let procfs_libra = pinned.pinned_libra_path();
        assert_eq!(scope.gitdir, procfs_libra);
        assert_eq!(scope.storage, procfs_libra);

        // Simulate concurrent attacker swap: move real `sub/.libra` aside and replace
        // it with a symlink pointing to `outside/.libra`.
        let sub_libra = sub_dir.join(util::ROOT_DIR);
        fs::rename(&sub_libra, &moved_libra).expect("move real sub .libra");
        std::os::unix::fs::symlink(&outside_libra, &sub_libra)
            .expect("symlink sub .libra -> outside .libra");

        // 1. Explicit verification catches the swap fail-closed.
        let verify_err = pinned
            .verify_pinned_libra_unchanged(Path::new("sub"))
            .expect_err("verify_pinned_libra_unchanged must fail closed on swapped .libra");
        assert!(
            matches!(
                &verify_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected symlink refusal, got {verify_err:?}"
        );
        let guard_err =
            SubmoduleDirGuard::enter_pinned(Arc::clone(&pinned), &parent_dir, Path::new("sub"))
                .err()
                .expect("SubmoduleDirGuard::enter_pinned must fail closed on swapped .libra");
        assert!(
            matches!(
                &guard_err,
                ResetError::Submodule { detail, .. } if detail.contains("symlink")
            ),
            "expected guard symlink refusal, got {guard_err:?}"
        );

        // 2. Even across an unobservable race window (without calling verify),
        //    `openat(libra_fd, "index")` and `/proc/self/fd/<libra_fd>` keep every
        //    index read/write, object read, and SQLite/Redb ref read/write strictly
        //    bound to the original pinned directory inode (`moved_libra`), NEVER
        //    touching the swapped `outside/.libra`.
        pinned.evict_db_conn_cache().await;
        let pinned_inner = Arc::clone(&pinned);
        let published_blob = Blob::from_content("pinned-only-entry\n");
        let published_blob_id = published_blob.id;
        let published_blob_len = published_blob.data.len() as u32;
        crate::internal::worktree_scope::with_request_scope(Some((*scope).clone()), async move {
            let loaded_index = pinned_inner
                .load_index_or_empty()
                .expect("openat index read must stay on original pinned .libra");
            assert!(
                loaded_index.get("s.txt", 0).is_some(),
                "pinned openat index read must see original submodule index"
            );
            assert!(
                loaded_index.get("outside.txt", 0).is_none(),
                "pinned openat index read must never observe swapped outside index"
            );

            let head_before = current_head_commit_for_request_scope()
                .await
                .expect("read pinned HEAD commit");
            assert_eq!(
                head_before,
                Some(c2),
                "pinned storage HEAD read must see original submodule HEAD c2, not outside HEAD"
            );

            let mut replacement_index = Index::new();
            replacement_index.add(IndexEntry::new_from_blob(
                "pinned_only.txt".to_string(),
                published_blob_id,
                published_blob_len,
            ));
            let index_path = path::index();
            assert_eq!(index_path, pinned_inner.pinned_libra_path().join("index"));
            crate::utils::index_tx::publish(&replacement_index, &index_path)
                .expect("index_tx::publish via /proc/self/fd/<libra_fd> must succeed");

            detach_submodule_head_with_reflog(head_before, c1)
                .await
                .expect("detach HEAD via /proc/self/fd/<libra_fd> must succeed");

            let head_after = current_head_commit_for_request_scope()
                .await
                .expect("re-read pinned HEAD after detach");
            assert_eq!(head_after, Some(c1));
        })
        .await;
        pinned.evict_db_conn_cache().await;
        drop(pinned);

        // Verify swapped `outside/.libra` was NEVER touched (index bytes + HEAD unchanged).
        let outside_index_after =
            fs::read(outside_libra.join("index")).expect("read outside index after");
        assert_eq!(
            outside_index_after, outside_index_before,
            "swapped outside/.libra/index must remain byte-for-byte untouched"
        );
        {
            let _out_guard = crate::utils::test::ChangeDirGuard::new(&outside_dir);
            assert_eq!(
                Head::current_commit().await,
                Some(outside_head),
                "swapped outside repository HEAD must remain untouched"
            );
        }

        // Restore `moved_libra` back into `sub/.libra` and confirm the writes landed
        // exclusively in the original pinned submodule storage.
        fs::remove_file(&sub_libra).expect("remove attacker symlink");
        fs::rename(&moved_libra, &sub_libra).expect("restore original sub .libra");
        let restored_index =
            load_existing_index_or_empty(&sub_libra.join("index")).expect("load restored index");
        assert!(
            restored_index.get("pinned_only.txt", 0).is_some(),
            "published index entry must have landed in the original pinned .libra"
        );
        {
            let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
            assert!(
                matches!(Head::current().await, Head::Detached(oid) if oid == c1),
                "detached HEAD update must have landed in the original pinned .libra"
            );
        }
    }

    #[test]
    fn gaw02_load_existing_index_or_empty_handles_missing_symlink_dir_and_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");

        // (a) Missing index file -> empty Index.
        let missing = temp.path().join("missing-index");
        let empty = load_existing_index_or_empty(&missing).expect("missing index returns empty");
        assert_eq!(empty.size(), 0);

        // (d) Valid regular index file -> loads entries accurately.
        let regular = temp.path().join("regular-index");
        let blob = Blob::from_content("hello index\n");
        let mut expected = Index::new();
        expected.add(IndexEntry::new_from_blob(
            "hello.txt".to_string(),
            blob.id,
            blob.data.len() as u32,
        ));
        expected.save(&regular).expect("save regular index");
        let loaded = load_existing_index_or_empty(&regular).expect("load regular index");
        assert_eq!(loaded.size(), 1);
        let entry = loaded.get("hello.txt", 0).expect("hello.txt entry");
        assert_eq!(entry.hash, blob.id);

        // (b) Symlink -> SymlinkIndexUnsupported.
        #[cfg(unix)]
        {
            let symlink_path = temp.path().join("symlink-index");
            std::os::unix::fs::symlink(&regular, &symlink_path).expect("create index symlink");
            let sym_err = load_existing_index_or_empty(&symlink_path)
                .err()
                .expect("symlink index must be rejected");
            assert!(
                matches!(sym_err, ResetError::SymlinkIndexUnsupported),
                "expected SymlinkIndexUnsupported, got {sym_err:?}"
            );
        }

        // (c) Directory -> IndexLoad.
        let dir_path = temp.path().join("dir-index");
        fs::create_dir_all(&dir_path).expect("create dir index");
        let dir_err = load_existing_index_or_empty(&dir_path)
            .err()
            .expect("directory index must be rejected");
        assert!(
            matches!(
                &dir_err,
                ResetError::IndexLoad(detail) if detail.contains("not a regular file")
            ),
            "expected IndexLoad(not a regular file), got {dir_err:?}"
        );
    }

    #[test]
    fn gaw02_safe_index_helpers_reject_symlink_and_fifo_without_blocking() {
        let temp = tempfile::tempdir().expect("tempdir");

        let missing = temp.path().join("missing-index");
        assert!(validate_index_path_is_regular_or_missing(&missing).is_ok());
        let missing_snap = capture_index_snapshot_at(&missing).expect("missing snapshot");
        assert!(!missing_snap.existed);
        assert!(missing_snap.bytes.is_empty());

        let regular = temp.path().join("regular-index");
        let blob = Blob::from_content("safe helper index\n");
        let mut expected = Index::new();
        expected.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            blob.id,
            blob.data.len() as u32,
        ));
        expected.save(&regular).expect("save regular index");
        let expected_bytes = fs::read(&regular).expect("read regular index");
        assert!(validate_index_path_is_regular_or_missing(&regular).is_ok());
        let reg_snap = capture_index_snapshot_at(&regular).expect("regular snapshot");
        assert!(reg_snap.existed);
        assert_eq!(reg_snap.bytes, expected_bytes);

        let dir_path = temp.path().join("dir-index");
        fs::create_dir_all(&dir_path).expect("create dir");
        for err in [
            validate_index_path_is_regular_or_missing(&dir_path).expect_err("dir validate"),
            capture_index_snapshot_at(&dir_path).expect_err("dir snapshot"),
            load_existing_index_or_empty(&dir_path)
                .err()
                .expect("dir load"),
        ] {
            assert!(
                matches!(&err, ResetError::IndexLoad(detail) if detail.contains("not a regular file")),
                "expected IndexLoad(not a regular file) for dir, got {err:?}"
            );
        }

        #[cfg(unix)]
        {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};

            let symlink_valid = temp.path().join("symlink-valid");
            std::os::unix::fs::symlink(&regular, &symlink_valid).expect("create valid symlink");
            let symlink_dangling = temp.path().join("symlink-dangling");
            std::os::unix::fs::symlink(temp.path().join("nonexistent-target"), &symlink_dangling)
                .expect("create dangling symlink");
            for sym in [&symlink_valid, &symlink_dangling] {
                for err in [
                    validate_index_path_is_regular_or_missing(sym).expect_err("symlink validate"),
                    capture_index_snapshot_at(sym).expect_err("symlink snapshot"),
                    load_existing_index_or_empty(sym)
                        .err()
                        .expect("symlink load"),
                ] {
                    assert!(
                        matches!(err, ResetError::SymlinkIndexUnsupported),
                        "expected SymlinkIndexUnsupported for {}, got {err:?}",
                        sym.display()
                    );
                }
            }

            let fifo_path = temp.path().join("fifo-index");
            let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("valid CString");
            // SAFETY: `c_fifo` is NUL-terminated and `mkfifo` creates a FIFO node at that path.
            let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

            for err in [
                validate_index_path_is_regular_or_missing(&fifo_path).expect_err("fifo validate"),
                capture_index_snapshot_at(&fifo_path).expect_err("fifo snapshot"),
                load_existing_index_or_empty(&fifo_path)
                    .err()
                    .expect("fifo load"),
            ] {
                assert!(
                    matches!(&err, ResetError::IndexLoad(detail) if detail.contains("not a regular file")),
                    "expected IndexLoad(not a regular file) for FIFO, got {err:?}"
                );
            }
        }
    }

    /// Codex R5 #5: directly invoke `run_reset` (bypassing CLI preflight) across
    /// mixed, `--hard`, `--merge`, `--keep`, `--soft`, and pathspec reset
    /// (`reset HEAD -- a.txt`) with symlinked and FIFO `.libra/index` files to
    /// prove every internal reset index loader fails closed without following
    /// symlinks or hanging on a FIFO.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn gaw02_run_reset_rejects_symlink_and_fifo_index_across_modes_directly() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::FileTypeExt},
            time::Duration,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("a.txt", b"v1\n").expect("write a.txt v1");
        let _commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("a.txt", b"v2\n").expect("write a.txt v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let index_path = path::index();
        let original_index_bytes = fs::read(&index_path).expect("read original index");

        let outside = tempfile::tempdir().expect("outside tempdir");
        let external_index = outside.path().join("external.index");
        fs::write(&external_index, &original_index_bytes).expect("write external index");

        let make_mode_cases = || -> Vec<(&'static str, ResetArgs)> {
            let mut pathspec_args = ResetArgs::parse_from(["reset", "HEAD"]);
            pathspec_args.pathspec_separator = true;
            pathspec_args.pathspecs = vec!["a.txt".to_string()];
            vec![
                ("mixed", ResetArgs::parse_from(["reset", "HEAD~1"])),
                ("hard", ResetArgs::parse_from(["reset", "--hard", "HEAD~1"])),
                (
                    "merge",
                    ResetArgs::parse_from(["reset", "--merge", "HEAD~1"]),
                ),
                ("keep", ResetArgs::parse_from(["reset", "--keep", "HEAD~1"])),
                ("soft", ResetArgs::parse_from(["reset", "--soft", "HEAD~1"])),
                ("pathspec", pathspec_args),
            ]
        };

        // 1. Symlink `.libra/index` -> external valid index.
        fs::remove_file(&index_path).expect("remove original index");
        std::os::unix::fs::symlink(&external_index, &index_path).expect("symlink index");

        for (label, args) in make_mode_cases() {
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                run_reset(args, ResetExtraOptions::default(), true),
            )
            .await
            .unwrap_or_else(|_| panic!("mode {label} timed out on symlink index"));
            let err = res
                .err()
                .unwrap_or_else(|| panic!("mode {label} must reject symlink index"));
            assert!(
                matches!(err, ResetError::SymlinkIndexUnsupported),
                "mode {label}: expected SymlinkIndexUnsupported, got {err:?}"
            );
            assert_eq!(
                Head::current_commit().await,
                Some(commit2),
                "mode {label}: HEAD must remain unchanged"
            );
            assert_eq!(
                fs::read("a.txt").expect("read a.txt"),
                b"v2\n",
                "mode {label}: worktree file must remain unchanged"
            );
            assert_eq!(
                fs::read(&external_index).expect("read external index"),
                original_index_bytes,
                "mode {label}: external symlink target must remain untouched"
            );
            assert!(
                fs::symlink_metadata(&index_path)
                    .expect("index symlink metadata")
                    .file_type()
                    .is_symlink(),
                "mode {label}: symlink .libra/index must not be replaced"
            );
        }

        // 2. Dangling symlink `.libra/index`.
        fs::remove_file(&index_path).expect("remove valid symlink");
        std::os::unix::fs::symlink(outside.path().join("missing.index"), &index_path)
            .expect("dangling symlink index");
        for (label, args) in make_mode_cases() {
            let err = tokio::time::timeout(
                Duration::from_secs(5),
                run_reset(args, ResetExtraOptions::default(), true),
            )
            .await
            .unwrap_or_else(|_| panic!("mode {label} timed out on dangling symlink"))
            .err()
            .unwrap_or_else(|| panic!("mode {label} must reject dangling symlink"));
            assert!(
                matches!(err, ResetError::SymlinkIndexUnsupported),
                "mode {label} (dangling): expected SymlinkIndexUnsupported, got {err:?}"
            );
            assert_eq!(Head::current_commit().await, Some(commit2));
        }

        // 3. FIFO at `.libra/index` -> fails closed immediately without hanging.
        fs::remove_file(&index_path).expect("remove dangling symlink");
        let c_index = CString::new(index_path.as_os_str().as_bytes()).expect("valid CString");
        // SAFETY: `c_index` is NUL-terminated and creates a FIFO at `.libra/index`.
        let rc = unsafe { libc::mkfifo(c_index.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        for (label, args) in make_mode_cases() {
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                run_reset(args, ResetExtraOptions::default(), true),
            )
            .await
            .unwrap_or_else(|_| panic!("mode {label} hung on FIFO index"));
            let err = res
                .err()
                .unwrap_or_else(|| panic!("mode {label} must reject FIFO index"));
            assert!(
                matches!(&err, ResetError::IndexLoad(detail) if detail.contains("not a regular file")),
                "mode {label}: expected IndexLoad(not a regular file) for FIFO, got {err:?}"
            );
            assert_eq!(
                Head::current_commit().await,
                Some(commit2),
                "mode {label}: HEAD must remain unchanged on FIFO rejection"
            );
            assert_eq!(
                fs::read("a.txt").expect("read a.txt"),
                b"v2\n",
                "mode {label}: worktree file must remain unchanged on FIFO rejection"
            );
            assert!(
                fs::symlink_metadata(&index_path)
                    .expect("fifo metadata")
                    .file_type()
                    .is_fifo(),
                "mode {label}: FIFO .libra/index must remain intact"
            );
        }
    }

    /// Codex R8 P1: a pre-existing `.libra/index.lock` must cause `reset --hard`,
    /// `reset --mixed`, `reset --merge`, `reset --keep`, and pathspec resets to
    /// fail closed cleanly without modifying `.libra/index`, `HEAD`, the
    /// worktree, or deleting the external `.libra/index.lock`. Once removed,
    /// `reset --hard` must succeed and leave no stale `.libra/index.lock`.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn codex_r8_p1_reset_respects_git_index_lock_across_modes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("a.txt", b"v1\n").expect("write a.txt v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        fs::write("a.txt", b"v2\n").expect("write a.txt v2");
        let commit2 = commit_all_for_reset_test("commit 2").await;

        let index_path = path::index();
        let lock_path = crate::utils::index_tx::git_lock_path(&index_path);
        let sentinel = b"external-git-index-lock-holder\n";

        let index_before_modes = fs::read(&index_path).expect("read pre-lock index");
        fs::write(&lock_path, sentinel).expect("create external .libra/index.lock");

        let whole_tree_cases = vec![
            ("hard", ResetArgs::parse_from(["reset", "--hard", "HEAD~1"])),
            (
                "mixed",
                ResetArgs::parse_from(["reset", "--mixed", "HEAD~1"]),
            ),
            (
                "merge",
                ResetArgs::parse_from(["reset", "--merge", "HEAD~1"]),
            ),
            ("keep", ResetArgs::parse_from(["reset", "--keep", "HEAD~1"])),
        ];

        for (label, args) in whole_tree_cases {
            let err = run_reset(args, ResetExtraOptions::default(), true)
                .await
                .err()
                .unwrap_or_else(|| panic!("mode {label} must fail closed on existing index.lock"));
            assert!(
                matches!(&err, ResetError::IndexSave(msg) if msg.contains("index.lock")),
                "mode {label}: expected clean IndexSave mentioning index.lock, got {err:?}"
            );
            assert_eq!(
                fs::read(&index_path).expect("read index after lock refusal"),
                index_before_modes,
                "mode {label}: .libra/index must remain byte-for-byte unchanged"
            );
            assert_eq!(
                fs::read(&lock_path).expect("read external index.lock"),
                sentinel,
                "mode {label}: pre-existing .libra/index.lock must remain intact"
            );
            assert_eq!(
                Head::current_commit().await,
                Some(commit2),
                "mode {label}: HEAD must remain unchanged"
            );
            assert_eq!(
                fs::read("a.txt").expect("read a.txt"),
                b"v2\n",
                "mode {label}: worktree must remain unchanged"
            );
        }

        // Also check pathspec reset (`reset HEAD -- a.txt`) with a staged diff.
        fs::remove_file(&lock_path).expect("temporarily remove lock to stage a.txt");
        fs::write("a.txt", b"staged-v3\n").expect("write staged-v3");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("stage a.txt");
        let staged_index_bytes = fs::read(&index_path).expect("read staged index");
        fs::write(&lock_path, sentinel).expect("recreate external .libra/index.lock");

        let mut pathspec_args = ResetArgs::parse_from(["reset", "HEAD"]);
        pathspec_args.pathspec_separator = true;
        pathspec_args.pathspecs = vec!["a.txt".to_string()];
        let pathspec_err = run_reset(pathspec_args, ResetExtraOptions::default(), true)
            .await
            .expect_err("pathspec reset must fail closed on existing index.lock");
        assert!(
            matches!(&pathspec_err, ResetError::IndexSave(msg) if msg.contains("index.lock")),
            "pathspec: expected clean IndexSave mentioning index.lock, got {pathspec_err:?}"
        );
        assert_eq!(
            fs::read(&index_path).expect("read staged index after pathspec refusal"),
            staged_index_bytes,
            "pathspec: .libra/index must remain byte-for-byte unchanged"
        );
        assert_eq!(
            fs::read(&lock_path).expect("read external index.lock after pathspec"),
            sentinel,
            "pathspec: pre-existing .libra/index.lock must remain intact"
        );

        // Once `.libra/index.lock` is removed, `reset --hard HEAD~1` succeeds
        // and leaves NO stale `.libra/index.lock` behind.
        fs::remove_file(&lock_path).expect("remove external .libra/index.lock");
        execute_safe(
            ResetArgs::parse_from(["reset", "--hard", "HEAD~1"]),
            &OutputConfig::default(),
        )
        .await
        .expect("reset --hard HEAD~1 must succeed once index.lock is removed");
        assert_eq!(Head::current_commit().await, Some(commit1));
        assert_eq!(fs::read("a.txt").expect("read a.txt after reset"), b"v1\n");
        assert!(
            !lock_path.exists(),
            "successful reset --hard must not leave a stale .libra/index.lock behind"
        );
    }

    /// Codex R8 P2 #3:
    /// (a) While another holder holds `branch-attach.lock`, `reset --hard HEAD`
    ///     must block until the lock is released rather than racing ahead to
    ///     mutate the index, worktree, or HEAD.
    /// (b) If `branch-attach.lock` cannot be acquired (e.g. replaced with a
    ///     directory), `reset --hard HEAD` must fail closed without mutating
    ///     the index, worktree, or HEAD.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn codex_r8_p2_reset_hard_serializes_and_fails_closed_on_branch_attach_lock() {
        use std::time::Duration;

        struct LockDirCleanup(PathBuf);
        impl Drop for LockDirCleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("a.txt", b"v1\n").expect("write a.txt v1");
        let commit1 = commit_all_for_reset_test("commit 1").await;

        // Stage a change and dirty the worktree so `reset --hard HEAD` must
        // mutate both index and worktree once it acquires the lock.
        fs::write("a.txt", b"staged-change\n").expect("write staged change");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("stage a.txt");
        fs::write("a.txt", b"dirty-worktree\n").expect("write dirty worktree");

        let index_path = path::index();
        let pre_index_bytes = fs::read(&index_path).expect("read pre-reset index");

        // (a) Deterministic serialization proof: hold `branch-attach.lock`,
        //     launch `reset --hard HEAD`, confirm it blocks without mutating
        //     index/worktree/HEAD, then release and verify completion.
        let held_lock =
            crate::utils::util::acquire_branch_attach_lock().expect("acquire branch-attach.lock");
        let reset_task = tokio::spawn(async move {
            execute_safe(
                ResetArgs::parse_from(["reset", "--hard", "HEAD"]),
                &OutputConfig::default(),
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !reset_task.is_finished(),
            "reset --hard HEAD must block on branch-attach.lock rather than racing ahead"
        );
        assert_eq!(
            fs::read("a.txt").expect("read a.txt while lock held"),
            b"dirty-worktree\n",
            "worktree must remain untouched while branch-attach.lock is held"
        );
        assert_eq!(
            fs::read(&index_path).expect("read index while lock held"),
            pre_index_bytes,
            "index must remain untouched while branch-attach.lock is held"
        );
        assert_eq!(
            Head::current_commit().await,
            Some(commit1),
            "HEAD must remain untouched while branch-attach.lock is held"
        );

        drop(held_lock);
        tokio::time::timeout(Duration::from_secs(10), reset_task)
            .await
            .expect("reset task timed out after branch-attach.lock release")
            .expect("join reset task")
            .expect("reset --hard HEAD must succeed once branch-attach.lock is released");

        assert_eq!(
            fs::read("a.txt").expect("read a.txt after reset"),
            b"v1\n",
            "worktree must be restored to HEAD after lock release"
        );
        assert_ne!(
            fs::read(&index_path).expect("read index after reset"),
            pre_index_bytes,
            "index must be reset back to HEAD after lock release"
        );
        assert_eq!(Head::current_commit().await, Some(commit1));

        // (b) Fail-closed proof: replace `branch-attach.lock` with a directory
        //     so acquiring the lock fails, and verify `reset --hard HEAD` fails
        //     closed without mutating index, worktree, or HEAD.
        fs::write("a.txt", b"staged-before-lock-dir\n").expect("write staged change #2");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("stage a.txt #2");
        fs::write("a.txt", b"dirty-before-lock-dir\n").expect("write dirty worktree #2");
        let pre_fail_index_bytes = fs::read(&index_path).expect("read pre-fail index");

        let lock_path = util::storage_path().join("branch-attach.lock");
        let _ = fs::remove_file(&lock_path);
        fs::create_dir_all(&lock_path).expect("replace branch-attach.lock with directory");
        let _cleanup = LockDirCleanup(lock_path);

        let err = execute_safe(
            ResetArgs::parse_from(["reset", "--hard", "HEAD"]),
            &OutputConfig::default(),
        )
        .await
        .expect_err(
            "reset --hard HEAD must fail closed when branch-attach.lock cannot be acquired",
        );
        assert!(
            err.message().contains("branch-attach lock"),
            "expected error mentioning branch-attach lock, got: {}",
            err.message()
        );
        assert_eq!(
            fs::read("a.txt").expect("read a.txt after lock failure"),
            b"dirty-before-lock-dir\n",
            "worktree must remain untouched when branch-attach.lock fails"
        );
        assert_eq!(
            fs::read(&index_path).expect("read index after lock failure"),
            pre_fail_index_bytes,
            "index must remain untouched when branch-attach.lock fails"
        );
        assert_eq!(
            Head::current_commit().await,
            Some(commit1),
            "HEAD must remain untouched when branch-attach.lock fails"
        );
    }

    /// Codex R8 P1 + P2 #3 (Linux pinned submodule):
    /// 1. Publishing to `/proc/self/fd/<libra_fd>/index` acquires
    ///    `/proc/self/fd/<libra_fd>/index.lock`, fails closed on a pre-existing
    ///    submodule `index.lock` without clobbering the index or deleting the
    ///    lock, and leaves no stale lock on success.
    /// 2. `PinnedSubmoduleDir::acquire_branch_attach_lock` refuses same-repo
    ///    `(st_dev, st_ino)` self-recursion immediately without deadlocking.
    /// 3. `reset --hard --recurse-submodules` blocks on the submodule's own
    ///    `branch-attach.lock` until released, then completes cleanly.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn codex_r8_pinned_submodule_index_lock_and_branch_attach_lock_coordination() {
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("tempdir");
        let parent_dir = temp.path().to_path_buf();
        let sub_dir = parent_dir.join("sub");

        let _guard = crate::utils::test::ChangeDirGuard::new(&parent_dir);
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init parent");
        crate::internal::config::ConfigKv::set("user.name", "Test", false)
            .await
            .expect("parent user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("parent user.email");
        fs::write(parent_dir.join("root.txt"), "root\n").expect("write root.txt");
        let _base = commit_all_for_reset_test("base").await;

        fs::create_dir_all(&sub_dir).expect("create sub dir");
        let (c1, c2) = {
            let _sub_guard = crate::utils::test::ChangeDirGuard::new(&sub_dir);
            crate::command::init::init(crate::command::init::InitArgs::parse_from([
                "init",
                "-q",
                "--initial-branch=main",
            ]))
            .await
            .expect("init sub");
            crate::internal::config::ConfigKv::set("user.name", "Sub", false)
                .await
                .expect("sub user.name");
            crate::internal::config::ConfigKv::set("user.email", "sub@example.com", false)
                .await
                .expect("sub user.email");
            fs::write(sub_dir.join("s.txt"), "v1\n").expect("write s.txt v1");
            let c1 = commit_all_for_reset_test("c1").await;
            fs::write(sub_dir.join("s.txt"), "v2\n").expect("write s.txt v2");
            let c2 = commit_all_for_reset_test("c2").await;
            (c1, c2)
        };

        let stage_gitlink = |oid: ObjectHash| {
            let index_path = path::index();
            let mut idx = Index::load(&index_path).expect("load parent index");
            let mut entry = IndexEntry::new_from_blob("sub".to_string(), oid, 0);
            entry.mode = 0o160000;
            idx.add(entry);
            crate::utils::index_tx::publish(&idx, &index_path).expect("publish parent index");
        };
        stage_gitlink(c1);
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "P1",
                "--no-verify",
            ])
            .expect("parse P1"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit P1");
        let p1 = Head::current_commit().await.expect("p1");

        stage_gitlink(c2);
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "P2",
                "--no-verify",
            ])
            .expect("parse P2"),
            &OutputConfig::default(),
        )
        .await
        .expect("commit P2");
        let p2 = Head::current_commit().await.expect("p2");

        // 1. Pinned `/proc/self/fd/<libra_fd>/index` respects `<sub_dir>/.libra/index.lock`
        //    and rejects same-repo `(st_dev, st_ino)` self-recursion without deadlocking.
        let sub_libra = sub_dir.join(".libra");
        let sub_index_path = sub_libra.join("index");
        let sub_index_lock = sub_libra.join("index.lock");
        let sub_sentinel = b"external-sub-git-lock\n";
        let sub_index_before = fs::read(&sub_index_path).expect("read sub index before");
        fs::write(&sub_index_lock, sub_sentinel).expect("create sub index.lock");

        let parent_storage = util::storage_path();
        let (scope, pinned) = match classify_submodule_dir(
            &parent_dir,
            &parent_storage,
            Path::new("sub"),
            Path::new("sub"),
        )
        .expect("classify submodule")
        {
            SubmoduleKind::ActiveLibra { scope, pinned, .. } => (scope, pinned),
            _ => panic!("expected ActiveLibra submodule"),
        };

        // Self-recursion guard: passing `pinned.libra_identity` in held set must
        // refuse immediately instead of attempting to re-lock.
        let self_held = HashSet::from([pinned.libra_identity]);
        let self_err = tokio::time::timeout(
            Duration::from_secs(2),
            pinned.acquire_branch_attach_lock(Path::new("sub"), &self_held),
        )
        .await
        .expect("self-recursion check must not deadlock")
        .err()
        .expect("self-recursion must be rejected");
        assert!(
            matches!(&self_err, ResetError::Submodule { detail, .. } if detail.contains("self-recursion")),
            "expected self-recursion refusal, got {self_err:?}"
        );

        let pinned_inner = Arc::clone(&pinned);
        crate::internal::worktree_scope::with_request_scope(Some((*scope).clone()), async move {
            let pinned_index = path::index();
            assert_eq!(pinned_index, pinned_inner.pinned_libra_path().join("index"));
            let err = crate::utils::index_tx::publish(&Index::new(), &pinned_index)
                .expect_err("pinned index_tx::publish must fail on existing submodule index.lock");
            assert!(
                err.to_string().contains("index.lock"),
                "expected index.lock error, got {err}"
            );
        })
        .await;
        assert_eq!(
            fs::read(&sub_index_path).expect("read sub index after refusal"),
            sub_index_before,
            "submodule index must remain unchanged when index.lock exists"
        );
        assert_eq!(
            fs::read(&sub_index_lock).expect("read sub index.lock"),
            sub_sentinel,
            "external submodule index.lock must remain intact"
        );
        drop(pinned);
        fs::remove_file(&sub_index_lock).expect("remove sub index.lock");

        // 2. While another holder holds `<sub_dir>/.libra/branch-attach.lock`,
        //    `reset --hard --recurse-submodules P1` must block on the submodule's
        //    lock before updating `sub/`, and complete cleanly once released.
        let sub_attach_lock_path = sub_libra.join("branch-attach.lock");
        let sub_attach_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&sub_attach_lock_path)
            .expect("open submodule branch-attach.lock");
        sub_attach_file
            .lock()
            .expect("lock submodule branch-attach.lock");

        let p1_str = p1.to_string();
        let reset_task = tokio::spawn(async move {
            execute_safe_with_extra_options(
                ResetArgs::parse_from(["reset", "--hard", &p1_str]),
                ResetExtraOptions {
                    recurse_submodules: Some(true),
                    ..Default::default()
                },
                &OutputConfig::default(),
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !reset_task.is_finished(),
            "recursive reset must wait for submodule branch-attach.lock"
        );
        assert_eq!(
            fs::read_to_string(sub_dir.join("s.txt")).expect("read s.txt while sub locked"),
            "v2\n",
            "submodule worktree must not be mutated while submodule branch-attach.lock is held"
        );

        sub_attach_file
            .unlock()
            .expect("unlock submodule branch-attach.lock");
        drop(sub_attach_file);

        tokio::time::timeout(Duration::from_secs(10), reset_task)
            .await
            .expect("recursive reset timed out after submodule lock release")
            .expect("join recursive reset task")
            .expect("recursive reset must succeed once submodule branch-attach.lock is released");

        assert_eq!(Head::current_commit().await, Some(p1));
        assert_ne!(p1, p2);
        assert_eq!(
            fs::read_to_string(sub_dir.join("s.txt")).expect("read s.txt after recursive reset"),
            "v1\n"
        );
        assert!(
            !sub_index_lock.exists(),
            "successful submodule reset must leave no stale submodule index.lock"
        );
        assert!(
            !parent_storage.join("index.lock").exists(),
            "successful parent reset must leave no stale parent index.lock"
        );
    }

    /// Codex R9 P1: `reset -p` snapshots the index baseline before interactive
    /// selection and must fail closed under `branch-attach.lock -> IndexTxLock ->
    /// GitIndexLockGuard` if a concurrent `add` changed the index while the
    /// prompt was open, preserving the concurrent staged changes.
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn codex_r9_p1_reset_patch_rejects_concurrent_index_change_during_prompt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let _guard = setup_reset_snapshot_test_repo(temp.path()).await;

        fs::write("a.txt", b"v1\n").expect("write a.txt v1");
        let _c1 = commit_all_for_reset_test("commit 1").await;

        fs::write("a.txt", b"v2\n").expect("write a.txt v2");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("stage a.txt v2");

        let index_path = path::index();
        let lock_path = crate::utils::index_tx::git_lock_path(&index_path);

        // 1. Capture pre-prompt baseline index + SHA-256.
        let (mut snapshot_index, baseline_sha) =
            load_index_and_baseline_sha256_nofollow(&index_path).expect("load patch baseline");
        assert!(baseline_sha.is_some(), "index must exist");

        // 2. Simulate a concurrent `add` while the interactive patch prompt is open.
        fs::write("concurrent.txt", b"staged-during-prompt\n").expect("write concurrent.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "concurrent.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("concurrent add during prompt");
        let concurrent_index_bytes = fs::read(&index_path).expect("read concurrent index bytes");

        // 3. Attempting to publish the stale patch snapshot must fail closed and
        //    preserve the concurrent staged index byte-for-byte.
        let err = apply_reset_patch_pending_under_lock(
            &index_path,
            baseline_sha,
            &mut snapshot_index,
            vec![(
                "a.txt".to_string(),
                AppliedIndexBlob {
                    bytes: Some(b"v1\n".to_vec()),
                    mode: None,
                },
            )],
        )
        .await
        .expect_err("stale patch snapshot must be rejected when index changed during prompt");
        assert!(
            matches!(&err, ResetError::IndexSave(msg) if msg.contains("concurrent modification")),
            "expected concurrent modification IndexSave error, got {err:?}"
        );
        assert_eq!(
            fs::read(&index_path).expect("read index after refusal"),
            concurrent_index_bytes,
            "concurrent staged changes must remain byte-for-byte intact"
        );
        assert!(
            !lock_path.exists(),
            "refusal must not leave stale .libra/index.lock"
        );

        // 4. With a fresh matching baseline, patch publication succeeds and cleans up index.lock.
        let (mut fresh_index, fresh_sha) =
            load_index_and_baseline_sha256_nofollow(&index_path).expect("load fresh baseline");
        apply_reset_patch_pending_under_lock(
            &index_path,
            fresh_sha,
            &mut fresh_index,
            vec![(
                "a.txt".to_string(),
                AppliedIndexBlob {
                    bytes: Some(b"v1\n".to_vec()),
                    mode: None,
                },
            )],
        )
        .await
        .expect("fresh matching baseline must succeed");
        assert!(
            !lock_path.exists(),
            "successful patch apply must leave no stale .libra/index.lock"
        );
        let reloaded = load_existing_index_or_empty(&index_path).expect("reload updated index");
        assert!(
            reloaded.get("concurrent.txt", 0).is_some(),
            "concurrent.txt remains staged in fresh apply"
        );
    }
}
