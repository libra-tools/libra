//! `libra read-tree` — read a tree object into the index. Plumbing companion to
//! `write-tree`.
//!
//! Scope: it reads a single tree-ish into the index, **replacing** the current
//! index content, resetting it with `--reset` (discarding unmerged stages and
//! intent-to-add placeholders while preserving `skip-worktree` on paths that
//! remain in the tree), or merging it with `-m`/`--merge` (tree entries are
//! added or replaced, index entries the tree does not mention are kept, and
//! replaced entries keep their index v3 extended flags). It does **not** touch
//! the working tree, and the Git options that would (`-u`, `-n`, `--prefix`)
//! are not exposed yet — so this command can never silently overwrite
//! working-tree files.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::index::Index};
use serde::Serialize;

use crate::{
    internal::{
        operation::{OperationError, PinnedRequestScope, ScopeLease},
        tree_plumbing,
        worktree_io::recovery,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path, util,
    },
};

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const READ_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra read-tree HEAD          Replace the index with HEAD's tree
    libra read-tree --reset HEAD  Reset the index to HEAD's tree (index-only)
    libra read-tree <tree-id>     Read a specific tree object into the index
    libra --json read-tree HEAD   Structured JSON output for agents";

/// Read a tree object into the index (index-only; the working tree is untouched).
#[derive(Parser, Debug)]
#[command(after_help = READ_TREE_EXAMPLES)]
pub struct ReadTreeArgs {
    /// Use this index file instead of `.libra/index` (a Libra flag standing
    /// in for Git's GIT_INDEX_FILE env; the file is created if missing).
    #[clap(long = "index-file", value_name = "PATH")]
    pub index_file: Option<String>,

    /// Merge the tree into the current index instead of replacing it: tree
    /// entries are added or updated, index entries the tree does not mention
    /// are kept, and replaced entries keep their extended flags
    /// (skip-worktree / intent-to-add).
    #[clap(short = 'm', long = "merge")]
    pub merge: bool,

    /// Reset the index to the target tree (index-only; working tree untouched):
    /// discards unmerged stages (1–3) and intent-to-add placeholders while
    /// preserving `skip-worktree` on paths that remain in the target tree.
    /// Mutually exclusive with `-m`/`--merge`.
    #[clap(long = "reset")]
    pub reset: bool,

    /// The tree-ish to read: a tree object id, a commit id/ref/tag (peeled to
    /// its tree), or a branch name / `HEAD`.
    #[clap(value_name = "TREE-ISH")]
    pub tree_ish: String,
}

#[derive(Debug, Serialize)]
struct ReadTreeOutput {
    tree: String,
    entries: usize,
}

pub async fn execute(args: ReadTreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Resolves the tree-ish, reads it into a fresh index, and
/// saves it to `.libra/index` (replacing the previous index). The working tree
/// is not modified.
pub async fn execute_safe(args: ReadTreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    // Acquire the worktree ScopeLease directly (WC-11b) without triggering the
    // central WorkspaceSnapshotter, so `read-tree` cannot race `reset --hard`
    // or `worktree remove` while also never fabricating missing tree objects.
    let cwd = std::env::current_dir().map_err(|e| {
        CliError::fatal(format!("failed to determine current directory: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let scope = PinnedRequestScope::try_resolve(cwd.clone())
        .map_err(|e| {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .ok_or_else(CliError::repo_not_found)?;
    let repo_id = recovery::resolve_repo_id_for_scope(&scope)
        .await
        .map_err(|e| {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let _lease =
        if std::env::var(crate::internal::operation::middleware::OPERATION_SCOPE_LEASE_HELD_ENV)
            .as_deref()
            == Ok("1")
        {
            None
        } else {
            Some(ScopeLease::acquire(&scope, &repo_id).await.map_err(|e| {
                match e {
                    OperationError::LeaseBusy { .. }
                    | OperationError::ResetRecoveryPending { .. }
                    | OperationError::WorktreeDetached { .. } => CliError::conflict(e.to_string())
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                    other => CliError::fatal(other.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed),
                }
            })?)
        };

    if args.reset && args.merge {
        return Err(CliError::fatal("Which one? -m, --reset, or --prefix?")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }

    let index_path = match args.index_file.as_deref() {
        Some(raw) => resolve_and_validate_index_file(raw, &cwd)?,
        None => path::index(),
    };
    let tree_id = resolve_tree_ish(&args.tree_ish).await?;
    let index = if args.merge {
        let mut current = Index::load(&index_path).unwrap_or_else(|_| Index::new());
        tree_plumbing::merge_tree_into_index(&tree_id, &mut current).map_err(|error| {
            CliError::fatal(format!("failed to read tree '{}': {error}", args.tree_ish))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;
        current
    } else if args.reset {
        // Git 2.56.0 `read-tree --reset <tree>` (RT-01):
        // Rebuild stage-0 entries strictly from `<tree>` (discarding unmerged
        // stages 1–3, paths absent from `<tree>`, and `intent-to-add`), while
        // preserving `skip-worktree` on stage-0 entries that remain in `<tree>`.
        let previous = if index_path.exists() {
            Index::load(&index_path).map_err(|error| {
                CliError::fatal(format!("failed to load index: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?
        } else {
            Index::new()
        };
        let skip_worktree_paths: HashSet<String> = previous
            .tracked_entries(0)
            .into_iter()
            .filter(|entry| entry.flags.skip_worktree)
            .map(|entry| entry.name.clone())
            .collect();
        let mut next = tree_plumbing::read_tree_into_index(&tree_id).map_err(|error| {
            CliError::fatal(format!("failed to read tree '{}': {error}", args.tree_ish))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;
        for path in &skip_worktree_paths {
            let _ = crate::utils::index_ext::set_skip_worktree(&mut next, path, true);
        }
        next
    } else {
        tree_plumbing::read_tree_into_index(&tree_id).map_err(|error| {
            CliError::fatal(format!("failed to read tree '{}': {error}", args.tree_ish))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
    };
    let entries = index.tracked_entries(0).len();
    crate::utils::index_tx::publish(&index, &index_path).map_err(|error| {
        CliError::fatal(format!("failed to save index: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if output.is_json() {
        emit_json_data(
            "read-tree",
            &ReadTreeOutput {
                tree: tree_id.to_string(),
                entries,
            },
            output,
        )
    } else {
        Ok(())
    }
}

/// Resolve `--index-file` relative to `cwd` and fail closed on invalid,
/// missing-parent, directory, or dangling-symlink targets before touching any
/// repository index (RT-01 security contract).
fn resolve_and_validate_index_file(raw: &str, cwd: &Path) -> CliResult<PathBuf> {
    if raw.is_empty() {
        return Err(CliError::fatal("index file path cannot be empty")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }
    let candidate = {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
    };

    if let Ok(sym_meta) = fs::symlink_metadata(&candidate) {
        if sym_meta.file_type().is_symlink() {
            let target_meta = fs::metadata(&candidate).map_err(|err| {
                CliError::fatal(format!(
                    "invalid --index-file symlink '{}': {err}",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            if target_meta.is_dir() {
                return Err(CliError::fatal(format!(
                    "invalid --index-file '{}': symlink target is a directory",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            return fs::canonicalize(&candidate).map_err(|err| {
                CliError::fatal(format!(
                    "failed to resolve --index-file symlink '{}': {err}",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            });
        }
        if sym_meta.is_dir() {
            return Err(CliError::fatal(format!(
                "invalid --index-file '{}': path is a directory",
                candidate.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    let parent = candidate.parent().ok_or_else(|| {
        CliError::fatal(format!(
            "invalid --index-file '{}': missing parent directory",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let parent_meta = fs::metadata(parent).map_err(|err| {
        CliError::fatal(format!(
            "invalid --index-file '{}': parent directory is unavailable: {err}",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    if !parent_meta.is_dir() {
        return Err(CliError::fatal(format!(
            "invalid --index-file '{}': parent path is not a directory",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(candidate)
}

/// Resolve a tree-ish to a concrete tree object id. Accepts a raw tree id, a
/// commit id (peeled to its tree), or any revision name `util::get_commit_base`
/// understands (branch, tag, `HEAD`, …, peeled to its tree).
pub(crate) async fn resolve_tree_ish(tree_ish: &str) -> CliResult<ObjectHash> {
    util::resolve_tree_ish_typed(tree_ish)
        .await
        .map_err(|error| match error {
            util::CommitBaseError::HeadUnborn | util::CommitBaseError::InvalidReference(_) => {
                CliError::fatal(format!("not a valid tree-ish '{tree_ish}': {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            util::CommitBaseError::Ambiguous { name, candidates } => {
                util::ambiguous_short_oid_error(&name, &candidates)
            }
            util::CommitBaseError::ReadFailure(detail) => {
                CliError::fatal(format!("failed to read tree-ish '{tree_ish}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            util::CommitBaseError::CorruptReference(detail) => {
                CliError::fatal(format!("tree-ish '{tree_ish}' is corrupt: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
        })
}
