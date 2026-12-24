//! Stages changes for the next commit (`libra add`).
//!
//! Implements the `add` subcommand: parses pathspecs and mode flags, applies
//! ignore policy, classifies each path against the working
//! tree and the on-disk index, writes new blob objects under the repository's
//! object storage, and finally persists the updated index.
//!
//! Non-obvious responsibilities:
//! - Maps low-level [`GitError`] / [`io::Error`] variants into structured
//!   [`AddError`] cases that each carry stable error codes and human-readable
//!   hints (see the `From<AddError> for CliError` impl).
//! - Supports four output channels in `render_add_output`: JSON, quiet
//!   (warnings only on stderr), normal (summary), and verbose (per-path).
//! - Provides a "refresh-only" mode that updates index stat metadata without
//!   rewriting blobs.
//! - Filters the running `libra` executable from staging candidates so a
//!   self-build does not accidentally stage its own binary.
//! - Honors the `force` flag by folding ignored paths back into the visible
//!   change set before pathspec validation runs.

use std::{
    collections::BTreeSet,
    env,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{ObjectTrait, blob::Blob},
    },
};
use serde::Serialize;

use crate::{
    command::{
        diff::{DiffAlgorithm, compute_unified_hunks},
        status::{self, Changes},
    },
    internal::{
        ai::automation::{VCS_EVENT_POST_ADD, dispatch_current_repo_vcs_event_to_history},
        patch_mode::{
            FileDiff, HunkUse, PatchApplyMode, SessionOptions, apply_selected_hunks_to_blob,
            parse_unified_diff, run_session_with,
        },
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        object_ext::BlobExt,
        output::{self, OutputConfig},
        pathspec::{PathspecError, PathspecSet},
        util, worktree_conversion,
    },
};

const ADD_EXAMPLES: &str = "\
EXAMPLES:
    libra add .                        Stage all changes in current directory
    libra add src/main.rs              Stage a specific file
    libra add src/ tests/              Stage multiple paths
    libra add -A                       Stage all changes (adds, modifies, removes)
    libra add -u                       Update tracked files only (no new files)
    libra add --dry-run .              Preview what would be staged
    libra add -f ignored_file.log      Force-add an ignored file
    libra add -N new_file.txt          Record intent-to-add (no content staged)
    libra add --refresh                Refresh index metadata without staging
    libra add --resolved               Stage resolved unmerged paths
    libra add -p                       Interactively stage hunks";

/// Stage file contents for the next commit.
// EXAMPLES are wired via `#[command(after_help = ADD_EXAMPLES)]` and render
// at the bottom of `libra add --help`. The meta-commentary that used to live
// here as a `///` line leaked into clap's `--help` body (see
// `tests/command/add_test.rs::test_add_help_does_not_leak_impl_meta`).
#[derive(Parser, Debug, Default)]
#[command(after_help = ADD_EXAMPLES)]
pub struct AddArgs {
    /// pathspec... files & dir to add content from.
    #[clap(required = false)]
    pub pathspec: Vec<String>,

    /// Update the index not only where the working tree has a file matching pathspec but also where the index already has an entry. This adds, modifies, and removes index entries to match the working tree.
    ///
    /// If no pathspec is given when -A option is used, all files in the entire working tree are updated
    #[clap(short = 'A', long, group = "mode")]
    pub all: bool,

    /// Update the index just where it already has an entry matching **pathspec**.
    /// This removes as well as modifies index entries to match the working tree, but adds no new files.
    #[clap(short, long, group = "mode")]
    pub update: bool,

    /// Refresh index entries for all files currently in the index.
    ///
    /// This updates only the metadata (e.g. file stat information such as
    /// timestamps, file size, etc.) of existing index entries to match
    /// the working tree, without adding new files or removing entries.
    #[clap(long, group = "mode")]
    pub refresh: bool,

    /// more detailed output
    #[clap(short, long)]
    pub verbose: bool,

    /// allow adding otherwise ignored files
    #[clap(short = 'f', long)]
    pub force: bool,

    /// dry run: show what would be staged without changing the index.
    /// `-n` matches Git; `-d` is kept as a Libra-compatible alias.
    #[clap(short = 'n', long, visible_short_alias = 'd')]
    pub dry_run: bool,

    /// ignore errors
    #[clap(long)]
    pub ignore_errors: bool,

    /// Read pathspecs from a file, one per line (or NUL-separated with
    /// `--pathspec-file-nul`). Use `-` to read the list from stdin. Cannot be
    /// combined with `-p`/`--patch`, interactive mode, or pathspec arguments.
    #[clap(long = "pathspec-from-file", value_name = "FILE")]
    pub pathspec_from_file: Option<String>,

    /// Use NUL as the pathspec separator when reading from --pathspec-from-file.
    #[clap(long = "pathspec-file-nul")]
    pub pathspec_file_nul: bool,

    /// Override the executable bit recorded in the index for the matched paths:
    /// `+x` makes them executable (mode `100755`), `-x` clears it (`100644`).
    /// Mirrors Git's `add --chmod=(+|-)x`.
    #[clap(long = "chmod", value_name = "(+|-)x")]
    pub chmod: Option<String>,

    /// Re-stage tracked files from scratch, rewriting their blobs even when the
    /// content is unchanged (Git's `--renormalize`). Implies `-u`: only tracked
    /// files are processed, never untracked ones.
    #[clap(long)]
    pub renormalize: bool,

    /// Under `--dry-run`, classify pathspecs that match no add candidate against
    /// the configured ignore rules: ignored patterns are reported and make the
    /// run exit non-zero; others are skipped with a warning. Mirrors Git's
    /// `add --ignore-missing`, which requires `--dry-run`.
    #[clap(long = "ignore-missing", requires = "dry_run")]
    pub ignore_missing: bool,

    /// Stage only unmerged (conflict) paths after the working-tree copies have
    /// been resolved. Refuses to run together with `-u`/`-A`. Does not require
    /// a pathspec; a pathspec, when given, limits which unmerged paths are
    /// considered. Mirrors Git's `add --resolved`.
    #[clap(long)]
    pub resolved: bool,

    /// Allow updating entries that exist outside the sparse-checkout definition
    /// (skip-worktree). Without it such pathspecs are reported and `add` exits
    /// 1; with it the entry is staged and its skip-worktree bit is preserved.
    /// Mirrors Git's `add --sparse`.
    #[clap(long)]
    pub sparse: bool,

    /// Record intent-to-add entries (empty blob plus the index v3
    /// `intent_to_add` extended flag) for the matched paths without staging
    /// content. Mirrors Git's `add -N/--intent-to-add`; the worktree file is
    /// shown by `status`/`diff` as an unstaged new file until a later `add`
    /// stages its real content.
    #[clap(short = 'N', long = "intent-to-add")]
    pub intent_to_add: bool,

    /// Interactively choose hunks to stage (`add -p`).
    #[clap(short = 'p', long = "patch")]
    pub patch: bool,

    /// Auto-advance after each hunk decision (the `add -p` default). Last
    /// one wins against `--no-auto-advance`.
    #[clap(long = "auto-advance", overrides_with = "no_auto_advance")]
    pub auto_advance: bool,

    /// Stay on the current hunk after `y`/`n` and enable `>`/`<` file
    /// navigation. Requires `-p`.
    #[clap(long = "no-auto-advance", overrides_with = "auto_advance")]
    pub no_auto_advance: bool,
}

/// Domain error for `libra add`.
///
/// Each variant maps to a specific failure mode of the staging pipeline and is
/// translated into a [`CliError`] (with a stable code and hints) by the
/// `From<AddError> for CliError` impl below. Variants are not numbered in the
/// public API; classification happens inside that impl.
#[derive(thiserror::Error, Debug)]
pub enum AddError {
    /// No `.libra` directory was found walking up from the CWD. Surfaced as
    /// [`StableErrorCode::RepoNotFound`].
    #[error("not a libra repository (or any of the parent directories): .libra")]
    NotInRepo,
    /// The `lfs.lockEnforce` gate refused the operation (lore.md 2.8); the
    /// carried [`CliError`] already has its stable code and hints.
    #[error("{0}")]
    LockPolicy(CliError),
    /// A layer-owned overlay path was requested for staging (lore.md 2.4).
    /// Layers are purely local and must never enter a commit.
    #[error("'{path}' is a layer overlay path and cannot be staged ({count} such path(s))")]
    LayerPath { path: String, count: usize },
    /// A user-supplied pathspec matched neither tracked files, working-tree
    /// changes, nor an ignored entry — typically a typo. Mapped to
    /// [`StableErrorCode::CliInvalidTarget`].
    #[error("pathspec '{pathspec}' did not match any files")]
    PathspecNotMatched { pathspec: String },
    /// `add -u` pathspec named an untracked working-tree path that is not in
    /// the index (any stage). Distinct from [`Self::PathspecNotMatched`] so
    /// callers can tell "does not exist" from "exists but is not tracked".
    #[error("pathspec '{pathspec}' did not match any file(s) known to the index")]
    PathspecNotKnownToIndex { pathspec: String },
    /// The (canonical) pathspec resolves outside the repository working tree,
    /// for example via `..` traversal or an absolute path to another repo.
    #[error("'{path}' is outside repository at '{repo_root}'")]
    PathOutsideRepo { path: String, repo_root: PathBuf },
    /// `Index::load` failed — usually means a corrupt or truncated
    /// `.libra/index`. Mapped to [`StableErrorCode::RepoCorrupt`].
    #[error("unable to read index '{path}': {source}")]
    IndexLoad { path: PathBuf, source: GitError },
    /// Persisting the updated index back to disk failed (e.g. permission
    /// denied or out of space).
    #[error("unable to write index '{path}': {source}")]
    IndexSave { path: PathBuf, source: GitError },
    /// `Index::refresh` could not stat a tracked file in `--refresh` mode.
    #[error("failed to refresh '{path}': {source}")]
    RefreshFailed { path: PathBuf, source: GitError },
    /// Stat/read I/O error while refreshing unchanged tracked entries; the
    /// on-disk index is left unchanged (`issues/660` I660-26).
    #[error("failed to refresh '{path}': {detail}; index is not updated")]
    RefreshIo { path: String, detail: String },
    /// Building an [`IndexEntry`] from a worktree file failed (typically an
    /// `lstat`/`open` error).
    #[error("failed to create index entry for '{path}': {source}")]
    CreateIndexEntry { path: PathBuf, source: io::Error },
    /// The blob payload was written, but durable local bookkeeping for the
    /// cloud object index could not be registered.
    #[error("failed to store object for '{path}': {source}")]
    ObjectSave { path: PathBuf, source: io::Error },
    /// Batch publication of cloud object-index repair markers failed after
    /// the payloads were stored (ADR-OI-04 / M-BATCH B2).
    #[error("failed to store object: {source}")]
    ObjectIndexBatchFlush {
        stored_objects: usize,
        source: io::Error,
    },
    /// Path bytes are not valid UTF-8 — Libra's index does not yet preserve
    /// non-UTF-8 paths verbatim.
    #[error("path '{path}' is not valid UTF-8")]
    InvalidPathEncoding { path: PathBuf },
    /// Failure resolving the working directory (CWD missing, permission
    /// denied, etc.). The `From` impl below distinguishes "missing" (treated
    /// as `RepoNotFound`) from other I/O errors.
    #[error("failed to determine repository working directory: {source}")]
    Workdir { source: io::Error },
    /// The status engine failed before staging could proceed; the underlying
    /// [`status::StatusError`] is preserved as a source.
    #[error("failed to inspect repository status: {source}")]
    Status { source: status::StatusError },
    /// The shared Git-style pathspec parser rejected the user input.
    #[error("{source}")]
    Pathspec { source: PathspecError },
    /// Object-store construction or a tree read failed. The string is the
    /// I/O error, which names the storage path.
    #[error("{0}")]
    Storage(String),
}

impl From<std::io::Error> for AddError {
    fn from(error: std::io::Error) -> Self {
        AddError::Storage(error.to_string())
    }
}

impl From<AddError> for CliError {
    fn from(error: AddError) -> Self {
        match &error {
            AddError::LockPolicy(inner) => inner.clone(),
            AddError::LayerPath { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::LayerConflict)
                .with_hint("layer overlays are local-only; 'libra layer unapply' to remove them"),
            AddError::NotInRepo => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoNotFound)
                .with_hint("run 'libra init' to create a repository"),
            AddError::PathspecNotMatched { .. } | AddError::PathspecNotKnownToIndex { .. } => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("check the path and try again.")
                    .with_hint("use 'libra status' to inspect tracked and untracked files.")
            }
            AddError::PathOutsideRepo { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("all paths must be within the repository working tree"),
            AddError::IndexLoad { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the index file may be corrupted; try 'libra status' to verify"),
            AddError::IndexSave { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            AddError::RefreshFailed { .. } | AddError::RefreshIo { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            AddError::CreateIndexEntry { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            AddError::ObjectSave { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_detail("stored_objects", 1usize)
                .with_detail("staged", 0usize),
            AddError::ObjectIndexBatchFlush { stored_objects, .. } => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_detail("stored_objects", *stored_objects as u64)
                    .with_detail("staged", 0usize)
            }
            AddError::InvalidPathEncoding { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("path contains non-UTF-8 characters"),
            AddError::Workdir { source } => {
                if source.kind() == io::ErrorKind::NotFound {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::RepoNotFound)
                } else {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                }
            }
            AddError::Status { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("failed to compute working tree status"),
            AddError::Pathspec { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob"),
            AddError::Storage(_) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Structured output types
// ---------------------------------------------------------------------------

/// One entry in [`AddOutput::failed`]: a path that could not be staged when
/// `--ignore-errors` was set. The `message` is the rendered [`AddError`].
#[derive(Debug, Clone, Serialize)]
pub struct AddFailure {
    pub path: String,
    pub message: String,
}

/// One entry in [`AddOutput::chmod_rejected`]: a path whose index entry is not
/// a regular file (symlink `120000` / gitlink `160000`), so `--chmod` cannot
/// set or clear its executable bit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChmodRejection {
    pub path: String,
    /// The requested flip — `"+x"` or `"-x"`.
    pub flip: String,
}

/// Structured result of a single `libra add` invocation.
///
/// Built by [`run_add`] and consumed by `render_add_output` (text mode) or
/// emitted directly through `output::emit_json_data` (JSON mode). The fields
/// always reference paths relative to the working directory.
#[derive(Debug, Clone, Serialize)]
pub struct AddOutput {
    /// New files staged
    pub added: Vec<String>,
    /// Modified files staged
    pub modified: Vec<String>,
    /// Deleted files staged (tracked file no longer in worktree)
    pub removed: Vec<String>,
    /// Files whose metadata was refreshed (--refresh mode)
    pub refreshed: Vec<String>,
    /// Paths ignored by configured ignore sources (only when pathspec matches ignored files)
    pub ignored: Vec<String>,
    /// Paths that failed under --ignore-errors
    pub failed: Vec<AddFailure>,
    /// Pathspecs skipped under `--ignore-missing` (dry-run only). Surfaced as
    /// stderr warnings in text mode and as a machine-readable list in the JSON
    /// payload so agent callers can see what was skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// Paths refused under `--chmod` because their index entry is not a
    /// regular file (symlink/gitlink). Reported in text mode as
    /// `error: cannot chmod …` lines and in JSON as `chmod_rejected`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chmod_rejected: Vec<ChmodRejection>,
    /// Pathspecs that matched only skip-worktree (sparse-checkout) entries.
    /// Reported as the sparse diagnostic and exit 1; `--sparse` opts out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparse_paths: Vec<String>,
    /// Paths recorded as intent-to-add entries (empty blob plus the index v3
    /// extended flag) by `add -N`; under `--dry-run` they are only previewed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intent_to_add: Vec<String>,
    /// Whether this was a dry-run (no actual changes made)
    pub dry_run: bool,
}

impl AddOutput {
    /// Construct an empty result, preserving the user's `--dry-run` choice so
    /// downstream rendering can switch on it.
    fn empty(dry_run: bool) -> Self {
        Self {
            added: Vec::new(),
            modified: Vec::new(),
            removed: Vec::new(),
            refreshed: Vec::new(),
            ignored: Vec::new(),
            failed: Vec::new(),
            missing: Vec::new(),
            chmod_rejected: Vec::new(),
            sparse_paths: Vec::new(),
            intent_to_add: Vec::new(),
            dry_run,
        }
    }

    /// Sum of paths that produced an actual index change. Excludes
    /// `refreshed`, since refreshing only updates stat metadata.
    ///
    /// See: tests::add_output_total_and_empty in src/command/add.rs:840.
    fn total_staged(&self) -> usize {
        self.added.len() + self.modified.len() + self.removed.len()
    }

    /// True when no path was staged or refreshed. Used together with
    /// [`Self::ignored`] in [`check_ignored_only_error`] to detect the
    /// "everything was filtered out" failure mode.
    fn is_empty(&self) -> bool {
        self.total_staged() == 0 && self.refreshed.is_empty() && self.intent_to_add.is_empty()
    }

    fn wrote_index(&self) -> bool {
        !self.dry_run && !self.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Action tracking for add_a_file
// ---------------------------------------------------------------------------

/// The outcome of staging a single path. Returned by [`stage_a_file`] so the
/// caller can sort each path into the correct [`AddOutput`] bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedAction {
    Added,
    Modified,
    Removed,
    Unchanged,
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Result of [`validate_pathspecs`]: the canonicalised set of pathspecs that
/// should drive staging, plus any pathspecs that only matched
/// ignored entries (reported as warnings).
#[derive(Debug)]
struct ValidatedPathspecs {
    pathspecs: PathspecSet,
    ignored: Vec<String>,
    /// Pathspecs skipped under `--ignore-missing` because they matched no add
    /// candidate (dry-run only). Reported as stderr warnings and the JSON
    /// payload.
    missing: Vec<String>,
    /// Pathspecs that matched only skip-worktree entries (ADR-SW-04/05).
    sparse: Vec<String>,
}

#[derive(Clone, Copy)]
struct PathspecMatchContext<'a> {
    workdir: &'a Path,
    current_dir: &'a Path,
    ignore_case: bool,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Fire-and-forget entry used by the simple CLI dispatcher.
///
/// Functional scope:
/// - Delegates to [`execute_safe`] using the default [`OutputConfig`].
/// - On error, prints the rendered [`CliError`] to stderr and returns; the
///   process exit code is the dispatcher's responsibility.
///
/// Boundary conditions:
/// - Does not propagate errors, so callers that care about the exit status
///   should call [`execute_safe`] directly.
pub async fn execute(args: AddArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Structured entry point used by `cli::parse` and integration tests.
///
/// # Side Effects
/// - Runs the staging pipeline via [`run_add`].
/// - Persists index updates unless `--dry-run` or `--refresh` short-circuits the
///   write path.
/// - Renders success output and records process-level warnings for ignored or
///   partially failed pathspecs.
///
/// # Errors
/// Returns [`CliError`] when repository discovery fails, pathspec validation
/// fails, ignored paths block staging, object/index I/O fails, or output
/// rendering fails.
///
/// Functional scope:
/// - Runs the full staging pipeline via [`run_add`].
/// - Renders the [`AddOutput`] in the format the user requested
///   (`OutputConfig::is_json`, `quiet`, normal, verbose).
/// - Records a process-level warning (via [`output::record_warning`]) when any
///   path was ignored or fell through `--ignore-errors`.
///
/// Boundary conditions:
/// - Returns the same `Err(CliError)` produced by [`run_add`]; rendering only
///   runs after a successful staging pass.
///
/// See: tests::test_add_single_file in tests/command/add_test.rs:12.
pub async fn execute_safe(mut args: AddArgs, output: &OutputConfig) -> CliResult<()> {
    let verbose = args.verbose;
    let dry_run = args.dry_run;

    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CliError::command_usage(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'.",
        ));
    }

    // ADR-PSF-01/03: `--pathspec-from-file` cannot be combined with an interactive
    // mode or with command-line pathspec arguments — Git refuses both with
    // `cannot be used together` before any write. (`--edit`/`--interactive`
    // combinations are caught in `cli::classify_parse_error` ahead of declined
    // flag classification; standalone `--edit`/`--interactive` stay fail-closed
    // at parse time.)
    let from_file_requested = args.pathspec_from_file.is_some();
    if from_file_requested {
        if args.patch {
            return Err(CliError::command_usage(
                "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together",
            ));
        }
        if !args.pathspec.is_empty() {
            return Err(CliError::command_usage(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            ));
        }
    }

    // If --pathspec-from-file is specified, read and merge pathspecs.
    if let Some(file) = args.pathspec_from_file.take() {
        // ADR-PSF-01: the value `-` reads the list from stdin (never a worktree
        // file literally named `-`); anything else is a file path.
        let data = if file == PATHSPEC_FROM_FILE_STDIN {
            read_pathspec_stdin()?
        } else {
            std::fs::read(&file).map_err(|e| {
                CliError::fatal(format!("cannot read pathspec file '{}': {}", file, e))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        };
        args.pathspec
            .extend(parse_pathspec_file(&data, args.pathspec_file_nul)?);
    }

    // ADR-PSF-02 (issues/669): an empty `--pathspec-from-file` list without
    // whole-tree staging flags is a successful no-op with Git's diagnostic on
    // stderr, before loading or mutating the index.
    if from_file_requested
        && args.pathspec.is_empty()
        && !args.all
        && !args.update
        && !args.refresh
        && !args.renormalize
        && !args.resolved
        && !args.patch
    {
        if output.is_json() {
            render_add_output(
                &AddOutput::empty(dry_run),
                output,
                verbose,
                dry_run,
                args.refresh,
            )?;
        } else {
            eprintln!("Nothing specified, nothing added.");
        }
        return Ok(());
    }

    if (args.no_auto_advance || args.auto_advance) && !args.patch {
        let option = if args.no_auto_advance {
            "--no-auto-advance"
        } else {
            "--auto-advance"
        };
        return Err(CliError::fatal(format!(
            "the option '{option}' requires '--interactive/--patch'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.patch && args.resolved {
        return Err(CliError::command_usage(
            "options '--resolved' and '-p/--patch' cannot be used together",
        ));
    }
    if args.patch && (output.is_json() || args.dry_run) {
        return Err(patch_machine_mode_error(output, args.dry_run));
    }

    // ADR-OI-04: accumulate marker publication for the whole staging pass.
    // `run_add` flushes right before each index write so durable markers
    // never lag behind index content; the end flush publishes any remainder.
    util::objects_storage()?.begin_object_index_batch();
    let mut result = match run_add(&args).await {
        Ok(result) => {
            let batch_storage = util::objects_storage()?;
            let stored_objects = batch_storage.pending_object_index_batch_count();
            batch_storage.end_object_index_batch().map_err(|source| {
                AddError::ObjectIndexBatchFlush {
                    stored_objects,
                    source,
                }
            })?;
            result
        }
        Err(error) => {
            util::objects_storage()?.abort_object_index_batch();
            return Err(error);
        }
    };
    normalize_add_output_paths(&mut result);

    if args.patch {
        if result.wrote_index() {
            dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_ADD).await;
        }
        return Ok(());
    }

    // --- Render output ---
    render_add_output(&result, output, verbose, dry_run, args.refresh)?;

    // --- Warning tracking for ignored / partial failures / skipped pathspecs ---
    if !result.ignored.is_empty() || !result.failed.is_empty() || !result.missing.is_empty() {
        output::record_warning();
    }
    if result.wrote_index() {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_ADD).await;
    }

    // ADR-SW-05: sparse pathspecs exit 1 after rendering; text mode prints the
    // header, each pathspec, and the hint, while JSON carries `sparse_paths`.
    if !result.sparse_paths.is_empty() {
        if !output.is_json() {
            eprintln!(
                "The following paths and/or pathspecs matched paths that exist outside of your \
                 sparse-checkout definition, so will not be updated in the index:"
            );
            for path in &result.sparse_paths {
                eprintln!("    {path}");
            }
            eprintln!("hint: use 'libra add --sparse <path>' to update such entries");
            eprintln!(
                "hint: or clear the skip-worktree bit with 'libra update-index --no-skip-worktree <path>'"
            );
        }
        return Err(CliError::silent_exit(1));
    }

    // ADR-CH-02: a `--chmod` refusal exits 1 after rendering, warning
    // tracking, and event dispatch — the same "render then non-zero" model as
    // the ignored report. Text mode prints one `error: cannot chmod …` line
    // per refused path; JSON carries `chmod_rejected` on the envelope instead.
    if !result.chmod_rejected.is_empty() {
        if !output.is_json() {
            for rejection in &result.chmod_rejected {
                eprintln!(
                    "error: cannot chmod {} '{}'",
                    rejection.flip, rejection.path
                );
            }
        }
        return Err(CliError::silent_exit(1));
    }

    // ADR-IA-02 item 1 / M-EXIT E1-E2: a mixed ignored report exits 1 after
    // full rendering, warning tracking, and event dispatch (Git parity).
    // "Only ignored" forms never reach this point: `check_ignored_only_error`
    // returns `LBR-ADD-001` / 128 from `run_add` instead.
    if !result.ignored.is_empty() {
        return Err(CliError::silent_exit(1));
    }

    Ok(())
}

/// Git's `--pathspec-from-file` stdin sentinel and the bounded-stdin cap
/// (ADR-PSF-01).
const PATHSPEC_FROM_FILE_STDIN: &str = "-";
const PATHSPEC_FROM_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Read a `--pathspec-from-file=-` list from stdin, bounded. Any failure is a
/// hard `LBR-IO-001` error with zero writes (ADR-PSF-01 item 4).
fn read_pathspec_stdin() -> CliResult<Vec<u8>> {
    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take(PATHSPEC_FROM_FILE_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|error| {
            CliError::fatal(format!("cannot read pathspec list from stdin: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if data.len() as u64 > PATHSPEC_FROM_FILE_MAX_BYTES {
        return Err(CliError::fatal(format!(
            "pathspec list from stdin exceeds {PATHSPEC_FROM_FILE_MAX_BYTES} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(data)
}

/// Decode a `--pathspec-from-file` payload (ADR-PSF-01/02): NUL mode splits on
/// `0` and keeps every byte; otherwise lines split on `\n` with one trailing
/// `\r` stripped and one C-style quoted line decoded (Git's `unquote_c_style`).
/// Empty entries are dropped; a non-UTF-8 entry or malformed quoting is a hard
/// `LBR-IO-001` failure rather than a silent skip. The quote decoding is the
/// shared [`crate::utils::text::decode_c_quoted`] helper — no second state
/// machine lives here.
fn parse_pathspec_file(data: &[u8], nul: bool) -> CliResult<Vec<String>> {
    crate::utils::pathspec::parse_pathspec_file(data, nul).map_err(|err| match err {
        crate::utils::pathspec::PathspecFileError::InvalidUtf8 => {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        crate::utils::pathspec::PathspecFileError::BadlyQuoted { line, detail } => CliError::fatal(
            format!("line is badly quoted in --pathspec-from-file: {detail}: {line}"),
        )
        .with_stable_code(StableErrorCode::IoReadFailed),
    })
}

const CONFLICT_MARKER_SIZE: usize = 7;

/// Git `die_for_incompatible_opt3` for `-u` / `-A` / `--resolved`.
/// Kept out of the clap `mode` group so the diagnostic uses Git's
/// `cannot be used together` wording instead of clap's `cannot be used with`.
fn resolved_option_conflict(args: &AddArgs) -> Option<CliError> {
    if !args.resolved {
        return None;
    }
    if args.update && args.all {
        return Some(CliError::command_usage(
            "options '-u/--update', '-A/--all' and '--resolved' cannot be used together",
        ));
    }
    if args.update {
        return Some(CliError::command_usage(
            "options '-u/--update' and '--resolved' cannot be used together",
        ));
    }
    if args.all {
        return Some(CliError::command_usage(
            "options '-A/--all' and '--resolved' cannot be used together",
        ));
    }
    None
}

fn collect_unmerged_paths(index: &Index) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for stage in 1..=3 {
        for entry in index.tracked_entries(stage) {
            paths.insert(entry.name.clone());
        }
    }
    paths.into_iter().collect()
}

fn path_has_conflict_stages(index: &Index, name: &str) -> bool {
    let key = crate::utils::index_path::normalize(name);
    (1..=3).any(|stage| index.tracked(key.as_ref(), stage))
}

/// Stage a worktree entry, applying Git's `ce_mode_from_stat` rules to an
/// unmerged path before its conflict stages are removed. Git selects the
/// existing entry in stage order 2, 1, 3. Ordinary stage-0 and new paths keep
/// using the shared helper unchanged.
fn update_add_entry_preserving_unmerged_mode(
    index: &mut Index,
    mut entry: IndexEntry,
    file_mode: bool,
    symlinks_enabled: bool,
) {
    let key = crate::utils::index_path::normalize(&entry.name);
    let conflict_mode = [2, 1, 3]
        .into_iter()
        .find_map(|stage| index.get(key.as_ref(), stage).map(|existing| existing.mode));
    let Some(conflict_mode) = conflict_mode else {
        crate::utils::index_ext::update_preserving_file_mode_except_intent(index, entry, file_mode);
        return;
    };

    const FILE_TYPE: u32 = 0o170000;
    const REGULAR_FILE: u32 = 0o100000;
    const SYMLINK: u32 = 0o120000;
    if entry.mode & FILE_TYPE == REGULAR_FILE {
        if !symlinks_enabled && conflict_mode & FILE_TYPE == SYMLINK {
            entry.mode = conflict_mode;
        } else if !file_mode {
            entry.mode = if conflict_mode & FILE_TYPE == REGULAR_FILE {
                conflict_mode
            } else {
                0o100644
            };
        }
    }
    crate::utils::index_ext::update_preserving(
        index,
        entry,
        crate::utils::index_ext::FlagPreservation::ExceptIntentToAdd,
    );
}

fn clear_conflict_stages(
    index: &mut Index,
    name: &str,
) -> Option<(
    Option<crate::utils::index_tx::ResolveUndoStage>,
    Option<crate::utils::index_tx::ResolveUndoStage>,
    Option<crate::utils::index_tx::ResolveUndoStage>,
)> {
    let key = crate::utils::index_path::normalize(name);
    let capture = |idx: &Index, stage: u8| {
        idx.get(key.as_ref(), stage)
            .map(|entry| crate::utils::index_tx::ResolveUndoStage {
                mode: entry.mode,
                hash: entry.hash.to_string(),
            })
    };
    let s1 = capture(index, 1);
    let s2 = capture(index, 2);
    let s3 = capture(index, 3);
    for stage in 1..=3 {
        index.remove(key.as_ref(), stage);
    }
    if s1.is_some() || s2.is_some() || s3.is_some() {
        Some((s1, s2, s3))
    } else {
        None
    }
}

fn pathspec_looks_like_glob(raw: &str) -> bool {
    raw.contains('*') || raw.contains('?') || raw.contains('[')
}

/// Whether default (non-verbose, non-dry-run) add summaries should go to
/// stdout. Non-terminal stdout is silent, matching Git; tests default to
/// silent unless `LIBRA_ADD_TTY` is set (same idea as the pager's
/// `LIBRA_TEST` gate).
fn stdout_is_tty_for_add() -> bool {
    if env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_some() {
        return env::var_os("LIBRA_ADD_TTY").is_some();
    }
    io::stdout().is_terminal()
}

fn index_paths_any_stage(index: &Index) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    for stage in 0..=3 {
        for entry in index.tracked_entries(stage) {
            paths.insert(PathBuf::from(&entry.name));
        }
    }
    paths.into_iter().collect()
}

fn remove_all_stages(index: &mut Index, name: &str) {
    let key = crate::utils::index_path::normalize(name);
    for stage in 0..=3 {
        index.remove(key.as_ref(), stage);
    }
}

/// Git `merge-ll.c:is_conflict_marker_line` with a fixed marker size of 7.
fn is_conflict_marker_line(line: &[u8]) -> bool {
    if line.len() < CONFLICT_MARKER_SIZE + 1 {
        return false;
    }
    let first = line[0];
    if !matches!(first, b'=' | b'>' | b'<' | b'|') {
        return false;
    }
    if line[1..CONFLICT_MARKER_SIZE]
        .iter()
        .any(|&byte| byte != first)
    {
        return false;
    }
    let after = line[CONFLICT_MARKER_SIZE];
    if matches!(first, b'<' | b'>') && after != b' ' {
        return false;
    }
    after.is_ascii_whitespace()
}

fn line_is_binary(line: &[u8]) -> bool {
    line.contains(&0)
}

/// Git `merge-ll.c:has_conflict_markers` without `conflict-marker-size`.
fn file_has_conflict_markers(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let mut start = 0usize;
    for i in 0..=bytes.len() {
        if i != bytes.len() && bytes[i] != b'\n' {
            continue;
        }
        let end = if i < bytes.len() { i + 1 } else { i };
        let line = &bytes[start..end];
        if is_conflict_marker_line(line) {
            return true;
        }
        if line_is_binary(line) {
            return false;
        }
        start = i.saturating_add(1);
    }
    false
}

fn worktree_regular_file_has_markers(workdir: &Path, rel: &str) -> bool {
    let abs = workdir.join(rel);
    let Ok(meta) = abs.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    file_has_conflict_markers(&abs)
}

fn conflict_markers_error(paths: &[String]) -> CliError {
    let listing = paths
        .iter()
        .map(|path| format!("\t{path}"))
        .collect::<Vec<_>>()
        .join("\n");
    CliError::fatal(format!(
        "the following paths still have conflict markers:\n{listing}"
    ))
    .with_stable_code(StableErrorCode::ConflictUnresolved)
}

fn stage_resolved_path(
    file: &str,
    index: &mut Index,
    workdir: &Path,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<StagedAction, AddError> {
    let rel = Path::new(file);
    let index_key = crate::utils::index_path::normalize(file);
    let file_abs = workdir.join(rel);
    if !util::is_sub_path(&file_abs, workdir) {
        return Err(AddError::PathOutsideRepo {
            path: file.to_string(),
            repo_root: workdir.to_path_buf(),
        });
    }
    if crate::utils::worktree_layout::is_worktree_metadata(&file_abs, workdir) {
        return Ok(StagedAction::Unchanged);
    }

    if crate::command::status_untracked::tracked_path_has_symlink_leading_component(workdir, rel) {
        remove_all_stages(index, file);
        return Ok(StagedAction::Removed);
    }

    match file_abs.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            remove_all_stages(index, file);
            Ok(StagedAction::Removed)
        }
        Err(source) => Err(AddError::CreateIndexEntry {
            path: rel.to_path_buf(),
            source,
        }),
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(StagedAction::Unchanged),
        Ok(_) => {
            let pre_read = file_abs.symlink_metadata().ok();
            let blob = gen_blob_from_file(
                &file_abs,
                workdir,
                index,
                worktree_conversion::CleanMode::Normal,
            )
            .map_err(|source| AddError::CreateIndexEntry {
                path: rel.to_path_buf(),
                source,
            })?;
            blob.try_save().map_err(|source| AddError::ObjectSave {
                path: rel.to_path_buf(),
                source,
            })?;
            let entry =
                crate::command::verified_index_entry(rel, blob.id, workdir, pre_read.as_ref())
                    .map_err(|source| AddError::CreateIndexEntry {
                        path: rel.to_path_buf(),
                        source,
                    })?;
            update_add_entry_preserving_unmerged_mode(index, entry, file_mode, symlinks_enabled);
            for stage in 1..=3 {
                index.remove(index_key.as_ref(), stage);
            }
            Ok(StagedAction::Modified)
        }
    }
}

fn patch_machine_mode_error(output: &OutputConfig, dry_run: bool) -> CliError {
    if dry_run {
        CliError::command_usage("options '--dry-run' and '-p/--patch' cannot be used together")
    } else if output.is_json() {
        CliError::command_usage(
            "options '--json'/'--machine' and '-p/--patch' cannot be used together",
        )
    } else {
        CliError::command_usage("patch mode cannot be used with machine-readable output")
    }
}

struct PatchCandidate {
    file: FileDiff,
    old_bytes: Vec<u8>,
}

fn patch_bytes_are_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

fn abbrev7(hash: &ObjectHash) -> String {
    let hex = hash.to_string();
    hex.chars().take(7).collect()
}

fn worktree_index_mode(path: &Path) -> Option<u32> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return Some(0o120000);
    }
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            Some(0o100755)
        } else {
            Some(0o100644)
        }
    }
    #[cfg(not(unix))]
    {
        Some(0o100644)
    }
}

fn load_index_blob_bytes(hash: &ObjectHash, path: &str) -> Result<Vec<u8>, AddError> {
    let storage = util::objects_storage()?;
    let data = storage.get(hash).map_err(|source| AddError::ObjectSave {
        path: PathBuf::from(path),
        source: io::Error::other(source.to_string()),
    })?;
    let blob = Blob::from_bytes(&data, *hash).map_err(|source| AddError::ObjectSave {
        path: PathBuf::from(path),
        source: io::Error::other(format!("{source:?}")),
    })?;
    Ok(blob.data)
}

fn build_patch_header(
    path: &str,
    old_hash: &ObjectHash,
    new_hash: Option<&ObjectHash>,
    old_mode: u32,
    new_mode: Option<u32>,
    deleted: bool,
    binary: bool,
) -> String {
    let mut header = format!("diff --git a/{path} b/{path}\n");
    if deleted {
        header.push_str(&format!("deleted file mode {old_mode:06o}\n"));
        header.push_str(&format!("index {}..0000000\n", abbrev7(old_hash)));
        header.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
        return header;
    }
    let new_mode = new_mode.unwrap_or(old_mode);
    if old_mode != new_mode {
        header.push_str(&format!("old mode {old_mode:06o}\n"));
        header.push_str(&format!("new mode {new_mode:06o}\n"));
        header.push_str(&format!(
            "index {}..{}\n",
            abbrev7(old_hash),
            new_hash.map(abbrev7).unwrap_or_else(|| "0000000".into())
        ));
    } else {
        header.push_str(&format!(
            "index {}..{} {old_mode:06o}\n",
            abbrev7(old_hash),
            new_hash.map(abbrev7).unwrap_or_else(|| "0000000".into())
        ));
    }
    if binary {
        header.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
    } else {
        header.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    }
    header
}

fn collect_patch_candidate(
    rel: &Path,
    index: &Index,
    workdir: &Path,
) -> Result<Option<PatchCandidate>, AddError> {
    let path = crate::utils::index_path::key_from_path(rel).ok_or_else(|| {
        AddError::InvalidPathEncoding {
            path: rel.to_path_buf(),
        }
    })?;
    let Some(entry) = index.get(&path, 0) else {
        return Ok(None);
    };
    let old_bytes = load_index_blob_bytes(&entry.hash, &path)?;
    let abs = workdir.join(rel);
    let deleted = match std::fs::symlink_metadata(&abs) {
        Ok(_) => false,
        Err(source)
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            true
        }
        Err(source) => {
            return Err(AddError::CreateIndexEntry {
                path: rel.to_path_buf(),
                source,
            });
        }
    };
    let new_bytes = if deleted {
        Vec::new()
    } else {
        worktree_conversion::read_clean_blob_bytes(
            &abs,
            worktree_conversion::CleanMode::Normal,
            || crate::command::status_io_worker::index_has_text_crlf(Some(entry.hash)),
        )
        .map_err(|source| AddError::CreateIndexEntry {
            path: rel.to_path_buf(),
            source,
        })?
    };
    let new_mode = if deleted {
        None
    } else {
        worktree_index_mode(&abs)
    };
    let binary = patch_bytes_are_binary(&old_bytes) || patch_bytes_are_binary(&new_bytes);
    let new_blob = if binary {
        None
    } else {
        Some(Blob::from_content_bytes(new_bytes.clone()))
    };
    let header = build_patch_header(
        &path,
        &entry.hash,
        new_blob.as_ref().map(|blob| &blob.id),
        entry.mode,
        new_mode,
        deleted,
        binary,
    );
    if binary {
        return Ok(Some(PatchCandidate {
            file: FileDiff {
                path: path.clone(),
                header,
                old_mode: Some(entry.mode),
                new_mode,
                added: false,
                deleted,
                mode_change: new_mode.is_some_and(|mode| mode != entry.mode),
                binary: true,
                hunks: Vec::new(),
            },
            old_bytes,
        }));
    }
    let old_text = String::from_utf8(old_bytes.clone()).ok();
    let new_text = String::from_utf8(new_bytes).ok();
    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Ok(Some(PatchCandidate {
            file: FileDiff {
                path: path.clone(),
                header,
                old_mode: Some(entry.mode),
                new_mode,
                added: false,
                deleted,
                mode_change: new_mode.is_some_and(|mode| mode != entry.mode),
                binary: true,
                hunks: Vec::new(),
            },
            old_bytes,
        }));
    };
    let hunk_body = if old_text == new_text {
        String::new()
    } else {
        compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers)
    };
    if hunk_body.is_empty() && !deleted && new_mode.is_none_or(|mode| mode == entry.mode) {
        return Ok(None);
    }
    let mut patch = header;
    patch.push_str(&hunk_body);
    let mut files = parse_unified_diff(&patch).map_err(|source| AddError::ObjectSave {
        path: rel.to_path_buf(),
        source: io::Error::other(source.to_string()),
    })?;
    let Some(file) = files.pop() else {
        return Ok(None);
    };
    Ok(Some(PatchCandidate { file, old_bytes }))
}

#[allow(clippy::too_many_arguments)]
async fn run_patch_staging_in_memory(
    raw_pathspecs: &[String],
    workdir: &Path,
    storage_path: &Path,
    layer_scope: &crate::internal::worktree_scope::WorktreeScope,
    pathspec_ctx: PathspecMatchContext<'_>,
    index: &mut Index,
    no_auto_advance: bool,
    sparse: bool,
) -> CliResult<AddOutput> {
    let file_mode = crate::internal::config::core_file_mode().await?;
    let symlinks_enabled = crate::internal::config::core_symlinks().await?;
    let (visible_changes, _ignored_changes) =
        status::changes_to_be_staged_split_safe_with_ignore_case_and_file_mode(
            pathspec_ctx.ignore_case,
            file_mode,
            symlinks_enabled,
        )
        .map_err(|source| AddError::Status { source })?;
    let validated = validate_pathspecs(
        raw_pathspecs,
        pathspec_ctx,
        &visible_changes,
        &Changes::default(),
        index,
        false,
        false,
        true,
        false,
        sparse,
        false,
    )?;
    let mut files = visible_changes.modified;
    files.extend(visible_changes.deleted);
    let mut files = filter_candidates(&files, &validated.pathspecs);
    for tracked in index.tracked_files() {
        if !validated.pathspecs.matches_path(&tracked) || files.contains(&tracked) {
            continue;
        }
        let Some(path_key) = crate::utils::index_path::key_from_path(&tracked) else {
            continue;
        };
        let Some(entry) = index.get(&path_key, 0) else {
            continue;
        };
        let Some(mode) = worktree_index_mode(&workdir.join(&tracked)) else {
            continue;
        };
        if mode != entry.mode {
            files.push(tracked);
        }
    }
    filter_out_current_executable(&mut files, workdir);
    files.sort();
    files.dedup();

    crate::internal::layer::verify_staging_context(workdir, layer_scope)?;
    let owned: std::collections::HashSet<String> =
        crate::internal::layer::LayerStore::owned_path_set_strict(layer_scope)
            .await
            .map_err(|e| {
                CliError::fatal(format!(
                    "cannot verify layer-owned paths before staging: {e}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .into_iter()
            .collect();
    if !owned.is_empty() {
        let blocked: Vec<String> = files
            .iter()
            .filter_map(|file| crate::internal::layer::normalize_key(file))
            .filter(|key| owned.contains(key))
            .collect();
        if let Some(first) = blocked.first() {
            return Err(CliError::from(AddError::LayerPath {
                path: first.clone(),
                count: blocked.len(),
            }));
        }
    }

    let mut candidates = Vec::new();
    for file in &files {
        if crate::utils::worktree_layout::is_worktree_metadata(&workdir.join(file), workdir) {
            continue;
        }
        if let Some(candidate) = collect_patch_candidate(file, index, workdir)? {
            candidates.push(candidate);
        }
    }
    candidates.sort_by(|a, b| a.file.path.as_bytes().cmp(b.file.path.as_bytes()));

    let mut session_files: Vec<FileDiff> = candidates.iter().map(|c| c.file.clone()).collect();
    let editor = crate::command::editor::resolve_editor().await;
    {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut stdout = io::stdout();
        let edit_path = storage_path.join("ADD_EDIT.patch");
        let index_blobs = candidates.iter().map(|c| c.old_bytes.clone()).collect();
        run_session_with(
            &mut session_files,
            &mut input,
            &mut stdout,
            SessionOptions {
                auto_advance: !no_auto_advance,
                editor,
                edit_path: Some(edit_path.clone()),
                index_blobs,
                kind: crate::internal::patch_mode::PatchSessionKind::Stage,
            },
        )
        .map_err(|source| {
            CliError::fatal(format!("failed to read patch-mode input: {source}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let _ = std::fs::remove_file(&edit_path);
    }

    let mut add_output = AddOutput::empty(false);
    let mut pending: Vec<(usize, crate::internal::patch_mode::AppliedIndexBlob)> = Vec::new();
    for (i, file) in session_files.iter().enumerate() {
        let decided = file
            .hunks
            .iter()
            .any(|hunk| hunk.use_decision == HunkUse::Use);
        if !decided {
            continue;
        }
        let applied =
            apply_selected_hunks_to_blob(&candidates[i].old_bytes, file, PatchApplyMode::Stage)
                .map_err(|source| {
                    CliError::fatal(source.to_string())
                        .with_stable_code(StableErrorCode::RepoStateInvalid)
                })?;
        pending.push((i, applied));
    }
    if pending.is_empty() {
        return Ok(add_output);
    }

    let lock_paths: Vec<String> = pending
        .iter()
        .map(|(i, _)| session_files[*i].path.clone())
        .collect();
    crate::command::lfs::enforce_lock_policy(&lock_paths)
        .await
        .map_err(AddError::LockPolicy)?;

    for (i, applied) in pending {
        let path = &session_files[i].path;
        let path_key = crate::utils::index_path::key_from_path(Path::new(path))
            .unwrap_or_else(|| crate::utils::index_path::normalize(path).into_owned());
        match applied.bytes {
            None => {
                index.remove(&path_key, 0);
                add_output.removed.push(path.clone());
            }
            Some(bytes) => {
                let blob = Blob::from_content_bytes(bytes);
                blob.try_save().map_err(|source| AddError::ObjectSave {
                    path: PathBuf::from(path),
                    source,
                })?;
                let mut entry =
                    IndexEntry::new_from_blob(path_key.clone(), blob.id, blob.data.len() as u32);
                if let Some(mode) = applied.mode {
                    entry.mode = mode;
                } else if let Some(existing) = index.get(&path_key, 0) {
                    entry.mode = existing.mode;
                }
                crate::utils::index_ext::update_preserving_flags(index, entry);
                add_output.modified.push(path.clone());
            }
        }
    }
    let batch_storage = util::objects_storage()?;
    let stored_objects = batch_storage.pending_object_index_batch_count();
    batch_storage
        .flush_object_index_batch_replayed()
        .await
        .map_err(|source| AddError::ObjectIndexBatchFlush {
            stored_objects,
            source,
        })?;
    Ok(add_output)
}

/// Interactive hunk staging entrypoint used by `libra commit -p/--patch`.
///
/// Operates directly on the caller-supplied isolated `index` (caller must have
/// installed `path::with_index_override` pointing to the isolated index file)
/// and never writes the live `.libra/index`.
pub(crate) async fn run_commit_patch_staging(
    raw_pathspecs: &[String],
    index: &mut Index,
) -> CliResult<AddOutput> {
    let current_dir = util::cur_dir();
    let invocation = AddInvocation::from_cwd(current_dir)?;
    let layer_scope =
        crate::internal::worktree_scope::WorktreeScope::for_workdir(&invocation.workdir);
    crate::internal::layer::refresh_exclusion_snapshot(&layer_scope).await;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|error| {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let pathspec_ctx = PathspecMatchContext {
        workdir: &invocation.workdir,
        current_dir: &invocation.current_dir,
        ignore_case,
    };

    util::objects_storage()?.begin_object_index_batch();
    let result = run_patch_staging_in_memory(
        raw_pathspecs,
        &invocation.workdir,
        &invocation.storage,
        &layer_scope,
        pathspec_ctx,
        index,
        false,
        false,
    )
    .await;
    match result {
        Ok(add_output) => {
            let batch_storage = util::objects_storage()?;
            let stored_objects = batch_storage.pending_object_index_batch_count();
            batch_storage.end_object_index_batch().map_err(|source| {
                AddError::ObjectIndexBatchFlush {
                    stored_objects,
                    source,
                }
            })?;
            Ok(add_output)
        }
        Err(error) => {
            util::objects_storage()?.abort_object_index_batch();
            Err(error)
        }
    }
}

#[derive(Debug, Clone)]
struct InteractiveStatusItem {
    path: String,
    staged_stat: String,
    unstaged_stat: String,
    index_differs_from_head: bool,
    worktree_differs_from_index: bool,
}

fn read_interactive_line() -> io::Result<Option<String>> {
    let mut line = String::new();
    let n = io::stdin().read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()))
}

fn highlight_unique_prefixes(items: &[String]) -> Vec<String> {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            if item.is_empty() {
                return String::new();
            }
            for (idx, ch) in item.char_indices() {
                let end = idx + ch.len_utf8();
                let prefix = &item[..end];
                let unique = items
                    .iter()
                    .enumerate()
                    .all(|(j, other)| i == j || !other.starts_with(prefix));
                if unique {
                    return format!("[{prefix}]{}", &item[end..]);
                }
            }
            item.clone()
        })
        .collect()
}

fn apply_interactive_selection_line(line: &str, items: &[String], selected: &mut [bool]) {
    for raw_token in line.split(|c: char| c.is_whitespace() || c == ',') {
        if raw_token.is_empty() {
            continue;
        }
        let (unselect, token) = match raw_token.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, raw_token),
        };
        let target_val = !unselect;
        if token == "*" {
            for slot in selected.iter_mut() {
                *slot = target_val;
            }
            continue;
        }
        if let Some((start_s, end_s)) = token.split_once('-')
            && let Ok(start) = start_s.parse::<usize>()
        {
            let end = if end_s.is_empty() {
                Some(items.len())
            } else {
                end_s.parse::<usize>().ok()
            };
            if let Some(end) = end
                && start >= 1
                && start <= end
                && end <= items.len()
            {
                for slot in &mut selected[start - 1..end] {
                    *slot = target_val;
                }
                continue;
            }
        }
        if let Ok(num) = token.parse::<usize>()
            && num >= 1
            && num <= items.len()
        {
            selected[num - 1] = target_val;
            continue;
        }
        if let Some(exact) = items.iter().position(|item| item == token) {
            selected[exact] = target_val;
            continue;
        }
        let matches: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.starts_with(token))
            .map(|(idx, _)| idx)
            .collect();
        if matches.len() == 1 {
            selected[matches[0]] = target_val;
            continue;
        }
        eprintln!("Huh ({raw_token})?");
    }
}

fn count_text_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    newlines + usize::from(!bytes.ends_with(b"\n"))
}

fn diff_stat_label(old: Option<&[u8]>, new: Option<&[u8]>) -> String {
    let old_bin = old.is_some_and(patch_bytes_are_binary);
    let new_bin = new.is_some_and(patch_bytes_are_binary);
    if old_bin || new_bin {
        return "binary".to_string();
    }
    match (old, new) {
        (None, Some(new_b)) => format!("+{}/-0", count_text_lines(new_b)),
        (Some(old_b), None) => format!("+0/-{}", count_text_lines(old_b)),
        (Some(old_b), Some(new_b)) => {
            let (Ok(old_str), Ok(new_str)) =
                (std::str::from_utf8(old_b), std::str::from_utf8(new_b))
            else {
                return "binary".to_string();
            };
            let hunks = compute_unified_hunks(old_str, new_str, 0, &DiffAlgorithm::Myers);
            let mut added = 0usize;
            let mut deleted = 0usize;
            for line in hunks.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    added += 1;
                } else if line.starts_with('-') && !line.starts_with("---") {
                    deleted += 1;
                }
            }
            format!("+{added}/-{deleted}")
        }
        (None, None) => "nothing".to_string(),
    }
}

fn collect_head_tree_entries(
    tree: &git_internal::internal::object::tree::Tree,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, (ObjectHash, u32)>,
) -> CliResult<()> {
    use git_internal::internal::object::tree::TreeItemMode;
    for item in &tree.tree_items {
        let full_path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        if item.mode == TreeItemMode::Tree {
            let subtree: git_internal::internal::object::tree::Tree =
                crate::command::load_object(&item.id).map_err(|err| {
                    CliError::fatal(format!("failed to load HEAD tree '{}': {err}", item.id))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            collect_head_tree_entries(&subtree, &full_path, out)?;
        } else {
            let mode = match item.mode {
                TreeItemMode::Blob => 0o100644,
                TreeItemMode::BlobExecutable => 0o100755,
                TreeItemMode::Link => 0o120000,
                TreeItemMode::Commit => 0o160000,
                TreeItemMode::Tree => continue,
            };
            out.insert(full_path, (item.id, mode));
        }
    }
    Ok(())
}

async fn load_head_tree_map() -> CliResult<std::collections::BTreeMap<String, (ObjectHash, u32)>> {
    let mut map = std::collections::BTreeMap::new();
    let Some(head_oid) = crate::internal::head::Head::current_commit_result()
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to resolve HEAD: {err}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?
    else {
        return Ok(map);
    };
    let commit: git_internal::internal::object::commit::Commit =
        crate::command::load_object(&head_oid).map_err(|err| {
            CliError::fatal(format!("failed to load HEAD commit '{head_oid}': {err}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    let tree: git_internal::internal::object::tree::Tree =
        crate::command::load_object(&commit.tree_id).map_err(|err| {
            CliError::fatal(format!(
                "failed to load HEAD tree '{}': {err}",
                commit.tree_id
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    collect_head_tree_entries(&tree, "", &mut map)?;
    Ok(map)
}

fn read_worktree_entry_for_interactive(
    abs: &Path,
    index_hash: Option<ObjectHash>,
) -> Result<Option<(Vec<u8>, u32)>, AddError> {
    let meta = match std::fs::symlink_metadata(abs) {
        Ok(m) => m,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(source) => {
            return Err(AddError::CreateIndexEntry {
                path: abs.to_path_buf(),
                source,
            });
        }
    };
    if meta.file_type().is_symlink() {
        let target = crate::command::read_symlink_blob_bytes(abs).map_err(|source| {
            AddError::CreateIndexEntry {
                path: abs.to_path_buf(),
                source,
            }
        })?;
        return Ok(Some((target, 0o120000)));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    let bytes = worktree_conversion::read_clean_blob_bytes_for_staging(
        abs,
        worktree_conversion::CleanMode::Normal,
        || crate::command::status_io_worker::index_has_text_crlf(index_hash),
    )
    .map_err(|source| AddError::CreateIndexEntry {
        path: abs.to_path_buf(),
        source,
    })?;
    let mode = worktree_index_mode(abs).unwrap_or(0o100644);
    Ok(Some((bytes, mode)))
}

fn collect_interactive_status_items(
    head_map: &std::collections::BTreeMap<String, (ObjectHash, u32)>,
    index: &Index,
    workdir: &Path,
    pathspecs: &PathspecSet,
    file_mode: bool,
) -> CliResult<Vec<InteractiveStatusItem>> {
    let mut all_paths = BTreeSet::new();
    for path in head_map.keys() {
        if pathspecs.matches_path(Path::new(path)) {
            all_paths.insert(path.clone());
        }
    }
    for entry in index.tracked_entries(0) {
        if pathspecs.matches_path(Path::new(&entry.name)) {
            all_paths.insert(entry.name.clone());
        }
    }

    let mut items = Vec::new();
    for path in all_paths {
        let head_entry = head_map.get(&path).copied();
        let path_key = crate::utils::index_path::normalize(&path);
        let idx_entry = index.get(path_key.as_ref(), 0).map(|e| (e.hash, e.mode));

        let index_differs_from_head = match (head_entry, idx_entry) {
            (Some((hh, hm)), Some((ih, im))) => hh != ih || (file_mode && hm != im),
            (None, None) => false,
            _ => true,
        };

        let abs = workdir.join(&path);
        let wt = read_worktree_entry_for_interactive(&abs, idx_entry.map(|(h, _)| h))?;
        let worktree_differs_from_index = match (idx_entry, &wt) {
            (Some((ih, im)), Some((wb, wm))) => {
                let wh = Blob::from_content_bytes(wb.clone()).id;
                wh != ih || (file_mode && *wm != im)
            }
            (Some(_), None) => true,
            (None, Some(_)) => true,
            (None, None) => false,
        };

        if !index_differs_from_head && !worktree_differs_from_index {
            continue;
        }

        let staged_stat = if !index_differs_from_head {
            "unchanged".to_string()
        } else {
            let head_bytes = match head_entry {
                Some((hh, _)) => Some(load_index_blob_bytes(&hh, &path)?),
                None => None,
            };
            let idx_bytes = match idx_entry {
                Some((ih, _)) => Some(load_index_blob_bytes(&ih, &path)?),
                None => None,
            };
            diff_stat_label(head_bytes.as_deref(), idx_bytes.as_deref())
        };

        let unstaged_stat = if !worktree_differs_from_index {
            "nothing".to_string()
        } else {
            let idx_bytes = match idx_entry {
                Some((ih, _)) => Some(load_index_blob_bytes(&ih, &path)?),
                None => None,
            };
            let wt_bytes = wt.as_ref().map(|(b, _)| b.as_slice());
            diff_stat_label(idx_bytes.as_deref(), wt_bytes)
        };

        items.push(InteractiveStatusItem {
            path,
            staged_stat,
            unstaged_stat,
            index_differs_from_head,
            worktree_differs_from_index,
        });
    }
    Ok(items)
}

fn print_interactive_status_rows(
    items: &[InteractiveStatusItem],
    selected: Option<&[bool]>,
    highlight_prefixes: bool,
) -> io::Result<()> {
    let mut stdout = io::stdout();
    writeln!(stdout, "           staged     unstaged path")?;
    let display_names: Vec<String> = if highlight_prefixes {
        let raw: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
        highlight_unique_prefixes(&raw)
    } else {
        items.iter().map(|i| i.path.clone()).collect()
    };
    for (idx, (item, display)) in items.iter().zip(display_names.iter()).enumerate() {
        let marker = if selected.is_some_and(|sel| sel[idx]) {
            '*'
        } else {
            ' '
        };
        writeln!(
            stdout,
            "{marker}{:>2}: {:>12} {:>12} {display}",
            idx + 1,
            item.staged_stat,
            item.unstaged_stat
        )?;
    }
    stdout.flush()
}

fn prompt_interactive_multi_select(
    items: &[InteractiveStatusItem],
    prompt: &str,
    immediate: bool,
) -> io::Result<Option<Vec<usize>>> {
    if items.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let paths: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
    let mut selected = vec![false; items.len()];
    loop {
        print_interactive_status_rows(items, Some(&selected), true)?;
        {
            let mut stdout = io::stdout();
            write!(stdout, "{prompt}>> ")?;
            stdout.flush()?;
        }
        let Some(line) = read_interactive_line()? else {
            return Ok(None);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        apply_interactive_selection_line(trimmed, &paths, &mut selected);
        if immediate {
            break;
        }
    }
    Ok(Some(
        selected
            .into_iter()
            .enumerate()
            .filter_map(|(idx, chosen)| chosen.then_some(idx))
            .collect(),
    ))
}

fn prompt_interactive_untracked_select(paths: &[String]) -> io::Result<Option<Vec<usize>>> {
    if paths.is_empty() {
        println!("No untracked files.");
        return Ok(Some(Vec::new()));
    }
    let highlighted = highlight_unique_prefixes(paths);
    let mut selected = vec![false; paths.len()];
    loop {
        {
            let mut stdout = io::stdout();
            for (idx, display) in highlighted.iter().enumerate() {
                let marker = if selected[idx] { '*' } else { ' ' };
                writeln!(stdout, "{marker}{:>2}: {display}", idx + 1)?;
            }
            write!(stdout, "Add untracked>> ")?;
            stdout.flush()?;
        }
        let Some(line) = read_interactive_line()? else {
            return Ok(None);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        apply_interactive_selection_line(trimmed, paths, &mut selected);
    }
    Ok(Some(
        selected
            .into_iter()
            .enumerate()
            .filter_map(|(idx, chosen)| chosen.then_some(idx))
            .collect(),
    ))
}

fn flush_isolated_index(index: &Index, isolated_path: &Path) -> CliResult<()> {
    crate::utils::index_tx::write_external_index(
        index,
        isolated_path,
        #[cfg(unix)]
        None,
    )
    .map_err(|source| {
        CliError::fatal(format!(
            "failed to save interactive index '{}': {source}",
            isolated_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

/// Interactive menu staging entrypoint used by `libra commit --interactive`.
///
/// Mirrors Git's `add --interactive` menu (`status`, `update`, `revert`,
/// `add untracked`, `patch`, `diff`, `quit`, `help`) on the caller-supplied
/// isolated index copy. Never writes the live `.libra/index`.
pub(crate) async fn run_commit_interactive_staging(
    raw_pathspecs: &[String],
    index: &mut Index,
    isolated_path: &Path,
) -> CliResult<()> {
    let current_dir = util::cur_dir();
    let invocation = AddInvocation::from_cwd(current_dir)?;
    let layer_scope =
        crate::internal::worktree_scope::WorktreeScope::for_workdir(&invocation.workdir);
    crate::internal::layer::refresh_exclusion_snapshot(&layer_scope).await;
    let file_mode = crate::internal::config::core_file_mode().await?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|error| {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let pathspec_ctx = PathspecMatchContext {
        workdir: &invocation.workdir,
        current_dir: &invocation.current_dir,
        ignore_case,
    };
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        raw_pathspecs,
        pathspec_ctx.current_dir,
        pathspec_ctx.workdir,
        pathspec_ctx.ignore_case,
    )
    .map_err(|source| AddError::Pathspec { source })?;

    let head_map = load_head_tree_map().await?;
    let io_err = |e: io::Error| {
        CliError::fatal(format!("failed to read interactive input: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    };

    // Show initial status table on entry (matching Git `git add -i` / `git commit --interactive`).
    let initial_items = collect_interactive_status_items(
        &head_map,
        index,
        &invocation.workdir,
        &pathspecs,
        file_mode,
    )?;
    if !initial_items.is_empty() {
        print_interactive_status_rows(&initial_items, None, false).map_err(io_err)?;
    }

    loop {
        {
            let mut stdout = io::stdout();
            writeln!(stdout, "\n*** Commands ***")
                .and_then(|()| {
                    writeln!(
                        stdout,
                        "  1: [s]tatus\t  2: [u]pdate\t  3: [r]evert\t  4: [a]dd untracked"
                    )
                })
                .and_then(|()| {
                    writeln!(
                        stdout,
                        "  5: [p]atch\t  6: [d]iff\t  7: [q]uit\t  8: [h]elp"
                    )
                })
                .and_then(|()| write!(stdout, "What now> "))
                .and_then(|()| stdout.flush())
                .map_err(io_err)?;
        }

        let Some(raw_cmd) = read_interactive_line().map_err(io_err)? else {
            break;
        };
        let cmd = raw_cmd.trim();
        if cmd.is_empty() {
            continue;
        }
        let lower = cmd.to_ascii_lowercase();
        let choice = if cmd == "1" || "status".starts_with(&lower) {
            Some(1)
        } else if cmd == "2" || "update".starts_with(&lower) {
            Some(2)
        } else if cmd == "3" || "revert".starts_with(&lower) {
            Some(3)
        } else if cmd == "4" || "add untracked".starts_with(&lower) {
            Some(4)
        } else if cmd == "5" || "patch".starts_with(&lower) {
            Some(5)
        } else if cmd == "6" || "diff".starts_with(&lower) {
            Some(6)
        } else if cmd == "7" || "quit".starts_with(&lower) {
            Some(7)
        } else if cmd == "8" || cmd == "?" || "help".starts_with(&lower) {
            Some(8)
        } else {
            None
        };

        match choice {
            Some(1) => {
                let items = collect_interactive_status_items(
                    &head_map,
                    index,
                    &invocation.workdir,
                    &pathspecs,
                    file_mode,
                )?;
                print_interactive_status_rows(&items, None, false).map_err(io_err)?;
            }
            Some(2) => {
                let items: Vec<InteractiveStatusItem> = collect_interactive_status_items(
                    &head_map,
                    index,
                    &invocation.workdir,
                    &pathspecs,
                    file_mode,
                )?
                .into_iter()
                .filter(|item| item.worktree_differs_from_index)
                .collect();
                let Some(chosen) =
                    prompt_interactive_multi_select(&items, "Update", false).map_err(io_err)?
                else {
                    break;
                };
                if !chosen.is_empty() {
                    let chosen_paths: Vec<String> =
                        chosen.iter().map(|&idx| items[idx].path.clone()).collect();
                    crate::internal::layer::verify_staging_context(
                        &invocation.workdir,
                        &layer_scope,
                    )?;
                    let owned: std::collections::HashSet<String> =
                        crate::internal::layer::LayerStore::owned_path_set_strict(&layer_scope)
                            .await
                            .map_err(|e| {
                                CliError::fatal(format!(
                                    "cannot verify layer-owned paths before staging: {e}"
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed)
                            })?
                            .into_iter()
                            .collect();
                    if !owned.is_empty() {
                        let blocked: Vec<String> = chosen_paths
                            .iter()
                            .filter_map(|p| crate::internal::layer::normalize_key(Path::new(p)))
                            .filter(|key| owned.contains(key))
                            .collect();
                        if let Some(first) = blocked.first() {
                            return Err(CliError::from(AddError::LayerPath {
                                path: first.clone(),
                                count: blocked.len(),
                            }));
                        }
                    }
                    crate::command::lfs::enforce_lock_policy(&chosen_paths)
                        .await
                        .map_err(AddError::LockPolicy)?;
                    util::objects_storage()?.begin_object_index_batch();
                    let update_res: CliResult<()> = async {
                        for p in &chosen_paths {
                            let path_key = crate::utils::index_path::normalize(p);
                            let abs = invocation.workdir.join(p);
                            let idx_hash = index.get(path_key.as_ref(), 0).map(|e| e.hash);
                            match read_worktree_entry_for_interactive(&abs, idx_hash)? {
                                None => {
                                    index.remove(path_key.as_ref(), 0);
                                }
                                Some((bytes, mode)) => {
                                    let blob = Blob::from_content_bytes(bytes);
                                    blob.try_save().map_err(|source| AddError::ObjectSave {
                                        path: PathBuf::from(p),
                                        source,
                                    })?;
                                    let mut entry = IndexEntry::new_from_blob(
                                        path_key.into_owned(),
                                        blob.id,
                                        blob.data.len() as u32,
                                    );
                                    entry.mode = mode;
                                    crate::utils::index_ext::update_preserving_file_mode_except_intent(
                                        index, entry, file_mode,
                                    );
                                }
                            }
                        }
                        let batch_storage = util::objects_storage()?;
                        let stored_objects = batch_storage.pending_object_index_batch_count();
                        batch_storage
                            .flush_object_index_batch_replayed()
                            .await
                            .map_err(|source| AddError::ObjectIndexBatchFlush {
                                stored_objects,
                                source,
                            })?;
                        batch_storage.end_object_index_batch().map_err(|source| {
                            AddError::ObjectIndexBatchFlush {
                                stored_objects,
                                source,
                            }
                        })?;
                        Ok(())
                    }
                    .await;
                    if let Err(err) = update_res {
                        util::objects_storage()?.abort_object_index_batch();
                        return Err(err);
                    }
                    flush_isolated_index(index, isolated_path)?;
                    println!("updated {} path(s)", chosen_paths.len());
                }
            }
            Some(3) => {
                let items: Vec<InteractiveStatusItem> = collect_interactive_status_items(
                    &head_map,
                    index,
                    &invocation.workdir,
                    &pathspecs,
                    file_mode,
                )?
                .into_iter()
                .filter(|item| item.index_differs_from_head)
                .collect();
                let Some(chosen) =
                    prompt_interactive_multi_select(&items, "Revert", false).map_err(io_err)?
                else {
                    break;
                };
                if !chosen.is_empty() {
                    for &idx in &chosen {
                        let p = &items[idx].path;
                        let path_key = crate::utils::index_path::normalize(p);
                        if let Some((head_oid, head_mode)) = head_map.get(p).copied() {
                            let size = load_index_blob_bytes(&head_oid, p)?.len() as u32;
                            let mut entry =
                                IndexEntry::new_from_blob(path_key.into_owned(), head_oid, size);
                            entry.mode = head_mode;
                            crate::utils::index_ext::update_preserving_flags(index, entry);
                        } else {
                            index.remove(path_key.as_ref(), 0);
                        }
                    }
                    flush_isolated_index(index, isolated_path)?;
                    println!("reverted {} path(s)", chosen.len());
                }
            }
            Some(4) => {
                let file_mode = crate::internal::config::core_file_mode().await?;
                let symlinks_enabled = crate::internal::config::core_symlinks().await?;
                let (visible_changes, _ignored) =
                    status::changes_to_be_staged_split_safe_with_ignore_case_and_file_mode(
                        ignore_case,
                        file_mode,
                        symlinks_enabled,
                    )
                    .map_err(|source| AddError::Status { source })?;
                let mut untracked: Vec<String> = visible_changes
                    .new
                    .into_iter()
                    .filter(|p| pathspecs.matches_path(p))
                    .filter_map(|p| {
                        if crate::utils::worktree_layout::is_worktree_metadata(
                            &invocation.workdir.join(&p),
                            &invocation.workdir,
                        ) {
                            return None;
                        }
                        p.to_str().map(str::to_string)
                    })
                    .collect();
                untracked.sort();
                untracked.dedup();
                let Some(chosen) =
                    prompt_interactive_untracked_select(&untracked).map_err(io_err)?
                else {
                    break;
                };
                if !chosen.is_empty() {
                    let chosen_paths: Vec<String> =
                        chosen.iter().map(|&idx| untracked[idx].clone()).collect();
                    crate::internal::layer::verify_staging_context(
                        &invocation.workdir,
                        &layer_scope,
                    )?;
                    let owned: std::collections::HashSet<String> =
                        crate::internal::layer::LayerStore::owned_path_set_strict(&layer_scope)
                            .await
                            .map_err(|e| {
                                CliError::fatal(format!(
                                    "cannot verify layer-owned paths before staging: {e}"
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed)
                            })?
                            .into_iter()
                            .collect();
                    if !owned.is_empty() {
                        let blocked: Vec<String> = chosen_paths
                            .iter()
                            .filter_map(|p| crate::internal::layer::normalize_key(Path::new(p)))
                            .filter(|key| owned.contains(key))
                            .collect();
                        if let Some(first) = blocked.first() {
                            return Err(CliError::from(AddError::LayerPath {
                                path: first.clone(),
                                count: blocked.len(),
                            }));
                        }
                    }
                    crate::command::lfs::enforce_lock_policy(&chosen_paths)
                        .await
                        .map_err(AddError::LockPolicy)?;
                    util::objects_storage()?.begin_object_index_batch();
                    let add_res: CliResult<()> = async {
                        for p in &chosen_paths {
                            let abs = invocation.workdir.join(p);
                            if let Some((bytes, mode)) =
                                read_worktree_entry_for_interactive(&abs, None)?
                            {
                                let blob = Blob::from_content_bytes(bytes);
                                blob.try_save().map_err(|source| AddError::ObjectSave {
                                    path: PathBuf::from(p),
                                    source,
                                })?;
                                let mut entry = IndexEntry::new_from_blob(
                                    p.clone(),
                                    blob.id,
                                    blob.data.len() as u32,
                                );
                                entry.mode = mode;
                                crate::utils::index_ext::update_preserving_file_mode_except_intent(
                                    index, entry, file_mode,
                                );
                            }
                        }
                        let batch_storage = util::objects_storage()?;
                        let stored_objects = batch_storage.pending_object_index_batch_count();
                        batch_storage
                            .flush_object_index_batch_replayed()
                            .await
                            .map_err(|source| AddError::ObjectIndexBatchFlush {
                                stored_objects,
                                source,
                            })?;
                        batch_storage.end_object_index_batch().map_err(|source| {
                            AddError::ObjectIndexBatchFlush {
                                stored_objects,
                                source,
                            }
                        })?;
                        Ok(())
                    }
                    .await;
                    if let Err(err) = add_res {
                        util::objects_storage()?.abort_object_index_batch();
                        return Err(err);
                    }
                    flush_isolated_index(index, isolated_path)?;
                    println!("added {} path(s)", chosen_paths.len());
                }
            }
            Some(5) => {
                let items: Vec<InteractiveStatusItem> = collect_interactive_status_items(
                    &head_map,
                    index,
                    &invocation.workdir,
                    &pathspecs,
                    file_mode,
                )?
                .into_iter()
                .filter(|item| {
                    let path_key = crate::utils::index_path::normalize(&item.path);
                    item.worktree_differs_from_index && index.get(path_key.as_ref(), 0).is_some()
                })
                .collect();
                let Some(chosen) = prompt_interactive_multi_select(&items, "Patch update", false)
                    .map_err(io_err)?
                else {
                    break;
                };
                if !chosen.is_empty() {
                    let selected_paths: Vec<String> =
                        chosen.iter().map(|&idx| items[idx].path.clone()).collect();
                    util::objects_storage()?.begin_object_index_batch();
                    let patch_ctx = PathspecMatchContext {
                        workdir: &invocation.workdir,
                        current_dir: &invocation.workdir,
                        ignore_case,
                    };
                    let patch_res = run_patch_staging_in_memory(
                        &selected_paths,
                        &invocation.workdir,
                        &invocation.storage,
                        &layer_scope,
                        patch_ctx,
                        index,
                        false,
                        false,
                    )
                    .await;
                    match patch_res {
                        Ok(_) => {
                            let batch_storage = util::objects_storage()?;
                            let stored_objects = batch_storage.pending_object_index_batch_count();
                            batch_storage.end_object_index_batch().map_err(|source| {
                                AddError::ObjectIndexBatchFlush {
                                    stored_objects,
                                    source,
                                }
                            })?;
                        }
                        Err(err) => {
                            util::objects_storage()?.abort_object_index_batch();
                            return Err(err);
                        }
                    }
                    flush_isolated_index(index, isolated_path)?;
                }
            }
            Some(6) => {
                let items: Vec<InteractiveStatusItem> = collect_interactive_status_items(
                    &head_map,
                    index,
                    &invocation.workdir,
                    &pathspecs,
                    file_mode,
                )?
                .into_iter()
                .filter(|item| item.index_differs_from_head)
                .collect();
                let Some(chosen) =
                    prompt_interactive_multi_select(&items, "Review diff", true).map_err(io_err)?
                else {
                    break;
                };
                let mut stdout = io::stdout();
                for &idx in &chosen {
                    let p = &items[idx].path;
                    let head_entry = head_map.get(p).copied();
                    let path_key = crate::utils::index_path::normalize(p);
                    let idx_entry = index.get(path_key.as_ref(), 0).map(|e| (e.hash, e.mode));
                    let old_bytes = match head_entry {
                        Some((hh, _)) => load_index_blob_bytes(&hh, p)?,
                        None => Vec::new(),
                    };
                    let new_bytes = match idx_entry {
                        Some((ih, _)) => load_index_blob_bytes(&ih, p)?,
                        None => Vec::new(),
                    };
                    writeln!(stdout, "diff --git a/{p} b/{p}").map_err(io_err)?;
                    if patch_bytes_are_binary(&old_bytes) || patch_bytes_are_binary(&new_bytes) {
                        writeln!(stdout, "Binary files a/{p} and b/{p} differ").map_err(io_err)?;
                        continue;
                    }
                    let old_str = String::from_utf8_lossy(&old_bytes);
                    let new_str = String::from_utf8_lossy(&new_bytes);
                    let from_name = if head_entry.is_some() {
                        format!("a/{p}")
                    } else {
                        "/dev/null".to_string()
                    };
                    let to_name = if idx_entry.is_some() {
                        format!("b/{p}")
                    } else {
                        "/dev/null".to_string()
                    };
                    writeln!(stdout, "--- {from_name}").map_err(io_err)?;
                    writeln!(stdout, "+++ {to_name}").map_err(io_err)?;
                    let hunks = compute_unified_hunks(&old_str, &new_str, 3, &DiffAlgorithm::Myers);
                    write!(stdout, "{hunks}").map_err(io_err)?;
                }
                stdout.flush().map_err(io_err)?;
            }
            Some(7) => {
                println!("Bye.");
                break;
            }
            Some(8) => {
                println!(
                    "status        - show paths with changes\n\
                     update        - add working tree state to the staged set of changes\n\
                     revert        - revert staged set of changes back to the HEAD version\n\
                     patch         - pick hunks and update selectively\n\
                     diff          - view diff between HEAD and index\n\
                     add untracked - add contents of untracked files to the staged set of changes"
                );
            }
            _ => {
                eprintln!("Huh ({cmd})?");
            }
        }
    }

    Ok(())
}

async fn run_add_patch(
    args: &AddArgs,
    workdir: &Path,
    index_path: &Path,
    storage_path: &Path,
    layer_scope: &crate::internal::worktree_scope::WorktreeScope,
    pathspec_ctx: PathspecMatchContext<'_>,
    mut index: Index,
) -> CliResult<AddOutput> {
    let add_output = run_patch_staging_in_memory(
        &args.pathspec,
        workdir,
        storage_path,
        layer_scope,
        pathspec_ctx,
        &mut index,
        args.no_auto_advance,
        args.sparse,
    )
    .await?;
    if !add_output.is_empty() {
        save_index(&index, index_path)?;
    }
    Ok(add_output)
}

fn save_index(index: &Index, index_path: &Path) -> Result<(), AddError> {
    save_index_with_resolve_undo(index, index_path, &[])
}

fn save_index_with_resolve_undo(
    index: &Index,
    index_path: &Path,
    resolve_undo: &[crate::utils::index_tx::PendingResolveUndo],
) -> Result<(), AddError> {
    crate::utils::index_tx::publish_with_resolve_undo(index, index_path, resolve_undo).map_err(
        |source| AddError::IndexSave {
            path: index_path.to_path_buf(),
            source,
        },
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_add_resolved(
    args: &AddArgs,
    workdir: &Path,
    index_path: &Path,
    layer_scope: &crate::internal::worktree_scope::WorktreeScope,
    pathspec_ctx: PathspecMatchContext<'_>,
    mut index: Index,
    file_mode: bool,
    symlinks_enabled: bool,
) -> CliResult<AddOutput> {
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        &args.pathspec,
        pathspec_ctx.current_dir,
        pathspec_ctx.workdir,
        pathspec_ctx.ignore_case,
    )
    .map_err(|source| AddError::Pathspec { source })?;

    if !args.pathspec.is_empty() {
        let index_paths = index_paths_any_stage(&index);
        if let Some(raw) = pathspecs.unmatched_positive(&index_paths)
            && !args.ignore_missing
        {
            return Err(CliError::from(AddError::PathspecNotMatched {
                pathspec: raw.to_string(),
            }));
        }
    }

    let unmerged = collect_unmerged_paths(&index);
    let files: Vec<String> = unmerged
        .into_iter()
        .filter(|path| pathspecs.matches_path(Path::new(path)))
        .collect();

    let mut add_output = AddOutput::empty(args.dry_run);
    if files.is_empty() {
        return Ok(add_output);
    }

    let leftover: Vec<String> = files
        .iter()
        .filter(|path| worktree_regular_file_has_markers(workdir, path))
        .cloned()
        .collect();
    if !leftover.is_empty() {
        return Err(conflict_markers_error(&leftover));
    }

    crate::internal::layer::verify_staging_context(workdir, layer_scope)?;
    let owned: std::collections::HashSet<String> =
        crate::internal::layer::LayerStore::owned_path_set_strict(layer_scope)
            .await
            .map_err(|e| {
                CliError::fatal(format!(
                    "cannot verify layer-owned paths before staging: {e}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .into_iter()
            .collect();
    if !owned.is_empty() {
        let blocked: Vec<String> = files
            .iter()
            .filter(|path| owned.contains(path.as_str()))
            .cloned()
            .collect();
        if let Some(first) = blocked.first() {
            return Err(CliError::from(AddError::LayerPath {
                path: first.clone(),
                count: blocked.len(),
            }));
        }
    }

    if !args.dry_run {
        crate::command::lfs::enforce_lock_policy(&files)
            .await
            .map_err(AddError::LockPolicy)?;
    }

    if args.dry_run {
        for file in &files {
            if crate::command::status_untracked::tracked_path_has_symlink_leading_component(
                workdir,
                Path::new(file),
            ) {
                add_output.removed.push(file.clone());
                continue;
            }
            match workdir.join(file).symlink_metadata() {
                Err(_) => add_output.removed.push(file.clone()),
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) => add_output.modified.push(file.clone()),
            }
        }
        return Ok(add_output);
    }

    for file in &files {
        match stage_resolved_path(file, &mut index, workdir, file_mode, symlinks_enabled) {
            Ok(action) => match action {
                StagedAction::Modified => add_output.modified.push(file.clone()),
                StagedAction::Removed => add_output.removed.push(file.clone()),
                StagedAction::Added | StagedAction::Unchanged => {}
            },
            Err(err) => {
                if !args.ignore_errors {
                    return Err(CliError::from(err));
                }
                add_output.failed.push(AddFailure {
                    path: file.clone(),
                    message: err.to_string(),
                });
            }
        }
    }
    let batch_storage = util::objects_storage()?;
    let stored_objects = batch_storage.pending_object_index_batch_count();
    batch_storage
        .flush_object_index_batch_replayed()
        .await
        .map_err(|source| AddError::ObjectIndexBatchFlush {
            stored_objects,
            source,
        })?;

    save_index(&index, index_path)?;

    Ok(add_output)
}

/// Pure staging implementation that produces [`AddOutput`] without printing.
///
/// Functional scope:
/// - Resolves repository paths (`workdir`, `.libra/index`, object storage),
///   loads the index, and runs `status::changes_to_be_staged_split_safe`.
/// - Validates pathspecs, optionally folding ignored paths in when `--force`
///   is set, and short-circuits to refresh-mode when `--refresh` is set.
/// - Filters tree changes against the requested pathspec set, then either
///   classifies (dry-run) or stages each file via [`stage_a_file`].
/// - Persists the index back to disk on the non-dry-run path.
///
/// Boundary conditions:
/// - Returns [`AddError::NotInRepo`] when the working dir, index, or storage
///   path lookups raise [`io::ErrorKind::NotFound`]; other I/O errors map to
///   [`AddError::Workdir`].
/// - Returns a `CliError::command_usage` (stable code
///   `CliInvalidArguments`) when no pathspec is given and none of `-A`,
///   `-u`, `--refresh` is set — see
///   `tests::test_add_without_path_should_error` in
///   `tests/command/add_test.rs:518`.
/// - Returns `Err(AddError::PathspecNotMatched)` for unknown pathspecs unless
///   `--ignore-errors` was set during the per-file staging loop.
///
/// See: tests::test_add_all_flag in tests/command/add_test.rs:100;
/// tests::test_add_force_tracks_ignored_file in tests/command/add_test.rs:319.
/// Build the index entry `add -N` records: the empty blob, zeroed stat data
/// (Git's smudged shape, so a later `add` re-hashes the content) and the index
/// v3 intent-to-add extended flag.
fn intent_to_add_entry(path: String, mode: u32) -> IndexEntry {
    let mut entry = IndexEntry::new_from_blob(path, Blob::from_content_bytes(Vec::new()).id, 0);
    entry.mode = mode;
    entry.flags.intent_to_add = true;
    entry
}

/// `add -N/--intent-to-add` (plan-20260918 WT-05): record an empty-blob entry
/// carrying the index v3 `intent_to_add` extended flag for every matched path
/// that is not already tracked, without staging content. Tracked paths are a
/// successful no-op (Git's `t2203:56`), a pathspec matching nothing keeps the
/// ordinary "did not match any files" error, and a dry-run writes nothing.
#[allow(clippy::too_many_arguments)]
async fn run_add_intent_to_add(
    args: &AddArgs,
    workdir: &Path,
    index_path: &Path,
    layer_scope: &crate::internal::worktree_scope::WorktreeScope,
    pathspec_ctx: PathspecMatchContext<'_>,
    mut index: Index,
    file_mode: bool,
    symlinks_enabled: bool,
) -> CliResult<AddOutput> {
    let (visible_changes, ignored_changes) = if args.force {
        status::changes_to_be_staged_split_force_with_ignore_case_and_file_mode(
            pathspec_ctx.ignore_case,
            file_mode,
            symlinks_enabled,
        )
        .map_err(|source| AddError::Status { source })?
    } else {
        status::changes_to_be_staged_split_safe_with_ignore_case_and_file_mode(
            pathspec_ctx.ignore_case,
            file_mode,
            symlinks_enabled,
        )
        .map_err(|source| AddError::Status { source })?
    };

    let validated = validate_pathspecs(
        &args.pathspec,
        pathspec_ctx,
        &visible_changes,
        &ignored_changes,
        &index,
        args.ignore_missing,
        args.force,
        false,
        false,
        args.sparse,
        false,
    )?;

    let mut add_output = AddOutput::empty(args.dry_run);
    add_output.ignored = validated.ignored.clone();
    add_output.missing = validated.missing.clone();
    {
        let mut sparse = validated.sparse.clone();
        sparse.sort();
        sparse.dedup();
        add_output.sparse_paths = sparse;
    }

    // Only untracked paths gain an intent-to-add entry; a pathspec that also
    // matched a tracked path is a no-op for that path (N3).
    let mut files = filter_candidates(&visible_changes.new, &validated.pathspecs);
    files.sort();
    files.dedup();

    // Layer never-enters-commit guard (lore.md 2.4): even a content-less entry
    // must not name an overlay path.
    crate::internal::layer::verify_staging_context(workdir, layer_scope)?;
    let owned: std::collections::HashSet<String> =
        crate::internal::layer::LayerStore::owned_path_set_strict(layer_scope)
            .await
            .map_err(|e| {
                CliError::fatal(format!(
                    "cannot verify layer-owned paths before staging: {e}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .into_iter()
            .collect();
    if !owned.is_empty() {
        let blocked: Vec<String> = files
            .iter()
            .filter_map(|file| crate::internal::layer::normalize_key(file))
            .filter(|key| owned.contains(key))
            .collect();
        if let Some(first) = blocked.first() {
            return Err(CliError::from(AddError::LayerPath {
                path: first.clone(),
                count: blocked.len(),
            }));
        }
    }

    // The empty blob is the tree-side placeholder Git stores for an
    // intent-to-add entry; the file's real content is deliberately not read.
    let empty_blob = Blob::from_content_bytes(Vec::new());
    let mut wrote_entries = false;
    for file in &files {
        let file_abs = workdir.join(file);
        if crate::utils::worktree_layout::is_worktree_metadata(&file_abs, workdir) {
            continue;
        }
        let path_str = file.display().to_string();
        if args.dry_run {
            add_output.intent_to_add.push(path_str);
            continue;
        }
        let metadata =
            file_abs
                .symlink_metadata()
                .map_err(|source| AddError::CreateIndexEntry {
                    path: file.clone(),
                    source,
                })?;
        let mode = if metadata.file_type().is_symlink() {
            0o120000
        } else if file_mode && worktree_exec_bit(&metadata) {
            0o100755
        } else {
            0o100644
        };
        empty_blob
            .try_save()
            .map_err(|source| AddError::ObjectSave {
                path: file.clone(),
                source,
            })?;
        crate::utils::index_ext::update_preserving_flags(
            &mut index,
            intent_to_add_entry(path_str.clone(), mode),
        );
        add_output.intent_to_add.push(path_str);
        wrote_entries = true;
    }

    if wrote_entries {
        save_index(&index, index_path)?;
    }

    if add_output.ignored.is_empty() {
        return Ok(add_output);
    }
    check_ignored_only_error(add_output)
}

/// Captured invocation paths for `run_add` resolved once from the caller's
/// initial working directory before any `.await` (ADR-EMPTY-02, issues/662).
#[derive(Debug, Clone)]
struct AddInvocation {
    current_dir: PathBuf,
    storage: PathBuf,
    workdir: PathBuf,
    index_path: PathBuf,
}

impl AddInvocation {
    fn from_cwd(current_dir: PathBuf) -> Result<Self, AddError> {
        let (storage, workdir, gitdir) = util::try_get_request_paths(Some(current_dir.clone()))
            .map_err(|source| {
                if source.kind() == io::ErrorKind::NotFound {
                    AddError::NotInRepo
                } else {
                    AddError::Workdir { source }
                }
            })?;
        let index_path = gitdir.join("index");
        Ok(Self {
            current_dir,
            storage,
            workdir,
            index_path,
        })
    }
}

/// Returns `Ok(true)` iff `index` has zero entries across all stages and the
/// worktree scope for `workdir` has an unborn `HEAD` in `storage` (ADR-EMPTY-02).
///
/// Fails closed on storage/DB open or read errors, or when `HEAD` is missing or
/// corrupt for `workdir`'s scope. Never consults ambient process cwd.
async fn is_unborn_empty_index_repo(
    storage: &Path,
    workdir: &Path,
    index: &Index,
) -> Result<bool, AddError> {
    if !index_paths_any_stage(index).is_empty() {
        return Ok(false);
    }
    let scope = crate::internal::worktree_scope::WorktreeScope::for_workdir(workdir);
    let store = crate::storage::runtime::open_git_store_read_only(storage)
        .await
        .map_err(|err| AddError::Workdir {
            source: io::Error::other(format!(
                "failed to open repository storage '{}' for HEAD lookup: {err}",
                storage.display()
            )),
        })?;
    let current_commit = crate::internal::head::Head::current_commit_for_scope_result_with_store(
        store.as_ref(),
        &scope,
    )
    .await
    .map_err(|err| AddError::Workdir {
        source: io::Error::other(format!("failed to read HEAD for empty-repo check: {err}")),
    })?;
    Ok(current_commit.is_none())
}

pub async fn run_add(args: &AddArgs) -> CliResult<AddOutput> {
    if let Some(err) = resolved_option_conflict(args) {
        return Err(err);
    }

    let current_dir = env::current_dir().map_err(|source| AddError::Workdir { source })?;
    let invocation = AddInvocation::from_cwd(current_dir)?;
    run_add_with_invocation(args, invocation).await
}

async fn run_add_with_invocation(
    args: &AddArgs,
    invocation: AddInvocation,
) -> CliResult<AddOutput> {
    let _request_scope_guard = crate::internal::worktree_scope::WorktreeScope::pin_request_scope(
        invocation.workdir.clone(),
    );
    // Open a single per-command ignore-walk epoch and prewarm DB-backed ignore
    // config once so status scanning and pathspec validation reuse parsed
    // `.gitignore`/`.libraignore` matchers across the entire `add` invocation.
    let _ignore_walk_guard = util::begin_secure_ignore_walk();
    util::prewarm_ignore_config(&invocation.workdir);
    let AddInvocation {
        current_dir,
        storage: storage_path,
        workdir,
        index_path,
    } = invocation;
    // ADR-FM-04: `core.fileMode=false` keeps an existing entry's recorded mode
    // and makes new paths plain 100644. Resolved once per invocation; an
    // invalid value fails closed before any staging.
    let file_mode = crate::internal::config::core_file_mode().await?;
    let symlinks_enabled = crate::internal::config::core_symlinks().await?;
    // lore.md 2.4: load the layer-overlay exclusion snapshot so the sync
    // ignore resolver skips layer-owned paths (a no-op with no layers).
    // W1 §C.4.1.1: the scope is derived from the CAPTURED workdir (not the
    // ambient cwd) so it stays bound to the tree this request stages into —
    // resolved ONCE and reused by the staging guard below.
    let layer_scope = crate::internal::worktree_scope::WorktreeScope::for_workdir(&workdir);
    crate::internal::layer::refresh_exclusion_snapshot(&layer_scope).await;

    // `--chmod=(+|-)x` -> the index mode to force on the matched regular files.
    // Validated up front so an invalid value fails before any staging work.
    let chmod_mode = match args.chmod.as_deref() {
        Some(value) => Some(parse_chmod(value)?),
        None => None,
    };

    // ADR-CH-05: `--chmod` with no pathspec (and no whole-tree selector) is a
    // successful no-op — there is nothing to apply the mode to, and Git exits 0
    // without writing. Short-circuit before the empty-pathspec usage gate below,
    // which exists precisely because an empty spec would otherwise match the
    // whole tree.
    if args.pathspec.is_empty()
        && args.chmod.is_some()
        && !args.all
        && !args.update
        && !args.refresh
        && !args.renormalize
        && !args.resolved
        && !args.patch
    {
        return Ok(AddOutput::empty(args.dry_run));
    }

    // Resolve pathspecs. `--renormalize` implies `-u` (tracked-only), so it also
    // permits an empty pathspec (operate on the whole tracked set). `--resolved`
    // likewise does not require a pathspec: it operates on unmerged index paths.
    if args.pathspec.is_empty()
        && !args.all
        && !args.update
        && !args.refresh
        && !args.renormalize
        && !args.resolved
        && !args.patch
    {
        return Err(CliError::command_usage("nothing specified, nothing added")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("maybe you wanted to say 'libra add .'?"));
    }

    let mut index = Index::load(&index_path).map_err(|source| AddError::IndexLoad {
        path: index_path.clone(),
        source,
    })?;
    // Racily-clean anchor for the stat refresh below: the index snapshot's
    // own mtime, read before this run rewrites the file.
    let index_file_mtime = std::fs::metadata(&index_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|error| {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let pathspec_ctx = PathspecMatchContext {
        workdir: &workdir,
        current_dir: &current_dir,
        ignore_case,
    };

    if args.patch {
        return run_add_patch(
            args,
            &workdir,
            &index_path,
            &storage_path,
            &layer_scope,
            pathspec_ctx,
            index,
        )
        .await;
    }

    if args.resolved {
        return run_add_resolved(
            args,
            &workdir,
            &index_path,
            &layer_scope,
            pathspec_ctx,
            index,
            file_mode,
            symlinks_enabled,
        )
        .await;
    }

    if args.intent_to_add {
        return run_add_intent_to_add(
            args,
            &workdir,
            &index_path,
            &layer_scope,
            pathspec_ctx,
            index,
            file_mode,
            symlinks_enabled,
        )
        .await;
    }

    let (mut visible_changes, mut ignored_changes) = if args.renormalize {
        // Renormalize selects tracked paths independently of ordinary clean
        // comparison. Replacing historical content must not require reading it.
        (Changes::default(), Changes::default())
    } else if args.force {
        status::changes_to_be_staged_split_force_with_ignore_case_and_file_mode(
            ignore_case,
            file_mode,
            symlinks_enabled,
        )
        .map_err(|source| AddError::Status { source })?
    } else {
        status::changes_to_be_staged_split_with_index(
            &workdir,
            &index,
            ignore_case,
            file_mode,
            symlinks_enabled,
        )
        .map_err(|source| AddError::Status { source })?
    };
    if args.force {
        visible_changes.extend(ignored_changes.clone());
        ignored_changes = Changes::default();
    }

    let empty_repo_root_eligible =
        !args.refresh && !args.update && !args.ignore_missing && !args.renormalize && !args.sparse;
    let is_empty_unborn_repo = if empty_repo_root_eligible
        && index_paths_any_stage(&index).is_empty()
        && visible_changes.is_empty()
        && ignored_changes.is_empty()
    {
        is_unborn_empty_index_repo(&storage_path, &workdir, &index).await?
    } else {
        false
    };

    let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
        .await
        .map_err(|err| {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;

    let validated = validate_pathspecs_with_sparse_rules(
        &args.pathspec,
        pathspec_ctx,
        &visible_changes,
        &ignored_changes,
        &index,
        args.ignore_missing,
        args.force,
        args.update,
        args.update && args.ignore_errors,
        args.sparse,
        is_empty_unborn_repo,
        sparse_rules.as_ref(),
    )?;

    // ADR-EMPTY-02 (issues/662): in an empty unborn repository with no files or
    // diagnostics, ordinary `add` with empty pathspecs or only plain repo-root
    // positive pathspecs is a true no-op — return before `save_index`.
    // Exclude-only sets (e.g. `:(exclude).`) are not plain repo-root positives
    // and fall through to `save_index` unchanged.
    if is_empty_unborn_repo
        && validated.ignored.is_empty()
        && validated.missing.is_empty()
        && validated.sparse.is_empty()
        && validated.pathspecs.all_plain_repo_root_positive_or_empty()
    {
        return Ok(AddOutput::empty(args.dry_run));
    }

    let mut add_output = AddOutput::empty(args.dry_run);

    // Collect ignored paths into output
    if !validated.ignored.is_empty() {
        let mut sorted_ignored = validated.ignored.clone();
        sorted_ignored.sort();
        sorted_ignored.dedup();
        add_output.ignored = sorted_ignored;
    }
    // Pathspecs skipped by `--ignore-missing` are surfaced as stderr warnings.
    add_output.missing = validated.missing.clone();
    // Sparse pathspecs (skip-worktree only) are reported and exit 1 after
    // rendering (ADR-SW-05).
    {
        let mut sparse = validated.sparse.clone();
        sparse.sort();
        sparse.dedup();
        add_output.sparse_paths = sparse;
    }

    // --- Refresh mode ---
    if args.refresh {
        // git's `add --refresh` refreshes the stat of every tracked path
        // under the pathspecs — including stat-dirty files whose content
        // still matches (the racy entries refresh exists to clear). The
        // content-based status diff would miss exactly those, so the
        // candidates are the tracked-file set itself.
        if args.dry_run {
            let tracked_files: Vec<PathBuf> = index
                .tracked_files()
                .iter()
                .filter_map(|path| path.to_str().map(PathBuf::from))
                .collect();
            let tracked_modified = crate::command::refresh::filter_refresh_candidates(
                &tracked_files,
                &validated.pathspecs,
            );
            add_output.refreshed = tracked_modified
                .iter()
                .map(|f| f.display().to_string())
                .collect();
        } else {
            let outcome = refresh_unchanged_tracked_beneath_filtered(
                &mut index,
                &validated.pathspecs,
                &[],
                &workdir,
                file_mode,
                index_file_mtime,
            )?;
            add_output.refreshed = outcome
                .refreshed
                .iter()
                .map(|f| f.display().to_string())
                .collect();
            let batch_storage = util::objects_storage()?;
            let stored_objects = batch_storage.pending_object_index_batch_count();
            batch_storage
                .flush_object_index_batch_replayed()
                .await
                .map_err(|source| AddError::ObjectIndexBatchFlush {
                    stored_objects,
                    source,
                })?;
            save_index(&index, &index_path)?;
        }

        return check_ignored_only_error(add_output);
    }

    // --- Normal add mode ---
    // `--renormalize` operates on the tracked set (implies `-u`) and force-rewrites
    // each matched blob; the regular path collects working-tree changes.
    let mut files = if args.renormalize {
        filter_candidates(&index.tracked_files(), &validated.pathspecs)
    } else {
        let mut f = visible_changes.modified;
        f.extend(visible_changes.deleted);
        if !args.update {
            f.extend(visible_changes.new);
        }
        filter_candidates(&f, &validated.pathspecs)
    };
    // Unmerged-only paths have no stage 0, so the status change calc skips
    // them. Ordinary add (not --renormalize) must still stage them.
    if !args.renormalize {
        for path in collect_unmerged_paths(&index) {
            let candidate = PathBuf::from(&path);
            if validated.pathspecs.matches_path(&candidate) && !files.contains(&candidate) {
                files.push(candidate);
            }
        }
    }

    // WT-07 (t2203:49): an intent-to-add entry is a placeholder, not stat
    // data. `add -u` stages its real worktree content (and clears the flag)
    // even when that content hashes to the same empty blob — the status
    // comparison alone would report it unchanged.
    if args.update && !args.renormalize {
        for entry in index.tracked_entries(0) {
            if !entry.flags.intent_to_add {
                continue;
            }
            let candidate = PathBuf::from(&entry.name);
            if !validated.pathspecs.matches_path(&candidate)
                || files.contains(&candidate)
                || workdir.join(&candidate).symlink_metadata().is_err()
            {
                continue;
            }
            files.push(candidate);
        }
    }
    // ADR-SW-04/05: without `--sparse` a skip-worktree path (or untracked file
    // outside active sparse-checkout rules) is never staged or deleted; with
    // `--sparse` a matched skip-worktree entry whose worktree file still exists
    // and differs from the index (or is targeted by `--renormalize`) is stageable.
    if !args.sparse {
        files.retain(|path| {
            if let Some(path_key) = crate::utils::index_path::key_from_path(path)
                && let Some(entry) = index.get(&path_key, 0)
            {
                return !entry.flags.skip_worktree;
            }
            sparse_rules
                .as_ref()
                .is_none_or(|rules| rules.matches_path(&path.to_string_lossy()))
        });
    } else {
        if args.renormalize {
            // Never stage deletion of an absent skip-worktree entry under
            // `add --sparse --renormalize`.
            files.retain(|path| {
                let is_skip = crate::utils::index_path::key_from_path(path)
                    .and_then(|path_key| index.get(&path_key, 0))
                    .is_some_and(|entry| entry.flags.skip_worktree);
                !is_skip || workdir.join(path).symlink_metadata().is_ok()
            });
        }
        for entry in index.tracked_entries(0) {
            if !entry.flags.skip_worktree {
                continue;
            }
            let candidate = PathBuf::from(&entry.name);
            if !validated.pathspecs.matches_path(&candidate) || files.contains(&candidate) {
                continue;
            }
            let absolute = workdir.join(&candidate);
            if absolute.symlink_metadata().is_err() {
                continue;
            }
            let changed = args.renormalize
                || matches!(
                    check_file_status(&candidate, &index, &workdir, file_mode)?,
                    FileStatus::Modified
                );
            if changed {
                files.push(candidate);
            }
        }
    }
    filter_out_current_executable(&mut files, &workdir);
    files.sort();
    files.dedup();

    // Layer never-enters-commit guard (lore.md 2.4): a layer-owned overlay
    // path must NEVER be staged, EVEN under --force (which bypasses ignore
    // filtering — the ignore-exclusion chokepoint alone is not airtight).
    // Under Respect, layer paths are already ignore-excluded so `files` is
    // empty of them (this loop is a no-op — zero overhead with no layers).
    {
        // W1 §C.4.1.1 scope↔workdir binding, last-moment re-verification:
        // awaits ran since `layer_scope` was derived from the entry workdir.
        // If the process cwd moved to ANOTHER worktree meanwhile, the index
        // this request stages into would no longer belong to `layer_scope` —
        // refuse rather than guard the wrong tree (fail closed).
        crate::internal::layer::verify_staging_context(&workdir, &layer_scope)?;
        // Fail-CLOSED (§C.4.1.1): a read failure here must NOT allow staging —
        // the invariant is that a materialized overlay never enters a commit.
        // The STRICT reader, because `materialized_paths` is absence-tolerant:
        // it answers "no overlays" for a missing `layer_path` table so a fresh
        // or pre-migration repository still works, and on a corrupt or partially
        // migrated database that same answer would let `add --force` stage an
        // overlay that is still on disk.
        let owned: std::collections::HashSet<String> =
            crate::internal::layer::LayerStore::owned_path_set_strict(&layer_scope)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "cannot verify layer-owned paths before staging: {e}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .into_iter()
                .collect();
        if !owned.is_empty() {
            let blocked: Vec<String> = files
                .iter()
                .filter_map(|file| crate::internal::layer::normalize_key(file))
                .filter(|key| owned.contains(key))
                .collect();
            if let Some(first) = blocked.first() {
                return Err(CliError::from(AddError::LayerPath {
                    path: first.clone(),
                    count: blocked.len(),
                }));
            }
        }
    }

    // `lfs.lockEnforce` gate (lore.md 2.8): before ANY blob/index write, and
    // never on --dry-run (previews must not touch the network). `--refresh`
    // returned above (stat-only rewrite — no content change to gate).
    if !args.dry_run {
        let candidates: Vec<String> = files
            .iter()
            .map(|file| file.display().to_string())
            .collect();
        crate::command::lfs::enforce_lock_policy(&candidates)
            .await
            .map_err(AddError::LockPolicy)?;
    }

    if args.dry_run {
        // Classify files for dry-run preview.
        for file in &files {
            let path_str = file.display().to_string();
            if args.renormalize {
                // Use the same beneath-root, no-follow stat as the real write:
                // gone -> deletion, directory -> skipped, file/symlink -> modified.
                match renormalize_lstat(&workdir, file) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        add_output.removed.push(path_str);
                    }
                    Err(source) => {
                        return Err(AddError::CreateIndexEntry {
                            path: file.to_path_buf(),
                            source,
                        }
                        .into());
                    }
                    Ok(meta) if meta.is_dir => {}
                    Ok(_) => add_output.modified.push(path_str),
                }
                continue;
            }
            let status = check_file_status(file, &index, &workdir, file_mode)?;
            match status {
                FileStatus::New => add_output.added.push(path_str),
                FileStatus::Modified => add_output.modified.push(path_str),
                FileStatus::Deleted => add_output.removed.push(path_str),
                FileStatus::Unchanged | FileStatus::NotFound => {}
            }
        }
        if let Some(target_mode) = chmod_mode {
            apply_chmod(
                &mut index,
                target_mode,
                &validated.pathspecs,
                &std::collections::HashSet::new(),
                true,
                &mut add_output,
            )?;
        }
        return check_ignored_only_error(add_output);
    }

    // Case-collision guard (lore.md 1.14): on a case-insensitive view, a
    // candidate whose FOLD matches a DIFFERENT-cased tracked entry must never
    // create an index twin (`Foo` + `foo`). Under the conservative default
    // (`core.casehandling=error`) the whole add refuses BEFORE mutating the
    // index; `warn`/`allow` skip the colliding candidates (staging under the
    // existing casing is the engine's job — v1 skips, documented).
    let files = if ignore_case {
        let policy = crate::utils::path_case::case_handling_from_config()
            .await
            .map_err(|error| {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
        let tracked_fold: std::collections::HashMap<String, String> = index
            .tracked_files()
            .iter()
            .filter_map(|path| {
                let text = crate::utils::index_path::key_from_path(path)?;
                Some((crate::utils::path_case::fold_path_key(&text), text))
            })
            .collect();
        let mut kept = Vec::with_capacity(files.len());
        let mut collisions: Vec<(String, String)> = Vec::new();
        for file in files {
            let Some(text) = crate::utils::index_path::key_from_path(&file) else {
                kept.push(file);
                continue;
            };
            match tracked_fold.get(&crate::utils::path_case::fold_path_key(&text)) {
                Some(existing) if existing != &text => {
                    if crate::utils::path_case::is_same_file_case_alias(
                        &workdir,
                        Path::new(&text),
                        Path::new(existing),
                    ) {
                        continue;
                    }
                    collisions.push((text, existing.clone()));
                }
                _ => kept.push(file),
            }
        }
        if !collisions.is_empty() {
            match policy {
                crate::utils::path_case::CaseHandling::Error => {
                    let listing = collisions
                        .iter()
                        .map(|(candidate, tracked)| {
                            format!("'{candidate}' collides with tracked '{tracked}'")
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(
                        CliError::failure(format!("case-fold path collision: {listing}"))
                            .with_stable_code(StableErrorCode::ConflictCaseCollision)
                            .with_hint(
                                "rename deliberately with 'libra mv <Tracked> <tracked>', or set \
                         core.casehandling=warn to proceed",
                            ),
                    );
                }
                crate::utils::path_case::CaseHandling::Warn => {
                    for (candidate, tracked) in &collisions {
                        crate::utils::error::emit_warning(format!(
                            "case-fold collision: '{candidate}' matches tracked '{tracked}' \
                             (skipped; use 'libra mv' for a deliberate case rename)"
                        ));
                    }
                }
                crate::utils::path_case::CaseHandling::Allow => {}
            }
        }
        kept
    } else {
        files
    };

    let head_oid_for_resolve_undo = crate::internal::head::Head::current_commit()
        .await
        .unwrap_or_else(|| {
            git_internal::hash::ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind())
        })
        .to_string();
    let mut resolve_undo_records: Vec<crate::utils::index_tx::PendingResolveUndo> = Vec::new();
    let batch_storage = util::objects_storage()?;
    let normalized_workdir = util::normalize_abs_path(&workdir);
    let mut parent_symlink_cache: std::collections::HashMap<PathBuf, bool> =
        std::collections::HashMap::new();

    // Stage each file (`--renormalize` force-rewrites instead of diffing).
    // For large batches of untracked regular/symlink files (`add .`), fan out
    // read+clean+hash+loose-object writes across Tokio's reused blocking worker
    // pool in bounded chunks, then apply index mutations in deterministic order.
    if !args.renormalize && files.len() >= 16 {
        stage_files_batch(
            &files,
            &mut index,
            &workdir,
            &normalized_workdir,
            &batch_storage,
            file_mode,
            symlinks_enabled,
            args.ignore_errors,
            &head_oid_for_resolve_undo,
            &mut parent_symlink_cache,
            &mut resolve_undo_records,
            &mut add_output,
        )
        .await?;
    } else {
        for file in &files {
            let staged = if args.renormalize {
                renormalize_entry(file, &mut index, &workdir, file_mode)
            } else {
                stage_a_file_with_context(
                    file,
                    &mut index,
                    &workdir,
                    &normalized_workdir,
                    &batch_storage,
                    file_mode,
                    symlinks_enabled,
                    &head_oid_for_resolve_undo,
                    &mut parent_symlink_cache,
                    &mut resolve_undo_records,
                )
                .await
            };
            match staged {
                Ok(action) => {
                    let path_str = file.display().to_string();
                    match action {
                        StagedAction::Added => add_output.added.push(path_str),
                        StagedAction::Modified => add_output.modified.push(path_str),
                        StagedAction::Removed => add_output.removed.push(path_str),
                        StagedAction::Unchanged => {}
                    }
                }
                Err(err) => {
                    if !args.ignore_errors {
                        return Err(CliError::from(err));
                    }
                    add_output.failed.push(AddFailure {
                        path: file.display().to_string(),
                        message: err.to_string(),
                    });
                }
            }
        }
    }

    // Git's `add` re-records the stat of every matched tracked path whose stat
    // changed but whose content did not (`add_to_index` / `add_files_to_cache`).
    // The staging loop above only saw content changes, so refresh the rest
    // silently — otherwise stat-based `diff-files`/`diff-index` keep reporting
    // them as `M` (issues/479 TC-0044). Racily clean matched entries whose
    // content differs are smudged so the save below cannot turn their racy
    // uncertainty into trust. Runs before `--chmod`, which deliberately
    // zeroes the stat of the entries it flips. The index is saved below
    // unconditionally, so the outcome is not needed here.
    refresh_unchanged_tracked_beneath_filtered(
        &mut index,
        &validated.pathspecs,
        &files,
        &workdir,
        file_mode,
        index_file_mtime,
    )?;

    // `--chmod=(+|-)x`: force the executable bit on the matched regular files'
    // index entries, even ones with no content change (Git's `--chmod`).
    if let Some(target_mode) = chmod_mode {
        // ADR-CHM-02: the real mutation candidates reuse the validation's
        // stage-0 skip-worktree set; without an explicit `--sparse` those
        // entries are excluded so the sparse refusal leaves the index intact.
        let excluded: std::collections::HashSet<String> = if args.sparse {
            std::collections::HashSet::new()
        } else {
            index
                .tracked_entries(0)
                .into_iter()
                .filter(|entry| entry.flags.skip_worktree)
                .map(|entry| entry.name.clone())
                .filter(|name| {
                    validated
                        .pathspecs
                        .matches_path(std::path::Path::new(name.as_str()))
                })
                .collect()
        };
        apply_chmod(
            &mut index,
            target_mode,
            &validated.pathspecs,
            &excluded,
            false,
            &mut add_output,
        )?;
    }

    let stored_objects = batch_storage.pending_object_index_batch_count();
    let replayed_objects = batch_storage
        .flush_object_index_batch_replayed()
        .await
        .map_err(|source| AddError::ObjectIndexBatchFlush {
            stored_objects,
            source,
        })?;
    #[cfg(debug_assertions)]
    record_test_object_index_replay_stats(replayed_objects);
    #[cfg(not(debug_assertions))]
    let _ = replayed_objects;
    save_index_with_resolve_undo(&index, &index_path, &resolve_undo_records)?;

    check_ignored_only_error(add_output)
}

fn clone_index_entry(existing: &IndexEntry) -> IndexEntry {
    IndexEntry {
        ctime: existing.ctime.clone(),
        mtime: existing.mtime.clone(),
        dev: existing.dev,
        ino: existing.ino,
        mode: existing.mode,
        uid: existing.uid,
        gid: existing.gid,
        size: existing.size,
        hash: existing.hash,
        flags: git_internal::internal::index::Flags {
            assume_valid: existing.flags.assume_valid,
            extended: existing.flags.extended,
            stage: existing.flags.stage,
            name_length: existing.flags.name_length,
            skip_worktree: existing.flags.skip_worktree,
            intent_to_add: existing.flags.intent_to_add,
        },
        name: existing.name.clone(),
    }
}

fn map_refresh_beneath_error(msg: String, candidates: &[String]) -> AddError {
    const PREFIXES: &[&str] = &[
        "failed to stat symlink ",
        "failed to read symlink ",
        "failed to stat ",
        "failed to open ",
        "failed to read ",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = msg.strip_prefix(prefix) {
            for name in candidates {
                if let Some(detail) = rest
                    .strip_prefix(name.as_str())
                    .and_then(|tail| tail.strip_prefix(": "))
                {
                    return AddError::RefreshIo {
                        path: name.clone(),
                        detail: detail.to_string(),
                    };
                }
            }
            if let Some((path, detail)) = rest.split_once(": ") {
                return AddError::RefreshIo {
                    path: path.to_string(),
                    detail: detail.to_string(),
                };
            }
        }
    }
    let detail = msg
        .strip_prefix("failed to open working directory: ")
        .unwrap_or(&msg)
        .to_string();
    AddError::RefreshIo {
        path: ".".to_string(),
        detail,
    }
}

/// Single-pass, descriptor-relative unchanged-tracked stat refresh for `add`
/// (`issues/660` I660-26).
///
/// Filters stage-0 matched candidates (excluding unmerged, intent-to-add, and
/// `exclude` entries) into a staging [`Index`] and delegates to
/// [`crate::command::refresh::refresh_unchanged_tracked_beneath`] so each file
/// is opened, stated, and hashed through a single descriptor-relative handle
/// without a pathname-reopen TOCTOU window. Missing files and type changes are
/// skipped cleanly; unexpected I/O errors (or the `LIBRA_TEST` +
/// `LIBRA_TEST_RESET_FAIL_STAT_REFRESH` fault-injection seam) abort without
/// mutating `index` and report the repo-relative path with
/// `"index is not updated"`.
fn refresh_unchanged_tracked_beneath_filtered(
    index: &mut Index,
    pathspecs: &PathspecSet,
    exclude: &[PathBuf],
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<std::time::SystemTime>,
) -> Result<crate::command::refresh::UnchangedRefresh, AddError> {
    let exclude_set: std::collections::HashSet<&Path> =
        exclude.iter().map(PathBuf::as_path).collect();
    let mut sub_index = Index::new();
    let mut candidate_names: Vec<String> = Vec::new();
    let mut first_non_skip_worktree: Option<String> = None;

    for entry in index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            continue;
        }
        if [1u8, 2, 3]
            .iter()
            .any(|stage| index.get(&entry.name, *stage).is_some())
        {
            continue;
        }
        let rel = Path::new(&entry.name);
        if exclude_set.contains(rel) || !pathspecs.matches_path(rel) {
            continue;
        }
        candidate_names.push(entry.name.clone());
        sub_index.update(clone_index_entry(entry));
    }

    if candidate_names.is_empty() {
        return Ok(crate::command::refresh::UnchangedRefresh::default());
    }
    candidate_names.sort();
    for name in &candidate_names {
        if sub_index
            .get(name, 0)
            .is_some_and(|entry| !entry.flags.skip_worktree)
        {
            first_non_skip_worktree = Some(name.clone());
            break;
        }
    }

    if std::env::var_os("LIBRA_TEST").is_some()
        && let Some(mode) = std::env::var_os("LIBRA_TEST_RESET_FAIL_STAT_REFRESH")
    {
        let mode = mode.to_string_lossy();
        if !mode.is_empty()
            && mode != "0"
            && let Some(name) = first_non_skip_worktree
        {
            return Err(AddError::RefreshIo {
                path: name,
                detail: format!("injected stat refresh failure ({mode})"),
            });
        }
    }

    let outcome = crate::command::refresh::refresh_unchanged_tracked_beneath(
        &mut sub_index,
        workdir,
        file_mode,
        index_file_mtime,
    )
    .map_err(|msg| map_refresh_beneath_error(msg, &candidate_names))?;

    for name in &candidate_names {
        if let Some(updated) = sub_index.remove(name, 0) {
            index.update(updated);
        }
    }

    Ok(outcome)
}

/// Parse a `--chmod=(+|-)x` value into the index mode to record: `+x` ->
/// `100755` (executable), `-x` -> `100644`.
fn parse_chmod(value: &str) -> CliResult<u32> {
    match value {
        "+x" => Ok(0o100755),
        "-x" => Ok(0o100644),
        other => Err(CliError::command_usage(format!(
            "invalid --chmod value '{other}' (expected +x or -x)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("use --chmod=+x to set the executable bit or --chmod=-x to clear it")),
    }
}

/// The `"(+|-)x"` spelling a `--chmod` target mode requests: `+x` sets the
/// executable bit (`100755`), `-x` clears it (`100644`).
fn chmod_flip(target_mode: u32) -> &'static str {
    if target_mode & 0o111 != 0 { "+x" } else { "-x" }
}

/// Force the executable bit on every matched, tracked **regular** file.
/// Symlinks and gitlinks carry no executable bit and are refused (recorded in
/// [`AddOutput::chmod_rejected`]). A path whose mode already matches is left
/// untouched; a real change is reported as `modified`. In `dry_run` the index
/// is not mutated, only the report. The mode flip itself is the shared
/// `crate::command::refresh::chmod_entry` primitive (issues/479 UI-03) — the
/// same implementation `update-index --chmod` uses.
fn apply_chmod(
    index: &mut Index,
    target_mode: u32,
    pathspecs: &PathspecSet,
    excluded: &std::collections::HashSet<String>,
    dry_run: bool,
    out: &mut AddOutput,
) -> Result<(), AddError> {
    let workdir = util::working_dir();
    let matched = filter_candidates(&index.tracked_files(), pathspecs);
    for file in &matched {
        let file_str = file
            .to_str()
            .ok_or_else(|| AddError::InvalidPathEncoding { path: file.clone() })?;
        if excluded.contains(file_str) {
            continue;
        }
        let Some(current_mode) = index.get(file_str, 0).map(|e| e.mode) else {
            continue;
        };
        // Non-regular index entries (symlinks `120000`, gitlinks `160000`)
        // carry no executable bit: record the refusal, leave the entry
        // unchanged, and keep processing the remaining paths (ADR-CH-01).
        if current_mode & 0o170000 != 0o100000 {
            out.chmod_rejected.push(ChmodRejection {
                path: file_str.to_string(),
                flip: chmod_flip(target_mode).to_string(),
            });
            continue;
        }
        // A regular blob already at the target mode needs no change.
        if current_mode == target_mode {
            continue;
        }
        let file_abs = workdir.join(file);
        let Ok(metadata) = std::fs::symlink_metadata(&file_abs) else {
            // The tracked path is gone: nothing to chmod.
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            // Only real regular files carry an executable bit.
            continue;
        }
        if !dry_run {
            crate::command::refresh::chmod_entry(index, file_str, target_mode).map_err(
                |message| AddError::CreateIndexEntry {
                    path: file.to_path_buf(),
                    source: io::Error::other(message),
                },
            )?;
        }
        let path_str = file.display().to_string();
        if !out.added.contains(&path_str) && !out.modified.contains(&path_str) {
            out.modified.push(path_str);
        }
    }
    Ok(())
}

fn renormalize_lstat(workdir: &Path, file: &Path) -> io::Result<crate::utils::beneath::RawLstat> {
    let root = crate::utils::beneath::open_root(workdir)?;
    crate::utils::beneath::lstat_beneath(&root, file)
}

/// Force-rewrite an already-tracked entry for `--renormalize`.
///
/// Re-reads the working-tree file, writes a fresh blob, and updates the index
/// entry — even when the content is unchanged (the point of `--renormalize`).
/// A tracked file that is gone from the working tree has its deletion staged; a
/// directory is a no-op.
fn renormalize_entry(
    file: &Path,
    index: &mut Index,
    workdir: &Path,
    file_mode: bool,
) -> Result<StagedAction, AddError> {
    let file_key = crate::utils::index_path::key_from_path(file).ok_or_else(|| {
        AddError::InvalidPathEncoding {
            path: file.to_path_buf(),
        }
    })?;
    let file_str = file_key.as_str();
    let file_abs = workdir.join(file);
    // Reject symlink ancestors; only an absent path beneath the sealed root
    // can be staged as a deletion. A dangling leaf symlink remains present.
    let meta = match renormalize_lstat(workdir, file) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Tracked but truly gone from the working tree: stage the deletion.
            index.remove(file_str, 0);
            return Ok(StagedAction::Removed);
        }
        Err(source) => {
            return Err(AddError::CreateIndexEntry {
                path: file.to_path_buf(),
                source,
            });
        }
    };
    if meta.is_dir {
        return Ok(StagedAction::Unchanged);
    }
    // Stat BEFORE reading — the entry's stat must describe the hashed
    // content, or it is smudged (2026-08-06 R0-8 review).
    let pre_read = file_abs.symlink_metadata().ok();
    let blob = gen_blob_from_file(
        &file_abs,
        workdir,
        index,
        worktree_conversion::CleanMode::Renormalize,
    )
    .map_err(|source| AddError::CreateIndexEntry {
        path: file.to_path_buf(),
        source,
    })?;
    blob.try_save().map_err(|source| AddError::ObjectSave {
        path: file.to_path_buf(),
        source,
    })?;
    let entry = crate::command::verified_index_entry(file, blob.id, workdir, pre_read.as_ref())
        .map_err(|source| AddError::CreateIndexEntry {
            path: file.to_path_buf(),
            source,
        })?;
    crate::utils::index_ext::update_preserving_file_mode_except_intent(index, entry, file_mode);
    Ok(StagedAction::Modified)
}

/// Convert "all paths ignored, nothing staged" into a hard error.
///
/// Functional scope:
/// - When `output.ignored` is non-empty *and* nothing else was staged or
///   refreshed, builds an error message listing each ignored path and
///   attaches a hint to use `-f`.
/// - Otherwise returns the input unchanged.
///
/// Boundary conditions:
/// - Always passes through when [`AddOutput::is_empty`] is false, even if
///   some paths were ignored — those become warnings instead.
/// - Stable code is [`StableErrorCode::AddNothingStaged`].
fn check_ignored_only_error(output: AddOutput) -> CliResult<AddOutput> {
    if !output.ignored.is_empty() && output.is_empty() && output.sparse_paths.is_empty() {
        let mut message =
            String::from("the following paths are ignored by configured ignore rules:");
        for path in &output.ignored {
            message.push('\n');
            message.push_str(path);
        }
        return Err(CliError::fatal(message)
            .with_stable_code(StableErrorCode::AddNothingStaged)
            .with_hint("use -f if you really want to add them."));
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Top-level dispatcher for the four output modes (JSON, quiet, dry-run,
/// refresh, normal).
///
/// Functional scope:
/// - Picks one body renderer based on flags and writes the result to stdout.
/// - Always emits warnings to stderr last, regardless of mode, so that users
///   who pipe stdout still see ignore/skip notices.
///
/// Boundary conditions:
/// - In quiet mode, stdout is suppressed entirely but stderr warnings still
///   flow.
/// - JSON mode bypasses stdout-locking and short-circuits with the structured
///   payload via [`output::emit_json_data`].
fn render_add_output(
    result: &AddOutput,
    output: &OutputConfig,
    verbose: bool,
    dry_run: bool,
    refresh: bool,
) -> CliResult<()> {
    // JSON / machine mode
    if output.is_json() {
        return output::emit_json_data("add", result, output);
    }

    // Quiet mode: suppress stdout, but still emit warnings to stderr
    if output.quiet {
        render_warnings_stderr(result);
        return Ok(());
    }

    let stdout = io::stdout();
    let mut w = stdout.lock();

    // ADR-I659-02 (#659): `--refresh` stays silent on both pipes and terminals
    // (including `--dry-run`) unless `--verbose` is explicitly requested;
    // plain `add` keeps its `--dry-run` and TTY summaries.
    let emit_body = verbose || (!refresh && (dry_run || stdout_is_tty_for_add()));
    if emit_body {
        if dry_run {
            render_dry_run(&mut w, result)?;
        } else if !result.refreshed.is_empty() {
            render_refresh(&mut w, result, verbose)?;
        } else {
            render_normal(&mut w, result, verbose)?;
        }
    }

    // Warnings to stderr
    render_warnings_stderr(result);

    Ok(())
}

/// Machine and human `add` output always exposes Git-style `/` separators for
/// worktree-relative paths, regardless of the host separator.
fn normalize_add_output_paths(output: &mut AddOutput) {
    fn normalize(path: &mut String) {
        *path = crate::utils::index_path::normalize(path).into_owned();
    }
    for path in &mut output.added {
        normalize(path);
    }
    for path in &mut output.modified {
        normalize(path);
    }
    for path in &mut output.removed {
        normalize(path);
    }
    for path in &mut output.refreshed {
        normalize(path);
    }
    for path in &mut output.ignored {
        normalize(path);
    }
    for failure in &mut output.failed {
        normalize(&mut failure.path);
    }
    for path in &mut output.missing {
        normalize(path);
    }
    for rejection in &mut output.chmod_rejected {
        normalize(&mut rejection.path);
    }
    for path in &mut output.sparse_paths {
        normalize(path);
    }
    for path in &mut output.intent_to_add {
        normalize(path);
    }
}

/// Render the `--dry-run` preview: one line per would-be-changed path,
/// suffixed with the explicit `(dry run, no files were staged)` footer.
fn render_dry_run(w: &mut impl Write, result: &AddOutput) -> CliResult<()> {
    for f in &result.added {
        writeln!(w, "add: {f}").map_err(write_err)?;
    }
    for f in &result.intent_to_add {
        writeln!(w, "add: {f}").map_err(write_err)?;
    }
    for f in &result.modified {
        writeln!(w, "add: {f}").map_err(write_err)?;
    }
    for f in &result.removed {
        writeln!(w, "remove: {f}").map_err(write_err)?;
    }
    for f in &result.refreshed {
        writeln!(w, "refresh: {f}").map_err(write_err)?;
    }
    writeln!(w, "(dry run, no files were staged)").map_err(write_err)?;
    Ok(())
}

/// Render the output of `--refresh`. In verbose mode each refreshed file is
/// printed; otherwise just a `refreshed N file(s)` summary is emitted.
fn render_refresh(w: &mut impl Write, result: &AddOutput, verbose: bool) -> CliResult<()> {
    if verbose {
        for f in &result.refreshed {
            writeln!(w, "refreshed: {f}").map_err(write_err)?;
        }
    }
    if result.refreshed.is_empty() {
        writeln!(w, "nothing to refresh").map_err(write_err)?;
    } else {
        let n = result.refreshed.len();
        let word = if n == 1 { "file" } else { "files" };
        writeln!(w, "refreshed {n} {word}").map_err(write_err)?;
    }
    Ok(())
}

/// Render the default text output: optional per-file lines (verbose) followed
/// by either a single-file message or a multi-file summary.
///
/// Boundary conditions:
/// - Returns [`CliError::internal`] if `total == 1` but every bucket is empty
///   — this is an internal invariant violation, not a user-visible state.
fn render_normal(w: &mut impl Write, result: &AddOutput, verbose: bool) -> CliResult<()> {
    let total = result.total_staged();

    if total == 0 && result.intent_to_add.is_empty() {
        writeln!(w, "nothing to add").map_err(write_err)?;
        return Ok(());
    }

    // Verbose: per-file listing
    if verbose {
        for f in &result.intent_to_add {
            writeln!(w, "add(intent-to-add): {f}").map_err(write_err)?;
        }
        for f in &result.added {
            writeln!(w, "add(new): {f}").map_err(write_err)?;
        }
        for f in &result.modified {
            writeln!(w, "add(modified): {f}").map_err(write_err)?;
        }
        for f in &result.removed {
            writeln!(w, "removed: {f}").map_err(write_err)?;
        }
    }

    // Intent-to-add alone has no staged content; Git stays silent here.
    if total == 0 {
        return Ok(());
    }

    // Summary line
    if total == 1 {
        let (path, kind) = if let Some(f) = result.added.first() {
            (f.as_str(), "new file")
        } else if let Some(f) = result.modified.first() {
            (f.as_str(), "modified")
        } else if let Some(f) = result.removed.first() {
            (f.as_str(), "removed")
        } else {
            return Err(CliError::internal(
                "single-file add summary is missing a staged path",
            ));
        };
        writeln!(w, "add '{path}' ({kind})").map_err(write_err)?;
    } else {
        let mut parts = Vec::new();
        if !result.added.is_empty() {
            parts.push(format!("{} new", result.added.len()));
        }
        if !result.modified.is_empty() {
            parts.push(format!("{} modified", result.modified.len()));
        }
        if !result.removed.is_empty() {
            parts.push(format!("{} removed", result.removed.len()));
        }
        writeln!(w, "add {total} files ({})", parts.join(", ")).map_err(write_err)?;
    }

    Ok(())
}

/// Emit the always-on warning footer: which paths were ignored, which paths
/// were skipped under `--ignore-errors`. Output goes to stderr so it survives
/// stdout redirection.
fn render_warnings_stderr(result: &AddOutput) {
    if !result.ignored.is_empty() {
        eprintln!("warning: the following paths are ignored by configured ignore rules:");
        for path in &result.ignored {
            eprintln!("{path}");
        }
        eprintln!();
        eprintln!("Hint: use -f if you really want to add them.");
    }
    if !result.failed.is_empty() {
        eprintln!(
            "warning: {} path(s) failed and were skipped (--ignore-errors):",
            result.failed.len()
        );
        for failure in &result.failed {
            eprintln!("  {}: {}", failure.path, failure.message);
        }
    }
    for pathspec in &result.missing {
        eprintln!(
            "warning: pathspec '{pathspec}' did not match any files and was skipped (--ignore-missing)"
        );
    }
}

/// Convert a `writeln!` failure into the standardized I/O [`CliError`] so the
/// caller does not need to repeat the format string at every call site.
fn write_err(e: io::Error) -> CliError {
    CliError::io(format!("failed to write add output: {e}"))
}

// ---------------------------------------------------------------------------
// Core staging logic
// ---------------------------------------------------------------------------

/// Resolve, canonicalise and classify each user-supplied pathspec.
///
/// Functional scope:
/// - When `raw_pathspecs` is empty, returns `requested_paths` unchanged
///   (caller passes the workdir as the implicit pathspec for `-A` / `-u`).
/// - For each pathspec, makes the path absolute, rejects anything outside
///   `workdir`, and probes three candidate sets in order: visible changes,
///   tracked files in the index, and ignored changes.
/// - Pathspecs that match only an ignored entry are returned in
///   [`ValidatedPathspecs::ignored`] so they can be reported as warnings.
/// - Under `ignore_missing` (and not `force`), a spec that matches nothing is
///   classified against the configured ignore rules: ignored → `ignored`
///   (reported, non-zero via the caller), otherwise → `missing` (skip warning).
///
/// Boundary conditions:
/// - Returns [`AddError::PathOutsideRepo`] for any pathspec resolving outside
///   the working tree (including via `..`).
/// - Returns [`AddError::PathspecNotMatched`] for the first pathspec that
///   matches no candidate at all — `--ignore-errors` does not affect this
///   pre-flight stage.
#[allow(clippy::too_many_arguments)]
fn validate_pathspecs(
    raw_pathspecs: &[String],
    pathspec_ctx: PathspecMatchContext<'_>,
    visible_changes: &Changes,
    ignored_changes: &Changes,
    index: &Index,
    ignore_missing: bool,
    force: bool,
    update_known_only: bool,
    ignore_unknown_pathspecs: bool,
    sparse: bool,
    allow_empty_repo_root_pathspecs: bool,
) -> Result<ValidatedPathspecs, AddError> {
    validate_pathspecs_with_sparse_rules(
        raw_pathspecs,
        pathspec_ctx,
        visible_changes,
        ignored_changes,
        index,
        ignore_missing,
        force,
        update_known_only,
        ignore_unknown_pathspecs,
        sparse,
        allow_empty_repo_root_pathspecs,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_pathspecs_with_sparse_rules(
    raw_pathspecs: &[String],
    pathspec_ctx: PathspecMatchContext<'_>,
    visible_changes: &Changes,
    ignored_changes: &Changes,
    index: &Index,
    ignore_missing: bool,
    force: bool,
    update_known_only: bool,
    ignore_unknown_pathspecs: bool,
    sparse: bool,
    allow_empty_repo_root_pathspecs: bool,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
) -> Result<ValidatedPathspecs, AddError> {
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        raw_pathspecs,
        pathspec_ctx.current_dir,
        pathspec_ctx.workdir,
        pathspec_ctx.ignore_case,
    )
    .map_err(|source| AddError::Pathspec { source })?;

    // ADR-SW-04/05 (SW-06) + CSR2-01 (t3705#16): skip-worktree entries AND
    // untracked worktree files outside the active sparse-checkout definition
    // are sparse-checkout paths. Without `--sparse` they are excluded from
    // ordinary add candidates and trigger the sparse-path diagnostic.
    let mut skip_worktree_paths: std::collections::HashSet<PathBuf> = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.flags.skip_worktree)
        .map(|entry| PathBuf::from(&entry.name))
        .collect();
    if let Some(rules) = sparse_rules
        && !update_known_only
    {
        for untracked in &visible_changes.new {
            let key = untracked.to_string_lossy();
            if !rules.matches_path(&key) {
                skip_worktree_paths.insert(untracked.clone());
            }
        }
    }
    let mut index_known = index_paths_any_stage(index);
    if !sparse {
        index_known.retain(|path| !skip_worktree_paths.contains(path));
    } else {
        index_known.retain(|path| {
            !skip_worktree_paths.contains(path)
                || pathspec_ctx.workdir.join(path).symlink_metadata().is_ok()
        });
    }
    let mut change_candidates = collect_change_candidates(visible_changes);
    if !sparse {
        change_candidates.retain(|path| !skip_worktree_paths.contains(path));
    }
    let ignored_candidates = collect_change_candidates(ignored_changes);
    let selectable_candidates = if update_known_only {
        index_known
    } else {
        pathspec_candidates(&change_candidates, &index_known)
    };
    let all_candidates = pathspec_candidates(&selectable_candidates, &ignored_candidates);
    let untracked_candidates = visible_changes.new.clone();

    let mut ignored = Vec::new();
    let mut missing = Vec::new();
    // A pathspec that matches a skip-worktree entry but nothing else is a
    // sparse pathspec (matrix D1–D3, D6–D9). It is reported separately and
    // never classified as ignored/missing.
    let mut sparse_pathspecs = Vec::new();
    if !sparse && !skip_worktree_paths.is_empty() {
        let skip_candidates: Vec<PathBuf> = skip_worktree_paths.iter().cloned().collect();
        // "Matches ONLY skip-worktree entries": unmatched once every skip
        // path is removed from the candidate universe, but matched among the
        // skip paths themselves. Comparing against `all_candidates` instead
        // would miss the common case where the sparse entry's worktree copy is
        // absent — its index entry then lands in `changes.deleted` and the
        // spec looks matched, so `add <sparse-path>` would silently stage a
        // deletion instead of reporting the sparse diagnostic (t3705-add-
        // sparse-checkout.sh#13).
        let non_skip_candidates: Vec<PathBuf> = all_candidates
            .iter()
            .filter(|path| !skip_worktree_paths.contains(*path))
            .cloned()
            .collect();
        let unmatched_without_skip = pathspecs.unmatched_positive_specs(&non_skip_candidates);
        let unmatched_with_skip = pathspecs.unmatched_positive_specs(&skip_candidates);
        for raw in unmatched_without_skip {
            if !unmatched_with_skip.contains(&raw) {
                sparse_pathspecs.push(raw.to_string());
            }
        }
    }

    let unmatched_selectable = pathspecs.unmatched_positive_specs(&selectable_candidates);
    if !unmatched_selectable.is_empty() {
        let unmatched_all = pathspecs.unmatched_positive_specs(&all_candidates);
        for raw in unmatched_selectable {
            if sparse_pathspecs.iter().any(|spec| spec == raw) {
                continue;
            }
            if !unmatched_all.contains(&raw) {
                ignored.push(raw.to_string());
                continue;
            }
            if allow_empty_repo_root_pathspecs && pathspecs.is_plain_repo_root_positive(raw) {
                continue;
            }
            if ignore_missing {
                // ADR-IA-03: a spec that matched nothing is classified against
                // the configured ignore rules (unless `--force`, which skips the
                // ignore check, mirroring Git). Ignored → reported and, via the
                // caller's exit-1 decision, non-zero; otherwise it stays a
                // skipped-warning `missing` spec.
                if !force
                    && pathspecs.positive_spec_match_path(raw).is_some_and(
                        |(match_path, _icase)| {
                            crate::utils::ignore::should_ignore(
                                Path::new(match_path),
                                crate::utils::ignore::IgnorePolicy::Respect,
                                index,
                            )
                        },
                    )
                {
                    ignored.push(raw.to_string());
                    continue;
                }
                missing.push(raw.to_string());
                continue;
            }
            if ignore_unknown_pathspecs {
                continue;
            }
            if update_known_only
                && !pathspec_looks_like_glob(raw)
                && pathspecs
                    .unmatched_positive_specs(&untracked_candidates)
                    .iter()
                    .all(|spec| *spec != raw)
            {
                return Err(AddError::PathspecNotKnownToIndex {
                    pathspec: raw.to_string(),
                });
            }
            return Err(AddError::PathspecNotMatched {
                pathspec: raw.to_string(),
            });
        }
    }

    Ok(ValidatedPathspecs {
        pathspecs,
        ignored,
        missing,
        sparse: sparse_pathspecs,
    })
}

fn pathspec_candidates(left: &[PathBuf], right: &[PathBuf]) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(left.len() + right.len());
    candidates.extend(left.iter().cloned());
    candidates.extend(right.iter().cloned());
    candidates
}

/// Flatten the three change buckets (`new`, `modified`, `deleted`) into a
/// single ordered candidate list for pathspec matching.
fn collect_change_candidates(changes: &Changes) -> Vec<PathBuf> {
    let mut files = Vec::new();
    files.extend(changes.new.iter().cloned());
    files.extend(changes.modified.iter().cloned());
    files.extend(changes.deleted.iter().cloned());
    files
}

/// Make a user-supplied pathspec absolute by joining onto `current_dir` when
/// it is relative. Mirrors how Git's pathspec parser anchors specs to the
/// invoking shell's CWD rather than to the worktree root.
/// Restrict `files` (workdir-relative) to entries that fall under at least
/// one of the user's pathspecs. Used to scope `-A`/`-u`-derived candidate
/// sets to the explicit positional arguments.
fn filter_candidates(files: &[PathBuf], pathspecs: &PathspecSet) -> Vec<PathBuf> {
    files
        .iter()
        .filter(|file| pathspecs.matches_path(file.as_path()))
        .cloned()
        .collect()
}

/// Remove the running `libra` binary from the candidate list.
///
/// Functional scope:
/// - Detects the executable via `current_exe` + `canonicalize`, and drops any
///   candidate whose absolute, canonicalised path matches.
///
/// Boundary conditions:
/// - Silent no-op when `current_exe()` or `canonicalize()` fail; we never
///   skip files based on speculative information.
/// - Important when running `libra add .` from inside a Libra checkout that
///   has compiled the binary into a tracked location (`target/`), which would
///   otherwise stage the freshly produced executable.
fn filter_out_current_executable(files: &mut Vec<PathBuf>, workdir: &Path) {
    let Some(exe_path) = std::env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok())
    else {
        return;
    };
    let canonical_workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    // Fast path: when the running binary does not live inside this worktree,
    // no candidate can resolve to it — skip O(N) per-file canonicalize syscalls.
    if !exe_path.starts_with(&canonical_workdir) {
        return;
    }
    let exe_file_name = exe_path.file_name();
    files.retain(|file| {
        if let Some(target_name) = exe_file_name
            && file.file_name() != Some(target_name)
        {
            return true;
        }
        workdir
            .join(file)
            .canonicalize()
            .ok()
            .is_none_or(|abs| abs != exe_path)
    });
}

#[cfg(debug_assertions)]
fn record_test_object_index_replay_stats(replayed: usize) {
    // Matches `INDEX_REPAIR_BATCH_SIZE` in `crates/libra-core/src/utils/client_storage.rs`.
    const REPLAY_BATCH_SIZE: usize = if cfg!(test) { 2 } else { 100 };
    let Some(path) = std::env::var_os("LIBRA_TEST_OBJECT_INDEX_REPLAY_STATS_PATH") else {
        return;
    };
    let replay_tx = if replayed == 0 {
        0
    } else {
        replayed.div_ceil(REPLAY_BATCH_SIZE)
    };
    let _ = std::fs::write(path, format!("enqueued=0 replay_tx={replay_tx}"));
}

fn is_sub_path_normalized(file_abs: &Path, normalized_workdir: &Path) -> bool {
    let normalized = util::normalize_abs_path(file_abs);
    normalized.starts_with(normalized_workdir)
}

fn cached_has_symlink_leading_component(
    workdir: &Path,
    file: &Path,
    cache: &mut std::collections::HashMap<PathBuf, bool>,
) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    if parent.as_os_str().is_empty() {
        return false;
    }
    if let Some(&cached) = cache.get(parent) {
        return cached;
    }
    let result =
        crate::command::status_untracked::tracked_path_has_symlink_leading_component(workdir, file);
    cache.insert(parent.to_path_buf(), result);
    result
}

fn save_blob_with_storage(
    storage: &crate::utils::client_storage::ClientStorage,
    blob: &Blob,
) -> io::Result<ObjectHash> {
    crate::utils::object::save_blob_to_storage(storage, blob)
}

struct HashKindRestoreGuard(git_internal::hash::HashKind);

impl Drop for HashKindRestoreGuard {
    fn drop(&mut self) {
        git_internal::hash::set_hash_kind(self.0);
    }
}

enum BatchWorkItem {
    ParallelNew { index: usize, file: PathBuf },
    Sequential { file: PathBuf },
}

#[allow(clippy::too_many_arguments)]
async fn stage_files_batch(
    files: &[PathBuf],
    index: &mut Index,
    workdir: &Path,
    normalized_workdir: &Path,
    storage: &crate::utils::client_storage::ClientStorage,
    file_mode: bool,
    symlinks_enabled: bool,
    ignore_errors: bool,
    head_oid: &str,
    parent_symlink_cache: &mut std::collections::HashMap<PathBuf, bool>,
    resolve_undo_records: &mut Vec<crate::utils::index_tx::PendingResolveUndo>,
    add_output: &mut AddOutput,
) -> CliResult<()> {
    let mut parallel_items = Vec::new();
    let mut work_plan = Vec::with_capacity(files.len());
    for (idx, file) in files.iter().enumerate() {
        let file_abs = workdir.join(file);
        if is_sub_path_normalized(&file_abs, normalized_workdir)
            && !crate::utils::worktree_layout::is_worktree_metadata(&file_abs, workdir)
            && let Some(file_key) = crate::utils::index_path::key_from_path(file)
            && !index.tracked(file_key.as_str(), 0)
            && !path_has_conflict_stages(index, file_key.as_str())
            && !cached_has_symlink_leading_component(workdir, file, parent_symlink_cache)
            && let Ok(meta) = file_abs.symlink_metadata()
            && (!meta.is_dir() || meta.file_type().is_symlink())
        {
            parallel_items.push((idx, file.clone(), file_abs, meta));
            work_plan.push(BatchWorkItem::ParallelNew {
                index: idx,
                file: file.clone(),
            });
            continue;
        }
        work_plan.push(BatchWorkItem::Sequential { file: file.clone() });
    }

    // Fan out pure `New` blob read+clean+hash+save+index-entry across Tokio's
    // reused blocking pool in bounded chunks so large `add .` runs saturate CPU
    // without spawning per-file OS threads.
    let mut prepared: std::collections::HashMap<usize, Result<IndexEntry, AddError>> =
        std::collections::HashMap::with_capacity(parallel_items.len());
    if !parallel_items.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        let chunk_size = parallel_items.len().div_ceil(workers).max(16);
        let hash_kind = git_internal::hash::get_hash_kind();
        let request_scope = crate::internal::worktree_scope::WorktreeScope::request_scope();
        let override_lease = crate::internal::config::capture_cli_config_override_lease();
        let mut handles = Vec::new();
        let mut iter = parallel_items.into_iter();
        loop {
            let chunk: Vec<_> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            let workdir_owned = workdir.to_path_buf();
            let storage_cloned = storage.clone();
            let scope_cloned = request_scope.clone();
            let lease_cloned = override_lease.clone();
            handles.push(tokio::task::spawn_blocking(move || {
                let prev_hash = git_internal::hash::get_hash_kind();
                git_internal::hash::set_hash_kind(hash_kind);
                let _hash_guard = HashKindRestoreGuard(prev_hash);
                let run_chunk = || {
                    let mut out = Vec::with_capacity(chunk.len());
                    for (idx, file, file_abs, pre_read) in chunk {
                        let res = (|| -> Result<IndexEntry, AddError> {
                            let bytes = worktree_conversion::read_clean_blob_bytes_for_staging(
                                &file_abs,
                                worktree_conversion::CleanMode::Normal,
                                || Ok(false),
                            )
                            .map_err(|source| {
                                AddError::CreateIndexEntry {
                                    path: file.clone(),
                                    source,
                                }
                            })?;
                            let blob = Blob::from_content_bytes(bytes);
                            save_blob_with_storage(&storage_cloned, &blob).map_err(|source| {
                                AddError::ObjectSave {
                                    path: file.clone(),
                                    source,
                                }
                            })?;
                            crate::command::verified_index_entry(
                                &file,
                                blob.id,
                                &workdir_owned,
                                Some(&pre_read),
                            )
                            .map_err(|source| {
                                AddError::CreateIndexEntry {
                                    path: file.clone(),
                                    source,
                                }
                            })
                        })();
                        out.push((idx, res));
                    }
                    out
                };
                crate::internal::config::with_cli_config_override_lease_sync(lease_cloned, || {
                    match scope_cloned {
                        Some(scope) => crate::internal::worktree_scope::with_request_scope_sync(
                            Some(scope),
                            run_chunk,
                        ),
                        None => run_chunk(),
                    }
                })
            }));
        }
        for handle in handles {
            let chunk_results = handle.await.map_err(|error| {
                CliError::fatal(format!("add worker task failed: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            for (idx, res) in chunk_results {
                prepared.insert(idx, res);
            }
        }
    }

    // Apply staged entries in deterministic sorted order.
    for item in work_plan {
        match item {
            BatchWorkItem::ParallelNew { index: idx, file } => {
                let res = prepared.remove(&idx).unwrap_or_else(|| {
                    Err(AddError::Storage(format!(
                        "missing staged result for '{}'",
                        file.display()
                    )))
                });
                match res {
                    Ok(entry) => {
                        crate::utils::index_ext::update_preserving_file_mode_except_intent(
                            index, entry, file_mode,
                        );
                        add_output.added.push(file.display().to_string());
                    }
                    Err(err) => {
                        if !ignore_errors {
                            return Err(CliError::from(err));
                        }
                        add_output.failed.push(AddFailure {
                            path: file.display().to_string(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            BatchWorkItem::Sequential { file } => {
                match stage_a_file_with_context(
                    &file,
                    index,
                    workdir,
                    normalized_workdir,
                    storage,
                    file_mode,
                    symlinks_enabled,
                    head_oid,
                    parent_symlink_cache,
                    resolve_undo_records,
                )
                .await
                {
                    Ok(action) => {
                        let path_str = file.display().to_string();
                        match action {
                            StagedAction::Added => add_output.added.push(path_str),
                            StagedAction::Modified => add_output.modified.push(path_str),
                            StagedAction::Removed => add_output.removed.push(path_str),
                            StagedAction::Unchanged => {}
                        }
                    }
                    Err(err) => {
                        if !ignore_errors {
                            return Err(CliError::from(err));
                        }
                        add_output.failed.push(AddFailure {
                            path: file.display().to_string(),
                            message: err.to_string(),
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Stage a single file and return the action taken.
///
/// Functional scope:
/// - Translates the file's [`FileStatus`] into the corresponding index
///   mutation: writes a new blob and inserts an [`IndexEntry`] for `New`,
///   updates the entry only when the on-disk hash differs for `Modified`,
///   and removes the entry for `Deleted`.
/// - Skips files that live inside the current worktree's `.libra/` metadata
///   directory by returning `Unchanged` without touching the index.
///
/// Boundary conditions:
/// - `file` must be relative to `workdir`. Absolute paths or paths that
///   resolve outside the worktree return [`AddError::PathOutsideRepo`].
/// - Non-UTF-8 paths return [`AddError::InvalidPathEncoding`].
/// - LFS-tracked files are written as pointer blobs through
///   [`gen_blob_from_file`].
#[allow(clippy::too_many_arguments)]
async fn stage_a_file_with_context(
    file: &Path,
    index: &mut Index,
    workdir: &Path,
    normalized_workdir: &Path,
    storage: &crate::utils::client_storage::ClientStorage,
    file_mode: bool,
    symlinks_enabled: bool,
    head_oid: &str,
    parent_symlink_cache: &mut std::collections::HashMap<PathBuf, bool>,
    resolve_undo_records: &mut Vec<crate::utils::index_tx::PendingResolveUndo>,
) -> Result<StagedAction, AddError> {
    let file_abs = workdir.join(file);
    if !is_sub_path_normalized(&file_abs, normalized_workdir) {
        return Err(AddError::PathOutsideRepo {
            path: file.display().to_string(),
            repo_root: workdir.to_path_buf(),
        });
    }
    if crate::utils::worktree_layout::is_worktree_metadata(&file_abs, workdir) {
        return Ok(StagedAction::Unchanged);
    }

    let file_key = crate::utils::index_path::key_from_path(file).ok_or_else(|| {
        AddError::InvalidPathEncoding {
            path: file.to_path_buf(),
        }
    })?;
    let file_str = file_key.as_str();

    let has_symlink_parent =
        cached_has_symlink_leading_component(workdir, file, parent_symlink_cache);
    let pre_read = if has_symlink_parent {
        None
    } else {
        file_abs.symlink_metadata().ok()
    };

    // Skip real directories - symlinks to directories are staged as link blobs.
    if let Some(metadata) = pre_read.as_ref()
        && metadata.is_dir()
        && !metadata.file_type().is_symlink()
    {
        return Ok(StagedAction::Unchanged);
    }

    let mode_dirty = pre_read
        .as_ref()
        .is_some_and(|meta| mode_only_worktree_change_with_meta(index, file_str, meta, file_mode));
    let file_status = check_file_status_with_meta(
        file,
        index,
        workdir,
        file_mode,
        has_symlink_parent,
        pre_read.as_ref(),
    )?;
    match file_status {
        FileStatus::New => {
            let blob = gen_blob_from_file(
                &file_abs,
                workdir,
                index,
                worktree_conversion::CleanMode::Normal,
            )
            .map_err(|source| AddError::CreateIndexEntry {
                path: file.to_path_buf(),
                source,
            })?;
            save_blob_with_storage(storage, &blob).map_err(|source| AddError::ObjectSave {
                path: file.to_path_buf(),
                source,
            })?;
            let entry =
                crate::command::verified_index_entry(file, blob.id, workdir, pre_read.as_ref())
                    .map_err(|source| AddError::CreateIndexEntry {
                        path: file.to_path_buf(),
                        source,
                    })?;
            update_add_entry_preserving_unmerged_mode(index, entry, file_mode, symlinks_enabled);
            if let Some((stage1, stage2, stage3)) = clear_conflict_stages(index, file_str)
                && let Some(stage0) = index.get(file_str, 0)
            {
                resolve_undo_records.push(crate::utils::index_tx::PendingResolveUndo {
                    path: file_str.to_string(),
                    head: head_oid.to_string(),
                    stage0_mode: stage0.mode,
                    stage0_hash: stage0.hash.to_string(),
                    stage1,
                    stage2,
                    stage3,
                });
            }
            Ok(StagedAction::Added)
        }
        FileStatus::Modified => {
            let unmerged = path_has_conflict_stages(index, file_str);
            let blob = gen_blob_from_file(
                &file_abs,
                workdir,
                index,
                worktree_conversion::CleanMode::Normal,
            )
            .map_err(|source| AddError::CreateIndexEntry {
                path: file.to_path_buf(),
                source,
            })?;
            let needs_entry = index.get(file_str, 0).is_none_or(|entry| {
                entry.flags.intent_to_add
                    || entry.hash != blob.id
                    || mode_dirty
                    || pre_read.as_ref().is_some_and(|stat| {
                        (entry.mode & 0o170000 == 0o120000) != stat.file_type().is_symlink()
                    })
            });
            if needs_entry {
                save_blob_with_storage(storage, &blob).map_err(|source| AddError::ObjectSave {
                    path: file.to_path_buf(),
                    source,
                })?;
                let entry =
                    crate::command::verified_index_entry(file, blob.id, workdir, pre_read.as_ref())
                        .map_err(|source| AddError::CreateIndexEntry {
                            path: file.to_path_buf(),
                            source,
                        })?;
                update_add_entry_preserving_unmerged_mode(
                    index,
                    entry,
                    file_mode,
                    symlinks_enabled,
                );
            }
            if let Some((stage1, stage2, stage3)) = clear_conflict_stages(index, file_str)
                && let Some(stage0) = index.get(file_str, 0)
            {
                resolve_undo_records.push(crate::utils::index_tx::PendingResolveUndo {
                    path: file_str.to_string(),
                    head: head_oid.to_string(),
                    stage0_mode: stage0.mode,
                    stage0_hash: stage0.hash.to_string(),
                    stage1,
                    stage2,
                    stage3,
                });
            }
            Ok(if needs_entry || unmerged {
                StagedAction::Modified
            } else {
                StagedAction::Unchanged
            })
        }
        FileStatus::Deleted => {
            remove_all_stages(index, file_str);
            Ok(StagedAction::Removed)
        }
        FileStatus::Unchanged => Ok(StagedAction::Unchanged),
        FileStatus::NotFound => Err(AddError::PathspecNotMatched {
            pathspec: file.display().to_string(),
        }),
    }
}

/// Internal classification of a path relative to the index. Drives the
/// branching in [`stage_a_file`] and the dry-run preview in [`run_add`].
enum FileStatus {
    /// file is new
    New,
    /// file is modified
    Modified,
    /// file is deleted
    Deleted,
    /// file exists or is tracked but has nothing to stage
    Unchanged,
    /// file is not tracked
    NotFound,
}

/// Whether a tracked regular file differs from the index only in its
/// owner-execute bit (ADR-FM-05). Only meaningful when `core.fileMode` is
/// enabled.
fn mode_only_worktree_change_with_meta(
    index: &Index,
    file_str: &str,
    metadata: &std::fs::Metadata,
    file_mode: bool,
) -> bool {
    if !file_mode {
        return false;
    }
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return false;
    }
    let key = crate::utils::index_path::normalize(file_str);
    index.get(key.as_ref(), 0).is_some_and(|entry| {
        entry.mode & 0o100000 == 0o100000
            && (entry.mode & 0o111 != 0) != worktree_exec_bit(metadata)
    })
}

/// Owner-execute bit of a worktree file (false on platforms without POSIX
/// permission bits).
fn worktree_exec_bit(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Compute a [`FileStatus`] for `file` (relative to `workdir`) using the
/// in-memory `index`.
///
/// Functional scope:
/// - Uses clean content, type and mode to classify tracked paths; an attribute
///   change cannot be hidden by a target stat match. Missing files are reported
///   as `Deleted` when tracked, else `NotFound`.
///
/// Boundary conditions:
/// - Returns [`AddError::InvalidPathEncoding`] when `file` is not UTF-8.
fn check_file_status(
    file: &Path,
    index: &Index,
    workdir: &Path,
    file_mode: bool,
) -> Result<FileStatus, AddError> {
    let has_symlink_parent =
        crate::command::status_untracked::tracked_path_has_symlink_leading_component(workdir, file);
    let metadata = if has_symlink_parent {
        None
    } else {
        workdir.join(file).symlink_metadata().ok()
    };
    check_file_status_with_meta(
        file,
        index,
        workdir,
        file_mode,
        has_symlink_parent,
        metadata.as_ref(),
    )
}

fn check_file_status_with_meta(
    file: &Path,
    index: &Index,
    workdir: &Path,
    file_mode: bool,
    has_symlink_parent: bool,
    metadata: Option<&std::fs::Metadata>,
) -> Result<FileStatus, AddError> {
    let file_key = crate::utils::index_path::key_from_path(file).ok_or_else(|| {
        AddError::InvalidPathEncoding {
            path: file.to_path_buf(),
        }
    })?;
    let file_abs = workdir.join(file);
    let unmerged = path_has_conflict_stages(index, &file_key);
    let Some(metadata) = metadata.filter(|_| !has_symlink_parent) else {
        if index.tracked(&file_key, 0) || unmerged {
            return Ok(FileStatus::Deleted);
        } else {
            return Ok(FileStatus::NotFound);
        }
    };
    if !index.tracked(&file_key, 0) {
        if unmerged {
            Ok(FileStatus::Modified)
        } else {
            Ok(FileStatus::New)
        }
    } else if unmerged
        || index
            .get(&file_key, 0)
            .is_some_and(|entry| entry.flags.intent_to_add)
        || mode_only_worktree_change_with_meta(index, &file_key, metadata, file_mode)
    {
        Ok(FileStatus::Modified)
    } else {
        let type_change = index.get(&file_key, 0).is_some_and(|entry| {
            (entry.mode & 0o170000 == 0o120000) != metadata.file_type().is_symlink()
                || (!metadata.is_file() && !metadata.file_type().is_symlink())
        });
        if type_change {
            return Ok(FileStatus::Modified);
        }
        // A target stat match alone says nothing about changed attributes.
        // Classification and the subsequent write use the same clean policy.
        let hash =
            crate::command::status_io_worker::clean_file_blob_hash(&file_abs, workdir, index)
                .map_err(|source| AddError::Status {
                    source: status::StatusError::FileHash {
                        path: file_abs.clone(),
                        source,
                    },
                })?;
        Ok(if index.verify_hash(&file_key, 0, &hash) {
            FileStatus::Unchanged
        } else {
            FileStatus::Modified
        })
    }
}

/// Generate a `Blob` from a file.
///
/// Functional scope:
/// - Reads the stored representation: explicit text/eol conversion for regular
///   files, generated LFS pointer content, or unconverted symlink target bytes.
fn gen_blob_from_file(
    path: impl AsRef<Path>,
    workdir: &Path,
    index: &Index,
    mode: worktree_conversion::CleanMode,
) -> io::Result<Blob> {
    let path = path.as_ref();
    let relative = path.strip_prefix(workdir).unwrap_or(path);
    let oid = crate::command::status_io_worker::selected_index_oid(index, relative);
    worktree_conversion::read_clean_blob_bytes_for_staging(path, mode, || {
        crate::command::status_io_worker::index_has_text_crlf(oid)
    })
    .map(Blob::from_content_bytes)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn add_output_paths_use_forward_slashes() {
        let mut output = AddOutput::empty(true);
        let native = PathBuf::from("sub")
            .join("a.txt")
            .to_string_lossy()
            .into_owned();
        output.added.push(native.clone());
        output.intent_to_add.push(native.clone());
        output.failed.push(AddFailure {
            path: native.clone(),
            message: "failed".to_string(),
        });
        output.chmod_rejected.push(ChmodRejection {
            path: native,
            flip: "+x".to_string(),
        });
        normalize_add_output_paths(&mut output);
        assert_eq!(output.added, vec!["sub/a.txt".to_string()]);
        assert_eq!(output.intent_to_add, vec!["sub/a.txt".to_string()]);
        assert_eq!(output.failed[0].path, "sub/a.txt");
        assert_eq!(output.chmod_rejected[0].path, "sub/a.txt");
    }

    /// WT-05: the `add -N` entry is the empty blob with zeroed stat data and
    /// the index v3 intent-to-add extended flag set (and skip-worktree clear).
    #[test]
    fn intent_to_add_entry_shape() {
        let _guard = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let entry = intent_to_add_entry("new.txt".to_string(), 0o100644);
        assert_eq!(entry.size, 0, "intent-to-add stat data is zeroed");
        assert_eq!(entry.mode, 0o100644);
        assert!(entry.flags.intent_to_add, "intent-to-add flag must be set");
        assert!(!entry.flags.skip_worktree, "skip-worktree must stay clear");
        assert_eq!(
            entry.hash.to_string(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
            "entry must carry the empty blob"
        );
        let symlink = intent_to_add_entry("link".to_string(), 0o120000);
        assert_eq!(symlink.mode, 0o120000, "symlink mode is preserved");
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`AddError`]. These strings are used as the `CliError`
    /// message via `From<AddError> for CliError` and surface in both
    /// human and `--json` envelopes.
    ///
    /// Source-chained variants (IndexLoad, IndexSave, RefreshFailed,
    /// CreateIndexEntry, Workdir, Status) wrap upstream error sources
    /// and are intentionally skipped — their `{source}` slot is owned
    /// by the wrapped error type.
    #[test]
    fn add_error_display_pins_static_message_variants() {
        assert_eq!(
            AddError::NotInRepo.to_string(),
            "not a libra repository (or any of the parent directories): .libra",
        );
        assert_eq!(
            AddError::PathspecNotMatched {
                pathspec: "src/missing.rs".to_string(),
            }
            .to_string(),
            "pathspec 'src/missing.rs' did not match any files",
        );
        assert_eq!(
            AddError::PathspecNotKnownToIndex {
                pathspec: "baz".to_string(),
            }
            .to_string(),
            "pathspec 'baz' did not match any file(s) known to the index",
        );
        assert_eq!(
            AddError::PathOutsideRepo {
                path: "/tmp/elsewhere".to_string(),
                repo_root: PathBuf::from("/home/user/repo"),
            }
            .to_string(),
            "'/tmp/elsewhere' is outside repository at '/home/user/repo'",
        );
        assert_eq!(
            AddError::InvalidPathEncoding {
                path: PathBuf::from("src/foo"),
            }
            .to_string(),
            "path 'src/foo' is not valid UTF-8",
        );
    }

    /// Scenario: clap should reject incompatible mode flags up front so the
    /// user gets a parse-time error rather than ambiguous staging behavior.
    /// The `mode` clap group ties `-A`, `-u`, and `--refresh` together.
    #[test]
    fn test_args_conflict_with_refresh() {
        // "--refresh" cannot be combined with "-A", "--refresh" or "-u"
        assert!(AddArgs::try_parse_from(["test", "-A", "--refresh"]).is_err());
        assert!(AddArgs::try_parse_from(["test", "-u", "--refresh"]).is_err());
        assert!(AddArgs::try_parse_from(["test", "-A", "-u", "--refresh"]).is_err());
    }

    #[test]
    #[serial_test::serial(env)]
    fn test_pathspec_looks_like_glob() {
        assert!(pathspec_looks_like_glob("b*"));
        assert!(pathspec_looks_like_glob("file?.txt"));
        assert!(pathspec_looks_like_glob("file[ab].txt"));
        assert!(!pathspec_looks_like_glob("baz"));
        assert!(!pathspec_looks_like_glob("top"));
    }

    #[test]
    #[serial_test::serial(env)]
    fn test_stdout_is_tty_for_add_respects_test_gate() {
        // The unit test process sets LIBRA_TEST in some suites and not in
        // others; the helper must not panic either way.
        let _ = stdout_is_tty_for_add();
    }

    #[test]
    fn test_args_accepts_resolved() {
        let args = AddArgs::try_parse_from(["test", "--resolved"]).expect("parse --resolved");
        assert!(args.resolved);
        assert!(args.pathspec.is_empty());
        // Combinations with -u/-A must parse so run_add can emit Git's wording.
        let with_u = AddArgs::try_parse_from(["test", "--resolved", "-u"]).expect("parse");
        assert!(with_u.resolved && with_u.update);
        let with_a = AddArgs::try_parse_from(["test", "--resolved", "-A"]).expect("parse");
        assert!(with_a.resolved && with_a.all);
    }

    #[test]
    fn test_args_accepts_hidden_patch() {
        let short = AddArgs::try_parse_from(["test", "-p"]).expect("parse -p");
        assert!(short.patch);
        let long = AddArgs::try_parse_from(["test", "--patch", "tracked.txt"]).expect("parse");
        assert!(long.patch);
        assert_eq!(long.pathspec, vec!["tracked.txt".to_string()]);
        assert!(!long.resolved);
    }

    #[test]
    fn test_conflict_marker_line_matches_git() {
        assert!(is_conflict_marker_line(b"<<<<<<< HEAD\n"));
        assert!(is_conflict_marker_line(b"=======\n"));
        assert!(is_conflict_marker_line(b">>>>>>> theirs\n"));
        assert!(is_conflict_marker_line(
            b"||||||| merged common ancestors\n"
        ));
        assert!(!is_conflict_marker_line(b"<<<<<< x\n"));
        assert!(!is_conflict_marker_line(b"<<<<<<<HEAD\n"));
        assert!(!is_conflict_marker_line(b"not a marker\n"));
        assert!(!is_conflict_marker_line(b"=======")); // no trailing whitespace
    }

    #[test]
    fn test_conflict_markers_stop_on_binary() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("text.txt");
        std::fs::write(
            &text,
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\n",
        )
        .unwrap();
        assert!(file_has_conflict_markers(&text));

        let marker_then_nul = dir.path().join("bin");
        std::fs::write(&marker_then_nul, b"<<<<<<< HEAD\n\0ours").unwrap();
        assert!(file_has_conflict_markers(&marker_then_nul));

        let binary_first = dir.path().join("bin_first");
        std::fs::write(&binary_first, b"\0<<<<<<< HEAD\n").unwrap();
        assert!(!file_has_conflict_markers(&binary_first));
    }

    /// Scenario: smoke-test `total_staged` and `is_empty` because every
    /// rendering branch keys off these helpers — a regression here would
    /// produce wrong summary lines or wrong "nothing to add" detection.
    #[test]
    fn add_output_total_and_empty() {
        let mut out = AddOutput::empty(false);
        assert!(out.is_empty());
        assert_eq!(out.total_staged(), 0);

        out.added.push("a.rs".to_string());
        assert_eq!(out.total_staged(), 1);
        assert!(!out.is_empty());
    }

    /// CH-01 (plan-20260918): `apply_chmod` refuses non-regular index entries
    /// (symlink `120000`, gitlink `160000`) into `chmod_rejected` with the
    /// requested flip, while a regular `100644` entry is still updated in the
    /// report; a dry run leaves the index untouched.
    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn apply_chmod_refuses_nonregular_entries() {
        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        std::fs::write(repo.path().join("reg"), "reg\n").unwrap();

        let mut index = Index::new();
        for (name, mode) in [("link", 0o120000u32), ("gl", 0o160000), ("reg", 0o100644)] {
            let mut entry = IndexEntry::new_from_blob(name.to_string(), ObjectHash::default(), 0);
            entry.mode = mode;
            index.add(entry);
        }
        let specs = PathspecSet::from_workdir(
            &["link".to_string(), "gl".to_string(), "reg".to_string()],
            repo.path(),
            repo.path(),
        )
        .expect("pathspec compiles");
        let mut out = AddOutput::empty(false);
        apply_chmod(
            &mut index,
            0o100755,
            &specs,
            &std::collections::HashSet::new(),
            true,
            &mut out,
        )
        .expect("apply_chmod");

        let rejected: Vec<&str> = out.chmod_rejected.iter().map(|r| r.path.as_str()).collect();
        assert!(
            rejected.contains(&"link"),
            "symlink must be refused: {rejected:?}"
        );
        assert!(
            rejected.contains(&"gl"),
            "gitlink must be refused: {rejected:?}"
        );
        assert!(
            !rejected.contains(&"reg"),
            "regular entry must not be refused: {rejected:?}"
        );
        assert!(
            out.chmod_rejected.iter().all(|r| r.flip == "+x"),
            "flip must reflect the request: {:?}",
            out.chmod_rejected
        );
        assert!(
            out.modified.iter().any(|entry| entry == "reg"),
            "regular entry is updated in the report: {:?}",
            out.modified
        );
        // Dry run: the refused entries keep their original modes in the index.
        assert_eq!(index.get("link", 0).unwrap().mode, 0o120000);
        assert_eq!(index.get("gl", 0).unwrap().mode, 0o160000);
        assert_eq!(index.get("reg", 0).unwrap().mode, 0o100644);
    }

    /// PSF-01 (plan-20260918): `parse_pathspec_file` implements the delimiter
    /// contract — LF mode strips one trailing CR, NUL mode keeps every byte,
    /// blanks are dropped, and non-UTF-8 is a hard error.
    #[test]
    fn parse_pathspec_file_splits_and_strips_cr() {
        let lf = parse_pathspec_file(b"a.txt\r\nb.txt\r\n", false).unwrap();
        assert_eq!(lf, vec!["a.txt".to_string(), "b.txt".to_string()]);

        // A CR that is not a line terminator is kept.
        let inner_cr = parse_pathspec_file(b"a\rb\n", false).unwrap();
        assert_eq!(inner_cr, vec!["a\rb".to_string()]);

        // Blank lines are dropped.
        let blanks = parse_pathspec_file(b"\n\na.txt\n\n", false).unwrap();
        assert_eq!(blanks, vec!["a.txt".to_string()]);

        // NUL mode splits on 0 and keeps CR bytes verbatim.
        let nul = parse_pathspec_file(b"a.txt\r\n\0b.txt", true).unwrap();
        assert_eq!(nul, vec!["a.txt\r\n".to_string(), "b.txt".to_string()]);

        // Non-UTF-8 is a hard failure, never a silent skip.
        assert!(
            parse_pathspec_file(b"\xff\xfe", false).is_err(),
            "non-UTF-8 must fail"
        );

        // An empty payload yields no pathspecs (falls through to the gate).
        assert!(parse_pathspec_file(b"", false).unwrap().is_empty());

        // PSF-02: newline mode decodes one C-style quoted line.
        let quoted = parse_pathspec_file(b"\"qu\\\"ote.txt\"\n", false).unwrap();
        assert_eq!(quoted, vec!["qu\"ote.txt".to_string()]);
        let spaced = parse_pathspec_file(b"\"we ird.txt\"\n", false).unwrap();
        assert_eq!(spaced, vec!["we ird.txt".to_string()]);

        // NUL mode keeps quoting verbatim (no C-quote decoding).
        let nul_quoted = parse_pathspec_file(b"\"a.txt\"\0", true).unwrap();
        assert_eq!(nul_quoted, vec!["\"a.txt\"".to_string()]);

        // Unterminated quoting is a hard failure.
        assert!(parse_pathspec_file(b"\"we ird.txt\n", false).is_err());

        // PSF-01 review P1-1: a CR is stripped only when it precedes the
        // terminating LF; an unterminated final segment keeps it.
        assert_eq!(
            parse_pathspec_file(b"a.txt\r", false).unwrap(),
            vec!["a.txt\r".to_string()]
        );
        assert_eq!(
            parse_pathspec_file(b"a.txt\n\r", false).unwrap(),
            vec!["a.txt".to_string(), "\r".to_string()]
        );

        // PSF-02 review P1-1: an empty C-quoted string is dropped, never the
        // whole-tree pathspec (fail closed).
        assert!(parse_pathspec_file(b"\"\"\n", false).unwrap().is_empty());
    }

    /// IA-02 (ADR-IA-03): `validate_pathspecs` classifies an unmatched spec
    /// against the ignore rules when `ignore_missing` is set, and `force`
    /// skips that classification — unit-tested directly over the
    /// `(ignore_missing, force)` combinations.
    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn validate_pathspecs_classifies_ignored_missing() {
        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        std::fs::write(repo.path().join(".libraignore"), "*.log\n").unwrap();

        let index = Index::new();
        let changes = Changes::default();
        let ctx = || PathspecMatchContext {
            workdir: repo.path(),
            current_dir: repo.path(),
            ignore_case: false,
        };
        let classify = |spec: &str, ignore_missing: bool, force: bool| {
            validate_pathspecs(
                &[spec.to_string()],
                ctx(),
                &changes,
                &changes,
                &index,
                ignore_missing,
                force,
                false,
                false,
                false,
                false,
            )
            .expect("validate_pathspecs")
        };

        // An ignored non-existent path lands in `ignored`.
        let validated = classify("x.log", true, false);
        assert_eq!(validated.ignored, vec!["x.log".to_string()]);
        assert!(validated.missing.is_empty());

        // An un-ignored non-existent path stays a `missing` skip.
        let validated = classify("note.txt", true, false);
        assert!(validated.ignored.is_empty());
        assert_eq!(validated.missing, vec!["note.txt".to_string()]);

        // `force` skips the ignore classification (Git parity).
        let validated = classify("x.log", true, true);
        assert!(validated.ignored.is_empty());
        assert_eq!(validated.missing, vec!["x.log".to_string()]);

        // Without `ignore_missing` an unmatched spec is a hard error.
        let err = validate_pathspecs(
            &["nope.txt".to_string()],
            ctx(),
            &changes,
            &changes,
            &index,
            false,
            false,
            false,
            false,
            false,
            false,
        )
        .expect_err("unmatched spec without ignore_missing must fail");
        assert!(
            matches!(err, AddError::PathspecNotMatched { .. }),
            "{err:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn unborn_nonempty_index_does_not_allow() {
        use crate::utils::test::setup_with_new_libra_in;

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let storage = repo.path().join(util::ROOT_DIR);

        let mut index = Index::new();
        let entry = IndexEntry::new_from_blob(
            "staged.txt".to_string(),
            git_internal::hash::ObjectHash::new(&[0u8; 20]),
            0,
        );
        index.add(entry);

        let allowed = is_unborn_empty_index_repo(&storage, repo.path(), &index)
            .await
            .expect("empty-repo check");
        assert!(
            !allowed,
            "AC57: unborn repo with a non-empty index must not allow empty-repo root shortcut"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn committed_empty_index_does_not_allow() {
        use crate::{
            storage::{RefKey, RefTarget},
            utils::test::setup_with_new_libra_in,
        };

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let storage = repo.path().join(util::ROOT_DIR);

        let store = crate::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git store");
        let commit_hex = "1".repeat(40);
        store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(commit_hex)),
                &[],
            )
            .await
            .expect("seed main branch commit");

        let index = Index::new();
        let allowed = is_unborn_empty_index_repo(&storage, repo.path(), &index)
            .await
            .expect("empty-repo check");
        assert!(
            !allowed,
            "AC58: committed repo with an empty index must not allow empty-repo root shortcut"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn head_store_error_fails_closed() {
        use crate::{storage::RefKey, utils::test::setup_with_new_libra_in};

        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let storage = repo.path().join(util::ROOT_DIR);

        // Delete the HEAD reference from storage so HEAD lookup must fail closed
        // instead of treating the missing HEAD as an unborn repository.
        let store = crate::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git store");
        let head_key = RefKey::LocalHead { worktree_id: None };
        let existing = store.get_ref(&head_key).await.expect("read HEAD");
        store
            .update_ref_cas(&head_key, existing.as_ref(), None, &[])
            .await
            .expect("delete HEAD row");

        let index = Index::new();
        let err = is_unborn_empty_index_repo(&storage, repo.path(), &index)
            .await
            .expect_err("AC61: missing/corrupt HEAD store must fail closed");
        assert!(matches!(err, AddError::Workdir { .. }), "{err:?}");
    }

    fn setup_linked_worktree_dir(main_storage: &Path, linked_workdir: &Path, wt_id: &str) {
        let linked_gitdir = linked_workdir.join(util::ROOT_DIR);
        std::fs::create_dir_all(&linked_gitdir).expect("create linked .libra");
        std::fs::write(
            linked_gitdir.join("commondir"),
            format!("{}\n", main_storage.display()),
        )
        .expect("write commondir");
        std::fs::write(linked_gitdir.join("worktree_id"), format!("{wt_id}\n"))
            .expect("write worktree_id");
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn linked_worktree_unborn_when_main_committed() {
        use crate::{
            storage::{RefKey, RefTarget},
            utils::test::setup_with_new_libra_in,
        };

        let fixture = tempfile::tempdir().unwrap();
        let main_workdir = fixture.path().join("main");
        let linked_workdir = fixture.path().join("linked");
        std::fs::create_dir_all(&main_workdir).unwrap();
        setup_with_new_libra_in(&main_workdir).await;
        let storage = main_workdir.join(util::ROOT_DIR);
        setup_linked_worktree_dir(&storage, &linked_workdir, "wt-unborn");

        let store = crate::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git store");
        // Main worktree has a commit on `main`.
        store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "main".to_string(),
                },
                None,
                Some(&RefTarget::Direct("1".repeat(40))),
                &[],
            )
            .await
            .expect("seed main branch");
        // Linked worktree points at an unborn branch `orphan`.
        store
            .update_ref_cas(
                &RefKey::LocalHead {
                    worktree_id: Some("wt-unborn".to_string()),
                },
                None,
                Some(&RefTarget::Symbolic("orphan".to_string())),
                &[],
            )
            .await
            .expect("seed linked HEAD");

        let empty_index = Index::new();
        assert!(
            !is_unborn_empty_index_repo(&storage, &main_workdir, &empty_index)
                .await
                .expect("main check"),
            "AC62: committed main worktree must not allow"
        );
        assert!(
            is_unborn_empty_index_repo(&storage, &linked_workdir, &empty_index)
                .await
                .expect("linked check"),
            "AC62: unborn linked worktree must allow even when main is committed"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn main_unborn_when_linked_worktree_committed() {
        use crate::{
            storage::{RefKey, RefTarget},
            utils::test::setup_with_new_libra_in,
        };

        let fixture = tempfile::tempdir().unwrap();
        let main_workdir = fixture.path().join("main");
        let linked_workdir = fixture.path().join("linked");
        std::fs::create_dir_all(&main_workdir).unwrap();
        setup_with_new_libra_in(&main_workdir).await;
        let storage = main_workdir.join(util::ROOT_DIR);
        setup_linked_worktree_dir(&storage, &linked_workdir, "wt-committed");

        let store = crate::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git store");
        // Linked worktree is on branch `wt-branch` which has a commit; main stays unborn.
        store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "wt-branch".to_string(),
                },
                None,
                Some(&RefTarget::Direct("2".repeat(40))),
                &[],
            )
            .await
            .expect("seed wt-branch");
        store
            .update_ref_cas(
                &RefKey::LocalHead {
                    worktree_id: Some("wt-committed".to_string()),
                },
                None,
                Some(&RefTarget::Symbolic("wt-branch".to_string())),
                &[],
            )
            .await
            .expect("seed linked HEAD");

        let empty_index = Index::new();
        assert!(
            is_unborn_empty_index_repo(&storage, &main_workdir, &empty_index)
                .await
                .expect("main check"),
            "AC63: unborn main worktree must allow even when linked worktree is committed"
        );
        assert!(
            !is_unborn_empty_index_repo(&storage, &linked_workdir, &empty_index)
                .await
                .expect("linked check"),
            "AC63: committed linked worktree must not allow"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn captured_invocation_ignores_later_cwd() {
        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let fixture = tempfile::tempdir().unwrap();
        let repo_a = fixture.path().join("repo-a");
        let repo_b = fixture.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        setup_with_new_libra_in(&repo_a).await;
        setup_with_new_libra_in(&repo_b).await;
        std::fs::write(repo_b.join("f"), "hello\n").unwrap();

        let index_b = repo_b.join(util::ROOT_DIR).join("index");
        let before_b = std::fs::read(&index_b).ok();

        // Capture repo A's invocation, then move the process cwd to repo B.
        let invocation = AddInvocation::from_cwd(repo_a.clone()).expect("resolve repo A");
        let _guard = ChangeDirGuard::new(&repo_b);

        let args = AddArgs::try_parse_from(["add", "."]).expect("parse add .");
        let output = run_add_with_invocation(&args, invocation)
            .await
            .expect("AC66: captured invocation for empty repo A must succeed");
        assert!(output.is_empty(), "AC66: expected no-op output for repo A");

        let after_b = std::fs::read(&index_b).ok();
        assert_eq!(
            before_b, after_b,
            "AC66: repo B index must remain completely untouched after running repo A's captured invocation"
        );
    }

    fn assert_plain_root_rejected(spec: &str) {
        let dir = tempfile::tempdir().unwrap();
        let set = PathspecSet::from_workdir(&[spec.to_string()], dir.path(), dir.path())
            .expect("parse pathspec");
        assert!(
            !set.is_plain_repo_root_positive(spec),
            "expected {spec:?} NOT to be accepted as a plain repo-root positive pathspec"
        );
    }

    #[test]
    fn plain_root_rejects_top() {
        assert_plain_root_rejected(":(top).");
    }

    #[test]
    fn plain_root_rejects_literal() {
        assert_plain_root_rejected(":(literal).");
    }

    #[test]
    fn plain_root_rejects_glob() {
        assert_plain_root_rejected(":(glob).");
    }

    #[test]
    fn plain_root_rejects_icase() {
        assert_plain_root_rejected(":(icase).");
    }

    #[test]
    fn plain_root_rejects_exclude() {
        assert_plain_root_rejected(":(exclude).");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn collect_patch_candidate_treats_modified_dangling_symlink_as_modified() {
        use std::os::unix::fs::symlink;

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let dir = tempfile::tempdir().expect("tempdir");
        setup_with_new_libra_in(dir.path()).await;
        let _guard = ChangeDirGuard::new(dir.path());

        let old_blob = Blob::from_content("old-missing-target");
        old_blob.try_save().expect("save old symlink target blob");
        let mut index = Index::new();
        let mut entry = IndexEntry::new_from_blob(
            "link.txt".to_string(),
            old_blob.id,
            old_blob.data.len() as u32,
        );
        entry.mode = 0o120000;
        index.add(entry);

        // Point the worktree symlink at a DIFFERENT nonexistent target so it is
        // both dangling (`abs.exists() == false`) and modified relative to the index.
        symlink("new-missing-target", dir.path().join("link.txt"))
            .expect("create dangling symlink");

        let candidate = collect_patch_candidate(Path::new("link.txt"), &index, dir.path())
            .expect("collect_patch_candidate must succeed for dangling symlink")
            .expect("modified dangling symlink must yield a patch candidate");
        assert!(
            !candidate.file.deleted,
            "modified dangling symlink must not be classified as deleted"
        );
        assert_eq!(candidate.file.old_mode, Some(0o120000));
        assert_eq!(candidate.file.new_mode, Some(0o120000));
        assert!(
            !candidate.file.hunks.is_empty(),
            "modified dangling symlink must produce a diff hunk for its target change"
        );
    }
}
