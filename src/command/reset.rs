//! Reset command covering soft/mixed/hard/merge/keep behaviors to move HEAD and align the index or working tree to a chosen commit.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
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
        diff::{DiffAlgorithm, compute_unified_hunks},
        load_object, symlink_target_blob_bytes,
    },
    common_utils::parse_commit_msg,
    internal::{
        branch::{self, Branch},
        db::get_db_conn_instance,
        head::Head,
        patch_mode::{
            FileDiff, HunkUse, PatchApplyMode, PatchSessionKind, SessionOptions,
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
    execute_safe_inner(args, output, true).await
}

/// `reset` as an INTERNAL step of another sequencer command (cherry-pick's
/// `--ff`/`--skip`/`--abort`, `am`'s rollback).
///
/// #477 HF-01: those commands drive their own sequence row, so the
/// external-conclusion rule (ADR-HF-03 item 1) must not fire underneath them —
/// it is the user's own `libra reset` that concludes a stopped item.
pub(crate) async fn execute_safe_internal(args: ResetArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_inner(args, output, false).await
}

async fn execute_safe_inner(
    args: ResetArgs,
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
        return run_reset_patch(&args).await;
    }
    let result = run_reset(args, conclude_sequences)
        .await
        .map_err(CliError::from)?;
    render_reset_output(&result.output, output)?;
    for warning in result.warnings {
        emit_post_envelope_warning(warning);
    }
    Ok(())
}

struct ResetPatchCandidate {
    file: FileDiff,
    old_bytes: Vec<u8>,
}

async fn run_reset_patch(args: &ResetArgs) -> CliResult<()> {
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
    let mut index =
        Index::load(&index_path).map_err(|error| ResetError::IndexLoad(error.to_string()))?;
    let target_index = index_for_tree(&target_tree)?;
    let mut candidates =
        collect_reset_patch_candidates(&index, &target_index, &pathspecs, unstage)?;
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
    crate::utils::index_tx::publish(&index, &index_path)
        .map_err(|source| ResetError::IndexSave(source.to_string()))?;
    Ok(())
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
        if let Some(candidate) =
            build_reset_patch_candidate(&path, index_entry, target_entry, unstage)?
        {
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
        compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers)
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
enum ResetError {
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
            Self::PathspecWithSoft
            | Self::PathspecWithHard
            | Self::PathspecWithPreservingMode(_)
            | Self::PathspecSourceConflict
            | Self::PathspecFileNulRequiresFromFile => Some(128),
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

/// Pre-operation-boundary `core.bare` validation for `libra reset` (RS-02 /
/// ADR-RS-03). Wired into `src/cli.rs` before the Operation v2 middleware so
/// an unparseable `core.bare` reports `LBR-CLI-002` (exit 129) instead of
/// tripping Operation v2's `snapshot.rs` working-copy scan (`LBR-INTERNAL-001`).
pub(crate) async fn validate_core_bare_preflight(args: &ResetArgs) -> CliResult<()> {
    if args.soft || args.patch || args.recover {
        return Ok(());
    }
    if util::try_get_storage_path(None).is_err() {
        return Ok(());
    }
    is_bare_repository()
        .await
        .map(|_| ())
        .map_err(CliError::from)?;

    // I670-01 / ADR-I670-02: if an implicit unborn mixed/hard reset sees a
    // symlinked index, fail closed with `LBR-CLI-003` before Operation v2's
    // pre-command snapshot tries to parse the symlink target as an index.
    if !args.merge
        && !args.keep
        && args.target.is_none()
        && !args.pathspec_separator
        && args.pathspecs.is_empty()
        && args.pathspec_from_file.is_none()
        && matches!(Head::current_commit_result().await, Ok(None))
        && fs::symlink_metadata(path::index()).is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(CliError::from(ResetError::SymlinkIndexUnsupported));
    }

    Ok(())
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

    match crate::internal::config::ConfigKv::get("core.bare").await {
        Ok(Some(entry)) => crate::internal::config::parse_git_bool(&entry.value)
            .ok_or(ResetError::InvalidCoreBare(entry.value)),
        Ok(None) => Ok(false),
        Err(error) => Err(ResetError::CoreBareRead(error.to_string())),
    }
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

async fn run_reset(
    args: ResetArgs,
    conclude_sequences: bool,
) -> Result<ResetExecution, ResetError> {
    util::require_repo().map_err(|_| ResetError::NotInRepo)?;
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
    let previous_commit = Head::current_commit().await.map(|hash| hash.to_string());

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

        let target = resolve_pathspec_target(&request.target).await?;
        reject_bare_repository_for_mode(mode).await?;
        let changed_paths = reset_pathspecs(&request.pathspecs, &target, refresh).await?;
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
            warnings: Vec::new(),
        });
    }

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
            let files_unstaged = clear_index_for_unborn_head()?;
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
                warnings: Vec::new(),
            });
        }
    }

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
    let mut reset_stats = perform_reset(target_commit_id, mode, &request.target, refresh).await?;

    // The reset itself is already durable, so a bookkeeping failure only adds a
    // warning (exit 0) naming the command that finishes the leftover state.
    // Resets run as an internal step of cherry-pick/am keep their caller's
    // sequence intact.
    //
    // ADR-HF-03 item 5 (#477 HF-26): promote/clear an in-progress merge first.
    // A merge-autostash promotion failure leaves both merge sidecars and must
    // not touch cherry-pick/revert state.
    let mut skip_sequence_conclusion = false;
    if conclude_sequences {
        match stopped_merge {
            Ok(None) => {}
            Ok(Some(snapshot)) => {
                match crate::command::merge::conclude_stopped_merge(snapshot).await {
                    Ok(notes) => reset_stats.warnings.extend(notes),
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
        match Index::load(path::index()) {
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

    let index = Index::load(path::index()).map_err(|e| ResetError::IndexLoad(e.to_string()))?;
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

fn clear_index_for_unborn_head() -> Result<usize, ResetError> {
    let index_path = path::index();
    let existing_entries = match fs::symlink_metadata(&index_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ResetError::SymlinkIndexUnsupported);
            }
            let existing =
                Index::load(&index_path).map_err(|e| ResetError::IndexLoad(e.to_string()))?;
            all_index_paths(&existing).len()
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
        Err(err) => {
            return Err(ResetError::IndexSave(format!(
                "failed to inspect index '{}': {err}",
                index_path.display()
            )));
        }
    };

    let parent = index_path.parent().ok_or_else(|| {
        ResetError::IndexSave(format!(
            "index path '{}' has no parent",
            index_path.display()
        ))
    })?;
    let empty = Index::new();
    crate::utils::index_tx::publish(&empty, &index_path)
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
    let index_file_mtime = fs::metadata(&index_file)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let mut index = Index::load(&index_file).map_err(|e| ResetError::IndexLoad(e.to_string()))?;

    // Containment and parsing (RS-11 / ADR-RS-13): compile the whole pathspec
    // list against the current working directory and repository worktree so
    // plain names match files and directory prefixes (including `.`, `./`, and
    // subdir-relative paths), wildcards/` :(magic)` keep their shared-engine
    // semantics, and escaping paths (`..`) fail closed with `LBR-CLI-002`.
    let set = reset_pathspec_set(pathspecs)?;

    let mut all_candidates = all_index_paths(&target_index);
    all_candidates.extend(all_index_paths(&index));
    let candidates_pb: Vec<PathBuf> = all_candidates.iter().map(PathBuf::from).collect();

    if !(all_candidates.is_empty() && set.is_full_tree_match())
        && let Some(spec) = set.unmatched_positive_specs(&candidates_pb).first()
    {
        return Err(ResetError::PathspecNotMatched((*spec).to_string()));
    }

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
        for stage in 0..=3 {
            if index.remove(path_str, stage).is_some() {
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
            changed = true;
            changed_paths.push(path_str.clone());
        }
    }

    let mut index_dirty = changed;
    if refresh {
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
    let index =
        Index::load(path::index()).map_err(|error| ResetError::IndexLoad(error.to_string()))?;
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
    let workdir = util::working_dir();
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
) -> Result<bool, ResetError> {
    if blocking_worktree_ancestor_rel(workdir, rel_path)?.is_some() {
        return Ok(false);
    }
    worktree_entry_matches(&workdir.join(rel_path), mode, expected)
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
) -> Result<bool, ResetError> {
    if blocking_worktree_ancestor(relative_path)?.is_some() {
        return Ok(value.is_none());
    }
    let full_path = util::working_dir().join(relative_path);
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
    worktree_entry_matches(&full_path, index_mode_to_tree_mode(value.mode)?, &blob.data)
}

fn unmerged_paths(index: &Index) -> HashSet<PathBuf> {
    (1..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| PathBuf::from(&entry.name))
        .collect()
}

fn build_guarded_reset_plan(
    mode: ResetMode,
    current_index: &Index,
    head_index: &Index,
    target_index: Index,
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
                let _: git_internal::internal::object::blob::Blob = load_object(&value.hash)
                    .map_err(|error| {
                        object_load_error("blob", value.hash.to_string(), error.to_string())
                    })?;
            }
            worktree_updates.push((path, target_value));
            continue;
        }
        if let Some(blocker) = blocking_worktree_ancestor(&path)? {
            let blocker_path = blocker.strip_prefix(util::working_dir()).map_err(|error| {
                ResetError::WorktreeRead(format!(
                    "failed to normalize blocking ancestor {}: {error}",
                    blocker.display()
                ))
            })?;
            let blocker_current = current.get(blocker_path).copied();
            let tracked_blocker_is_safely_removed = blocker_current.is_some()
                && !target.contains_key(blocker_path)
                && worktree_matches_value(blocker_path, blocker_current)?;
            if !tracked_blocker_is_safely_removed {
                return Err(ResetError::LocalChangesWouldBeOverwritten {
                    mode: mode.as_str(),
                    path: blocker_path.display().to_string(),
                });
            }
        }
        let current_value = current.get(&path).copied();
        let head_value = head.get(&path).copied();
        let target_value = target.get(&path).copied();
        let worktree_matches_index = worktree_matches_value(&path, current_value)?;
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
    let index_path = path::index();
    match fs::read(&index_path) {
        Ok(bytes) => Ok(IndexSnapshot {
            existed: true,
            bytes,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(IndexSnapshot {
            existed: false,
            bytes: Vec::new(),
        }),
        Err(error) => Err(ResetError::IndexLoad(error.to_string())),
    }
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
    let full_path = util::working_dir().join(relative_path);
    match fs::symlink_metadata(&full_path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => fs::remove_file(&full_path).map_err(|error| {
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

fn write_guarded_worktree_value(
    relative_path: &Path,
    value: ResetIndexValue,
) -> Result<(), ResetError> {
    if let Some(blocker) = blocking_worktree_ancestor(relative_path)? {
        return Err(ResetError::WorktreeRestore(format!(
            "refusing to write '{}' through non-directory or symlink ancestor '{}'",
            relative_path.display(),
            blocker.display()
        )));
    }
    let full_path = util::working_dir().join(relative_path);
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
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::remove_file(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to replace symlink {}: {error}",
                    full_path.display()
                ))
            })?;
        }
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir(&full_path).map_err(|error| {
                ResetError::WorktreeRestore(format!(
                    "failed to replace directory {}: {error}",
                    full_path.display()
                ))
            })?;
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
    write_worktree_entry(&full_path, mode, &blob.data)
}

fn apply_guarded_worktree_updates_with_snapshot(
    updates: &[(PathBuf, Option<ResetIndexValue>)],
    snapshot: Option<&mut HardWorktreeSnapshot>,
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
        write_guarded_worktree_value(path, value)?;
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
    let workdir = util::working_dir();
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
fn restore_worktree_snapshots(snapshots: &[WorktreePathSnapshot]) -> Result<(), ResetError> {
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
                write_worktree_entry(&full_path, mode, &blob.data)?;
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
    let current_index =
        Index::load(path::index()).map_err(|error| ResetError::IndexLoad(error.to_string()))?;
    let head_index = index_for_commit(&old_oid)?;
    let target_index = index_for_commit(&target_commit_id)?;
    let mut plan =
        build_guarded_reset_plan(ResetMode::Merge, &current_index, &head_index, target_index)?;
    let index_snapshot = capture_index_snapshot()?;
    let index_file_mtime = fs::metadata(path::index())
        .ok()
        .and_then(|meta| meta.modified().ok());
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(ResetError::Config)?;
    let mut worktree_snapshot =
        HardWorktreeSnapshot::capture_guarded_updates(&plan.worktree_updates)?;

    let mut index_written = false;
    let apply_result = (|| {
        let stats = apply_guarded_worktree_updates_with_snapshot(
            &plan.worktree_updates,
            Some(&mut worktree_snapshot),
        )?;
        refresh_reset_index_stat(
            &mut plan.target_index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
        maybe_inject_after_guarded_worktree_failure(stats.files_restored)?;
        post_worktree_check()?;
        index_written = true;
        crate::utils::index_tx::publish(&plan.target_index, &path::index())
            .map_err(|error| ResetError::IndexSave(error.to_string()))?;
        Ok(stats)
    })();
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
    let current_index =
        Index::load(path::index()).map_err(|error| ResetError::IndexLoad(error.to_string()))?;
    let head_index = index_for_commit(&old_oid)?;
    let target_index = index_for_commit(&target_commit_id)?;
    let mut plan =
        build_guarded_reset_plan(ResetMode::Keep, &current_index, &head_index, target_index)?;
    let index_snapshot = capture_index_snapshot()?;
    let index_file_mtime = fs::metadata(path::index())
        .ok()
        .and_then(|meta| meta.modified().ok());
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(ResetError::Config)?;
    let mut worktree_snapshot =
        HardWorktreeSnapshot::capture_guarded_updates(&plan.worktree_updates)?;

    let mut index_written = false;
    let apply_result = (|| {
        let stats = apply_guarded_worktree_updates_with_snapshot(
            &plan.worktree_updates,
            Some(&mut worktree_snapshot),
        )?;
        refresh_reset_index_stat(
            &mut plan.target_index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
        post_worktree_check()?;
        index_written = true;
        crate::utils::index_tx::publish(&plan.target_index, &path::index())
            .map_err(|error| ResetError::IndexSave(error.to_string()))?;
        Ok(stats)
    })();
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

async fn perform_guarded_reset(
    target_commit_id: ObjectHash,
    old_oid: ObjectHash,
    current_head_state: Option<Head>,
    mode: ResetMode,
    target_ref_str: &str,
) -> Result<ResetStats, ResetError> {
    if matches!(mode, ResetMode::Merge) {
        return perform_merge_reset_with_hook(
            target_commit_id,
            old_oid,
            current_head_state,
            target_ref_str,
            maybe_inject_merge_apply_failure,
        )
        .await;
    }
    perform_keep_reset_with_hook(
        target_commit_id,
        old_oid,
        current_head_state,
        target_ref_str,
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
        let storage_path = util::try_get_storage_path(None).map_err(|source| {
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
        let workdir = util::working_dir();
        let workdir_fd = crate::utils::beneath::open_root(&workdir).map_err(|error| {
            ResetError::WorktreeRead(format!("failed to open working directory: {error}"))
        })?;
        let current_index = Index::load(path::index()).ok();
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
        let workdir = util::working_dir();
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
                    fs::remove_file(&full_path).map_err(|error| {
                        ResetError::WorktreeRestore(format!(
                            "failed to clear {} during rollback: {error}",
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

async fn perform_reset(
    target_commit_id: ObjectHash,
    mode: ResetMode,
    target_ref_str: &str, // e.g, "HEAD~2"
    refresh: bool,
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
    if matches!(mode, ResetMode::Merge | ResetMode::Keep) {
        return perform_guarded_reset(
            target_commit_id,
            old_oid,
            current_head_state,
            mode,
            target_ref_str,
        )
        .await;
    }
    if matches!(mode, ResetMode::Hard) {
        let head_state = current_head_state
            .ok_or_else(|| ResetError::HeadUpdate("missing HEAD state for reset --hard".into()))?;
        return perform_hard_reset_durable(target_commit_id, old_oid, head_state, target_ref_str)
            .await;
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
    let stats = match apply_reset_side_effects(
        mode,
        &target_commit_id,
        &previously_tracked_paths,
        hard_snapshot.as_mut(),
        refresh,
    )
    .await
    {
        Ok(stats) => stats,
        Err(error) => {
            let rollback =
                rollback_reset_side_effects(mode, index_snapshot.as_ref(), hard_snapshot.as_ref());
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
        let rollback =
            rollback_reset_side_effects(mode, index_snapshot.as_ref(), hard_snapshot.as_ref());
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
            reset_index_to_commit_and_refresh_typed(target_commit_id, file_mode)?;
        }
        ResetMode::Hard => {
            reset_index_to_commit_typed(target_commit_id)?;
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
) -> Result<(), ResetError> {
    match mode {
        ResetMode::Soft => Ok(()),
        ResetMode::Mixed => {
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
            let index_rollback = match index_snapshot {
                Some(snapshot) => restore_index_snapshot(snapshot),
                None => Err(ResetError::IndexSave(
                    "missing pre-mutation index snapshot for rollback".into(),
                )),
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

fn install_target_entry_noreplace(
    workdir: &Path,
    full_path: &Path,
    rel_path: &Path,
    blob_oid: &ObjectHash,
    target_mode: u32,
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
                    created_parent_dirs.push(cur_rel.to_string_lossy().into_owned());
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
        fs::remove_dir(full_path).map_err(|e| {
            ResetError::WorktreeRestore(format!(
                "failed to clear empty directory {}: {e}",
                full_path.display()
            ))
        })?;
    }
    if target_mode == 0o120000 {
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
    recovery::install_bytes_noreplace_fsync(
        full_path,
        &blob.data,
        recovery::InstallFileMode::Umask {
            executable: target_mode == 0o100755,
        },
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
                fs::remove_file(&full_path).map_err(|e| {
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
    // external edits).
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
                    recovery::write_file_atomic_fsync(&index_path, &bytes)
                        .map_err(|e| ResetError::IndexSave(format!("restore index backup: {e}")))?;
                }
                Err(recovery::ResetRecoveryError::NotFound(_)) => {}
                Err(e) => {
                    return Err(ResetError::IndexSave(format!(
                        "read index backup {backup_rel}: {e}"
                    )));
                }
            }
        }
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

    // Fail-closed before any mutation if atomic no-replace rename is unsupported.
    recovery::check_atomic_noreplace_supported(&recovery::recovery_dir(&gitdir))
        .map_err(map_recovery_err)?;

    let target_commit: Commit = load_object(&target_commit_id)
        .map_err(|e| object_load_error("commit", target_commit_id.to_string(), e.to_string()))?;
    let target_tree: Tree = load_object(&target_commit.tree_id)
        .map_err(|e| object_load_error("tree", target_commit.tree_id.to_string(), e.to_string()))?;
    let target_items = target_tree.get_plain_items_with_mode()?;
    let target_set_with_gitlinks: HashSet<PathBuf> =
        target_items.iter().map(|(p, _, _)| p.clone()).collect();
    let mut target_map: HashMap<PathBuf, (ObjectHash, TreeItemMode)> = HashMap::new();
    for (rel, oid, mode) in target_items {
        if mode != TreeItemMode::Commit {
            target_map.insert(rel, (oid, mode));
        }
    }

    let previously_tracked = tracked_paths_for_hard_reset(&old_oid)?;
    let unmerged_set = Index::load(path::index())
        .map(|idx| unmerged_paths(&idx))
        .unwrap_or_default();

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
        let blob: git_internal::internal::object::blob::Blob = load_object(oid)
            .map_err(|e| object_load_error("blob", oid.to_string(), e.to_string()))?;
        let matches = worktree_entry_matches_beneath(&workdir, rel, *mode, &blob.data)?;
        if !matches || unmerged_set.contains(rel) {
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

    for idx in 0..manifest.resources.len() {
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
            let now_id = capture_worktree_physical_identity(&workdir, &rel_path, "re-inspect")?;
            if now_id != manifest.resources[idx].pre_identity {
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
                    let _ = fs::remove_dir(&full_path);
                }
                Some(_) => {
                    fs::remove_file(&full_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "remove {} after backup: {e}",
                            rel_path.display()
                        ))
                    })?;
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
    manifest.removed_empty_dirs = removed_empty_dirs
        .into_iter()
        .map(|d| recovery::RemovedEmptyDirRecord {
            path: d.path.to_string_lossy().into_owned(),
            #[cfg(unix)]
            unix_mode: d.unix_mode,
            #[cfg(not(unix))]
            unix_mode: 0o755,
        })
        .collect();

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
            &mut manifest.resources[idx].created_parent_dirs,
        ) {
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
    let previous_index = Index::load(&index_path).unwrap_or_else(|_| Index::new());
    let mut new_index = index_for_commit(&target_commit_id)?;
    crate::utils::index_ext::preserve_skip_worktree_from(&previous_index, &mut new_index);
    let index_file_mtime = fs::metadata(&index_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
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
            let previous_idx = Index::load(&index_path).unwrap_or_else(|_| Index::new());
            let mut target_idx = index_for_commit(&target_oid).map_err(CliError::from)?;
            crate::utils::index_ext::preserve_skip_worktree_from(&previous_idx, &mut target_idx);
            let current_idx = recovery::capture_file_identity(&index_path).map_err(|e| {
                CliError::fatal(format!("failed to inspect index '{}': {e}", index_path.display()))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if current_idx != manifest.index_backup.post_identity {
                save_index_atomic_fsync(&target_idx, &index_path).map_err(CliError::from)?;
                manifest.index_backup.post_identity =
                    recovery::capture_file_identity(&index_path).map_err(|e| {
                        CliError::fatal(format!(
                            "failed to verify rebuilt index '{}': {e}",
                            index_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
            }
            let mut unreconciled_paths = Vec::new();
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
                            &mut res.created_parent_dirs,
                        )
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
    reset_index_to_commit_typed(commit_id).map_err(|e| e.to_string())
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

    let workdir = util::working_dir();
    // `get_plain_items` omits `160000` gitlinks, so the target set must be
    // taken with modes: otherwise a submodule the target tree still declares
    // would look "removed" and the loop below would try to `remove_file` the
    // submodule DIRECTORY (ADR-MG-01: submodule working trees are not Libra's
    // to delete).
    let target_files = tree.get_plain_items_with_mode()?;
    let target_files_set: HashSet<_> = target_files
        .iter()
        .map(|(path, _, _)| path.clone())
        .collect();
    let mut files_restored = 0;

    // Remove tracked files that should not exist in the target tree.
    for file_path in previously_tracked_paths {
        if !target_files_set.contains(file_path) {
            if blocking_worktree_ancestor_rel(&workdir, file_path)?.is_some() {
                continue;
            }
            let full_path = workdir.join(file_path);
            match fs::symlink_metadata(&full_path) {
                Ok(_) => {
                    fs::remove_file(&full_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "failed to remove file {}: {}",
                            file_path.display(),
                            e
                        ))
                    })?;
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

    // Restore files from target tree
    files_restored += restore_working_directory_from_tree_counted_typed(&tree, &workdir, "")?;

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

fn reset_index_to_commit_and_refresh_typed(
    commit_id: &ObjectHash,
    refresh_file_mode: Option<bool>,
) -> Result<(), ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;

    let index_file = path::index();
    let previous = Index::load(&index_file).unwrap_or_else(|_| Index::new());
    let index_file_mtime = fs::metadata(&index_file)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let mut index = Index::new();

    rebuild_index_from_tree_typed(&tree, &mut index, "")?;
    crate::utils::index_ext::preserve_skip_worktree_from(&previous, &mut index);
    preserve_unreplaced_entries_from(&previous, &mut index);
    if let Some(file_mode) = refresh_file_mode {
        let _ = refresh_reset_index_stat(
            &mut index,
            &util::working_dir(),
            file_mode,
            index_file_mtime,
        )?;
    }

    crate::utils::index_tx::publish(&index, &index_file)
        .map_err(|e| ResetError::IndexSave(e.to_string()))?;

    Ok(())
}

fn reset_index_to_commit_typed(commit_id: &ObjectHash) -> Result<(), ResetError> {
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| object_load_error("tree", commit.tree_id.to_string(), e.to_string()))?;

    let index_file = path::index();
    let previous = Index::load(&index_file).unwrap_or_else(|_| Index::new());
    let mut index = Index::new();

    rebuild_index_from_tree_typed(&tree, &mut index, "")?;
    // Git's `unpack_trees(reset)` preserves skip-worktree across the rebuild
    // (intent-to-add is not preserved: the path now has tree content).
    crate::utils::index_ext::preserve_skip_worktree_from(&previous, &mut index);

    crate::utils::index_tx::publish(&index, &index_file)
        .map_err(|e| ResetError::IndexSave(e.to_string()))?;

    Ok(())
}

fn rebuild_index_from_tree_typed(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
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
                rebuild_index_from_tree_typed(&subtree, index, &full_path)?;
            }
            // A `160000` gitlink records a SUBMODULE's commit id, which is not
            // an object of THIS repository — `Blob::load` would have panicked
            // trying to size it. Record the pointer verbatim (size 0) so the
            // rebuilt index keeps the submodule the tree declares, matching what
            // `ls-files`/`status` already expect of a gitlink index entry.
            TreeItemMode::Commit => {
                let mut entry = IndexEntry::new_from_blob(full_path, item.id, 0);
                entry.mode = tree_item_mode_to_index_mode(item.mode)?;
                index.add(entry);
            }
            _ => {
                // Add file to index - but don't modify working directory files
                // Use the blob hash from the tree, not from working directory
                // Get blob size for IndexEntry
                let blob = git_internal::internal::object::blob::Blob::load(&item.id)?;

                // Create IndexEntry with the tree's blob hash
                let mut entry =
                    IndexEntry::new_from_blob(full_path, item.id, blob.data.len() as u32);
                entry.mode = tree_item_mode_to_index_mode(item.mode)?;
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
pub(crate) fn restore_working_directory_from_tree(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
) -> Result<(), String> {
    restore_working_directory_from_tree_counted_typed(tree, workdir, prefix)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn restore_working_directory_from_tree_counted_typed(
    tree: &Tree,
    workdir: &Path,
    prefix: &str,
) -> Result<usize, ResetError> {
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
                if let Ok(meta) = fs::symlink_metadata(&file_path)
                    && (meta.file_type().is_symlink() || !meta.is_dir())
                {
                    fs::remove_file(&file_path).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "failed to replace non-directory {} with directory: {}",
                            file_path.display(),
                            e
                        ))
                    })?;
                }
                // Create directory
                fs::create_dir_all(&file_path).map_err(|e| {
                    ResetError::WorktreeRestore(format!(
                        "failed to create directory {}: {}",
                        file_path.display(),
                        e
                    ))
                })?;

                let subtree: Tree = load_object(&item.id)
                    .map_err(|e| object_load_error("tree", item.id.to_string(), e.to_string()))?;
                files_restored += restore_working_directory_from_tree_counted_typed(
                    &subtree, workdir, &full_path,
                )?;
            }
            // A `160000` gitlink points at a SUBMODULE's commit, which is not
            // an object of this repository and has no working-tree file of its
            // own: Libra never materializes submodule working trees (see
            // `TreeExt::get_plain_items`). Restoring one is a no-op rather than
            // a failed blob load.
            TreeItemMode::Commit => {}
            _ => {
                let blob = load_object::<git_internal::internal::object::blob::Blob>(&item.id)
                    .map_err(|e| object_load_error("blob", item.id.to_string(), e.to_string()))?;

                let rel_item = Path::new(&full_path);
                if let Some(blocker) = blocking_worktree_ancestor_rel(workdir, rel_item)? {
                    let blocker_abs = workdir.join(&blocker);
                    fs::remove_file(&blocker_abs).map_err(|e| {
                        ResetError::WorktreeRestore(format!(
                            "failed to replace non-directory {} with directory: {}",
                            blocker_abs.display(),
                            e
                        ))
                    })?;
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

                let needs_write =
                    !worktree_entry_matches_beneath(workdir, rel_item, item.mode, &blob.data)?;

                if needs_write {
                    write_worktree_entry(&file_path, item.mode, &blob.data)?;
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
        if mode != TreeItemMode::Link {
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
        return Ok(false);
    }

    if metadata.is_dir() {
        return Ok(false);
    }

    if !metadata.is_file() {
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

    if crate::utils::lfs::is_lfs_tracked(path)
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

fn write_worktree_entry(path: &Path, mode: TreeItemMode, content: &[u8]) -> Result<(), ResetError> {
    if mode == TreeItemMode::Link {
        return write_worktree_symlink(path, content);
    }

    // Replace atomically with the entry-mode permissions (ADR-FM-02/03); the
    // rename also replaces a symlink sitting at the path.
    crate::utils::worktree_blob::write_worktree_blob(
        path,
        content,
        mode == TreeItemMode::BlobExecutable,
    )
    .map_err(|error| {
        ResetError::WorktreeRestore(format!(
            "failed to write file {}: {}",
            path.display(),
            error
        ))
    })
}

#[cfg(unix)]
fn write_worktree_symlink(path: &Path, target: &[u8]) -> Result<(), ResetError> {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            return Err(ResetError::WorktreeRestore(format!(
                "cannot replace directory {} with symlink",
                path.display()
            )));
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
    let commit: Commit = load_object(commit_id)
        .map_err(|e| object_load_error("commit", commit_id.to_string(), e.to_string()))?;

    let first_line = parse_commit_msg(&commit.message)
        .0
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok(first_line)
}

fn tracked_paths_from_index() -> Result<HashSet<PathBuf>, ResetError> {
    let index = Index::load(path::index()).map_err(|e| ResetError::IndexLoad(e.to_string()))?;
    // `160000` gitlinks are excluded on purpose. Libra never materializes a
    // submodule working tree (ADR-MG-01), so whatever sits at that path was not
    // written by Libra and is not Libra's to remove — deleting it would destroy
    // either the user's submodule checkout or an unrelated file they left
    // there. (`tracked_paths_from_commit` gets this for free: `get_plain_items`
    // already skips gitlinks.)
    // Include stages 0..=3 so unmerged paths (stage 1/2/3, e.g. modify/delete
    // conflicts) are removed from the working tree when absent from the target
    // commit (#1012).
    Ok((0..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .filter(|entry| entry.mode & 0o170000 != 0o160000)
        .map(|entry| PathBuf::from(&entry.name))
        .collect())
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
        restore_worktree_snapshots(&file_snapshots).expect("roll back directory to file");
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
        restore_worktree_snapshots(&directory_snapshots).expect("roll back file to directory");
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

        let reset_forward =
            ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
        let err = execute_safe(reset_forward, &OutputConfig::default()).await;
        assert!(
            err.is_err(),
            "expected reset --hard to fail on z_conflict dir"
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

            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on z_conflict dir"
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

            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on z_conflict dir"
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

            let reset_forward =
                ResetArgs::try_parse_from(["reset", "--hard", &commit2.to_string()]).unwrap();
            let err = execute_safe(reset_forward, &OutputConfig::default()).await;
            assert!(
                err.is_err(),
                "expected reset --hard to fail on z_conflict dir"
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

        // Invalid core.bare fails closed with LBR-CLI-002 (exit 129) and exact ADR-RS-03 message.
        crate::internal::config::ConfigKv::set("core.bare", "maybe", false)
            .await
            .expect("set core.bare=maybe");
        let err = validate_core_bare_preflight(&hard_args)
            .await
            .expect_err("invalid core.bare must fail preflight");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(err.exit_code(), 129);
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
            worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data)
                .expect("smudged v1 matches pointer")
        );
        fs::write(&asset_path, &pointer_blob.data).expect("write literal pointer v1");
        assert!(
            worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data)
                .expect("literal pointer matches pointer")
        );
        fs::write(&asset_path, payload_v2).expect("restore v2");
        assert!(
            !worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data)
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
        let match_err = worktree_entry_matches(&asset_path, TreeItemMode::Blob, &pointer_blob.data)
            .expect_err("worktree_entry_matches must reject an LFS-tracked FIFO without blocking");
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
                &mut res.created_parent_dirs,
            )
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
}
