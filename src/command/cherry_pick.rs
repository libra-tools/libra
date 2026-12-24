//! Applies commits onto the current branch by replaying their changes into the index/worktree and emitting new commits or conflict notices.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque},
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    },
};
use sea_orm::ConnectionTrait;
use serde::Serialize;

use crate::{
    command::{
        commit::{
            CleanupMode, cleanup_commit_message, create_committer_signature, parse_cleanup_mode,
        },
        load_object,
        merge::{self, MergeFavor},
        save_object,
    },
    common_utils::{format_commit_msg, parse_commit_msg},
    internal::{
        branch::Branch,
        change::{RelationKind, record_current_repo_commit_revision_for_active_operation},
        head::Head,
        reflog::{ReflogAction, ReflogContext, with_reflog},
        sequencer::{self, SequenceKind, SequenceState},
        tree_plumbing,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        object_ext::BlobExt,
        output::{OutputConfig, emit_json_data},
        path,
        text::short_display_hash,
        util, worktree,
    },
};

/// A divergent path recorded during replay: `(path, ours blob, theirs blob,
/// base blob)`. Each blob side is `None` when that side has no content (an
/// add/delete on that side). The base feeds the line-level conflict merge.
type ConflictEntry = (
    PathBuf,
    Option<ObjectHash>,
    Option<ObjectHash>,
    Option<ObjectHash>,
    merge::BuiltinMergeDriver,
);

const CHERRY_PICK_EXAMPLES: &str = "\
EXAMPLES:
    libra cherry-pick abc1234              Apply a single commit
    libra cherry-pick abc1234 def5678      Apply multiple commits in order
    libra cherry-pick -n abc1234           Apply without auto-committing
    libra cherry-pick -x abc1234           Append a '(cherry picked from ...)' line
    libra cherry-pick -s abc1234           Add a Signed-off-by trailer
    libra cherry-pick -m 1 <merge>         Cherry-pick a merge commit along parent 1
    libra cherry-pick -X ours abc1234      Favor current-side conflicting hunks
    libra cherry-pick --cleanup=strip abc1234  Clean up the replayed commit message
    libra cherry-pick --empty=drop abc1234  Skip the pick if it is already upstream
    libra cherry-pick --continue           Resume after resolving conflicts
    libra cherry-pick --abort              Cancel and restore the original HEAD
    libra cherry-pick --json abc1234       Structured JSON output for agents";

// ── Typed error ──────────────────────────────────────────────────────

/// Where an untracked-overwrite refusal stopped a pick (ADR-HF-04 U8-U14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UntrackedStop {
    /// No commit of this invocation was applied yet: nothing was written.
    BeforeAnyWrite,
    /// A commit-per-pick sequence stopped before this commit and saved its state.
    SequenceStopped,
    /// A `--no-commit` pick stopped after earlier commits were already staged.
    NoCommitPartial,
}

#[derive(Debug, thiserror::Error)]
enum CherryPickError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("failed to resolve commit reference '{0}'")]
    InvalidCommit(String),

    #[error("cherry-picking merge commits is not supported")]
    MergeCommitUnsupported,

    #[error("{0}")]
    InvalidMainline(String),

    #[error("invalid --cleanup mode '{0}'")]
    InvalidCleanup(String),

    #[error("invalid value for '--empty': '{0}'")]
    InvalidEmpty(String),

    #[error("unsupported cherry-pick option: {0}")]
    Unsupported(String),

    /// The pick's three-way inputs carry a gitlink the cherry-pick would have
    /// to arbitrate. Refused before any index/worktree write (ADR-MG-01) rather
    /// than silently dropped from the picked change set.
    #[error("{0}")]
    GitlinkUnsupported(String),

    #[error("commit {0} is empty (its change set is empty)")]
    EmptyCommit(String),

    #[error(
        "The previous cherry-pick is now empty, possibly due to conflict resolution (commit {0} became redundant after replay)"
    )]
    RedundantCommit(String),

    #[error("commit {0} has an empty commit message")]
    EmptyMessage(String),

    #[error("{}", format_could_not_apply(.commit, .subject))]
    Conflict {
        commit: String,
        subject: String,
        #[allow(dead_code)]
        reason: String,
    },

    /// `--continue` refused because unresolved conflict stages remain in the
    /// index (exits 128 like Git's `Committing is not possible because you have
    /// unmerged files.`, unlike a fresh pick conflict which exits 1).
    #[error("failed to cherry-pick {commit}: {reason}")]
    ContinueUnresolved { commit: String, reason: String },

    /// ADR-HF-04: a new pick refuses to start while the index still has
    /// unmerged entries, before any index, worktree, ref or sequence write.
    #[error("cherry-pick is not possible because the index has unmerged entries")]
    UnmergedIndex(Vec<String>),

    /// A `--no-commit` pick stopped on conflicts. No resumable sequence is
    /// written, so the guidance points at `libra add`, not `--continue`.
    #[error("{}", format_could_not_apply(.commit, .subject))]
    NoCommitConflict {
        commit: String,
        subject: String,
        #[allow(dead_code)]
        paths: usize,
    },

    /// ADR-HF-04 (U8-U10): a pick would overwrite an untracked working tree
    /// file. Refused before any index, worktree, ref or sequence write.
    #[error(
        "failed to cherry-pick {commit}: untracked working tree file would be overwritten: {path}"
    )]
    UntrackedOverwrite {
        commit: String,
        path: String,
        stop: UntrackedStop,
    },

    /// SA-05c: an unborn branch cannot `--ff` while the index still has staged
    /// entries (the fast-forward would overwrite or delete them).
    #[error("your local changes would be overwritten by cherry-pick")]
    UnbornFfStaged,

    /// #477 HF-31: an interrupted `--skip`/`--abort` left its phase marker;
    /// the same verb must finish before the sequence can continue.
    #[error("an interrupted 'libra cherry-pick --{0}' has not finished")]
    ControlPending(ControlPhase),

    /// #477 HF-02 / M-CONT C4: `--continue` after an external conclusion
    /// refuses when the index already has staged changes the next pick would
    /// overwrite.
    #[error("your local changes would be overwritten by cherry-pick")]
    LocalChangesWouldBeOverwritten,

    /// Unstaged edits or deletions to tracked files overlap paths modified or
    /// removed by the cherry-pick; refused before mutating index or worktree.
    #[error(
        "Your local changes to the following files would be overwritten by merge:\n{}",
        format_overlap_paths(.0)
    )]
    LocalChangesOverlap(Vec<String>),

    /// A picked tree or index carries an unsafe worktree path (traversal,
    /// absolute path, NUL byte, or `.libra`/`.git` metadata path).
    #[error("refusing unsafe worktree path: {0}")]
    UnsafePath(String),

    /// #477 HF-01: the row claims an externally concluded stop but has no
    /// remaining commits, which no writer produces.
    #[error("cherry-pick state is inconsistent: {0}")]
    CorruptState(String),

    #[error("a cherry-pick is already in progress")]
    InProgress { advise_skip: bool },

    #[error("cannot abort from a branch yet to be born")]
    UnbornAbort,

    #[error("no cherry-pick in progress")]
    NoCherryPickInProgress,

    #[error(
        "the current branch '{current}' does not match the in-progress cherry-pick branch '{expected}'"
    )]
    WrongBranch { current: String, expected: String },

    #[error("failed to load cherry-pick state: {0}")]
    LoadObject(String),

    #[error("failed to update cherry-pick state: {0}")]
    SaveFailed(String),

    /// The repository configures an unsupported `merge.conflictStyle` value —
    /// a hard error before any conflicted index/worktree state is written,
    /// consistent with `libra merge`.
    #[error("unsupported merge.conflictStyle '{0}' (expected 'merge', 'diff3', or 'zdiff3')")]
    InvalidConflictStyle(String),

    /// The `merge.conflictStyle` config could not be read (config-store I/O
    /// failure) — never a silent default-style fall-back.
    #[error("failed to read merge.conflictStyle config: {0}")]
    ConflictStyleRead(String),

    #[error("failed to read merge.default config: {0}")]
    MergeDriverConfigRead(String),

    #[error("failed to sign cherry-pick commit: {0}")]
    CommitSigning(String),

    #[error("{0}")]
    HistoryConfig(#[from] crate::command::history_config::HistoryConfigError),
}

impl CherryPickError {
    fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::NotInRepo => StableErrorCode::RepoNotFound,
            Self::InvalidCommit(_) => StableErrorCode::CliInvalidTarget,
            Self::MergeCommitUnsupported => StableErrorCode::CliInvalidArguments,
            Self::InvalidMainline(_) => StableErrorCode::CliInvalidArguments,
            Self::InvalidCleanup(_) => StableErrorCode::CliInvalidArguments,
            Self::InvalidEmpty(_) => StableErrorCode::CliInvalidArguments,
            Self::Unsupported(_) | Self::GitlinkUnsupported(_) => StableErrorCode::Unsupported,
            Self::EmptyCommit(_) => StableErrorCode::CliInvalidArguments,
            Self::RedundantCommit(_) => StableErrorCode::ConflictUnresolved,
            Self::EmptyMessage(_) => StableErrorCode::CliInvalidArguments,
            Self::Conflict { .. } | Self::ContinueUnresolved { .. } => {
                StableErrorCode::ConflictUnresolved
            }
            Self::UnmergedIndex(_)
            | Self::NoCommitConflict { .. }
            | Self::UntrackedOverwrite { .. }
            | Self::LocalChangesWouldBeOverwritten
            | Self::LocalChangesOverlap(_)
            | Self::UnbornFfStaged => StableErrorCode::ConflictUnresolved,
            Self::InProgress { .. } => StableErrorCode::ConflictOperationBlocked,
            Self::UnbornAbort => StableErrorCode::RepoStateInvalid,
            Self::NoCherryPickInProgress => StableErrorCode::RepoStateInvalid,
            Self::CorruptState(_) | Self::UnsafePath(_) => StableErrorCode::RepoCorrupt,
            Self::ControlPending(_) => StableErrorCode::RepoStateInvalid,
            Self::WrongBranch { .. } => StableErrorCode::RepoStateInvalid,
            Self::LoadObject(_) => StableErrorCode::IoReadFailed,
            Self::SaveFailed(_) => StableErrorCode::IoWriteFailed,
            Self::InvalidConflictStyle(_) => StableErrorCode::RepoStateInvalid,
            Self::ConflictStyleRead(_) => StableErrorCode::IoReadFailed,
            Self::MergeDriverConfigRead(_) => StableErrorCode::IoReadFailed,
            Self::CommitSigning(_) => StableErrorCode::AuthMissingCredentials,
            Self::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
                ..
            }) => StableErrorCode::IoReadFailed,
            Self::HistoryConfig(crate::command::history_config::HistoryConfigError::Invalid {
                ..
            }) => StableErrorCode::CliInvalidArguments,
        }
    }
}

impl From<CherryPickError> for CliError {
    fn from(error: CherryPickError) -> Self {
        let stable_code = error.stable_code();
        let message = error.to_string();
        match error {
            CherryPickError::NotInRepo => CliError::repo_not_found(),
            CherryPickError::InvalidCommit(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("use 'libra log' to find valid commit references"),
            CherryPickError::MergeCommitUnsupported => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("specify -m <parent-number> to cherry-pick a merge commit"),
            CherryPickError::InvalidMainline(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("use -m <parent-number> only on a merge commit, within its parent count"),
            CherryPickError::InvalidCleanup(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("valid modes: strip, whitespace, verbatim, scissors, default"),
            CherryPickError::InvalidEmpty(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("valid modes: drop, keep, stop"),
            CherryPickError::Unsupported(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("this Git option is not supported by libra cherry-pick"),
            CherryPickError::GitlinkUnsupported(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(
                    "submodule merging is a permanent non-goal; resolve the submodule pointer outside Libra",
                )
                .with_hint(
                    "or drop the gitlink entry from the commits involved so no submodule decision is needed",
                ),
            CherryPickError::EmptyCommit(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("use --allow-empty to cherry-pick an empty commit"),
            CherryPickError::RedundantCommit(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_exit_code(1)
                .with_hint("use --keep-redundant-commits to keep the redundant commit, or 'libra cherry-pick --skip'"),
            CherryPickError::EmptyMessage(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("use --allow-empty-message to cherry-pick with an empty message"),
            CherryPickError::Conflict { .. } => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_exit_code(1)
                .with_hint(
                    "After resolving the conflicts, mark them with \"libra add/rm <pathspec>\", then run \"libra cherry-pick --continue\".",
                )
                .with_hint(
                    "You can instead skip this commit with \"libra cherry-pick --skip\", or abort with \"libra cherry-pick --abort\".",
                ),
            CherryPickError::ContinueUnresolved { .. } => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(
                    "resolve conflicts and 'libra add' them, then 'libra cherry-pick --continue' \
                     (or --skip / --abort / --quit)",
                ),
            CherryPickError::UnmergedIndex(paths) => unmerged_index_cli_error(message, &paths),
            CherryPickError::NoCommitConflict { .. } => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_exit_code(1)
                .with_hint(
                    "after resolving the conflicts, mark the corrected paths with 'libra add <paths>' or 'libra rm <paths>'",
                )
                .with_hint("or discard the staged pick with 'libra reset --hard'"),
            CherryPickError::UntrackedOverwrite { path, stop, .. } => {
                let hint = match stop {
                    UntrackedStop::BeforeAnyWrite => format!(
                        "move or remove '{path}', then run the same command again; nothing was written"
                    ),
                    UntrackedStop::SequenceStopped => format!(
                        "the sequence stopped before this commit and nothing of it was written; move or remove '{path}', then run 'libra cherry-pick --continue' (or --skip / --abort)"
                    ),
                    UntrackedStop::NoCommitPartial => format!(
                        "earlier picks of this '--no-commit' run stay staged; move or remove '{path}', then pick the remaining commits again, or discard everything with 'libra reset --hard'"
                    ),
                };
                CliError::failure(message)
                    .with_stable_code(stable_code)
                    .with_hint(hint)
            }
            CherryPickError::InProgress { advise_skip } => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(if advise_skip {
                    "try \"libra cherry-pick (--continue | --skip | --abort | --quit)\""
                } else {
                    "try \"libra cherry-pick (--continue | --abort | --quit)\""
                }),
            CherryPickError::UnbornAbort => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint(
                    "HEAD is on an unborn branch; use 'libra cherry-pick --skip' or 'libra cherry-pick --quit'",
                ),
            CherryPickError::NoCherryPickInProgress => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("there is no cherry-pick to --continue/--skip/--abort/--quit"),
            CherryPickError::CorruptState(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("cancel the sequence with 'libra cherry-pick --abort'")
                .with_hint("or forget it with 'libra cherry-pick --quit'"),
            CherryPickError::UnbornFfStaged => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(
                    "nothing was written; the index must be empty before 'libra cherry-pick --ff' can fast-forward an unborn branch",
                ),
            CherryPickError::LocalChangesWouldBeOverwritten => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("commit or stash the staged changes before continuing")
                .with_hint("or skip the stopped commit with 'libra cherry-pick --skip'"),
            CherryPickError::LocalChangesOverlap(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_exit_code(1)
                .with_hint("please commit your changes or stash them before you merge"),
            CherryPickError::UnsafePath(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("inspect the commit tree for invalid or repository-metadata paths"),
            CherryPickError::ControlPending(phase) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(format!("run 'libra cherry-pick --{phase}' again to finish it"))
                .with_hint("or forget the sequence with 'libra cherry-pick --quit'"),
            CherryPickError::WrongBranch { expected, .. } => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint(format!("switch back to '{expected}' before continuing")),
            CherryPickError::LoadObject(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check repository integrity and retry"),
            CherryPickError::SaveFailed(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check filesystem permissions and repository writability"),
            CherryPickError::InvalidConflictStyle(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("set merge.conflictStyle to 'merge' (default), 'diff3', or 'zdiff3'"),
            CherryPickError::ConflictStyleRead(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check repository integrity and retry"),
            CherryPickError::MergeDriverConfigRead(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check repository config readability and retry"),
            CherryPickError::CommitSigning(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check vault configuration with 'libra config --list'"),
            CherryPickError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Read { key, .. },
            ) => {
                let cli_err = CliError::fatal(message).with_stable_code(stable_code);
                if key == "vault.signing" {
                    cli_err.with_hint("check vault configuration with 'libra config --list'")
                } else {
                    cli_err
                }
            }
            CherryPickError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Invalid { .. },
            ) => CliError::command_usage(message)
                .with_stable_code(stable_code)
                .with_hint("fix the offending value with 'libra config <key> <value>'"),
        }
    }
}

fn format_overlap_paths(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| format!("\t{p}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Most conflicted paths named in the unmerged-index refusal hint (ADR-HF-04).
const UNMERGED_HINT_LIMIT: usize = 10;

/// Paths that still carry unmerged (stage 1-3) index entries, sorted by path.
/// A missing index file is a clean index; symlinks, non-regular files, and
/// oversized index files fail closed via `load_index_nofollow_bounded`.
pub(crate) fn unmerged_index_paths() -> Result<Vec<String>, String> {
    let index_file = path::index();
    let index = load_index_or_empty(&index_file)?;
    Ok(crate::command::unmerged::collect(&index)
        .into_iter()
        .map(|entry| entry.path.display().to_string())
        .collect())
}

/// `unmerged paths: a, b (and N more)`, naming at most [`UNMERGED_HINT_LIMIT`] paths.
fn unmerged_paths_hint(paths: &[String]) -> String {
    let mut listed = paths
        .iter()
        .take(UNMERGED_HINT_LIMIT)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > UNMERGED_HINT_LIMIT {
        listed.push_str(&format!(
            " (and {} more)",
            paths.len() - UNMERGED_HINT_LIMIT
        ));
    }
    format!("unmerged paths: {listed}")
}

/// The refusal a new cherry-pick or revert returns on an unmerged index
/// (ADR-HF-04): exit 128 with `LBR-CONFLICT-001`, the conflicted paths, and how
/// to resolve or discard them.
pub(crate) fn unmerged_index_cli_error(message: String, paths: &[String]) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::ConflictUnresolved)
        .with_hint(unmerged_paths_hint(paths))
        .with_hint(
            "resolve each path and 'libra add' (or 'libra rm') it, or discard the conflict with 'libra reset --hard'",
        )
}

#[derive(Debug)]
enum CherryPickSingleError {
    MergeCommitUnsupported,
    InvalidMainline(String),
    EmptyCommit(String),
    RedundantCommit(String),
    EmptyMessage(String),
    /// A real three-way conflict: the listed paths were written to the index
    /// (stages 1/2/3) and worktree (conflict markers). The caller persists the
    /// sequencer state (commit-per-pick mode) before exiting.
    Conflicted(Vec<String>),
    /// A pick would overwrite an untracked working tree file; raised before the
    /// index or worktree is written (ADR-HF-04 U8-U10).
    UntrackedOverwrite(String),
    /// SA-05c / SAA-06: an unborn branch `--ff` refused because the index has
    /// staged entries.
    UnbornFfStaged,
    /// SAA-06 (`DEFER-SA-22`): a born-branch `--ff` refused because staged
    /// entries or dirty touched working-tree files would be overwritten.
    LocalChangesWouldBeOverwritten,
    /// Unstaged tracked modifications/deletions overlap paths written or
    /// removed by the cherry-pick.
    LocalChangesOverlap(Vec<String>),
    /// Unsafe worktree path encountered in a tree or index.
    UnsafePath(String),
    LoadObject(String),
    SaveFailed(String),
    /// Unsupported `merge.conflictStyle` value — raised BEFORE the conflicted
    /// index/worktree state is written, so nothing is mutated.
    InvalidConflictStyle(String),
    /// `merge.conflictStyle` config-store read failure.
    ConflictStyleRead(String),
    MergeDriverConfigRead(String),
    /// The pick's three-way inputs carry a gitlink the cherry-pick would have to
    /// arbitrate — refused before any index/worktree write (ADR-MG-01).
    GitlinkUnsupported(String),
    CommitSigning(String),
    HistoryConfig(crate::command::history_config::HistoryConfigError),
}

impl From<std::io::Error> for CherryPickSingleError {
    fn from(error: std::io::Error) -> Self {
        CherryPickSingleError::LoadObject(error.to_string())
    }
}

/// Sequencer action deferred behind a two-phase durable intent on Redb.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum PendingSequenceAction {
    /// Advance the sequencer row to the next commit once `landed_commit_oid` is at HEAD.
    Save {
        head_name: String,
        head_orig: String,
        current_oid: String,
        todo: Vec<String>,
        payload: String,
    },
    /// Clear the sequencer row once `landed_commit_oid` is at HEAD.
    Clear,
}

/// Durable two-phase intent recorded in `SequenceState.payload` on Redb before
/// `update_ref_cas`, allowing crash recovery if the process stops between the
/// ref update (`git.redb`) and the sequencer update (`git_state.redb`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct PendingSequenceAdvance {
    /// Commit OID that `update_ref_cas` is about to land at the sequence target ref.
    landed_commit_oid: String,
    /// Transition to apply idempotently once the target ref equals `landed_commit_oid`.
    next: PendingSequenceAction,
}

/// Serializable snapshot of the commit-modifier options for a cherry-pick
/// sequence, persisted in the sequencer payload so `--continue`/`--skip`
/// rebuild the same commit shape after a conflict.
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
struct CherryPickOpts {
    /// §C.5 conflict-phase discriminator: `true` only when the sequence is
    /// STOPPED ON A CONFLICT. `resume_picks` persists position BEFORE every
    /// attempt, so the row alone cannot distinguish "stopped on conflict"
    /// from "stopped on a hard error mid-resume" — and `CHERRY_PICK_HEAD`
    /// is defined for the former only. Set on each conflict stop, stripped
    /// on every resume, absent (= false) in rows from older binaries.
    #[serde(default)]
    stopped_on_conflict: bool,
    /// #477 HF-31: set while an interrupted `--skip`/`--abort` still has to
    /// finish; every position write clears it. Absent in older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_phase: Option<ControlPhase>,
    /// #477 HF-31: `--ff` is a sequence option, so resumed picks fast-forward
    /// the way the starting run would have. Absent (= false) in older rows.
    #[serde(default)]
    ff: bool,
    /// #477 HF-31: the commit a fast-forward pick is about to move HEAD to,
    /// written just before its `reset --hard`. `--continue` skips the stopped
    /// commit only when this names it and HEAD already points at it; every
    /// position write clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ff_landing: Option<String>,
    /// Durable Redb two-phase ref/sequencer reconciliation marker. Absent in
    /// normal rows and in rows written by older binaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_advance: Option<PendingSequenceAdvance>,
    /// #477 HF-31: identifies the run that claimed a multi-commit sequence, so
    /// releasing that claim after an early refusal cannot erase a row another
    /// start claimed since. Absent in older rows and single-commit picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claim_token: Option<String>,
    /// #477 HF-01: the stopped commit was concluded from outside the sequence
    /// (a later `reset`, and from HF-29 a later `commit`). Additive, so a row
    /// written here still loads on binaries that predate the field (ER-HF-02),
    /// which keep seeing an ordinary stopped sequence.
    #[serde(default)]
    stop_concluded: bool,
    #[serde(default)]
    append_source: bool,
    #[serde(default)]
    signoff: bool,
    #[serde(default)]
    edit: bool,
    #[serde(default)]
    allow_empty: bool,
    #[serde(default)]
    allow_empty_message: bool,
    #[serde(default)]
    keep_redundant_commits: bool,
    #[serde(default)]
    gpg_sign: bool,
    /// Snapshotted signing policy (`Force`/`Disable`/`InheritVault`) captured
    /// when the sequence started, so `--continue` after a conflict honors the
    /// original decision even if config changes mid-conflict (I631-02).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signing_policy: Option<crate::command::history_config::CommitSigningPolicy>,
    /// Snapshotted effective boolean signing decision at sequence start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signing_resolved: Option<bool>,
    /// Explicit rerere staging policy. `None` inherits `rerere.autoUpdate`;
    /// either value must survive a conflict + resumed sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rerere_autoupdate: Option<bool>,
    /// Mainline parent for merge-commit picks; applies to every commit in the
    /// `-m <n>` invocation, so it must survive a conflict + resume.
    #[serde(default)]
    mainline: Option<usize>,
    /// Message cleanup mode; must survive a conflict + resume so resumed commits
    /// clean their message the same way. Stored as the raw mode string.
    #[serde(default)]
    cleanup: Option<String>,
    /// `--empty=<mode>` policy; must survive a conflict + resume so a later
    /// redundant commit in the sequence is handled the same way. Raw mode string.
    #[serde(default)]
    empty: Option<String>,
    /// Effective (last supplied) `-X` side preference. Later commits in a
    /// resumed sequence must resolve overlapping hunks the same way.
    #[serde(default)]
    strategy_option: Option<MergeFavor>,
}

impl CherryPickOpts {
    fn from_args(args: &CherryPickArgs) -> Self {
        Self {
            stopped_on_conflict: false,
            control_phase: None,
            ff: args.ff,
            ff_landing: None,
            pending_advance: None,
            claim_token: None,
            stop_concluded: false,
            append_source: args.append_source,
            signoff: args.signoff,
            edit: args.edit,
            allow_empty: args.allow_empty,
            allow_empty_message: args.allow_empty_message,
            keep_redundant_commits: args.keep_redundant_commits,
            gpg_sign: args.gpg_sign,
            signing_policy: None,
            signing_resolved: None,
            rerere_autoupdate: rerere_autoupdate_override(args),
            mainline: args.mainline,
            cleanup: args.cleanup.clone(),
            empty: args.empty.clone(),
            strategy_option: args.strategy_option.last().copied(),
        }
    }

    /// Rebuild a minimal [`CherryPickArgs`] carrying just these options (used to
    /// re-run the commit-assembly path during `--continue`/`--skip`). EVERY
    /// commit-shaping modifier must round-trip so resumed commits keep the same
    /// shape — e.g. a `-S` sequence stays signed and a `-m <n>` sequence keeps
    /// applying later merge commits along the chosen parent.
    fn into_args(self) -> CherryPickArgs {
        CherryPickArgs {
            ff: self.ff,
            append_source: self.append_source,
            signoff: self.signoff,
            edit: self.edit,
            allow_empty: self.allow_empty,
            allow_empty_message: self.allow_empty_message,
            keep_redundant_commits: self.keep_redundant_commits,
            gpg_sign: self.gpg_sign,
            rerere_autoupdate: self.rerere_autoupdate == Some(true),
            no_rerere_autoupdate: self.rerere_autoupdate == Some(false),
            mainline: self.mainline,
            cleanup: self.cleanup,
            empty: self.empty,
            strategy_option: self.strategy_option.into_iter().collect(),
            ..Default::default()
        }
    }
}

/// A `--skip`/`--abort` that recorded its intent before resetting (#477 HF-31).
/// An interruption after the reset leaves the marker, so the same verb can be
/// re-run to finish, and `--continue` refuses instead of committing the reset
/// index as the stopped commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ControlPhase {
    Skip,
    Abort,
}

impl std::fmt::Display for ControlPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ControlPhase::Skip => "skip",
            ControlPhase::Abort => "abort",
        })
    }
}

const fn rerere_autoupdate_override(args: &CherryPickArgs) -> Option<bool> {
    if args.rerere_autoupdate {
        Some(true)
    } else if args.no_rerere_autoupdate {
        Some(false)
    } else {
        None
    }
}

/// Policy for a pick whose change set becomes redundant against HEAD after
/// replay (Git's `--empty=<mode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyMode {
    /// Halt and let the user decide (Git's default).
    Stop,
    /// Skip the redundant commit and continue (`--empty=drop`).
    Drop,
    /// Keep the now-empty commit (`--empty=keep`, == `--keep-redundant-commits`).
    Keep,
}

/// Parse a `--empty=<mode>` value; `None` for an unrecognized mode.
fn parse_empty_mode(value: &str) -> Option<EmptyMode> {
    match value {
        "stop" => Some(EmptyMode::Stop),
        "drop" => Some(EmptyMode::Drop),
        "keep" => Some(EmptyMode::Keep),
        _ => None,
    }
}

/// The effective become-redundant policy: `--empty=<mode>` wins; otherwise
/// `--keep-redundant-commits` means `keep` and the default is `stop` (matching
/// Git). Assumes `--empty` was already validated by [`run_cherry_pick`], so an
/// unexpected value defaults to `stop`.
fn effective_empty_mode(args: &CherryPickArgs) -> EmptyMode {
    if let Some(raw) = &args.empty {
        return parse_empty_mode(raw).unwrap_or(EmptyMode::Stop);
    }
    if args.keep_redundant_commits {
        EmptyMode::Keep
    } else {
        EmptyMode::Stop
    }
}

/// Outcome of picking a single commit.
enum PickOutcome {
    /// A new commit was created (or HEAD fast-forwarded) at this id.
    Committed(ObjectHash),
    /// `--no-commit`: changes staged, no commit created.
    Staged,
    /// `--empty=drop`: the pick was redundant against HEAD and was skipped. Carries
    /// the dropped commit's subject for the `dropping … -- patch contents already
    /// upstream` notice.
    Dropped(String),
}

// ── Structured output ────────────────────────────────────────────────

/// A commit skipped under `--empty=drop` (its patch is already upstream).
#[derive(Debug, Clone, Serialize)]
pub struct DroppedCommit {
    pub commit: String,
    pub subject: String,
}

/// Running tally of a pick sequence: committed/staged commits and the commits
/// dropped under `--empty=drop`. Bundled so the sequencer functions take one
/// accumulator rather than two parallel out-parameters.
#[derive(Default)]
struct PickAccumulator {
    picked: Vec<CherryPickEntry>,
    dropped: Vec<DroppedCommit>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CherryPickOutput {
    pub picked: Vec<CherryPickEntry>,
    pub no_commit: bool,
    /// Commits skipped under `--empty=drop` (additive; absent when none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<DroppedCommit>,
    /// Sequencer action: `"continue"`/`"skip"`/`"abort"`/`"quit"`. Absent for a
    /// plain pick (back-compatible: old consumers see the same `{picked,no_commit}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// OID `--abort` restored HEAD to (only set for the abort action).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_head: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CherryPickEntry {
    pub source_commit: String,
    pub short_source: String,
    pub new_commit: Option<String>,
    pub short_new: Option<String>,
}

// ── Entry points ─────────────────────────────────────────────────────

/// Arguments for the cherry-pick command
#[derive(Parser, Debug, Default)]
#[command(about = "Apply the changes introduced by some existing commits")]
#[command(after_help = CHERRY_PICK_EXAMPLES)]
pub struct CherryPickArgs {
    /// Commits to cherry-pick
    #[clap(required_unless_present_any = ["continue_pick", "skip", "abort", "quit"])]
    pub commits: Vec<String>,

    /// Don't automatically commit the cherry-pick
    #[clap(short = 'n', long)]
    pub no_commit: bool,

    /// Resume the in-progress cherry-pick after resolving conflicts
    #[clap(
        long = "continue",
        conflicts_with_all = ["commits", "skip", "abort", "quit", "no_commit", "keep_redundant_commits", "empty", "rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub continue_pick: bool,

    /// Skip the current conflicted commit and continue the sequence
    #[clap(
        long = "skip",
        conflicts_with_all = ["commits", "continue_pick", "abort", "quit", "no_commit", "keep_redundant_commits", "empty", "rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub skip: bool,

    /// Abort the in-progress cherry-pick and restore the original HEAD
    #[clap(
        long = "abort",
        conflicts_with_all = ["commits", "continue_pick", "skip", "quit", "no_commit", "keep_redundant_commits", "empty", "rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub abort: bool,

    /// Forget the in-progress cherry-pick without changing the working tree
    #[clap(
        long = "quit",
        conflicts_with_all = ["commits", "continue_pick", "skip", "abort", "no_commit", "keep_redundant_commits", "empty", "rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub quit: bool,

    #[cfg_attr(
        doc,
        doc = " Append a \"(cherry picked from commit `<oid>`)\" line to the commit message"
    )]
    #[cfg_attr(
        not(doc),
        doc = " Append a \"(cherry picked from commit <oid>)\" line to the commit message"
    )]
    #[clap(short = 'x')]
    pub append_source: bool,

    /// Add a Signed-off-by trailer to the commit message
    #[clap(short = 's', long = "signoff", overrides_with = "no_signoff")]
    pub signoff: bool,

    /// Edit the commit message before committing
    #[clap(short = 'e', long = "edit", overrides_with = "no_edit")]
    pub edit: bool,

    /// Cherry-pick a commit even if its own change set is empty
    #[clap(long = "allow-empty", overrides_with = "no_allow_empty")]
    pub allow_empty: bool,

    /// Cherry-pick a commit even if its message is empty
    #[clap(
        long = "allow-empty-message",
        overrides_with = "no_allow_empty_message"
    )]
    pub allow_empty_message: bool,

    /// Keep commits that become redundant (empty) after being replayed
    #[clap(
        long = "keep-redundant-commits",
        overrides_with = "no_keep_redundant_commits"
    )]
    pub keep_redundant_commits: bool,

    /// Parent number (1-based) to follow when cherry-picking a merge commit
    #[clap(short = 'm', long = "mainline", value_name = "parent-number")]
    pub mainline: Option<usize>,

    /// Fast-forward when the picked commit is a direct child of HEAD
    #[clap(long = "ff", overrides_with = "no_ff")]
    pub ff: bool,

    /// GPG-sign the cherry-picked commit using the vault signing key
    #[clap(short = 'S', long = "gpg-sign", overrides_with = "no_gpg_sign")]
    pub gpg_sign: bool,

    // ── Negative (reset-to-default) forms; last flag wins, never an error ──
    #[clap(long = "no-signoff", overrides_with = "signoff", hide = true)]
    pub no_signoff: bool,
    #[clap(long = "no-edit", overrides_with = "edit", hide = true)]
    pub no_edit: bool,
    #[clap(long = "no-allow-empty", overrides_with = "allow_empty", hide = true)]
    pub no_allow_empty: bool,
    #[clap(
        long = "no-allow-empty-message",
        overrides_with = "allow_empty_message",
        hide = true
    )]
    pub no_allow_empty_message: bool,
    #[clap(
        long = "no-keep-redundant-commits",
        overrides_with = "keep_redundant_commits",
        hide = true
    )]
    pub no_keep_redundant_commits: bool,
    #[clap(long = "no-ff", overrides_with = "ff", hide = true)]
    pub no_ff: bool,
    #[clap(long = "no-gpg-sign", overrides_with = "gpg_sign", hide = true)]
    pub no_gpg_sign: bool,

    /// How to clean up the commit message
    /// (`strip`/`whitespace`/`verbatim`/`scissors`/`default`). Cleans the picked
    /// body (and any `-e` edited buffer) first; the generated `-x`/`Signed-off-by`
    /// trailers are appended afterward so their separator is preserved.
    #[clap(long = "cleanup", value_name = "mode")]
    pub cleanup: Option<String>,

    /// How to handle a pick that becomes empty (redundant against HEAD) after
    /// replay: `stop` (default — halt for you to decide), `drop` (skip it), or
    /// `keep` (record the empty commit; same as `--keep-redundant-commits`).
    #[clap(long = "empty", value_name = "mode")]
    pub empty: Option<String>,

    /// Resolve only overlapping three-way merge hunks in favor of the selected
    /// side. Repeatable; the last value wins.
    #[clap(
        short = 'X',
        long = "strategy-option",
        value_name = "option",
        value_enum,
        action = clap::ArgAction::Append
    )]
    pub strategy_option: Vec<MergeFavor>,

    // ── Unsupported Git options captured for explicit rejection ──
    #[clap(long = "strategy", value_name = "name", hide = true)]
    pub strategy: Option<String>,
    /// Auto-stage a rerere-replayed resolution for this pick, overriding
    /// `rerere.autoUpdate`. The last rerere toggle wins.
    #[clap(
        long = "rerere-autoupdate",
        overrides_with_all = ["rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub rerere_autoupdate: bool,
    /// Do not auto-stage a rerere-replayed resolution for this pick, overriding
    /// `rerere.autoUpdate`. The last rerere toggle wins.
    #[clap(
        long = "no-rerere-autoupdate",
        overrides_with_all = ["rerere_autoupdate", "no_rerere_autoupdate"]
    )]
    pub no_rerere_autoupdate: bool,
    #[clap(long = "commit", hide = true)]
    pub commit: bool,
}

pub async fn execute(args: CherryPickArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Replays one or more commit changes onto the current
/// branch, optionally creating new commits or leaving them staged.
pub async fn execute_safe(args: CherryPickArgs, output: &OutputConfig) -> CliResult<()> {
    // Part C W1 (§C.4.2): cherry-pick is now safe in a LINKED worktree — its
    // entire state is worktree-scoped (`sequence_state` keyed by `worktree_id`
    // plus the local-gitdir `CHERRY_PICK_MSG`; there is no `CHERRY_PICK_HEAD`
    // file), the start-time mutex `detect_active_operation` no longer sees
    // another worktree's sequence, and it advances only THIS worktree's own
    // current branch. Two worktrees can cherry-pick concurrently without
    // interfering, so the `ensure_main_worktree` guard is lifted here.
    //
    // Symmetric sequencer mutex (lore.md 2.6): a NEW cherry-pick is refused
    // while ANY other sequence (merge/revert/rebase) is unresolved. Control
    // verbs are exempt (they conclude the in-progress cherry-pick). Same-op
    // in-progress falls through to run_cherry_pick's typed InProgress check.
    // Reconcile any interrupted Redb two-phase ref/sequencer advance before
    // checking active operations or dispatching any cherry-pick verb.
    if util::require_repo().is_ok() {
        reconcile_pending_cherry_pick_sequence()
            .await
            .map_err(|e| CliError::from(CherryPickError::LoadObject(e)))?;
    }
    if !(args.continue_pick || args.skip || args.abort || args.quit) {
        sequencer::ensure_none_in_progress(SequenceKind::CherryPick).await?;
    }
    let mut args = args;
    // SA-07c: Git rewrites only the FIRST revision argument when it is `-` to
    // the previous checkout target (`@{-1}`); other positions stay literal.
    if args.commits.first().is_some_and(|first| first == "-") {
        let target = crate::command::switch::resolve_previous_checkout_target()
            .await
            .map_err(CliError::from)?;
        let commit = match target {
            crate::command::switch::PreviousCheckoutTarget::Branch { commit, .. } => commit,
            crate::command::switch::PreviousCheckoutTarget::Detached { commit } => commit,
        };
        args.commits[0] = commit.to_string();
    }
    let result = run_cherry_pick(args, output)
        .await
        .map_err(CliError::from)?;
    render_cherry_pick_output(&result, output)
}

// ── Core execution ───────────────────────────────────────────────────

/// Reject Git options libra cherry-pick does not implement. Returns the first
/// offending flag (so the error names a concrete option) or `None`.
fn reject_unsupported_options(args: &CherryPickArgs) -> Option<&'static str> {
    // `--rerere-autoupdate` is honoured: when `rerere.enabled` is set it makes
    // the rerere hook stage a replayed resolution. With rerere disabled it is a
    // harmless no-op, matching Git's behaviour when rerere is off.
    if args.commit {
        return Some("--commit (auto-commit is the default; use -n to stage only)");
    }
    if args.strategy.is_some() {
        return Some("--strategy (custom merge strategies are not supported)");
    }
    None
}

/// Map a per-commit error onto the public [`CherryPickError`]. `Conflicted` is
/// handled by the caller (it persists sequencer state), so it is unreachable here.
fn format_could_not_apply(commit: &str, subject: &str) -> String {
    if subject.is_empty() {
        format!("could not apply {commit}...")
    } else {
        format!("could not apply {commit}... {subject}")
    }
}

fn conflict_commit_display(commit_id: &ObjectHash, fallback_label: &str) -> (String, String) {
    let short_oid = short_display_hash(&commit_id.to_string()).to_string();
    let subject = load_object::<Commit>(commit_id)
        .ok()
        .and_then(|commit| {
            let (body, _) = parse_commit_msg(&commit.message);
            body.lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().to_string())
        })
        .unwrap_or_else(|| fallback_label.to_string());
    (short_oid, subject)
}

fn map_single_error(err: CherryPickSingleError, commit_label: &str) -> CherryPickError {
    match err {
        CherryPickSingleError::MergeCommitUnsupported => CherryPickError::MergeCommitUnsupported,
        CherryPickSingleError::InvalidMainline(m) => CherryPickError::InvalidMainline(m),
        CherryPickSingleError::EmptyCommit(c) => CherryPickError::EmptyCommit(c),
        CherryPickSingleError::RedundantCommit(c) => CherryPickError::RedundantCommit(c),
        CherryPickSingleError::EmptyMessage(c) => CherryPickError::EmptyMessage(c),
        CherryPickSingleError::UntrackedOverwrite(path) => CherryPickError::UntrackedOverwrite {
            commit: commit_label.to_string(),
            path,
            stop: UntrackedStop::BeforeAnyWrite,
        },
        CherryPickSingleError::UnbornFfStaged => CherryPickError::UnbornFfStaged,
        CherryPickSingleError::LocalChangesWouldBeOverwritten => {
            CherryPickError::LocalChangesWouldBeOverwritten
        }
        CherryPickSingleError::LocalChangesOverlap(paths) => {
            CherryPickError::LocalChangesOverlap(paths)
        }
        CherryPickSingleError::UnsafePath(detail) => CherryPickError::UnsafePath(detail),
        CherryPickSingleError::Conflicted(paths) => CherryPickError::Conflict {
            commit: short_display_hash(commit_label).to_string(),
            subject: commit_label.to_string(),
            reason: format!("conflicts in {} path(s)", paths.len()),
        },
        CherryPickSingleError::LoadObject(r) => CherryPickError::LoadObject(r),
        CherryPickSingleError::SaveFailed(r) => CherryPickError::SaveFailed(r),
        CherryPickSingleError::InvalidConflictStyle(v) => CherryPickError::InvalidConflictStyle(v),
        CherryPickSingleError::ConflictStyleRead(r) => CherryPickError::ConflictStyleRead(r),
        CherryPickSingleError::MergeDriverConfigRead(r) => {
            CherryPickError::MergeDriverConfigRead(r)
        }
        CherryPickSingleError::GitlinkUnsupported(detail) => {
            CherryPickError::GitlinkUnsupported(detail)
        }
        CherryPickSingleError::CommitSigning(detail) => CherryPickError::CommitSigning(detail),
        CherryPickSingleError::HistoryConfig(err) => CherryPickError::HistoryConfig(err),
    }
}

fn make_entry(source: &ObjectHash, new_commit: Option<ObjectHash>) -> CherryPickEntry {
    let source_str = source.to_string();
    CherryPickEntry {
        source_commit: source_str.clone(),
        short_source: short_display_hash(&source_str).to_string(),
        new_commit: new_commit.as_ref().map(|id| id.to_string()),
        short_new: new_commit
            .as_ref()
            .map(|id| short_display_hash(&id.to_string()).to_string()),
    }
}

/// Record a single pick's [`PickOutcome`] into the accumulator: a
/// committed/staged pick becomes a `CherryPickEntry`, a `--empty=drop` pick
/// becomes a `DroppedCommit`.
fn record_outcome(outcome: PickOutcome, commit_id: &ObjectHash, acc: &mut PickAccumulator) {
    match outcome {
        PickOutcome::Committed(id) => acc.picked.push(make_entry(commit_id, Some(id))),
        PickOutcome::Staged => acc.picked.push(make_entry(commit_id, None)),
        PickOutcome::Dropped(subject) => acc.dropped.push(DroppedCommit {
            commit: commit_id.to_string(),
            subject,
        }),
    }
}

/// Sentinel recorded as the sequencer `head_name` when the sequence started on
/// a detached HEAD. Git's sequencer stores `detached HEAD` for the same case;
/// the literal `HEAD` keeps the value a valid ref name for the shared row.
const DETACHED_HEAD_SENTINEL: &str = "HEAD";

/// The branch HEAD points at, or [`DETACHED_HEAD_SENTINEL`] when detached.
///
/// Cherry-pick is allowed on a detached HEAD (Git commits onto the detached
/// HEAD and moves it); the sentinel lets the persisted sequence remember that
/// no branch ref must be updated when a pick lands (issue #528).
async fn current_branch_name() -> Result<String, CherryPickError> {
    match Head::current().await {
        Head::Branch(name) => Ok(name),
        Head::Detached(_) => Ok(DETACHED_HEAD_SENTINEL.to_string()),
    }
}

async fn load_state_or_err() -> Result<CherryPickState, CherryPickError> {
    CherryPickState::load()
        .await
        .map_err(CherryPickError::LoadObject)?
        .ok_or(CherryPickError::NoCherryPickInProgress)
}

/// Fail closed on a row whose external-conclusion marker contradicts its todo
/// (#477 HF-01): no writer marks a sequence that has nothing left to pick, so
/// the row is corrupt. `--abort`/`--quit` stay available to clean it up.
fn reject_inconsistent_conclusion(state: &CherryPickState) -> Result<(), CherryPickError> {
    if state.stop_concluded && state.todo.is_empty() {
        return Err(CherryPickError::CorruptState(
            "the stopped commit is marked concluded but no commits remain".to_string(),
        ));
    }
    Ok(())
}

/// Reject continuing on a different branch than the one the sequence began on.
async fn ensure_on_state_branch(state: &CherryPickState) -> Result<(), CherryPickError> {
    let current = current_branch_name().await?;
    if current != state.head_name {
        return Err(CherryPickError::WrongBranch {
            current,
            expected: state.head_name.clone(),
        });
    }
    Ok(())
}

fn silent_child_output(output: &OutputConfig) -> OutputConfig {
    let mut child = output.child_output_config();
    child.quiet = true;
    child
}

/// `reset --hard <target>` via the reset command, silenced so cherry-pick owns
/// the stdout/JSON envelope.
async fn reset_hard(target: &str, output: &OutputConfig) -> Result<(), CherryPickError> {
    let child = silent_child_output(output);
    crate::command::reset::execute_safe_internal(
        crate::command::reset::ResetArgs {
            target: Some(target.to_string()),
            soft: false,
            mixed: false,
            hard: true,
            merge: false,
            keep: false,
            pathspecs: Vec::new(),
            pathspec_separator: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            refresh: false,
            no_refresh: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
            recover: false,
            list: false,
            confirm: None,
            intent_to_add: false,
            unified: None,
            inter_hunk_context: None,
            recurse_submodules: false,
            no_recurse_submodules: false,
        },
        &child,
    )
    .await
    .map_err(|e| {
        CherryPickError::SaveFailed(format!("failed to reset to '{target}': {}", e.message()))
    })
}

async fn resolve_cherry_pick_signing_snapshot(
    args: &CherryPickArgs,
) -> Result<(crate::command::history_config::CommitSigningPolicy, bool), CherryPickError> {
    use crate::command::history_config::{
        CommitSigningPolicy, commit_signing_policy, vault_signing_enabled,
    };

    if args.gpg_sign {
        return Ok((CommitSigningPolicy::Force, true));
    }
    if args.no_gpg_sign {
        return Ok((CommitSigningPolicy::Disable, false));
    }
    let policy = commit_signing_policy(false)
        .await
        .map_err(CherryPickError::HistoryConfig)?;
    match policy {
        CommitSigningPolicy::Force => Ok((CommitSigningPolicy::Force, true)),
        CommitSigningPolicy::Disable => Ok((CommitSigningPolicy::Disable, false)),
        CommitSigningPolicy::InheritVault => {
            let enabled = vault_signing_enabled()
                .await
                .map_err(CherryPickError::HistoryConfig)?;
            Ok((CommitSigningPolicy::InheritVault, enabled == Some(true)))
        }
    }
}

async fn run_cherry_pick(
    args: CherryPickArgs,
    output: &OutputConfig,
) -> Result<CherryPickOutput, CherryPickError> {
    util::require_repo().map_err(|_| CherryPickError::NotInRepo)?;

    // Validate `--cleanup=<mode>` before ANY dispatch (including the sequencer
    // controls below), so an invalid mode fails fast (exit 129) and never slips
    // through `--continue`/`--skip`.
    if let Some(raw) = &args.cleanup
        && parse_cleanup_mode(raw).is_none()
    {
        return Err(CherryPickError::InvalidCleanup(raw.clone()));
    }

    // Validate `--empty=<mode>` before ANY dispatch too, for the same reason: an
    // invalid mode must fail fast (exit 129) and never slip through `--continue`.
    if let Some(raw) = &args.empty
        && parse_empty_mode(raw).is_none()
    {
        return Err(CherryPickError::InvalidEmpty(raw.clone()));
    }

    if args.mainline == Some(0) {
        return Err(CherryPickError::InvalidMainline(
            "option 'mainline' expects a number greater than zero".to_string(),
        ));
    }

    // Sequencer controls operate on the in-progress state and are dispatched
    // FIRST — they must never be rejected by the in-progress guard below.
    if args.continue_pick {
        return run_cherry_pick_continue(output).await;
    }
    if args.skip {
        return run_cherry_pick_skip(output).await;
    }
    if args.abort {
        return run_cherry_pick_abort(output).await;
    }
    if args.quit {
        return run_cherry_pick_quit().await;
    }

    if let Some(flag) = reject_unsupported_options(&args) {
        return Err(CherryPickError::Unsupported(flag.to_string()));
    }

    // A brand-new pick must not start on top of an in-progress sequence.
    if let Some(existing) = CherryPickState::load()
        .await
        .map_err(CherryPickError::LoadObject)?
    {
        return Err(CherryPickError::InProgress {
            advise_skip: !existing.stop_concluded,
        });
    }

    // ADR-HF-04: refuse before resolving targets or writing anything while the
    // index still has unmerged entries (Git: "Cherry-picking is not possible
    // because you have unmerged files."). Sequencer controls returned above.
    let unmerged = unmerged_index_paths()
        .map_err(|e| CherryPickError::LoadObject(format!("failed to load index: {e}")))?;
    if !unmerged.is_empty() {
        return Err(CherryPickError::UnmergedIndex(unmerged));
    }

    // SAA-04: expand ranges (`A..B`, `..B`, `A..`, `A...B`, `^A B`) with a
    // Git-compatible `rev-list --reverse` commit-date priority queue, or
    // resolve explicit commits in literal command-line order when no range or
    // exclusion syntax is present.
    let (commit_ids, labels) = expand_cherry_pick_commits(&args.commits).await?;
    if commit_ids.is_empty() {
        return Err(CherryPickError::InvalidCommit(args.commits.join(" ")));
    }

    // Resolve and snapshot signing policy before any mutation or conflict stop
    // so config read/value errors fail closed immediately and `--continue`
    // honors the start-time signing decision (I631-02).
    let (signing_policy, signing_resolved) = if !args.no_commit {
        let (policy, resolved) = resolve_cherry_pick_signing_snapshot(&args).await?;
        (Some(policy), Some(resolved))
    } else {
        (None, None)
    };

    // Anchors for sequencer persistence if a commit-per-pick conflict occurs.
    let head_name = current_branch_name().await?;
    let head_orig = Head::current_commit().await;
    let mut initial_opts = CherryPickOpts::from_args(&args);
    initial_opts.signing_policy = signing_policy;
    initial_opts.signing_resolved = signing_resolved;
    let opts_json = serde_json::to_string(&initial_opts)
        .map_err(|e| CherryPickError::SaveFailed(format!("failed to serialize options: {e}")))?;

    // ADR-MG-01: refuse the whole sequence before the first pick mutates the
    // index, the working tree, or HEAD.
    preflight_pick_gitlinks(&commit_ids, &args).await?;

    let mut acc = PickAccumulator::default();
    // #477 HF-31 X1/X7 + SAA-06: a commit-per-pick run of several commits
    // claims its sequence row before the first pick writes anything (even when
    // starting on an unborn branch where `head_orig` is `None`) and moves the
    // row with every landing, so an interruption between two picks still leaves
    // `--continue`/`--skip`/`--abort` a sequence to act on.
    let track_sequence = commit_ids.len() > 1 && !args.no_commit;
    let (opts_json, claim_needle) = if track_sequence {
        opts_json_with_claim_token(&opts_json)
    } else {
        (opts_json, None)
    };
    if track_sequence {
        claim_sequence_start(&CherryPickState {
            head_name: head_name.clone(),
            head_orig,
            current_oid: commit_ids[0],
            stop_concluded: false,
            todo: commit_ids[1..].iter().copied().collect(),
            opts_json: opts_json_with_conflict_flag(&opts_json, false),
        })
        .await?;
    }
    let row_exists = track_sequence;
    for (i, commit_id) in commit_ids.iter().enumerate() {
        let advance = if track_sequence {
            let rest: VecDeque<ObjectHash> = commit_ids[i + 1..].iter().copied().collect();
            SequenceAdvance::after(&head_name, head_orig, commit_id, &rest, &opts_json)
        } else {
            SequenceAdvance::NoRow
        };
        match cherry_pick_single_commit(commit_id, &args, signing_resolved, output, &advance).await
        {
            Ok(outcome) => {
                if matches!(outcome, PickOutcome::Dropped(_)) {
                    // HF-31 X6: a dropped pick moves no HEAD, so no transaction
                    // carried the advance; apply it here.
                    advance
                        .apply_without_head_move()
                        .await
                        .map_err(CherryPickError::SaveFailed)?;
                    after_drop_failpoint()?;
                }
                record_outcome(outcome, commit_id, &mut acc)
            }
            Err(CherryPickSingleError::UntrackedOverwrite(path)) if i > 0 => {
                // Earlier picks already landed (ADR-HF-04 U14). A commit-per-pick
                // run stops at this commit with its state saved, so `--continue`
                // re-attempts it once the file is moved.
                let label = labels[i].clone();
                if args.no_commit {
                    return Err(CherryPickError::UntrackedOverwrite {
                        commit: label,
                        path,
                        stop: UntrackedStop::NoCommitPartial,
                    });
                }
                let state = CherryPickState {
                    head_name: head_name.clone(),
                    head_orig,
                    current_oid: *commit_id,
                    stop_concluded: false,
                    todo: commit_ids[i + 1..].iter().copied().collect(),
                    opts_json: opts_json_with_conflict_flag(&opts_json, false),
                };
                let persisted = if row_exists {
                    state.save().await
                } else {
                    state.claim_start().await
                };
                persisted.map_err(CherryPickError::SaveFailed)?;
                return Err(CherryPickError::UntrackedOverwrite {
                    commit: label,
                    path,
                    stop: UntrackedStop::SequenceStopped,
                });
            }
            Err(CherryPickSingleError::RedundantCommit(c)) => {
                // ADR-SA-01: an empty replay under `--empty=stop` is a RESUMABLE
                // stop: persist the sequencer row (current_oid = this commit) so
                // `--abort` restores HEAD, then report Git's diagnostic with
                // LBR-CONFLICT-001 and command-level exit code 1.
                let state = CherryPickState {
                    head_name: head_name.clone(),
                    head_orig,
                    current_oid: *commit_id,
                    stop_concluded: false,
                    todo: commit_ids[i + 1..].iter().copied().collect(),
                    opts_json: opts_json_with_conflict_flag(&opts_json, false),
                };
                let persisted = if row_exists {
                    state.save().await
                } else {
                    state.claim_start().await
                };
                persisted.map_err(CherryPickError::SaveFailed)?;
                return Err(CherryPickError::RedundantCommit(c));
            }
            Err(CherryPickSingleError::Conflicted(paths)) => {
                let (short_oid, subject) = conflict_commit_display(commit_id, &labels[i]);
                if args.no_commit {
                    // `--no-commit` sequences have no per-step snapshot, so a
                    // conflict is terminal: no resumable state is written.
                    return Err(CherryPickError::NoCommitConflict {
                        commit: short_oid,
                        subject,
                        paths: paths.len(),
                    });
                }
                let state = CherryPickState {
                    head_name: head_name.clone(),
                    head_orig,
                    current_oid: *commit_id,
                    stop_concluded: false,
                    todo: commit_ids[i + 1..].iter().copied().collect(),
                    // This claim only happens on a conflict stop — say so
                    // durably (§C.5 conflict-phase discriminator).
                    opts_json: opts_json_with_conflict_flag(&opts_json, true),
                };
                // A multi-commit run already claimed its row before the first
                // pick (§C.4.4, HF-31), so the stop replaces the row it owns; a
                // single-commit stop makes the first, atomic claim here.
                let persisted = if row_exists {
                    state.save().await
                } else {
                    state.claim_start().await
                };
                persisted.map_err(CherryPickError::SaveFailed)?;
                return Err(CherryPickError::Conflict {
                    commit: short_oid,
                    subject,
                    reason: format!("conflicts in {} path(s)", paths.len()),
                });
            }
            Err(other) => {
                // Nothing landed yet (HEAD unmoved): release this run's claim so
                // the refusal leaves no sequence, as before HF-31. Once HEAD has
                // moved, the row stays for `--continue`/`--skip`/`--abort`.
                if row_exists && Head::current_commit().await == head_orig {
                    release_sequence_claim(claim_needle.as_deref())
                        .await
                        .map_err(|error| {
                        CherryPickError::SaveFailed(format!(
                            "{error}; the refused pick left its sequence claim in place (run 'libra cherry-pick --quit')"
                        ))
                    })?;
                }
                return Err(map_single_error(other, &labels[i]));
            }
        }
    }

    Ok(CherryPickOutput {
        picked: acc.picked,
        no_commit: args.no_commit,
        dropped: acc.dropped,
        ..Default::default()
    })
}

/// Pick the remaining `todo` of an in-progress sequence (used by `--continue`
/// after the resolved commit and by `--skip` after the dropped commit). On a
/// fresh conflict — or a non-conflict stop — it re-persists state advancing
/// `current_oid`/`todo` to the commit that stopped the sequence, so a follow-up
/// `--skip`/`--abort`/`--continue` operates on the correct position rather than
/// the stale pre-resume one. On completion it clears the state row.
/// `opts_json` with the §C.5 conflict-phase flag set or cleared. Falls back
/// to the input on a parse failure — the option payload is validated where
/// it is USED; the flag must never turn a working sequence into an error.
/// Whether a persisted options blob carries the `stopped_on_conflict` key at
/// all. Rows from binaries that predate the flag omit it and must keep the old
/// finalize-on-continue behavior.
fn opts_json_has_conflict_flag(opts_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(opts_json)
        .ok()
        .is_some_and(|value| value.get("stopped_on_conflict").is_some())
}

fn opts_json_with_conflict_flag(opts_json: &str, stopped_on_conflict: bool) -> String {
    match serde_json::from_str::<CherryPickOpts>(opts_json) {
        Ok(mut opts) => {
            opts.stopped_on_conflict = stopped_on_conflict;
            // A position write means no `--skip`/`--abort` is still pending,
            // no fast-forward is between its row write and its reset, and the
            // sequence is no longer sitting on an externally concluded stop.
            opts.control_phase = None;
            opts.ff_landing = None;
            opts.pending_advance = None;
            opts.stop_concluded = false;
            serde_json::to_string(&opts).unwrap_or_else(|_| opts_json.to_string())
        }
        Err(_) => opts_json.to_string(),
    }
}

/// `opts_json` marked as externally concluded (#477 HF-01). Options this
/// binary cannot read are an error rather than a silent no-op: the row is left
/// byte-identical and the caller (`reset`) warns about the state it could not
/// update, naming `libra cherry-pick --quit`.
fn opts_json_with_stop_concluded(opts_json: &str) -> Result<String, String> {
    let mut opts: CherryPickOpts = serde_json::from_str(opts_json)
        .map_err(|e| format!("failed to read the stopped sequence's saved options: {e}"))?;
    opts.stop_concluded = true;
    serde_json::to_string(&opts).map_err(|e| format!("failed to record the concluded stop: {e}"))
}

/// End the cherry-pick item a stopped sequence is sitting on, because a later
/// `reset` concluded it (ADR-HF-03 items 1 and 4, #477 HF-01). Reused by HF-29
/// for the `commit` entry point.
pub(crate) async fn snapshot_stopped_cherry_pick()
-> Result<Option<crate::internal::sequencer::SequenceState>, String> {
    reconcile_pending_cherry_pick_sequence().await
}

/// Conclude exactly the row `snapshot` describes (see
/// [`sequencer::conclude_stopped_sequence`] for why the caller snapshots first).
pub(crate) async fn conclude_stopped_cherry_pick(
    snapshot: crate::internal::sequencer::SequenceState,
) -> Result<crate::internal::sequencer::ExternalConclusion, String> {
    sequencer::conclude_stopped_sequence(snapshot, opts_json_with_stop_concluded).await
}

/// The `--skip`/`--abort` still pending in a row's options (#477 HF-31); `None`
/// for unmarked rows, rows from older binaries and unreadable options.
fn opts_json_control_phase(opts_json: &str) -> Option<ControlPhase> {
    serde_json::from_str::<CherryPickOpts>(opts_json)
        .ok()
        .and_then(|opts| opts.control_phase)
}

/// `opts_json` marked with a pending control phase, or `None` when the options
/// cannot be read (the control verb then proceeds unmarked, as before).
fn opts_json_with_control_phase(opts_json: &str, phase: ControlPhase) -> Option<String> {
    let mut opts = serde_json::from_str::<CherryPickOpts>(opts_json).ok()?;
    opts.control_phase = Some(phase);
    serde_json::to_string(&opts).ok()
}

/// Attach a durable Redb two-phase `pending_advance` marker to `opts_json`.
fn opts_json_with_pending_advance(
    opts_json: &str,
    pending: &PendingSequenceAdvance,
) -> Result<String, String> {
    let mut opts: CherryPickOpts = serde_json::from_str(opts_json)
        .map_err(|e| format!("failed to parse cherry-pick options before ref advance: {e}"))?;
    opts.pending_advance = Some(pending.clone());
    serde_json::to_string(&opts)
        .map_err(|e| format!("failed to encode pending cherry-pick advance: {e}"))
}

/// `opts_json` naming `landing` as the fast-forward about to move HEAD (HF-31
/// X2); unreadable options are returned unchanged (no marker, so `--continue`
/// re-attempts instead of skipping).
fn opts_json_with_ff_landing(opts_json: &str, landing: &ObjectHash) -> String {
    match serde_json::from_str::<CherryPickOpts>(opts_json) {
        Ok(mut opts) => {
            opts.ff_landing = Some(landing.to_string());
            serde_json::to_string(&opts).unwrap_or_else(|_| opts_json.to_string())
        }
        Err(_) => opts_json.to_string(),
    }
}

/// `opts_json` stamped with a fresh claim token, plus the payload fragment a
/// fenced release matches (HF-31). Unreadable options stay unstamped, and the
/// release then falls back to the scoped clear.
fn opts_json_with_claim_token(opts_json: &str) -> (String, Option<String>) {
    let Ok(mut opts) = serde_json::from_str::<CherryPickOpts>(opts_json) else {
        return (opts_json.to_string(), None);
    };
    let token = uuid::Uuid::new_v4().to_string();
    opts.claim_token = Some(token.clone());
    match serde_json::to_string(&opts) {
        Ok(stamped) => (stamped, Some(format!("\"claim_token\":\"{token}\""))),
        Err(_) => (opts_json.to_string(), None),
    }
}

/// Test-only stand-in for a concurrent `--quit` followed by a new start that
/// claims this worktree's sequence before a refused run releases its own
/// claim (HF-31 X7; gated on `LIBRA_TEST`).
async fn reclaim_before_release_failpoint() {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_RECLAIM_BEFORE_RELEASE").is_some()
        && let Ok(Some(mut row)) = CherryPickState::load().await
    {
        let _ = CherryPickState::clear().await;
        row.opts_json = opts_json_with_claim_token(&row.opts_json).0;
        let _ = row.claim_start().await;
    }
}

/// Test-only stand-in for a concurrent start that claims this worktree's
/// sequence between the in-progress check and this run's claim (HF-31 X7;
/// gated on `LIBRA_TEST`).
async fn race_before_claim_failpoint(state: &CherryPickState) {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_RACE_BEFORE_CLAIM").is_some()
    {
        let _ = state.claim_start().await;
    }
}

/// Claim a multi-commit sequence before its first pick writes anything
/// (HF-31 X1/X7). Losing the claim to a concurrent start is the ordinary
/// in-progress refusal, and nothing has been written yet.
async fn claim_sequence_start(state: &CherryPickState) -> Result<(), CherryPickError> {
    race_before_claim_failpoint(state).await;
    state.claim_start().await.map_err(|error| {
        if error.contains("already in progress") {
            CherryPickError::InProgress { advise_skip: true }
        } else {
            CherryPickError::SaveFailed(error)
        }
    })
}

/// Test-only interruption right after a dropped pick advanced the sequence row
/// (HF-31 X6; gated on `LIBRA_TEST`).
fn after_drop_failpoint() -> Result<(), CherryPickError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_DROP").is_some()
    {
        return Err(CherryPickError::SaveFailed(
            "test-injected cherry-pick interruption after a dropped pick".to_string(),
        ));
    }
    Ok(())
}

/// Release this run's sequence claim after a refusal before anything landed
/// (HF-31 X7). `LIBRA_TEST_CHERRY_PICK_FAIL_RELEASE_CLAIM` (gated on
/// `LIBRA_TEST`) injects a failure so the caller's error path is testable.
async fn release_sequence_claim(claim_needle: Option<&str>) -> Result<(), String> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_RELEASE_CLAIM").is_some()
    {
        return Err("test-injected failure releasing the sequence claim".to_string());
    }
    reclaim_before_release_failpoint().await;
    match claim_needle {
        // Fenced by this run's token: a row claimed by a later start stays.
        Some(needle) => sequencer::clear_if_payload_contains(SequenceKind::CherryPick, needle)
            .await
            .map(|_| ()),
        None => CherryPickState::clear().await,
    }
}

/// Test-only interruption right after `--skip`/`--abort` reset the index and
/// worktree, before the sequence row changes (gated on `LIBRA_TEST`).
fn after_control_reset_failpoint() -> Result<(), CherryPickError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_CONTROL_RESET").is_some()
    {
        return Err(CherryPickError::SaveFailed(
            "test-injected cherry-pick interruption after the control reset".to_string(),
        ));
    }
    Ok(())
}

/// ADR-MG-01 gate for a WHOLE cherry-pick sequence, ahead of its first write.
///
/// The per-pick guard inside `cherry_pick_single_commit` runs after earlier
/// picks have already been committed and after `resume_picks` has persisted the
/// sequencer row, so a later refusal would leave the sequence half-applied.
/// This asks the conservative whole-sequence question first: every input tree of
/// every pick, plus the index the picks land on, must record the same pointer
/// for a given gitlink path (`merge::ensure_gitlinks_uniform_across_inputs`).
/// Resolution failures are deliberately NOT reported here (an unresolvable
/// object, an out-of-range `-m`): `cherry_pick_single_commit` owns those
/// messages, and a preflight that failed first would change them. Only a
/// gitlink refusal escapes.
async fn preflight_pick_gitlinks(
    commit_ids: &[ObjectHash],
    args: &CherryPickArgs,
) -> Result<(), CherryPickError> {
    let mut inputs: Vec<merge::GitlinkEntries> = Vec::new();
    // Mirror the HEAD *and the index* the sequence will actually see. `--ff`
    // eligibility is judged exactly as `cherry_pick_single_commit` judges it:
    // an eligible pick fast-forwards, adopting the picked tree wholesale
    // (deciding nothing) while REPLACING the index — so the "ours" side of any
    // later pick is that tree, not the index we started from. A pick that
    // replays creates a new commit, after which no later pick can fast-forward.
    let mut simulated_head = Head::current_commit().await;
    let index = load_index_or_empty(&path::index())
        .map_err(|e| CherryPickError::LoadObject(format!("failed to load current index: {e}")))?;
    let mut simulated_ours = merge::index_gitlink_entries(&index);
    // Every early exit below stops modelling FURTHER picks — it must never
    // discard the picks already modelled, or a divergent pointer in an earlier
    // pick would escape the gate and be applied before the per-pick guard
    // refused it.
    macro_rules! stop_modelling {
        () => {
            return decide_pick_gitlinks(&inputs)
        };
    }
    for commit_id in commit_ids {
        let Ok(commit) = load_object::<Commit>(commit_id) else {
            stop_modelling!();
        };
        let parent_count = commit.parent_commit_ids.len();
        let can_ff = (parent_count == 0 && simulated_head.is_none())
            || (parent_count == 1 && simulated_head == Some(commit.parent_commit_ids[0]));
        if args.ff
            && !args.no_commit
            && !args.append_source
            && !args.signoff
            && !args.edit
            && args.mainline.is_none()
            && can_ff
        {
            let Ok(adopted) = merge::commit_gitlink_entries(&commit) else {
                stop_modelling!();
            };
            simulated_head = Some(*commit_id);
            simulated_ours = adopted;
            continue;
        }
        // The diff base, honoring `-m <n>` exactly as the pick does. Any shape
        // the pick would reject as a usage error leaves the preflight silent.
        let base_parent = match (parent_count, args.mainline) {
            (0, None) => None,
            (0, Some(m)) if m >= 1 => None,
            (1, None) | (1, Some(1)) => Some(commit.parent_commit_ids[0]),
            (n, Some(m)) if n > 1 && m >= 1 && m <= n => Some(commit.parent_commit_ids[m - 1]),
            _ => stop_modelling!(),
        };
        // A root commit diffs against the CANONICAL EMPTY TREE, which declares
        // no gitlink at all — so a submodule the picked commit does declare is
        // an addition the pick would have to arbitrate. Modelling that as an
        // empty base is what makes the refusal land here rather than mid-sequence.
        let base_gitlinks = match base_parent {
            Some(parent_id) => {
                let Ok(parent) = load_object::<Commit>(&parent_id) else {
                    stop_modelling!();
                };
                let Ok(parent_gitlinks) = merge::commit_gitlink_entries(&parent) else {
                    stop_modelling!();
                };
                parent_gitlinks
            }
            None => merge::GitlinkEntries::new(),
        };
        // `--allow-empty` precedence: a pick whose change set is empty is
        // rejected as `EmptyCommit` BEFORE the pick's own gitlink gate runs, so
        // the preflight must not overtake that error.
        let parent_tree_id = match base_parent {
            Some(parent_id) => match load_object::<Commit>(&parent_id) {
                Ok(parent) => parent.tree_id,
                Err(_) => stop_modelling!(),
            },
            None => ObjectHash::from_type_and_data(ObjectType::Tree, &[]),
        };
        if commit.tree_id == parent_tree_id && !args.allow_empty {
            stop_modelling!();
        }
        let Ok(picked) = merge::commit_gitlink_entries(&commit) else {
            stop_modelling!();
        };
        inputs.push(simulated_ours.clone());
        inputs.push(picked.clone());
        inputs.push(base_gitlinks);
        // Whatever this pick produces, the uniform gate below requires it to
        // agree with `picked` — so that is the "ours" side the next pick sees.
        simulated_ours = picked;
        simulated_head = None;
    }
    decide_pick_gitlinks(&inputs)
}

/// Verdict over the inputs modelled so far. An empty set means no pick performs
/// a three-way apply at all (every one fast-forwards), so there is nothing to
/// arbitrate.
fn decide_pick_gitlinks(inputs: &[merge::GitlinkEntries]) -> Result<(), CherryPickError> {
    if inputs.is_empty() {
        return Ok(());
    }
    merge::ensure_gitlinks_uniform_across_inputs("cherry-pick", inputs)
        .map_err(|refusal| CherryPickError::GitlinkUnsupported(refusal.to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn resume_picks(
    head_name: &str,
    head_orig: Option<ObjectHash>,
    mut todo: VecDeque<ObjectHash>,
    opts_args: &CherryPickArgs,
    signing_resolved: Option<bool>,
    opts_json: &str,
    output: &OutputConfig,
    acc: &mut PickAccumulator,
) -> Result<(), CherryPickError> {
    // Before the first `pending.save()` below: a gitlink refusal must not leave
    // the sequencer row advanced onto a pick that can never run (ADR-MG-01).
    let remaining: Vec<ObjectHash> = todo.iter().copied().collect();
    preflight_pick_gitlinks(&remaining, opts_args).await?;
    while let Some(commit_id) = todo.pop_front() {
        // Persist the position BEFORE attempting each commit so that whatever
        // happens — clean success, conflict, or a non-conflict hard error — the
        // `sequence_state` row already reflects `current_oid = commit_id` and
        // the remaining `todo`. This keeps state accurate even when the pick
        // fails with a non-conflict error after earlier resumed commits landed.
        // A pick that lands moves the row past `commit_id` in the same
        // transaction as HEAD (`SequenceAdvance`), so no crash can leave the row
        // naming a commit that already landed.
        let pending = CherryPickState {
            head_name: head_name.to_string(),
            head_orig,
            current_oid: commit_id,
            stop_concluded: false,
            todo: todo.clone(),
            // STRIPPED flag: this save happens before the attempt, so if the
            // pick stops on a NON-conflict error the row must not carry a
            // stale conflict claim from an earlier stop.
            opts_json: opts_json_with_conflict_flag(opts_json, false),
        };
        pending.save().await.map_err(CherryPickError::SaveFailed)?;
        let advance = SequenceAdvance::after(head_name, head_orig, &commit_id, &todo, opts_json);

        match cherry_pick_single_commit(&commit_id, opts_args, signing_resolved, output, &advance)
            .await
        {
            Ok(outcome) => {
                if matches!(outcome, PickOutcome::Dropped(_)) {
                    // HF-31 X6: a dropped pick moves no HEAD; advance the row here.
                    advance
                        .apply_without_head_move()
                        .await
                        .map_err(CherryPickError::SaveFailed)?;
                    after_drop_failpoint()?;
                }
                record_outcome(outcome, &commit_id, acc)
            }
            Err(CherryPickSingleError::UntrackedOverwrite(path)) => {
                // `pending` (conflict flag stripped) already records this commit
                // as the stop, so `--continue` re-attempts it (ADR-HF-04 U12/U13).
                return Err(CherryPickError::UntrackedOverwrite {
                    commit: commit_id.to_string(),
                    path,
                    stop: UntrackedStop::SequenceStopped,
                });
            }
            Err(CherryPickSingleError::Conflicted(paths)) => {
                // Re-persist WITH the conflict flag: `CHERRY_PICK_HEAD` is
                // defined only for a conflict stop (§C.5), and this is the
                // one place that knows which stop this is.
                let conflicted = CherryPickState {
                    opts_json: opts_json_with_conflict_flag(opts_json, true),
                    ..pending
                };
                conflicted
                    .save()
                    .await
                    .map_err(CherryPickError::SaveFailed)?;
                let (short_oid, subject) =
                    conflict_commit_display(&commit_id, &commit_id.to_string());
                return Err(CherryPickError::Conflict {
                    commit: short_oid,
                    subject,
                    reason: format!("conflicts in {} path(s)", paths.len()),
                });
            }
            Err(other) => return Err(map_single_error(other, &commit_id.to_string())),
        }
    }
    CherryPickState::clear()
        .await
        .map_err(CherryPickError::SaveFailed)?;
    Ok(())
}

/// #477 HF-02 / M-CONT C4: after an external conclusion the next pick applies
/// onto the current index. Staged changes would be overwritten, so refuse
/// before touching the sequence.
async fn refuse_staged_changes_on_concluded_continue() -> Result<(), CherryPickError> {
    let staged = crate::command::status::changes_to_be_committed_safe()
        .await
        .map_err(|e| CherryPickError::LoadObject(e.to_string()))?;
    if staged.is_empty() {
        Ok(())
    } else {
        Err(CherryPickError::LocalChangesWouldBeOverwritten)
    }
}

async fn run_cherry_pick_continue(
    output: &OutputConfig,
) -> Result<CherryPickOutput, CherryPickError> {
    let state = load_state_or_err().await?;
    ensure_on_state_branch(&state).await?;
    // The corrupt-row check runs before the control-phase one: a row that is
    // both marked concluded with nothing left and mid-`--skip` is corrupt, and
    // must fail closed (LBR-REPO-002) rather than look like a resumable phase.
    reject_inconsistent_conclusion(&state)?;
    if let Some(phase) = opts_json_control_phase(&state.opts_json) {
        return Err(CherryPickError::ControlPending(phase));
    }
    if state.stop_concluded {
        // #477 HF-02: a later reset/commit already concluded this stop. Do not
        // record the current index as that commit; apply the remaining todo.
        refuse_staged_changes_on_concluded_continue().await?;
        let opts: CherryPickOpts = serde_json::from_str(&state.opts_json).map_err(|e| {
            CherryPickError::LoadObject(format!("failed to read saved options: {e}"))
        })?;
        let signing_resolved = opts.signing_resolved;
        let opts_args = opts.into_args();
        let mut acc = PickAccumulator::default();
        resume_picks(
            &state.head_name,
            state.head_orig,
            state.todo,
            &opts_args,
            signing_resolved,
            &state.opts_json,
            output,
            &mut acc,
        )
        .await?;
        return Ok(CherryPickOutput {
            picked: acc.picked,
            dropped: acc.dropped,
            action: Some("continue".to_string()),
            ..Default::default()
        });
    }

    // The conflicted index must be fully resolved (no stage 1/2/3 left).
    let index = load_index_or_empty(&path::index())
        .map_err(|e| CherryPickError::LoadObject(format!("failed to load index: {e}")))?;
    // Validate every path across all index stages (0..=3) before running
    // rerere, building a tree, or committing.
    validate_index_paths(&index).map_err(|e| map_single_error(e, ""))?;
    // Same guard: `--continue` builds a commit from the current index.
    crate::internal::layer::reject_layer_owned_entries(&index, "to continue the cherry-pick")
        .await
        .map_err(CherryPickError::LoadObject)?;
    if !merge::unresolved_conflicted_paths(&index, &[]).is_empty() {
        return Err(CherryPickError::ContinueUnresolved {
            commit: short_display_hash(&state.current_oid.to_string()).to_string(),
            reason: "unresolved conflicts remain in the index".to_string(),
        });
    }

    let opts: CherryPickOpts = serde_json::from_str(&state.opts_json)
        .map_err(|e| CherryPickError::LoadObject(format!("failed to read saved options: {e}")))?;
    // A stop that was not a conflict (for example an untracked-overwrite
    // refusal, ADR-HF-04 U12-U14) never applied `current_oid`: re-attempt it
    // instead of recording the untouched index as that commit. Rows written
    // before the flag existed keep finalizing from the index.
    let reattempt_current =
        !opts.stopped_on_conflict && opts_json_has_conflict_flag(&state.opts_json);
    let ff_landed = opts.ff_landing.as_deref() == Some(state.current_oid.to_string().as_str());
    let signing_resolved = opts.signing_resolved;
    let opts_args = opts.into_args();

    if reattempt_current {
        let mut todo = state.todo;
        let mut acc = PickAccumulator::default();
        if ff_landed && Head::current_commit().await == Some(state.current_oid) {
            // HF-31 X2: a fast-forward pick marks its commit in the row, then
            // moves HEAD through `reset --hard` outside that write. A marked
            // commit that HEAD already points at landed before an interruption;
            // anything else (HF-31 X8: HEAD moved by hand) is re-attempted.
            acc.picked
                .push(make_entry(&state.current_oid, Some(state.current_oid)));
        } else {
            todo.push_front(state.current_oid);
        }
        resume_picks(
            &state.head_name,
            state.head_orig,
            todo,
            &opts_args,
            signing_resolved,
            &state.opts_json,
            output,
            &mut acc,
        )
        .await?;
        return Ok(CherryPickOutput {
            picked: acc.picked,
            dropped: acc.dropped,
            action: Some("continue".to_string()),
            ..Default::default()
        });
    }

    // rerere: the conflict is resolved — record its postimage so an identical
    // conflict is auto-resolved next time. A no-op unless `rerere.enabled`.
    if let Err(error) =
        crate::command::rerere::auto_update(rerere_autoupdate_override(&opts_args)).await
    {
        tracing::warn!("rerere auto-update on cherry-pick --continue failed: {error}");
    }

    // Finalize the resolved pick: reload the resolved index and baseline SHA-256
    // after rerere, capture HEAD + reflog fence, run any interactive editor
    // BEFORE acquiring `branch-attach.lock`, then serialize `[verify -> commit ->
    // advance ref]` under `branch-attach.lock`.
    let index_file = path::index();
    let (index, loaded_index_sha256) = load_index_with_baseline_sha256(&index_file)
        .map_err(|e| CherryPickError::LoadObject(format!("failed to load index: {e}")))?;
    validate_index_paths(&index).map_err(|e| map_single_error(e, ""))?;
    crate::internal::layer::reject_layer_owned_entries(&index, "to continue the cherry-pick")
        .await
        .map_err(CherryPickError::LoadObject)?;
    if !merge::unresolved_conflicted_paths(&index, &[]).is_empty() {
        return Err(CherryPickError::ContinueUnresolved {
            commit: short_display_hash(&state.current_oid.to_string()).to_string(),
            reason: "unresolved conflicts remain in the index".to_string(),
        });
    }
    let original: Commit = load_object(&state.current_oid).map_err(|e| {
        CherryPickError::LoadObject(format!("failed to load conflicted commit: {e}"))
    })?;
    let (expected_head, parent) = resolve_current_head_and_commit()
        .await
        .map_err(CherryPickError::LoadObject)?;
    let expected_head_reflog_fence = capture_head_reflog_fence()
        .await
        .map_err(|e| map_single_error(e, &state.current_oid.to_string()))?;
    let prepared_message = prepare_cherry_pick_commit_message(&original, &opts_args, output)
        .await
        .map_err(|e| map_single_error(e, &state.current_oid.to_string()))?;

    let _branch_attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
        CherryPickError::SaveFailed(format!("failed to acquire branch-attach lock: {e}"))
    })?;
    verify_head_and_reflog_fence_unchanged(
        &expected_head,
        parent.as_ref(),
        &expected_head_reflog_fence,
    )
    .await
    .map_err(|e| map_single_error(e, &state.current_oid.to_string()))?;
    drop(
        lock_and_verify_published_index_for_ref_update(Some((&index_file, loaded_index_sha256)))
            .map_err(|e| map_single_error(e, &state.current_oid.to_string()))?,
    );

    let tree_id = create_tree_from_index(&index).map_err(|e| map_single_error(e, ""))?;
    // The resolved commit lands and the row moves past it in one transaction.
    let advance = SequenceAdvance::after(
        &state.head_name,
        state.head_orig,
        &state.current_oid,
        &state.todo,
        &state.opts_json,
    );
    // PLM-07 (`TC-0430`/`TC-0438`/`TC-0449`): when conflict resolution yields
    // the exact parent tree (nil patch), honor the persisted `--allow-empty` /
    // `--keep-redundant-commits` / `--empty=<mode>` policy before committing.
    let parent_tree_matches = match parent.as_ref() {
        Some(parent_id) => {
            load_object::<Commit>(parent_id)
                .map_err(|e| {
                    CherryPickError::LoadObject(format!("failed to load HEAD commit: {e}"))
                })?
                .tree_id
                == tree_id
        }
        None => false,
    };
    if parent_tree_matches && !opts_args.allow_empty {
        match effective_empty_mode(&opts_args) {
            EmptyMode::Keep => {}
            EmptyMode::Drop => {
                drop(_branch_attach_lock);
                advance
                    .apply_without_head_move()
                    .await
                    .map_err(CherryPickError::SaveFailed)?;
                let mut acc = PickAccumulator::default();
                let subject = original
                    .message
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                record_outcome(PickOutcome::Dropped(subject), &state.current_oid, &mut acc);
                resume_picks(
                    &state.head_name,
                    state.head_orig,
                    state.todo,
                    &opts_args,
                    signing_resolved,
                    &state.opts_json,
                    output,
                    &mut acc,
                )
                .await?;
                return Ok(CherryPickOutput {
                    picked: acc.picked,
                    dropped: acc.dropped,
                    action: Some("continue".to_string()),
                    ..Default::default()
                });
            }
            EmptyMode::Stop => {
                drop(_branch_attach_lock);
                return Err(CherryPickError::RedundantCommit(
                    state.current_oid.to_string(),
                ));
            }
        }
    }
    let new_commit = create_cherry_pick_commit_prepared(
        &original,
        prepared_message,
        &expected_head,
        parent.as_ref(),
        tree_id,
        &opts_args,
        signing_resolved,
        &advance,
        &expected_head_reflog_fence,
        Some((&index_file, loaded_index_sha256)),
        None,
    )
    .await
    .map_err(|e| map_single_error(e, &state.current_oid.to_string()))?;
    drop(_branch_attach_lock);

    let mut acc = PickAccumulator {
        picked: vec![make_entry(&state.current_oid, Some(new_commit))],
        dropped: Vec::new(),
    };
    resume_picks(
        &state.head_name,
        state.head_orig,
        state.todo,
        &opts_args,
        signing_resolved,
        &state.opts_json,
        output,
        &mut acc,
    )
    .await?;

    Ok(CherryPickOutput {
        picked: acc.picked,
        dropped: acc.dropped,
        action: Some("continue".to_string()),
        ..Default::default()
    })
}

async fn run_cherry_pick_skip(output: &OutputConfig) -> Result<CherryPickOutput, CherryPickError> {
    let state = load_state_or_err().await?;
    ensure_on_state_branch(&state).await?;
    reject_inconsistent_conclusion(&state)?;
    if opts_json_control_phase(&state.opts_json) == Some(ControlPhase::Abort) {
        return Err(CherryPickError::ControlPending(ControlPhase::Abort));
    }

    // HF-31 X3: record the skip before resetting, so an interruption after the
    // reset leaves a row that `--skip` finishes and `--continue` refuses.
    if let Some(opts_json) = opts_json_with_control_phase(&state.opts_json, ControlPhase::Skip) {
        let marked = CherryPickState {
            opts_json,
            ..state.clone()
        };
        marked.save().await.map_err(CherryPickError::SaveFailed)?;
    }

    // Drop the current conflicted commit: restore index+worktree to the last
    // successful tip (current HEAD), or to the empty unborn state if the
    // branch still has no commits yet (SAA-06).
    if Head::current_commit().await.is_some() {
        reset_hard("HEAD", output).await?;
    } else {
        reset_unborn_index_and_worktree()?;
    }
    after_control_reset_failpoint()?;

    let opts: CherryPickOpts = serde_json::from_str(&state.opts_json)
        .map_err(|e| CherryPickError::LoadObject(format!("failed to read saved options: {e}")))?;
    let signing_resolved = opts.signing_resolved;
    let opts_args = opts.into_args();

    let mut acc = PickAccumulator::default();
    resume_picks(
        &state.head_name,
        state.head_orig,
        state.todo,
        &opts_args,
        signing_resolved,
        &state.opts_json,
        output,
        &mut acc,
    )
    .await?;

    Ok(CherryPickOutput {
        picked: acc.picked,
        dropped: acc.dropped,
        action: Some("skip".to_string()),
        ..Default::default()
    })
}

async fn run_cherry_pick_abort(output: &OutputConfig) -> Result<CherryPickOutput, CherryPickError> {
    let state = load_state_or_err().await?;
    ensure_on_state_branch(&state).await?;

    // PLM-07 (`TC-0470` / `t3510#18`): when HEAD is still unborn (nothing has
    // landed on the orphan branch yet), match Git by refusing `--abort` with
    // `cannot abort from a branch yet to be born` while keeping `--skip`/`--quit`
    // available. If an earlier pick already born the branch (SAA-06), allow
    // unwinding back to unborn cleanly.
    if state.head_orig.is_none() && Head::current_commit().await.is_none() {
        return Err(CherryPickError::UnbornAbort);
    }

    // HF-31 X4: record the abort before resetting; re-running `--abort` after an
    // interruption resets to the same commit again and then clears the row.
    if let Some(opts_json) = opts_json_with_control_phase(&state.opts_json, ControlPhase::Abort) {
        let marked = CherryPickState {
            opts_json,
            ..state.clone()
        };
        marked.save().await.map_err(CherryPickError::SaveFailed)?;
    }
    let restored_head = match state.head_orig {
        Some(orig) => {
            let restored = orig.to_string();
            reset_hard(&restored, output).await?;
            Some(restored)
        }
        None => {
            // SAA-06: the sequence began on an unborn branch. Restore the
            // empty index/worktree and delete the branch ref if an earlier
            // pick in this sequence created it, leaving symbolic HEAD unborn.
            reset_unborn_index_and_worktree()?;
            if Head::current_commit().await.is_some()
                && matches!(Head::current().await, Head::Branch(ref name) if name == &state.head_name)
            {
                Branch::delete_branch_result(&state.head_name, None)
                    .await
                    .map_err(|e| {
                        CherryPickError::SaveFailed(format!(
                            "failed to remove branch '{}' while aborting unborn cherry-pick: {e}",
                            state.head_name
                        ))
                    })?;
            }
            None
        }
    };
    after_control_reset_failpoint()?;
    CherryPickState::clear()
        .await
        .map_err(CherryPickError::SaveFailed)?;

    Ok(CherryPickOutput {
        action: Some("abort".to_string()),
        restored_head,
        ..Default::default()
    })
}

async fn run_cherry_pick_quit() -> Result<CherryPickOutput, CherryPickError> {
    // `--quit` only forgets the sequence; it is idempotent in Git — running it
    // with nothing in progress exits 0 (issues/528). It must not touch the
    // index or the working tree either way.
    if !CherryPickState::is_in_progress()
        .await
        .map_err(CherryPickError::LoadObject)?
    {
        return Ok(CherryPickOutput {
            action: Some("quit".to_string()),
            ..Default::default()
        });
    }
    CherryPickState::clear()
        .await
        .map_err(CherryPickError::SaveFailed)?;

    Ok(CherryPickOutput {
        action: Some("quit".to_string()),
        ..Default::default()
    })
}

// ── Rendering ────────────────────────────────────────────────────────

fn render_cherry_pick_output(result: &CherryPickOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("cherry-pick", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    match result.action.as_deref() {
        Some("abort") => {
            match &result.restored_head {
                Some(head) => println!(
                    "cherry-pick aborted; HEAD reset to {}",
                    short_display_hash(head)
                ),
                None => println!("cherry-pick aborted"),
            }
            return Ok(());
        }
        Some("quit") => {
            println!("cherry-pick state cleared; working tree left unchanged");
            return Ok(());
        }
        _ => {}
    }

    // `--empty=drop`: note each redundant commit that was skipped (Git's
    // `dropping <sha> <subject> -- patch contents already upstream`).
    for d in &result.dropped {
        println!(
            "dropping {} {} -- patch contents already upstream",
            d.commit, d.subject
        );
    }
    for entry in &result.picked {
        if let Some(short_new) = &entry.short_new {
            println!("[{}] cherry-picked from {}", short_new, entry.short_source,);
        } else {
            println!(
                "Changes from {} staged. Use 'libra commit' to finalize.",
                entry.short_source,
            );
        }
    }
    Ok(())
}

// ── Internal logic ───────────────────────────────────────────────────

/// Open the pinned worktree root, honoring `core.symlinks` on Windows so Git
/// `120000` entries materialize as regular files by default there.
fn open_pinned_worktree_root(
    workdir: &Path,
    storage_dir: &Path,
    symlinks_enabled: bool,
) -> Result<PinnedWorktreeRoot, CherryPickSingleError> {
    #[cfg(windows)]
    {
        PinnedWorktreeRoot::open_for_repo_with_symlinks(workdir, storage_dir, symlinks_enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = symlinks_enabled;
        PinnedWorktreeRoot::open_for_repo(workdir, storage_dir)
    }
}

async fn cherry_pick_single_commit(
    commit_id: &ObjectHash,
    args: &CherryPickArgs,
    signing_resolved: Option<bool>,
    output: &OutputConfig,
    advance: &SequenceAdvance,
) -> Result<PickOutcome, CherryPickSingleError> {
    let commit_to_pick: Commit =
        load_object(commit_id).map_err(|e| CherryPickSingleError::LoadObject(e.to_string()))?;

    #[cfg(windows)]
    let symlinks_enabled = crate::internal::config::core_symlinks()
        .await
        .map_err(|e| {
            CherryPickSingleError::SaveFailed(format!("failed to read core.symlinks: {e}"))
        })?;
    #[cfg(not(windows))]
    let symlinks_enabled = false;

    let parent_count = commit_to_pick.parent_commit_ids.len();
    let short = short_display_hash(&commit_id.to_string()).to_string();

    // `--ff`: when the picked commit is a single-parent direct child of HEAD and
    // no commit-rewriting modifier is set, advance HEAD without replaying or
    // rewriting the commit (no hash drift).
    let (expected_head, head_commit) = resolve_current_head_and_commit()
        .await
        .map_err(CherryPickSingleError::LoadObject)?;
    let expected_head_reflog_fence = capture_head_reflog_fence().await?;
    let unborn_ff = parent_count == 0 && head_commit.is_none();
    let child_ff = parent_count == 1
        && head_commit
            .as_ref()
            .is_some_and(|head| commit_to_pick.parent_commit_ids[0] == *head);
    if args.ff
        && !args.no_commit
        && !args.append_source
        && !args.signoff
        && !args.edit
        && args.mainline.is_none()
        && (unborn_ff || child_ff)
    {
        // SAA-06 (`DEFER-SA-22`): protect local staged entries and dirty
        // touched working-tree files before mutating the worktree, index, or
        // branch ref (replacing the unconditional `reset --hard`).
        let target_tree: Tree = load_object(&commit_to_pick.tree_id).map_err(|e| {
            CherryPickSingleError::LoadObject(format!("failed to load fast-forward tree: {e}"))
        })?;
        // Validate every path in target_tree before rebuilding index or touching worktree.
        let _ = flatten_validated_tree(&target_tree)?;
        let mut target_index = Index::new();
        crate::command::reset::rebuild_index_from_tree(&target_tree, &mut target_index, "")
            .map_err(CherryPickSingleError::LoadObject)?;
        validate_index_paths(&target_index)?;
        let index_file = path::index();
        let (current_index, loaded_index_sha256) = load_index_with_baseline_sha256(&index_file)
            .map_err(|e| CherryPickSingleError::LoadObject(format!("failed to load index: {e}")))?;
        validate_index_paths(&current_index)?;
        let head_index = match head_commit {
            Some(head_oid) => {
                let head_obj: Commit = load_object(&head_oid).map_err(|e| {
                    CherryPickSingleError::LoadObject(format!(
                        "failed to load current HEAD commit: {e}"
                    ))
                })?;
                let head_tree: Tree = load_object(&head_obj.tree_id).map_err(|e| {
                    CherryPickSingleError::LoadObject(format!(
                        "failed to load current HEAD tree: {e}"
                    ))
                })?;
                let _ = flatten_validated_tree(&head_tree)?;
                let mut idx = Index::new();
                crate::command::reset::rebuild_index_from_tree(&head_tree, &mut idx, "")
                    .map_err(CherryPickSingleError::LoadObject)?;
                validate_index_paths(&idx)?;
                idx
            }
            None => Index::new(),
        };
        if unborn_ff {
            if !current_index.tracked_files().is_empty() {
                return Err(CherryPickSingleError::UnbornFfStaged);
            }
        } else if index_differs_from_tree(&current_index, &head_index) {
            return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
        }
        guard_cherry_pick_indexes(&[&current_index, &target_index, &head_index]).await?;
        let workdir = util::working_dir();
        let root = open_pinned_worktree_root(&workdir, &util::storage_path(), symlinks_enabled)?;
        let delta = CherryPickWorktreeDelta::compute(&current_index, &target_index, &[])?;
        ensure_no_untracked_overwrite(&root, &current_index, &target_index, &delta)?;
        ensure_no_dirty_ff_overwrite(&root, &head_index, &current_index, &target_index)?;
        // Serialize `[verify HEAD/reflog fence -> sequence row -> apply index+worktree ->
        // advance ref]` under the repository-wide `branch-attach.lock` shared with
        // `checkout`/`switch`/`worktree` (strictly outermost in lock order).
        let _branch_attach_lock =
            crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to acquire branch-attach lock: {e}"
                ))
            })?;
        verify_head_and_reflog_fence_unchanged(
            &expected_head,
            head_commit.as_ref(),
            &expected_head_reflog_fence,
        )
        .await?;
        // HF-31 X2: fast-forward moves HEAD outside the sequence row's
        // transaction, so first persist the row naming this commit with the
        // `ff_landing` marker (and Redb `pending_advance`) BEFORE mutating
        // index/worktree. If `sequencer::save` fails, neither index nor
        // worktree was touched. Across `fast_forward_head`, hold a
        // `WorktreeIndexRollbackGuard` so any CAS conflict or storage error
        // restores BOTH worktree and index AND strips the landing/pending
        // sequence markers.
        let clean_pre_row = if let Some(mut row) = advance.landing_row(commit_id) {
            let prev_row = match sequencer::load()
                .await
                .map_err(CherryPickSingleError::SaveFailed)?
            {
                Some(state) if state.kind == SequenceKind::CherryPick => Some(state),
                _ => None,
            };
            if matches!(
                crate::storage::runtime::detect_current_repo_backend(),
                Ok(crate::storage::StorageBackendKind::Redb)
            ) && let Some(pending) = advance.to_pending_advance(commit_id)
            {
                row.payload = opts_json_with_pending_advance(&row.payload, &pending)
                    .map_err(CherryPickSingleError::SaveFailed)?;
            }
            sequencer::save(&row)
                .await
                .map_err(CherryPickSingleError::SaveFailed)?;
            Some(prev_row)
        } else {
            None
        };
        let mut rollback_guard = match apply_index_and_worktree_with_rollback_guard_verified(
            &root,
            &current_index,
            loaded_index_sha256,
            &target_index,
            &index_file,
            &delta,
            &[],
            || ensure_no_dirty_ff_overwrite(&root, &head_index, &current_index, &target_index),
        ) {
            Ok(guard) => guard,
            Err(err) => {
                restore_pre_ff_sequence_row(clean_pre_row).await;
                return Err(err);
            }
        };
        let published_index_sha256 = rollback_guard.published_index_sha256;
        if let Err(err) = fast_forward_head(
            &expected_head,
            head_commit.as_ref(),
            commit_id,
            &commit_to_pick.message,
            &expected_head_reflog_fence,
            Some((&index_file, Some(published_index_sha256))),
        )
        .await
        {
            restore_pre_ff_sequence_row(clean_pre_row).await;
            return Err(rollback_guard.rollback(err));
        }
        // HEAD has now landed at `commit_id`; commit the index/worktree changes
        // and release `branch-attach.lock` before running post-ref failpoints
        // or advancing the sequence row.
        rollback_guard.disarm();
        drop(_branch_attach_lock);
        redb_after_ref_before_sequencer_failpoint()?;
        after_head_move_failpoint()?;
        advance
            .apply_without_head_move()
            .await
            .map_err(CherryPickSingleError::SaveFailed)?;
        return Ok(PickOutcome::Committed(*commit_id));
    }

    if args.mainline == Some(0) {
        return Err(CherryPickSingleError::InvalidMainline(
            "option 'mainline' expects a number greater than zero".to_string(),
        ));
    }

    // Resolve the diff base parent, honoring `-m <n>` per Git >= 2.21:
    // root commits always diff against the empty tree, single-parent commits
    // accept `-m 1` (rejecting `m > 1` with "does not have parent"), and merge
    // commits require `1 <= m <= parent_count`.
    let base_parent: Option<ObjectHash> = match (parent_count, args.mainline) {
        (0, _) => None,
        (1, None) | (1, Some(1)) => Some(commit_to_pick.parent_commit_ids[0]),
        (1, Some(m)) => {
            return Err(CherryPickSingleError::InvalidMainline(format!(
                "commit {short} does not have parent {m}"
            )));
        }
        (_, None) => return Err(CherryPickSingleError::MergeCommitUnsupported),
        (n, Some(m)) => {
            if m > n {
                return Err(CherryPickSingleError::InvalidMainline(format!(
                    "commit {short} does not have parent {m}"
                )));
            }
            Some(commit_to_pick.parent_commit_ids[m - 1])
        }
    };

    let parent_tree = match base_parent {
        None => {
            let empty_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
            Tree::from_bytes(&[], empty_id).map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to create empty tree for root commit: {e}",
                ))
            })?
        }
        Some(parent_id) => {
            let parent_commit: Commit = load_object(&parent_id).map_err(|e| {
                CherryPickSingleError::LoadObject(format!("failed to load parent commit: {e}"))
            })?;
            load_object(&parent_commit.tree_id).map_err(|e| {
                CherryPickSingleError::LoadObject(format!("failed to load parent tree: {e}"))
            })?
        }
    };

    let their_tree: Tree = load_object(&commit_to_pick.tree_id).map_err(|e| {
        CherryPickSingleError::LoadObject(format!("failed to load commit tree: {e}"))
    })?;

    // (A) "Empty" class 1: the picked commit's own change set is empty (its tree
    // equals its parent tree). Git blocks this unless `--allow-empty`. Checked
    // before any index/worktree mutation so a blocked pick leaves state intact.
    let originally_empty = commit_to_pick.tree_id == parent_tree.id;
    if originally_empty && !args.allow_empty {
        return Err(CherryPickSingleError::EmptyCommit(commit_id.to_string()));
    }

    let index_file = path::index();
    let (current_index, mut index, loaded_index_sha256) =
        load_index_pair_with_baseline_sha256(&index_file).map_err(|e| {
            CherryPickSingleError::LoadObject(format!("failed to load current index: {e}"))
        })?;
    // Validate every path across base, ours, and theirs BEFORE any mutation.
    validate_index_paths(&current_index)?;
    let base_entries = flatten_validated_tree(&parent_tree)?;
    let their_entries = flatten_validated_tree(&their_tree)?;
    // ── Three-way apply: base = parent tree, ours = current index stage 0,
    // theirs = picked commit tree. A path whose ours-side still matches base
    // fast-forwards to theirs; a path where both sides agree is a no-op; a path
    // that diverged on both sides becomes a stage 1/2/3 conflict. ──
    let ours_items: HashMap<PathBuf, ObjectHash> = current_index
        .tracked_files()
        .into_iter()
        .filter_map(|p| {
            let key = p.to_str()?;
            current_index.get_hash(key, 0).map(|h| (p.clone(), h))
        })
        .collect();

    // ADR-MG-01 fail-closed gate, shared with `merge` and `rebase`: a submodule
    // pointer that diverged between the parent, the picked commit and the index
    // stops the pick before anything is written. Pointers all three sides agree
    // on need no action — the pick only rewrites paths it changes, so the
    // existing index entry is carried through untouched.
    let parent_gitlinks = merge::tree_gitlink_entries(&parent_tree)?;
    let their_gitlinks = merge::tree_gitlink_entries(&their_tree)?;
    merge::ensure_gitlinks_not_arbitrated(
        "cherry-pick",
        &parent_gitlinks,
        &merge::index_gitlink_entries(&current_index),
        &their_gitlinks,
    )
    .map_err(|refusal| CherryPickSingleError::GitlinkUnsupported(refusal.to_string()))?;

    let (their_items, their_index_modes) = mergeable_entries_and_modes(&their_entries);
    let (base_items, base_index_modes) = mergeable_entries_and_modes(&base_entries);
    let changes = diff_tree_maps(&their_items, &base_items);
    let needs_content_driver = changes.iter().any(|(path, their_hash, base_hash)| {
        let ours_hash = ours_items.get(path).copied();
        ours_hash != *base_hash
            && ours_hash != *their_hash
            && (ours_hash.is_some() || their_hash.is_some())
    });
    let default_driver = if needs_content_driver {
        merge::read_merge_default_driver()
            .await
            .map_err(CherryPickSingleError::MergeDriverConfigRead)?
    } else {
        None
    };
    let (preflighted_conflict_style, mut deferred_conflict_style_error) = if needs_content_driver {
        match merge::conflict_style_from_config().await {
            Ok(style) => (Some(style), None),
            Err(error) => (Some(merge::ConflictStyle::Merge), Some(error)),
        }
    } else {
        (None, None)
    };

    let mut conflicts: Vec<ConflictEntry> = Vec::new();
    for (path, their_hash, base_hash) in changes {
        let ours_hash = ours_items.get(&path).cloned();
        if ours_hash == base_hash {
            match their_hash {
                Some(th) => update_index_entry(
                    &mut index,
                    &path,
                    th,
                    their_index_modes.get(&path).copied().unwrap_or(0o100644),
                )?,
                None => {
                    index.remove(path_to_utf8(&path)?, 0);
                }
            }
        } else if ours_hash == their_hash {
            // Both sides already converged on the same content — nothing to do.
        } else if let (Some(ours_hash), Some(their_hash)) = (ours_hash, their_hash) {
            let driver = merge::builtin_merge_driver_for_path(&path, default_driver.as_deref());
            // Preserve the pre-driver add/add behavior for the implicit text
            // fallback (MG-08 G15). An explicitly selected binary/union driver
            // still owns the base-less content merge below.
            if base_hash.is_none() && driver == merge::BuiltinMergeDriver::Text {
                if let Some(favor) = args.strategy_option.last().copied() {
                    apply_favored_pick_resolution(
                        &mut index,
                        &path,
                        base_hash,
                        Some(ours_hash),
                        Some(their_hash),
                        favor,
                        (
                            current_index_mode(&current_index, &path),
                            their_index_modes.get(&path).copied().unwrap_or(0o100644),
                        ),
                    )?;
                } else {
                    index.remove(path_to_utf8(&path)?, 0);
                    add_stage_entry(
                        &mut index,
                        &path,
                        ours_hash,
                        2,
                        current_index_mode(&current_index, &path),
                    )?;
                    add_stage_entry(
                        &mut index,
                        &path,
                        their_hash,
                        3,
                        their_index_modes.get(&path).copied().unwrap_or(0o100644),
                    )?;
                    conflicts.push((path, Some(ours_hash), Some(their_hash), None, driver));
                }
                continue;
            }
            let base_data = match base_hash {
                Some(base_hash) => {
                    let base: Blob = load_object(&base_hash)
                        .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
                    base.data
                }
                None => Vec::new(),
            };
            let ours: Blob = load_object(&ours_hash)
                .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
            let theirs: Blob = load_object(&their_hash)
                .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
            match merge::merge_bytes_with_refined_driver(
                driver,
                &base_data,
                &ours.data,
                &theirs.data,
                args.strategy_option.last().copied(),
                preflighted_conflict_style.unwrap_or(merge::ConflictStyle::Merge),
                0,
            )
            .map_err(CherryPickSingleError::SaveFailed)?
            {
                merge::BuiltinMergeOutcome::Clean(bytes) => {
                    let blob = Blob::from_content_bytes(bytes);
                    save_object(&blob, &blob.id).map_err(|error| {
                        CherryPickSingleError::SaveFailed(format!(
                            "failed to save merged cherry-pick result for '{}': {error}",
                            path.display()
                        ))
                    })?;
                    let mode = merged_entry_mode(
                        current_index_mode(&current_index, &path),
                        base_index_modes.get(&path).copied(),
                        their_index_modes.get(&path).copied(),
                    );
                    update_index_entry(&mut index, &path, blob.id, mode)?;
                }
                merge::BuiltinMergeOutcome::Conflict(_) => {
                    index.remove(path_to_utf8(&path)?, 0);
                    if let Some(base_hash) = base_hash {
                        add_stage_entry(
                            &mut index,
                            &path,
                            base_hash,
                            1,
                            base_index_modes.get(&path).copied().unwrap_or(0o100644),
                        )?;
                    }
                    add_stage_entry(
                        &mut index,
                        &path,
                        ours_hash,
                        2,
                        current_index_mode(&current_index, &path),
                    )?;
                    add_stage_entry(
                        &mut index,
                        &path,
                        their_hash,
                        3,
                        their_index_modes.get(&path).copied().unwrap_or(0o100644),
                    )?;
                    conflicts.push((path, Some(ours_hash), Some(their_hash), base_hash, driver));
                }
            }
        } else if let Some(favor) = args.strategy_option.last().copied() {
            apply_favored_pick_resolution(
                &mut index,
                &path,
                base_hash,
                ours_hash,
                their_hash,
                favor,
                (
                    current_index_mode(&current_index, &path),
                    their_index_modes.get(&path).copied().unwrap_or(0o100644),
                ),
            )?;
        } else {
            let driver = merge::builtin_merge_driver_for_path(&path, default_driver.as_deref());
            index.remove(path_to_utf8(&path)?, 0);
            if let Some(b) = base_hash {
                add_stage_entry(
                    &mut index,
                    &path,
                    b,
                    1,
                    base_index_modes.get(&path).copied().unwrap_or(0o100644),
                )?;
            }
            if let Some(o) = ours_hash {
                add_stage_entry(
                    &mut index,
                    &path,
                    o,
                    2,
                    current_index_mode(&current_index, &path),
                )?;
            }
            if let Some(t) = their_hash {
                add_stage_entry(
                    &mut index,
                    &path,
                    t,
                    3,
                    their_index_modes.get(&path).copied().unwrap_or(0o100644),
                )?;
            }
            conflicts.push((path, ours_hash, their_hash, base_hash, driver));
        }
    }

    if !conflicts.is_empty() {
        // Honor the shared merge/diff3/zdiff3 renderer. A bad setting was
        // deferred while deciding whether a real conflict existed; surface it
        // now, before the conflicted index or worktree is written.
        if let Some(error) = deferred_conflict_style_error.take() {
            return Err(match error {
                super::merge::ConflictStyleError::Invalid(value) => {
                    CherryPickSingleError::InvalidConflictStyle(value)
                }
                super::merge::ConflictStyleError::Read(detail) => {
                    CherryPickSingleError::ConflictStyleRead(detail)
                }
            });
        }
        let conflict_style =
            match preflighted_conflict_style {
                Some(style) => style,
                None => super::merge::conflict_style_from_config()
                    .await
                    .map_err(|error| match error {
                        super::merge::ConflictStyleError::Invalid(value) => {
                            CherryPickSingleError::InvalidConflictStyle(value)
                        }
                        super::merge::ConflictStyleError::Read(detail) => {
                            CherryPickSingleError::ConflictStyleRead(detail)
                        }
                    })?,
            };
        validate_index_paths(&index)?;
        guard_cherry_pick_indexes(&[&current_index, &index]).await?;
        let conflict_paths: Vec<PathBuf> = conflicts
            .iter()
            .map(|(path, _, _, _, _)| {
                validate_safe_worktree_path(path)?;
                Ok(path.clone())
            })
            .collect::<Result<Vec<_>, CherryPickSingleError>>()?;
        let workdir = util::working_dir();
        let root = open_pinned_worktree_root(&workdir, &util::storage_path(), symlinks_enabled)?;
        let delta = CherryPickWorktreeDelta::compute(&current_index, &index, &conflict_paths)?;
        ensure_no_untracked_overwrite(&root, &current_index, &index, &delta)?;
        ensure_no_dirty_tracked_overwrite(&current_index, &delta)?;
        let labels =
            super::merge::GitConflictLabels::for_cherry_pick(commit_id, &commit_to_pick.message);
        // Pre-render every conflict-marker payload in memory before mutating
        // the on-disk index or worktree, so blob/merge-driver failures bail out
        // cleanly with zero on-disk mutation.
        let mut rendered_conflicts = Vec::with_capacity(conflicts.len());
        for (path, ours_hash, their_hash, base_hash, driver) in &conflicts {
            rendered_conflicts.push(render_conflict_markers_file(
                &index,
                path,
                ours_hash,
                their_hash,
                base_hash,
                &labels,
                conflict_style,
                *driver,
            )?);
        }
        // Publish the conflicted index, sync cleanly-applied stage-0 paths, and
        // overlay conflict markers under `branch-attach.lock`; on any I/O failure
        // roll back both worktree and index so no unrecorded unmerged stages remain.
        {
            let _branch_attach_lock =
                crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to acquire branch-attach lock: {e}"
                    ))
                })?;
            verify_head_and_reflog_fence_unchanged(
                &expected_head,
                head_commit.as_ref(),
                &expected_head_reflog_fence,
            )
            .await?;
            publish_index_and_apply_worktree_verified(
                &root,
                &current_index,
                loaded_index_sha256,
                &index,
                &index_file,
                &delta,
                &rendered_conflicts,
                || ensure_no_dirty_tracked_overwrite(&current_index, &delta),
            )?;
        }
        // rerere: record the preimage of each just-written conflict and replay a
        // previously recorded resolution if one matches. A no-op unless
        // `rerere.enabled` is set, so default cherry-pick behaviour is unchanged.
        if let Err(error) =
            crate::command::rerere::auto_update(rerere_autoupdate_override(args)).await
        {
            tracing::warn!("rerere auto-update after cherry-pick conflict failed: {error}");
        }
        let mut paths: Vec<String> = conflicts
            .iter()
            .map(|(path, _, _, _, _)| path.display().to_string())
            .collect();
        paths.sort();
        return Err(CherryPickSingleError::Conflicted(paths));
    }

    // Validate every path in the candidate index before building tree or touching worktree.
    validate_index_paths(&index)?;
    guard_cherry_pick_indexes(&[&current_index, &index]).await?;

    // Build the candidate tree first (saves tree objects, but does NOT touch the
    // on-disk index or worktree yet) so the "redundant after replay" check can
    // bail out before mutating any state.
    let tree_id = create_tree_from_index(&index)?;

    if args.no_commit {
        let workdir = util::working_dir();
        let root = open_pinned_worktree_root(&workdir, &util::storage_path(), symlinks_enabled)?;
        let delta = CherryPickWorktreeDelta::compute(&current_index, &index, &[])?;
        ensure_no_untracked_overwrite(&root, &current_index, &index, &delta)?;
        ensure_no_dirty_tracked_overwrite(&current_index, &delta)?;
        let _branch_attach_lock =
            crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to acquire branch-attach lock: {e}"
                ))
            })?;
        verify_head_and_reflog_fence_unchanged(
            &expected_head,
            head_commit.as_ref(),
            &expected_head_reflog_fence,
        )
        .await?;
        publish_index_and_apply_worktree_verified(
            &root,
            &current_index,
            loaded_index_sha256,
            &index,
            &index_file,
            &delta,
            &[],
            || ensure_no_dirty_tracked_overwrite(&current_index, &delta),
        )?;
        return Ok(PickOutcome::Staged);
    }

    let current_head = head_commit;

    // (B) "Empty" class 2: the replayed change is redundant against the current
    // HEAD (resulting tree is identical, or matches the canonical empty tree
    // when HEAD is unborn). Git's `--empty=<mode>` decides: `stop` (default)
    // halts, `drop` skips the commit, `keep` records the empty commit.
    // An originally-empty commit that reached here has already passed `--allow-empty`,
    // so it is committed regardless (its emptiness is intentional, not redundant).
    let head_tree_id = match current_head {
        Some(oid) => {
            let head_commit: Commit = load_object(&oid).map_err(|e| {
                CherryPickSingleError::LoadObject(format!(
                    "failed to load current HEAD commit: {e}"
                ))
            })?;
            head_commit.tree_id
        }
        None => ObjectHash::from_type_and_data(ObjectType::Tree, &[]),
    };
    if tree_id == head_tree_id && !originally_empty {
        match effective_empty_mode(args) {
            EmptyMode::Stop => {
                return Err(CherryPickSingleError::RedundantCommit(
                    commit_id.to_string(),
                ));
            }
            EmptyMode::Drop => {
                // Skip without touching the index/worktree or advancing HEAD. Take
                // the subject from the de-signed message so a signed commit reports
                // its real first line, not the `gpgsig` header.
                let (clean_msg, _) = crate::common_utils::parse_commit_msg(&commit_to_pick.message);
                let subject = clean_msg.lines().next().unwrap_or("").to_string();
                return Ok(PickOutcome::Dropped(subject));
            }
            // `keep`: fall through and commit the (empty) commit.
            EmptyMode::Keep => {}
        }
    }

    let workdir = util::working_dir();
    let root = open_pinned_worktree_root(&workdir, &util::storage_path(), symlinks_enabled)?;
    let delta = CherryPickWorktreeDelta::compute(&current_index, &index, &[])?;
    ensure_no_untracked_overwrite(&root, &current_index, &index, &delta)?;
    ensure_no_dirty_tracked_overwrite(&current_index, &delta)?;
    // Prepare the commit message (including any interactive `$EDITOR` session)
    // BEFORE acquiring `branch-attach.lock` or mutating the index/worktree so
    // locks are never held across `$EDITOR`.
    let prepared_message =
        prepare_cherry_pick_commit_message(&commit_to_pick, args, output).await?;

    let _branch_attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
        CherryPickSingleError::SaveFailed(format!("failed to acquire branch-attach lock: {e}"))
    })?;
    verify_head_and_reflog_fence_unchanged(
        &expected_head,
        current_head.as_ref(),
        &expected_head_reflog_fence,
    )
    .await?;

    let mut rollback_guard = apply_index_and_worktree_with_rollback_guard_verified(
        &root,
        &current_index,
        loaded_index_sha256,
        &index,
        &index_file,
        &delta,
        &[],
        || ensure_no_dirty_tracked_overwrite(&current_index, &delta),
    )?;
    let published_index_sha256 = rollback_guard.published_index_sha256;

    let commit_result = create_cherry_pick_commit_prepared(
        &commit_to_pick,
        prepared_message,
        &expected_head,
        current_head.as_ref(),
        tree_id,
        args,
        signing_resolved,
        advance,
        &expected_head_reflog_fence,
        Some((&index_file, Some(published_index_sha256))),
        Some(&mut rollback_guard),
    )
    .await;
    let cherry_pick_commit_id = match commit_result {
        Ok(id) => {
            rollback_guard.disarm();
            drop(_branch_attach_lock);
            id
        }
        Err(err) => return Err(rollback_guard.rollback(err)),
    };
    Ok(PickOutcome::Committed(cherry_pick_commit_id))
}

/// Resolve the Signed-off-by identity from the configured `user.name`/`user.email`
/// (falling back to the same defaults `libra commit` uses).
async fn resolve_signoff_identity() -> (String, String) {
    let (_, committer) = util::create_signatures().await;
    (committer.name, committer.email)
}

/// Assemble the cherry-pick commit message, honoring `-x` (append source line),
/// `-s` (Signed-off-by trailer, in that order), and `-e` (interactive edit).
async fn build_cherry_pick_message(
    original_commit: &Commit,
    args: &CherryPickArgs,
    output: &OutputConfig,
) -> Result<String, CherryPickSingleError> {
    // Resolve the editor up front: `-e` only opens one on an interactive TTY,
    // never in machine/JSON mode, and only if one is configured. Whether it
    // actually opens governs the `default`/`scissors` cleanup fallback.
    let editor = if args.edit && !output.is_json() && std::io::stdin().is_terminal() {
        crate::command::editor::resolve_editor().await
    } else {
        None
    };

    // Resolve `--cleanup=<mode>` to its effective mode (validated up front, so an
    // unparseable value cannot reach here). `default`/`scissors` fall back to
    // `whitespace` when no editor opens — matching Git's "if the message is to be
    // edited" clause and `libra commit`.
    let effective_cleanup = args
        .cleanup
        .as_deref()
        .and_then(parse_cleanup_mode)
        .map(|mode| {
            if editor.is_some() {
                mode
            } else {
                match mode {
                    CleanupMode::Default | CleanupMode::Scissors => CleanupMode::Whitespace,
                    other => other,
                }
            }
        });

    let (body, _) = parse_commit_msg(&original_commit.message);
    let body = body.trim_end_matches('\n');

    if let Some(mode) = effective_cleanup {
        // `--cleanup` path: clean the BODY (and, after `-e`, the edited buffer),
        // THEN append the generated trailers — so cleanup applies to everything
        // the user can change while never collapsing the trailer separator.
        let mut message = cleanup_commit_message(body, mode);
        if let Some(editor) = editor {
            let edited = edit_cherry_pick_message(&message, &editor).await?;
            message = cleanup_commit_message(&edited, mode);
        }
        append_cherry_pick_trailers(&mut message, original_commit, args).await;
        Ok(message)
    } else if args.append_source {
        // PLM-07 (`TC-0530` / `t3511#21`): `-x` applies whitespace cleanup
        // before appending `(cherry picked from commit ...)` so trailing spaces
        // and repeated blank lines are normalized to match Git.
        let mut message = cleanup_commit_message(body, CleanupMode::Whitespace);
        append_cherry_pick_trailers(&mut message, original_commit, args).await;
        if let Some(editor) = editor {
            message = edit_cherry_pick_message(&message, &editor).await?;
        }
        Ok(message)
    } else {
        // Default path: trim trailing newlines → trailers → optional `-e` edit.
        let mut message = body.trim().to_string();
        append_cherry_pick_trailers(&mut message, original_commit, args).await;
        if let Some(editor) = editor {
            message = edit_cherry_pick_message(&message, &editor).await?;
        }
        Ok(message)
    }
}

/// Whether `line` is a Git trailer line (RFC-style `Token: value` or
/// `(cherry picked from commit ...)` per `t3511` / Git `trailer.c`).
fn is_cherry_pick_trailer_line(line: &str) -> bool {
    if line.starts_with("(cherry picked from commit ") {
        return true;
    }
    let Some((token, _)) = line.split_once(':') else {
        return false;
    };
    !token.is_empty()
        && token
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether `message` ends with a conforming trailer/footer paragraph (preceded
/// by at least one blank line, containing trailer lines and treating
/// `(cherry picked from commit ...)` as part of the footer per `t3511`).
fn has_conforming_footer(message: &str) -> bool {
    let trimmed = message.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return false;
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    // Locate the start of the last non-empty paragraph (must follow a blank line).
    let Some(last_blank_idx) = lines.iter().rposition(|line| line.trim().is_empty()) else {
        return false;
    };
    let footer_lines = &lines[last_blank_idx + 1..];
    if footer_lines.is_empty() {
        return false;
    }
    // Must have at least one non-empty line before the blank line (a subject).
    if !lines[..last_blank_idx]
        .iter()
        .any(|line| !line.trim().is_empty())
    {
        return false;
    }

    let mut trailer_count = 0usize;
    let mut non_trailer_count = 0usize;
    let mut has_git_trailer = false;
    let mut in_trailer = false;
    for line in footer_lines {
        if is_cherry_pick_trailer_line(line) {
            trailer_count += 1;
            in_trailer = true;
            if line.starts_with("Signed-off-by:") || line.starts_with("(cherry picked from commit ")
            {
                has_git_trailer = true;
            }
        } else if in_trailer && (line.starts_with(' ') || line.starts_with('\t')) {
            trailer_count += 1;
        } else {
            non_trailer_count += 1;
            in_trailer = false;
        }
    }
    trailer_count > 0
        && (non_trailer_count == 0 || (has_git_trailer && trailer_count * 3 >= non_trailer_count))
}

fn append_trailer_line(message: &mut String, line: &str) {
    while message.ends_with('\n') {
        message.pop();
    }
    if message.is_empty() {
        message.push_str(line);
        return;
    }
    if has_conforming_footer(message) {
        message.push('\n');
    } else {
        message.push_str("\n\n");
    }
    message.push_str(line);
}

/// Append the cherry-pick trailer block to `message`: the `-x`
/// `(cherry picked from commit …)` line first, then the `-s` `Signed-off-by`
/// line, matching Git's `t3511-cherry-pick-x.sh` footer and duplicate rules.
async fn append_cherry_pick_trailers(
    message: &mut String,
    original_commit: &Commit,
    args: &CherryPickArgs,
) {
    if args.append_source {
        let line = format!("(cherry picked from commit {})", original_commit.id);
        let already_last = message
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| l == line);
        if !already_last {
            append_trailer_line(message, &line);
        }
    }
    if args.signoff {
        let (name, email) = resolve_signoff_identity().await;
        let line = format!("Signed-off-by: {name} <{email}>");
        // Git only suppresses `-s` when the trailing non-empty line is already
        // an identical `Signed-off-by:` trailer (`TC-0492..0495`).
        let already_last_sob = message
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| l == line);
        if !already_last_sob {
            append_trailer_line(message, &line);
        }
    }
}

/// Launch the resolved editor on a scratch message file via the shared editor
/// helper. A missing or failing editor aborts the cherry-pick instead of
/// silently committing the unedited message.
async fn edit_cherry_pick_message(
    message: &str,
    editor: &str,
) -> Result<String, CherryPickSingleError> {
    // Part C §C.4.3: the editor buffer is transient per-worktree scratch, so it
    // lives in THIS worktree's gitdir. On shared storage two worktrees editing a
    // message concurrently would truncate each other's buffer. Unchanged for the
    // main worktree, where local and common storage are the same directory.
    let path = util::request_worktree_gitdir()
        .map(|gitdir| gitdir.join("CHERRY_PICK_MSG"))
        .map_err(|error| CherryPickSingleError::SaveFailed(error.to_string()))?;
    crate::command::editor::edit_message(&path, message, editor, true)
        .await
        .map_err(|e| CherryPickSingleError::SaveFailed(e.to_string()))
}

async fn prepare_cherry_pick_commit_message(
    original_commit: &Commit,
    args: &CherryPickArgs,
    output: &OutputConfig,
) -> Result<String, CherryPickSingleError> {
    let mut message = build_cherry_pick_message(original_commit, args, output).await?;
    // Git stores a commit message with its trailing newline; the shared message
    // builder trims it, so restore it here to keep cherry-pick objects
    // byte-identical to Git's (same tree/parent/identity => same OID).
    if !message.ends_with('\n') {
        message.push('\n');
    }

    if message.trim().is_empty() && !args.allow_empty_message {
        return Err(CherryPickSingleError::EmptyMessage(
            original_commit.id.to_string(),
        ));
    }

    Ok(message)
}

#[allow(clippy::too_many_arguments)]
async fn create_cherry_pick_commit_prepared(
    original_commit: &Commit,
    message: String,
    expected_head: &Head,
    parent_id: Option<&ObjectHash>,
    tree_id: ObjectHash,
    args: &CherryPickArgs,
    signing_resolved: Option<bool>,
    advance: &SequenceAdvance,
    expected_head_reflog_fence: &HeadReflogFence,
    expected_index_sha256: Option<(&Path, Option<[u8; 32]>)>,
    rollback_guard: Option<&mut WorktreeIndexRollbackGuard<'_>>,
) -> Result<ObjectHash, CherryPickSingleError> {
    let parents: Vec<ObjectHash> = parent_id.copied().into_iter().collect();
    let author = original_commit.author.clone();
    let (committer, _identity) = create_committer_signature()
        .await
        .map_err(|e| CherryPickSingleError::SaveFailed(e.to_string()))?;
    let map_sign_err = |error: crate::command::commit::CommitError| match error {
        crate::command::commit::CommitError::HistoryConfig(err) => {
            CherryPickSingleError::HistoryConfig(err)
        }
        other => CherryPickSingleError::CommitSigning(other.to_string()),
    };
    let should_sign = match signing_resolved {
        Some(resolved) => Some(resolved),
        None => {
            if args.gpg_sign {
                Some(true)
            } else if args.no_gpg_sign {
                Some(false)
            } else {
                match crate::command::history_config::commit_signing_policy(false)
                    .await
                    .map_err(CherryPickSingleError::HistoryConfig)?
                {
                    crate::command::history_config::CommitSigningPolicy::Force => Some(true),
                    crate::command::history_config::CommitSigningPolicy::Disable => Some(false),
                    crate::command::history_config::CommitSigningPolicy::InheritVault => None,
                }
            }
        }
    };
    let gpgsig = match should_sign {
        Some(false) => None,
        Some(true) => {
            let sig = crate::command::commit::vault_sign_commit(
                &tree_id, &parents, &author, &committer, &message, true,
            )
            .await
            .map_err(map_sign_err)?;
            match sig {
                Some(sig) => Some(sig),
                None => {
                    return Err(CherryPickSingleError::CommitSigning(
                        "vault signing enabled but no unseal key found".to_string(),
                    ));
                }
            }
        }
        None => crate::command::commit::vault_sign_commit(
            &tree_id, &parents, &author, &committer, &message, false,
        )
        .await
        .map_err(map_sign_err)?,
    };
    let commit = Commit::new(
        author,
        committer,
        tree_id,
        parents,
        &format_commit_msg(&message, gpgsig.as_deref()),
    );

    save_object(&commit, &commit.id)
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to save commit: {e}")))?;
    record_current_repo_commit_revision_for_active_operation(
        commit.id.to_string(),
        Some((original_commit.id.to_string(), RelationKind::CherryPick)),
    )
    .await
    .map_err(|error| CherryPickSingleError::SaveFailed(error.to_string()))?;

    let action = ReflogAction::CherryPick {
        source_message: original_commit.message.clone(),
    };
    let context = ReflogContext {
        old_oid: parent_id.map_or_else(
            || ObjectHash::zero_str(git_internal::hash::get_hash_kind()),
            ObjectHash::to_string,
        ),
        new_oid: commit.id.to_string(),
        action,
    };

    race_before_ref_update_failpoint().await;

    let advance = advance.clone();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to detect backend: {e}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::RefBatchCasOutcome;

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!("failed to open git store: {e}"))
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!("failed to open config store: {e}"))
                })?;
            let commit_oid_str = commit.id.to_string();
            let cas_ops = build_redb_head_advance_cas_ops(
                &*cfg_store,
                expected_head,
                parent_id,
                &commit_oid_str,
                &context,
            )
            .await?;
            // Durable two-phase intent: persist `pending_advance` into the
            // active sequencer row BEFORE advancing the ref in `git.redb`, so
            // any crash or write failure between `update_refs_cas_batch_atomic`
            // and the subsequent `sequencer::save`/`clear` reconciles
            // deterministically on the next load.
            let clean_pre_state = if let Some(pending) = advance.to_pending_advance(&commit.id) {
                let mut pre_state = match sequencer::load()
                    .await
                    .map_err(CherryPickSingleError::SaveFailed)?
                {
                    Some(state) if state.kind == SequenceKind::CherryPick => state,
                    _ => advance
                        .pre_advance_row(&original_commit.id)
                        .ok_or_else(|| {
                            CherryPickSingleError::SaveFailed(
                                "missing cherry-pick sequence state before Redb ref advance"
                                    .to_string(),
                            )
                        })?,
                };
                let clean = pre_state.clone();
                pre_state.payload = opts_json_with_pending_advance(&pre_state.payload, &pending)
                    .map_err(CherryPickSingleError::SaveFailed)?;
                sequencer::save(&pre_state)
                    .await
                    .map_err(CherryPickSingleError::SaveFailed)?;
                Some(clean)
            } else {
                None
            };
            let cas_result: Result<RefBatchCasOutcome, CherryPickSingleError> = async {
                before_ref_update_failpoint()?;
                verify_redb_head_reflog_fence(&*git_store, expected_head_reflog_fence).await?;
                let held_index_locks =
                    lock_and_verify_published_index_for_ref_update(expected_index_sha256)?;
                let res = git_store
                    .update_refs_cas_batch_atomic(&cas_ops)
                    .await
                    .map_err(|e| {
                        CherryPickSingleError::SaveFailed(format!(
                            "failed to update branch and reflog: {e}"
                        ))
                    });
                drop(held_index_locks);
                res
            }
            .await;
            match cas_result {
                Ok(RefBatchCasOutcome::Applied) => {
                    if let Some(guard) = rollback_guard {
                        guard.disarm();
                    }
                }
                Ok(RefBatchCasOutcome::CasConflict { index, actual }) => {
                    if let Some(clean) = &clean_pre_state {
                        let _ = sequencer::save(clean).await;
                    }
                    let msg = if index == 0 && matches!(expected_head, Head::Branch(_)) {
                        format!(
                            "concurrent modification while updating HEAD during cherry-pick (expected {expected_head:?}, found {actual:?})"
                        )
                    } else {
                        "concurrent modification while updating branch during cherry-pick"
                            .to_string()
                    };
                    return Err(CherryPickSingleError::SaveFailed(msg));
                }
                Err(err) => {
                    if let Some(clean) = &clean_pre_state {
                        let _ = sequencer::save(clean).await;
                    }
                    return Err(err);
                }
            }
            redb_after_ref_before_sequencer_failpoint()?;
            match &advance {
                SequenceAdvance::NoRow => {}
                SequenceAdvance::Save(next) => {
                    sequencer::save(next)
                        .await
                        .map_err(CherryPickSingleError::SaveFailed)?;
                }
                SequenceAdvance::Clear(_) => {
                    sequencer::clear(SequenceKind::CherryPick)
                        .await
                        .map_err(CherryPickSingleError::SaveFailed)?;
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            before_ref_update_failpoint()?;
            let held_index_locks =
                lock_and_verify_published_index_for_ref_update(expected_index_sha256)?;
            let expected_head_for_txn = expected_head.clone();
            let expected_old_for_txn = parent_id.copied();
            let expected_fence_for_txn = expected_head_reflog_fence.clone();
            let ref_update_res = with_reflog(
                context,
                move |txn| {
                    Box::pin(async move {
                        update_head(
                            txn,
                            &expected_head_for_txn,
                            expected_old_for_txn.as_ref(),
                            &expected_fence_for_txn,
                            &commit.id.to_string(),
                        )
                        .await?;
                        match &advance {
                            SequenceAdvance::NoRow => {}
                            SequenceAdvance::Save(next) => {
                                sequencer::save_with_conn(txn, next).await?
                            }
                            SequenceAdvance::Clear(_) => {
                                sequencer::clear_with_conn(txn, SequenceKind::CherryPick).await?
                            }
                        }
                        Ok(())
                    })
                },
                true,
            )
            .await
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to update branch and reflog: {e}"
                ))
            });
            drop(held_index_locks);
            ref_update_res?;
            if let Some(guard) = rollback_guard {
                guard.disarm();
            }
        }
    }
    after_head_move_failpoint()?;
    Ok(commit.id)
}

async fn guard_cherry_pick_indexes(indexes: &[&Index]) -> Result<(), CherryPickSingleError> {
    let workdir = util::working_dir();
    let mut names: Vec<String> = Vec::new();
    for index in indexes {
        for stage in 0u8..=3 {
            names.extend(
                index
                    .tracked_entries(stage)
                    .into_iter()
                    .map(|entry| entry.name.clone()),
            );
        }
    }
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &names)
        .await
        .map_err(|error| CherryPickSingleError::UnsafePath(error.to_string()))
}

fn is_literal_metadata_component(component: &str) -> bool {
    component.eq_ignore_ascii_case(".libra") || component.eq_ignore_ascii_case(".git")
}

/// Validate that `path` is a strictly relative, safe worktree path that cannot
/// escape the worktree root or target repository metadata (`.libra` / `.git`).
/// Full NTFS portability is enforced separately by `guard_cherry_pick_indexes`
/// through `guard_worktree_paths`.
fn validate_safe_worktree_path(path: &Path) -> Result<(), CherryPickSingleError> {
    #[cfg(unix)]
    let raw_bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let raw_bytes = path.as_os_str().as_encoded_bytes();

    if raw_bytes.is_empty() {
        return Err(CherryPickSingleError::UnsafePath(
            "empty worktree path".to_string(),
        ));
    }
    if raw_bytes.contains(&0) {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "'{}' contains a NUL byte",
            path.display()
        )));
    }
    if raw_bytes.starts_with(b"/") || raw_bytes.ends_with(b"/") {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "'{}' has leading or trailing slash",
            path.display()
        )));
    }
    #[cfg(windows)]
    if raw_bytes.contains(&b'\\') {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "'{}' contains a Windows backslash separator",
            path.display()
        )));
    }
    if path.is_absolute() {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "'{}' is an absolute path",
            path.display()
        )));
    }

    // Inspect raw `/`-separated segments so interior `.` or empty segments
    // (`a/./b`, `a//b`) that `Path::components()` normalizes away are still rejected.
    let mut raw_segments = 0usize;
    for seg in raw_bytes.split(|&b| b == b'/') {
        raw_segments += 1;
        if seg.is_empty() || seg == b"." || seg == b".." {
            return Err(CherryPickSingleError::UnsafePath(format!(
                "'{}' contains an unsafe path component",
                path.display()
            )));
        }
        if std::str::from_utf8(seg).is_ok_and(is_literal_metadata_component) {
            return Err(CherryPickSingleError::UnsafePath(format!(
                "'{}' targets repository metadata",
                path.display()
            )));
        }
    }
    if raw_segments == 0 {
        return Err(CherryPickSingleError::UnsafePath(
            "empty worktree path".to_string(),
        ));
    }

    // Also inspect `Path::components()` to reject platform prefixes
    // (`Component::Prefix` on Windows), `RootDir`, `CurDir`, and `ParentDir`.
    let mut component_count = 0usize;
    for component in path.components() {
        component_count += 1;
        match component {
            std::path::Component::Normal(name) => {
                #[cfg(unix)]
                let bytes = {
                    use std::os::unix::ffi::OsStrExt;
                    name.as_bytes()
                };
                #[cfg(not(unix))]
                let bytes = name.as_encoded_bytes();
                if bytes.is_empty()
                    || bytes == b"."
                    || bytes == b".."
                    || bytes.contains(&0)
                    || std::str::from_utf8(bytes).is_ok_and(is_literal_metadata_component)
                {
                    return Err(CherryPickSingleError::UnsafePath(format!(
                        "'{}' contains a forbidden component",
                        path.display()
                    )));
                }
                #[cfg(windows)]
                crate::utils::windows_fs::validate_component(name).map_err(|e| {
                    CherryPickSingleError::UnsafePath(format!(
                        "'{}' contains a Windows-invalid component: {e}",
                        path.display()
                    ))
                })?;
            }
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::CurDir
            | std::path::Component::ParentDir => {
                return Err(CherryPickSingleError::UnsafePath(format!(
                    "'{}' contains an unsafe path component",
                    path.display()
                )));
            }
        }
    }
    if component_count == 0 {
        return Err(CherryPickSingleError::UnsafePath(
            "empty worktree path".to_string(),
        ));
    }
    Ok(())
}

/// Validate a single tree entry name as one safe path component (no slashes).
fn validate_tree_entry_name(name: &str) -> Result<(), CherryPickSingleError> {
    if name.contains('/') {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "tree entry '{name}' contains path separator '/'"
        )));
    }
    #[cfg(windows)]
    if name.contains('\\') {
        return Err(CherryPickSingleError::UnsafePath(format!(
            "tree entry '{name}' contains path separator '\\'"
        )));
    }
    validate_safe_worktree_path(Path::new(name))
}

/// Join a validated relative prefix and one child name using `/`, the canonical
/// worktree-relative form used by index and tree paths on every platform.
#[cfg(windows)]
fn join_worktree_rel_path(prefix: &Path, name: &std::ffi::OsStr) -> PathBuf {
    if prefix.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        let mut joined = prefix.as_os_str().to_os_string();
        joined.push("/");
        joined.push(name);
        PathBuf::from(joined)
    }
}

/// Iteratively flatten `tree` to its leaf entries, validating EVERY tree entry
/// name and assembled relative path before returning.
fn flatten_validated_tree(
    tree: &Tree,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, CherryPickSingleError> {
    const MAX_TREE_DEPTH: usize = 4096;
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, Tree, usize)> = vec![(PathBuf::new(), tree.clone(), 0)];
    while let Some((prefix, current, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(CherryPickSingleError::UnsafePath(
                "tree nesting depth exceeds safety limit".to_string(),
            ));
        }
        for item in current.tree_items.iter().rev() {
            validate_tree_entry_name(&item.name)?;
            #[cfg(windows)]
            let rel_path = join_worktree_rel_path(&prefix, std::ffi::OsStr::new(&item.name));
            #[cfg(not(windows))]
            let rel_path = if prefix.as_os_str().is_empty() {
                PathBuf::from(&item.name)
            } else {
                prefix.join(&item.name)
            };
            validate_safe_worktree_path(&rel_path)?;
            if item.mode == TreeItemMode::Tree {
                let sub_tree: Tree = load_object(&item.id).map_err(|e| {
                    CherryPickSingleError::LoadObject(format!(
                        "failed to load subtree '{}' ({}): {e}",
                        rel_path.display(),
                        item.id
                    ))
                })?;
                stack.push((rel_path, sub_tree, depth + 1));
            } else {
                out.push((rel_path, item.id, item.mode));
            }
        }
    }
    Ok(out)
}

/// Validate every path present at any stage (0-3) in `index`.
fn validate_index_paths(index: &Index) -> Result<(), CherryPickSingleError> {
    for stage in 0..=3u8 {
        for entry in index.tracked_entries(stage) {
            validate_safe_worktree_path(Path::new(&entry.name))?;
        }
    }
    Ok(())
}

/// Split validated flat tree entries into non-gitlink hash and index-mode maps.
/// Gitlinks are excluded on purpose: the ADR-MG-01 guard has already decided
/// whether they are acceptable.
fn mergeable_entries_and_modes(
    entries: &[(PathBuf, ObjectHash, TreeItemMode)],
) -> (HashMap<PathBuf, ObjectHash>, HashMap<PathBuf, u32>) {
    let mut items = HashMap::with_capacity(entries.len());
    let mut modes = HashMap::with_capacity(entries.len());
    for (path, hash, mode) in entries {
        if *mode == TreeItemMode::Commit {
            continue;
        }
        items.insert(path.clone(), *hash);
        modes.insert(path.clone(), tree_mode_to_index_mode(*mode));
    }
    (items, modes)
}

/// Paths whose blob content differs between the picked commit and its parent.
///
/// Gitlinks are excluded on purpose: submodule content is never merged
/// (ADR-MG-01), and a diverged one is already refused by
/// [`merge::ensure_gitlinks_not_arbitrated`] before this runs, so anything left
/// here is a pointer all three sides agree on and needs no index change.
/// Each path that differs between two trees, with its object on each side.
type TreeDiffs = Vec<(PathBuf, Option<ObjectHash>, Option<ObjectHash>)>;

fn diff_tree_maps(
    their_items: &HashMap<PathBuf, ObjectHash>,
    base_items: &HashMap<PathBuf, ObjectHash>,
) -> TreeDiffs {
    let mut diffs = Vec::new();
    let all_paths: HashSet<_> = their_items.keys().chain(base_items.keys()).collect();

    for path in all_paths {
        let their_hash = their_items.get(path).copied();
        let base_hash = base_items.get(path).copied();
        if their_hash != base_hash {
            diffs.push((path.clone(), their_hash, base_hash));
        }
    }
    diffs
}

fn tree_mode_to_index_mode(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

/// Stage-0 mode currently recorded in the index, defaulting to a plain file.
fn current_index_mode(index: &Index, path: &Path) -> u32 {
    path.to_str()
        .and_then(|name| index.get(name, 0))
        .map(|entry| entry.mode)
        .unwrap_or(0o100644)
}

/// Git's `merge_mode` behaviour: a side that matches the base yields to the
/// other side's mode; otherwise ours wins.
fn merged_entry_mode(ours: u32, base: Option<u32>, theirs: Option<u32>) -> u32 {
    match (base, theirs) {
        (Some(base), Some(theirs)) if ours == base => theirs,
        (Some(base), Some(theirs)) if theirs == base => ours,
        _ => ours,
    }
}

/// Resolve a divergent cherry-pick path using the same hunk-level side
/// preference as merge. A true three-sided content conflict preserves clean
/// ranges; add/add and modify/delete conflicts select the requested whole side.
fn apply_favored_pick_resolution(
    index: &mut Index,
    path: &Path,
    base_hash: Option<ObjectHash>,
    ours_hash: Option<ObjectHash>,
    theirs_hash: Option<ObjectHash>,
    favor: MergeFavor,
    modes: (u32, u32),
) -> Result<(), CherryPickSingleError> {
    let selected_hash = match (base_hash, ours_hash, theirs_hash) {
        (Some(base_hash), Some(ours_hash), Some(theirs_hash)) => {
            let base: Blob = load_object(&base_hash)
                .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
            let ours: Blob = load_object(&ours_hash)
                .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
            let theirs: Blob = load_object(&theirs_hash)
                .map_err(|error| CherryPickSingleError::LoadObject(error.to_string()))?;
            let merged = merge::merge_bytes_with_favor(&base.data, &ours.data, &theirs.data, favor)
                .map_err(CherryPickSingleError::SaveFailed)?;
            let blob = Blob::from_content_bytes(merged);
            save_object(&blob, &blob.id).map_err(|error| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to save favored merge result for '{}': {error}",
                    path.display()
                ))
            })?;
            Some(blob.id)
        }
        _ => match favor {
            MergeFavor::Ours => ours_hash,
            MergeFavor::Theirs => theirs_hash,
        },
    };

    let selected_mode = match favor {
        MergeFavor::Ours => modes.0,
        MergeFavor::Theirs => modes.1,
    };
    let path_str = path_to_utf8(path)?;
    index.remove(path_str, 0);
    if let Some(hash) = selected_hash {
        update_index_entry(index, path, hash, selected_mode)?;
    }
    Ok(())
}

fn update_index_entry(
    index: &mut Index,
    path: &Path,
    hash: ObjectHash,
    mode: u32,
) -> Result<(), CherryPickSingleError> {
    let blob = git_internal::internal::object::blob::Blob::load(&hash)?;
    let mut entry = IndexEntry::new_from_blob(
        path_to_utf8(path)?.to_string(),
        hash,
        blob.data.len() as u32,
    );
    entry.mode = mode;
    index.add(entry);
    Ok(())
}

/// Add a conflict-stage (1=base / 2=ours / 3=theirs) index entry for `path`.
fn add_stage_entry(
    index: &mut Index,
    path: &Path,
    hash: ObjectHash,
    stage: u8,
    mode: u32,
) -> Result<(), CherryPickSingleError> {
    let blob = git_internal::internal::object::blob::Blob::load(&hash)?;
    let mut entry = IndexEntry::new_from_blob(
        path_to_utf8(path)?.to_string(),
        hash,
        blob.data.len() as u32,
    );
    entry.mode = mode;
    entry.flags.stage = stage;
    index.add(entry);
    Ok(())
}

struct RenderedConflictFile {
    path: PathBuf,
    content: Vec<u8>,
    executable: bool,
}

/// Exact set of worktree paths touched by a cherry-pick transition between
/// `current_index` and `new_index` (plus any conflicted paths). Unchanged
/// stage-0 entries are deliberately excluded so they are never snapshotted,
/// checked for unrelated local edits, or rewritten.
#[derive(Debug, Default)]
struct CherryPickWorktreeDelta {
    /// Tracked stage-0 paths removed by this pick (excluding gitlinks and conflicts).
    removed_paths: BTreeSet<PathBuf>,
    /// Stage-0 paths added or whose blob hash / mode changed (excluding gitlinks and conflicts).
    written_stage0_paths: BTreeSet<PathBuf>,
    /// Conflicted paths that will receive rendered conflict markers.
    conflict_paths: BTreeSet<PathBuf>,
    /// Union of `removed_paths ∪ written_stage0_paths ∪ conflict_paths`.
    affected_paths: BTreeSet<PathBuf>,
}

impl CherryPickWorktreeDelta {
    fn compute(
        current_index: &Index,
        new_index: &Index,
        conflict_paths: &[PathBuf],
    ) -> Result<Self, CherryPickSingleError> {
        let mut delta = Self::default();
        for path in conflict_paths {
            validate_safe_worktree_path(path)?;
            delta.conflict_paths.insert(path.clone());
            delta.affected_paths.insert(path.clone());
        }

        for entry in current_index.tracked_entries(0) {
            if is_submodule_index_mode(entry.mode) {
                continue;
            }
            let rel = PathBuf::from(&entry.name);
            validate_safe_worktree_path(&rel)?;
            if delta.conflict_paths.contains(&rel) {
                continue;
            }
            if new_index.get(&entry.name, 0).is_none() {
                delta.removed_paths.insert(rel.clone());
                delta.affected_paths.insert(rel);
            }
        }

        for entry in new_index.tracked_entries(0) {
            if is_submodule_index_mode(entry.mode) {
                continue;
            }
            let rel = PathBuf::from(&entry.name);
            validate_safe_worktree_path(&rel)?;
            if delta.conflict_paths.contains(&rel) {
                continue;
            }
            let unchanged = current_index
                .get(&entry.name, 0)
                .is_some_and(|cur| cur.hash == entry.hash && cur.mode == entry.mode);
            if !unchanged {
                delta.written_stage0_paths.insert(rel.clone());
                delta.affected_paths.insert(rel);
            }
        }

        Ok(delta)
    }
}

/// Strict relative ancestor directories of `rel_path`, shallowest-first.
fn strict_ancestors(rel_path: &Path) -> Vec<PathBuf> {
    let mut ancestors = Vec::new();
    let mut cur = PathBuf::new();
    let comps: Vec<_> = rel_path.components().collect();
    if comps.len() <= 1 {
        return ancestors;
    }
    for comp in &comps[..comps.len() - 1] {
        #[cfg(windows)]
        {
            // Index/tree paths use `/`; `PathBuf::push` would inject `\` on
            // Windows, which `validate_safe_worktree_path` rejects.
            cur = join_worktree_rel_path(&cur, comp.as_os_str());
        }
        #[cfg(not(windows))]
        {
            cur.push(comp.as_os_str());
        }
        ancestors.push(cur.clone());
    }
    ancestors
}

#[derive(Debug, Clone)]
#[cfg_attr(all(not(unix), not(windows)), allow(dead_code))]
enum PinnedEntryKind {
    Missing,
    Directory,
    Symlink,
    RegularFile {
        #[cfg(unix)]
        mode: libc::mode_t,
        #[cfg(not(unix))]
        permissions: fs::Permissions,
        len: u64,
    },
    Other,
}

#[cfg(unix)]
enum DirWalkOutcome {
    Found(std::os::fd::OwnedFd),
    Missing,
    NotDirectory,
    SymlinkAncestor(PathBuf),
}

#[cfg(any(unix, windows))]
static PINNED_TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
struct PinnedTempCleanup<'a> {
    parent_fd: std::os::fd::RawFd,
    name: &'a std::ffi::CStr,
    armed: bool,
}

#[cfg(unix)]
impl Drop for PinnedTempCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `parent_fd` outlives this guard and `name` is a valid CString.
            unsafe {
                libc::unlinkat(self.parent_fd, self.name.as_ptr(), 0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct ReadLeaseGuard {
    fd: std::os::fd::RawFd,
}

#[cfg(target_os = "linux")]
impl Drop for ReadLeaseGuard {
    fn drop(&mut self) {
        // SAFETY: `self.fd` outlives `ReadLeaseGuard` (stored before the
        // owning `fs::File` in every holder) so releasing `F_UNLCK` before
        // closing the FD always unblocks any waiting opener promptly.
        unsafe {
            let _ = libc::fcntl(self.fd, libc::F_SETLEASE, libc::F_UNLCK as libc::c_int);
        }
    }
}

#[cfg(target_os = "linux")]
enum QuarantinedVerifyOutcome {
    /// The quarantined entry matched `expectation` under an intact kernel
    /// `F_RDLCK` lease: regular files were atomically retired (`RENAME_NOREPLACE`,
    /// preserving `st_nlink == 1`) into the repo quarantine directory (never
    /// unlinked into `nlink == 0`, so even a kernel-preempted late writer's
    /// bytes stay linked and recoverable), and symlinks were verified and
    /// unlinked from `dir_fd`.
    VerifiedAndRetired,
    /// The quarantined entry did not match `expectation`, had an open writable
    /// FD, or observed a lease break; the entry remains linked at the
    /// quarantine name in `dir_fd` and must be restored to the target path
    /// BEFORE `_held_lease` is dropped.
    MismatchPreserve {
        _held_lease: Option<(ReadLeaseGuard, fs::File)>,
    },
}

#[cfg(windows)]
struct WindowsPinnedParent {
    /// Directory handles from the worktree root down to (excluding) `dir`.
    /// Retaining every ancestor without `FILE_SHARE_DELETE` prevents any
    /// component from being renamed, deleted, or swapped for a junction while
    /// child operations run.
    _ancestors: Vec<fs::File>,
    /// Pinned immediate parent directory. Opened with
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE` (never `FILE_SHARE_DELETE`) so
    /// handle-relative child create/rename/delete operations succeed while the
    /// directory itself cannot be renamed or removed.
    dir: fs::File,
}

#[cfg(windows)]
enum WindowsDirWalkOutcome {
    Found(WindowsPinnedParent),
    Missing,
    NotDirectory,
    SymlinkAncestor(PathBuf),
}

#[cfg(windows)]
enum WindowsEnsureOutcome {
    Found(WindowsPinnedParent),
    Blocked { path: PathBuf, reparse: bool },
}

#[cfg(windows)]
struct PinnedWindowsTempCleanup<'a> {
    parent: &'a fs::File,
    name: std::ffi::OsString,
    identity: Option<(u64, u64)>,
    directory: bool,
    armed: bool,
}

#[cfg(windows)]
impl Drop for PinnedWindowsTempCleanup<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        use crate::utils::windows_fs;
        match self.identity {
            Some(identity) => {
                let _ =
                    windows_fs::remove_entry_at(self.parent, &self.name, identity, self.directory);
            }
            None => {
                if let Ok(entry) = windows_fs::inspect_entry_at(self.parent, &self.name) {
                    let _ = windows_fs::remove_entry_at(
                        self.parent,
                        &self.name,
                        entry.identity,
                        entry.directory,
                    );
                }
            }
        }
    }
}

#[cfg(windows)]
fn windows_is_sharing_conflict(err: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    matches!(
        err.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION)
    )
}

#[cfg(windows)]
fn windows_is_reparse_access_error(err: &io::Error) -> bool {
    // `ERROR_CANT_ACCESS_FILE` from an `OBJ_DONT_REPARSE` open means the entry
    // is now a reparse point (or otherwise not the expected disk entry).
    const ERROR_CANT_ACCESS_FILE: i32 = 1920;
    err.raw_os_error() == Some(ERROR_CANT_ACCESS_FILE)
}

#[cfg(windows)]
fn windows_entry_matches_expectation_kind(
    entry: &crate::utils::windows_fs::EntryIdentity,
    expectation: &AppliedPathExpectation,
) -> bool {
    match expectation {
        AppliedPathExpectation::Removed => false,
        AppliedPathExpectation::RegularFile { .. } => !entry.directory && !entry.reparse_point,
        AppliedPathExpectation::Symlink { .. } => entry.reparse_point,
    }
}

/// Pinned worktree root handle.
///
/// On Unix, holds an `O_RDONLY | O_DIRECTORY | O_CLOEXEC` file descriptor for
/// the worktree root so every directory walk (`openat` with `O_NOFOLLOW`),
/// directory creation (`mkdirat`), atomic file write (`openat` + `renameat`),
/// symlink write (`symlinkat` + `renameat`), and unlink (`unlinkat`) stays
/// anchored to the worktree root and cannot follow symlinked ancestors.
///
/// On Windows, holds an uncached mutable directory handle (`FILE_SHARE_READ |
/// FILE_SHARE_WRITE`, never `FILE_SHARE_DELETE`) obtained through
/// `windows_fs::open_mutable_tree`, which rejects reparse-point roots and
/// ancestors. Every walk, create, replace, and remove stays handle-relative to
/// the pinned parent and never follows a symlink or junction. The handle is not
/// cached thread-locally, so dropping the root immediately releases the root
/// directory for `worktree remove` and temporary-directory cleanup.
///
/// On Linux, also holds a pinned `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` file
/// descriptor for the same-filesystem quarantine directory
/// (`.libra/cherry-pick-quarantine/`) so retired regular files retain
/// `st_nlink == 1` instead of being unlinked into `nlink == 0`.
///
/// On platforms without Unix `openat` or Windows handle-relative support, every
/// opening and mutating operation fails closed with
/// `io::ErrorKind::Unsupported` instead of falling back to check-then-use path
/// operations.
struct PinnedWorktreeRoot {
    #[cfg(unix)]
    root_fd: std::os::fd::OwnedFd,
    #[cfg(windows)]
    root_dir: fs::File,
    #[cfg(windows)]
    symlinks_enabled: bool,
    #[cfg(target_os = "linux")]
    quarantine_dir_fd: Option<std::os::fd::OwnedFd>,
    #[cfg(all(test, target_os = "linux"))]
    _test_quarantine_dir: Option<tempfile::TempDir>,
}

impl PinnedWorktreeRoot {
    #[cfg(all(not(unix), not(windows)))]
    fn non_unix_unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "handle-relative no-follow worktree mutations require Unix openat/renameat support",
        )
    }

    #[cfg(target_os = "linux")]
    fn open_quarantine_dir_for_root(
        root_fd: std::os::fd::RawFd,
        storage_dir: &Path,
    ) -> Result<Option<std::os::fd::OwnedFd>, CherryPickSingleError> {
        use std::os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::OpenOptionsExt,
        };

        let root_st = Self::fstat_fd(root_fd).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!("failed to stat worktree root: {e}"))
        })?;
        let storage_file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(storage_dir)
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to open storage directory '{}': {e}",
                    storage_dir.display()
                ))
            })?;
        let sfd = storage_file.as_raw_fd();
        let qname = c"cherry-pick-quarantine";
        // SAFETY: `sfd` is a valid pinned directory fd and `qname` is a single
        // static NUL-terminated component.
        let mk_rc = unsafe { libc::mkdirat(sfd, qname.as_ptr(), 0o700) };
        if mk_rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(CherryPickSingleError::SaveFailed(format!(
                    "failed to create quarantine directory under '{}': {err}",
                    storage_dir.display()
                )));
            }
        }
        // SAFETY: `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` guarantees the leaf is
        // a real directory, never a symlink.
        let qfd = unsafe {
            libc::openat(
                sfd,
                qname.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if qfd < 0 {
            let err = io::Error::last_os_error();
            return Err(CherryPickSingleError::SaveFailed(format!(
                "failed to open quarantine directory under '{}': {err}",
                storage_dir.display()
            )));
        }
        // SAFETY: `qfd` is a freshly opened directory descriptor owned by us.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(qfd) };
        let q_st = Self::fstat_fd(owned.as_raw_fd()).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!("failed to stat quarantine directory: {e}"))
        })?;
        if q_st.st_dev != root_st.st_dev {
            // Cross-mount `GIT_DIR` / `GIT_WORK_TREE`: allow read-only and
            // additive cherry-picks, and fail closed if a destructive regular-file
            // replacement/removal actually requires same-mount quarantine.
            return Ok(None);
        }
        Ok(Some(owned))
    }

    #[cfg(target_os = "linux")]
    fn format_quarantine_entry_name(
        epoch_secs: u64,
        expected_len: u64,
        sha256: &[u8; 32],
    ) -> Result<std::ffi::CString, io::Error> {
        use std::{
            fmt::Write as _,
            sync::atomic::{AtomicU64, Ordering},
        };

        static QUARANTINE_NAME_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = QUARANTINE_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut hex = String::with_capacity(64);
        for b in sha256 {
            let _ = write!(&mut hex, "{b:02x}");
        }
        let name = format!("{epoch_secs}-{pid}-{seq}-{expected_len}-{hex}.q");
        std::ffi::CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid quarantine name"))
    }

    #[cfg(windows)]
    fn open_for_repo_with_symlinks(
        workdir: &Path,
        storage_dir: &Path,
        symlinks_enabled: bool,
    ) -> Result<Self, CherryPickSingleError> {
        // Windows removes verified entries directly under the pinned parent
        // (no cross-filesystem Linux quarantine directory), so `storage_dir`
        // is not touched here.
        let _ = storage_dir;
        let root_dir = crate::utils::windows_fs::open_mutable_tree(workdir).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!(
                "failed to open worktree root '{}': {e}",
                workdir.display()
            ))
        })?;
        Ok(Self {
            root_dir,
            symlinks_enabled,
        })
    }

    fn open_for_repo(workdir: &Path, storage_dir: &Path) -> Result<Self, CherryPickSingleError> {
        #[cfg(unix)]
        {
            #[cfg(target_os = "linux")]
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;

            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(workdir)
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to open worktree root '{}': {e}",
                        workdir.display()
                    ))
                })?;
            let root_fd: std::os::fd::OwnedFd = file.into();
            #[cfg(target_os = "linux")]
            let quarantine_dir_fd =
                Self::open_quarantine_dir_for_root(root_fd.as_raw_fd(), storage_dir)?;
            #[cfg(not(target_os = "linux"))]
            let _ = storage_dir;
            Ok(Self {
                root_fd,
                #[cfg(target_os = "linux")]
                quarantine_dir_fd,
                #[cfg(all(test, target_os = "linux"))]
                _test_quarantine_dir: None,
            })
        }
        #[cfg(windows)]
        {
            Self::open_for_repo_with_symlinks(
                workdir,
                storage_dir,
                crate::internal::config::default_core_symlinks(),
            )
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (workdir, storage_dir);
            Err(CherryPickSingleError::SaveFailed(
                Self::non_unix_unsupported().to_string(),
            ))
        }
    }

    #[cfg(test)]
    fn open(workdir: &Path) -> Result<Self, CherryPickSingleError> {
        #[cfg(unix)]
        {
            #[cfg(target_os = "linux")]
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;

            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(workdir)
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to open worktree root '{}': {e}",
                        workdir.display()
                    ))
                })?;
            let root_fd: std::os::fd::OwnedFd = file.into();
            #[cfg(target_os = "linux")]
            let (quarantine_dir_fd, _test_quarantine_dir) = {
                let parent = workdir.parent().unwrap_or(workdir);
                let tmp = tempfile::Builder::new()
                    .prefix(".libra-cp-test-q-")
                    .tempdir_in(parent)
                    .map_err(|e| {
                        CherryPickSingleError::SaveFailed(format!(
                            "failed to create test quarantine dir: {e}"
                        ))
                    })?;
                let qfd = Self::open_quarantine_dir_for_root(root_fd.as_raw_fd(), tmp.path())?;
                (qfd, Some(tmp))
            };
            Ok(Self {
                root_fd,
                #[cfg(target_os = "linux")]
                quarantine_dir_fd,
                #[cfg(all(test, target_os = "linux"))]
                _test_quarantine_dir,
            })
        }
        #[cfg(windows)]
        {
            let root_dir = crate::utils::windows_fs::open_mutable_tree(workdir).map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to open worktree root '{}': {e}",
                    workdir.display()
                ))
            })?;
            Ok(Self {
                root_dir,
                symlinks_enabled: crate::internal::config::default_core_symlinks(),
            })
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = workdir;
            Err(CherryPickSingleError::SaveFailed(
                Self::non_unix_unsupported().to_string(),
            ))
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    fn test_quarantine_subdir(&self) -> Option<PathBuf> {
        self._test_quarantine_dir
            .as_ref()
            .map(|d| d.path().join("cherry-pick-quarantine"))
    }

    #[cfg(windows)]
    fn classify_windows_dir_missing(
        parent: &fs::File,
        comp: &std::ffi::OsStr,
        cur_rel: &Path,
        err: io::Error,
    ) -> io::Result<WindowsDirWalkOutcome> {
        use crate::utils::windows_fs;

        if err.kind() == io::ErrorKind::NotFound {
            return Ok(WindowsDirWalkOutcome::Missing);
        }
        match windows_fs::inspect_entry_at(parent, comp) {
            Ok(entry) if entry.reparse_point => Ok(WindowsDirWalkOutcome::SymlinkAncestor(
                cur_rel.to_path_buf(),
            )),
            Ok(entry) if !entry.directory => Ok(WindowsDirWalkOutcome::NotDirectory),
            Ok(_) => Err(err),
            Err(inspect_err) if inspect_err.kind() == io::ErrorKind::NotFound => {
                Ok(WindowsDirWalkOutcome::Missing)
            }
            Err(_) => Err(err),
        }
    }

    #[cfg(windows)]
    fn walk_existing_dir_windows(
        &self,
        parents: &[std::ffi::OsString],
    ) -> io::Result<WindowsDirWalkOutcome> {
        use crate::utils::windows_fs;

        let mut ancestors = Vec::with_capacity(parents.len());
        let mut cur = self.root_dir.try_clone()?;
        let mut cur_rel = PathBuf::new();
        for comp in parents {
            cur_rel = join_worktree_rel_path(&cur_rel, comp);
            match windows_fs::open_mutable_at(&cur, comp) {
                Ok(next) => {
                    ancestors.push(cur);
                    cur = next;
                }
                Err(err) => return Self::classify_windows_dir_missing(&cur, comp, &cur_rel, err),
            }
        }
        Ok(WindowsDirWalkOutcome::Found(WindowsPinnedParent {
            _ancestors: ancestors,
            dir: cur,
        }))
    }

    #[cfg(windows)]
    fn ensure_parent_dir_windows_inner(
        &self,
        parents: &[std::ffi::OsString],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<WindowsEnsureOutcome> {
        use crate::utils::windows_fs;

        let mut ancestors = Vec::with_capacity(parents.len());
        let mut cur = self.root_dir.try_clone()?;
        let mut cur_rel = PathBuf::new();
        for comp in parents {
            cur_rel = join_worktree_rel_path(&cur_rel, comp);
            let mut next: Option<fs::File> = None;
            for _ in 0..8 {
                match windows_fs::open_mutable_at(&cur, comp) {
                    Ok(dir) => {
                        next = Some(dir);
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return match windows_fs::inspect_entry_at(&cur, comp) {
                            Ok(entry) if entry.reparse_point => Ok(WindowsEnsureOutcome::Blocked {
                                path: cur_rel.clone(),
                                reparse: true,
                            }),
                            Ok(entry) if !entry.directory => Ok(WindowsEnsureOutcome::Blocked {
                                path: cur_rel.clone(),
                                reparse: false,
                            }),
                            _ => Err(err),
                        };
                    }
                }

                match windows_fs::create_mutable_directory_at(&cur, comp) {
                    Ok(dir) => {
                        if !preexisting_dirs.contains(&cur_rel) && !created_dirs.contains(&cur_rel)
                        {
                            created_dirs.push(cur_rel.clone());
                        }
                        next = Some(dir);
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return match windows_fs::inspect_entry_at(&cur, comp) {
                            Ok(entry) if entry.reparse_point => Ok(WindowsEnsureOutcome::Blocked {
                                path: cur_rel.clone(),
                                reparse: true,
                            }),
                            Ok(entry) if !entry.directory => Ok(WindowsEnsureOutcome::Blocked {
                                path: cur_rel.clone(),
                                reparse: false,
                            }),
                            _ => Err(err),
                        };
                    }
                }
            }
            let Some(next) = next else {
                return Err(io::Error::other(format!(
                    "directory '{}' kept changing while preparing parent directories",
                    cur_rel.display()
                )));
            };
            ancestors.push(cur);
            cur = next;
        }
        Ok(WindowsEnsureOutcome::Found(WindowsPinnedParent {
            _ancestors: ancestors,
            dir: cur,
        }))
    }

    #[cfg(windows)]
    fn ensure_parent_dir_windows(
        &self,
        parents: &[std::ffi::OsString],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<WindowsPinnedParent> {
        match self.ensure_parent_dir_windows_inner(parents, preexisting_dirs, created_dirs)? {
            WindowsEnsureOutcome::Found(parent) => Ok(parent),
            WindowsEnsureOutcome::Blocked { path, reparse } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                if reparse {
                    format!(
                        "refusing to traverse symbolic link ancestor '{}'",
                        path.display()
                    )
                } else {
                    format!("'{}' is not a directory", path.display())
                },
            )),
        }
    }

    #[cfg(windows)]
    fn ensure_parent_dir_for_restore_windows(
        &self,
        parents: &[std::ffi::OsString],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<Option<WindowsPinnedParent>> {
        match self.ensure_parent_dir_windows_inner(parents, preexisting_dirs, created_dirs)? {
            WindowsEnsureOutcome::Found(parent) => Ok(Some(parent)),
            WindowsEnsureOutcome::Blocked { .. } => Ok(None),
        }
    }

    #[cfg(windows)]
    fn split_windows_components(
        rel_path: &Path,
    ) -> io::Result<(Vec<std::ffi::OsString>, std::ffi::OsString)> {
        use crate::utils::windows_fs;

        validate_safe_worktree_path(rel_path).map_err(|e| match e {
            CherryPickSingleError::UnsafePath(msg) => {
                io::Error::new(io::ErrorKind::InvalidInput, msg)
            }
            other => io::Error::new(io::ErrorKind::InvalidInput, format!("{other:?}")),
        })?;
        let mut comps = Vec::new();
        for comp in rel_path.components() {
            match comp {
                std::path::Component::Normal(os) => {
                    windows_fs::validate_component(os)?;
                    comps.push(os.to_os_string());
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unsafe non-normal path component",
                    ));
                }
            }
        }
        let Some(leaf) = comps.pop() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty relative path",
            ));
        };
        Ok((comps, leaf))
    }

    #[cfg(windows)]
    fn stage_temp_file_windows(
        parent: &fs::File,
        reader: &mut impl io::Read,
        exact_permissions: Option<&fs::Permissions>,
    ) -> io::Result<(std::ffi::OsString, (u64, u64))> {
        use std::{io::Write as _, sync::atomic::Ordering};

        use crate::utils::windows_fs;

        let pid = std::process::id();
        for _ in 0..64 {
            let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = std::ffi::OsString::from(format!(".libra-cp-{pid}-{seq}"));
            let mut cleanup = PinnedWindowsTempCleanup {
                parent,
                name: candidate.clone(),
                identity: None,
                directory: false,
                armed: false,
            };
            let mut file = match windows_fs::create_new_file_at(parent, &candidate) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            cleanup.armed = true;
            let identity = windows_fs::identity(&file)?;
            cleanup.identity = Some(identity);
            io::copy(reader, &mut file)?;
            file.flush()?;
            if let Some(permissions) = exact_permissions {
                file.set_permissions(permissions.clone())?;
            }
            drop(file);
            cleanup.armed = false;
            return Ok((candidate, identity));
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts in worktree directory",
        ))
    }

    #[cfg(windows)]
    fn stage_temp_symlink_windows(
        parent: &fs::File,
        target: &[u8],
    ) -> io::Result<(std::ffi::OsString, (u64, u64), bool)> {
        use std::sync::atomic::Ordering;

        use crate::utils::windows_fs;

        if target.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "symlink target contains NUL",
            ));
        }
        let target_str = std::str::from_utf8(target).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows symbolic link target is not valid UTF-8",
            )
        })?;
        let target_path = Path::new(target_str);
        let parent_path = windows_fs::handle_path(parent)?;
        let target_for_type = if target_path.is_absolute() {
            target_path.to_path_buf()
        } else {
            parent_path.join(target_path)
        };
        let create_dir_link = target_for_type.is_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = std::ffi::OsString::from(format!(".libra-cplnk-{pid}-{seq}"));
            let link_path = parent_path.join(&candidate);
            let created = if create_dir_link {
                std::os::windows::fs::symlink_dir(target_path, &link_path)
            } else {
                std::os::windows::fs::symlink_file(target_path, &link_path)
            };
            match created {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
            let mut cleanup = PinnedWindowsTempCleanup {
                parent,
                name: candidate.clone(),
                identity: None,
                directory: create_dir_link,
                armed: true,
            };
            let entry = windows_fs::inspect_entry_at(parent, &candidate)?;
            cleanup.identity = Some(entry.identity);
            cleanup.directory = entry.directory;
            if !entry.reparse_point {
                return Err(io::Error::other(
                    "newly created symlink did not carry a reparse point",
                ));
            }
            cleanup.armed = false;
            return Ok((candidate, entry.identity, entry.directory));
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary symlink filename attempts",
        ))
    }

    #[cfg(windows)]
    fn verify_entry_matches_expectation_windows(
        &self,
        parent: &fs::File,
        leaf: &std::ffi::OsStr,
        rel_path: &Path,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<bool> {
        use crate::utils::windows_fs;

        let entry = match windows_fs::inspect_entry_at(parent, leaf) {
            Ok(entry) => entry,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(matches!(expectation, AppliedPathExpectation::Removed));
            }
            Err(err)
                if windows_is_sharing_conflict(&err) || windows_is_reparse_access_error(&err) =>
            {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        match expectation {
            AppliedPathExpectation::Removed => Ok(false),
            AppliedPathExpectation::RegularFile {
                sha256,
                len,
                applied_identity,
            } => {
                if entry.directory || entry.reparse_point {
                    return Ok(false);
                }
                if let Some(expected_id) = applied_identity
                    && entry.identity != *expected_id
                {
                    return Ok(false);
                }
                let mut file = match windows_fs::open_at(parent, leaf, false) {
                    Ok(file) => file,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound
                                | io::ErrorKind::NotADirectory
                                | io::ErrorKind::InvalidData
                                | io::ErrorKind::InvalidInput
                        ) =>
                    {
                        return Ok(false);
                    }
                    Err(err)
                        if windows_is_sharing_conflict(&err)
                            || windows_is_reparse_access_error(&err) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(err),
                };
                if windows_fs::identity(&file)? != entry.identity {
                    return Ok(false);
                }
                let meta = file.metadata()?;
                if !meta.is_file() || meta.len() != *len {
                    return Ok(false);
                }
                let open_len = meta.len();
                match Self::hash_regular_file_fd_bounded(&mut file, open_len, *len)? {
                    Some(cur_sha) => Ok(cur_sha == *sha256),
                    None => Ok(false),
                }
            }
            AppliedPathExpectation::Symlink {
                target,
                applied_identity,
            } => {
                if !entry.reparse_point {
                    return Ok(false);
                }
                if let Some(expected_id) = applied_identity
                    && entry.identity != *expected_id
                {
                    return Ok(false);
                }
                let target_bytes =
                    match crate::utils::beneath::read_symlink_beneath(&self.root_dir, rel_path) {
                        Ok(bytes) => bytes,
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::NotFound
                                    | io::ErrorKind::NotADirectory
                                    | io::ErrorKind::InvalidInput
                                    | io::ErrorKind::InvalidData
                            ) =>
                        {
                            return Ok(false);
                        }
                        Err(err) if windows_is_reparse_access_error(&err) => return Ok(false),
                        Err(err) => return Err(err),
                    };
                let after = match windows_fs::inspect_entry_at(parent, leaf) {
                    Ok(after) => after,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(err),
                };
                if !after.reparse_point || after.identity != entry.identity {
                    return Ok(false);
                }
                Ok(symlink_target_pathbuf(&target_bytes) == *target)
            }
        }
    }

    #[cfg(windows)]
    fn publish_noreplace_windows(
        parent: &fs::File,
        leaf: &std::ffi::OsStr,
        temp_name: &std::ffi::OsStr,
        temp_identity: (u64, u64),
        temp_is_symlink: bool,
    ) -> io::Result<bool> {
        use crate::utils::windows_fs;

        match windows_fs::inspect_entry_at(parent, leaf) {
            Ok(_) => return Ok(false),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => return Err(err),
        }
        let result = if temp_is_symlink {
            windows_fs::rename_entry_beneath_parents(parent, temp_name, parent, leaf, false)
        } else {
            windows_fs::rename_file_at(parent, temp_name, temp_identity, parent, leaf)
        };
        match result {
            Ok(()) => Ok(true),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(windows)]
    fn move_to_quarantine_windows(
        parent: &fs::File,
        leaf: &std::ffi::OsStr,
        entry: &crate::utils::windows_fs::EntryIdentity,
    ) -> io::Result<(std::ffi::OsString, crate::utils::windows_fs::EntryIdentity)> {
        use std::sync::atomic::Ordering;

        use crate::utils::windows_fs;

        let pid = std::process::id();
        for _ in 0..64 {
            let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = std::ffi::OsString::from(format!(".libra-cp-q-{pid}-{seq}"));
            let moved = if entry.reparse_point {
                windows_fs::rename_entry_beneath_parents(parent, leaf, parent, &candidate, false)
            } else {
                windows_fs::rename_file_at(parent, leaf, entry.identity, parent, &candidate)
            };
            match moved {
                Ok(()) => {
                    return match windows_fs::inspect_entry_at(parent, &candidate) {
                        Ok(moved_entry) => Ok((candidate, moved_entry)),
                        Err(err) => {
                            let restore = if entry.reparse_point {
                                windows_fs::rename_entry_beneath_parents(
                                    parent, &candidate, parent, leaf, false,
                                )
                            } else {
                                windows_fs::rename_file_at(
                                    parent,
                                    &candidate,
                                    entry.identity,
                                    parent,
                                    leaf,
                                )
                            };
                            Err(match restore {
                                Ok(()) => io::Error::other(format!(
                                    "failed to inspect quarantined entry '{}': {err}",
                                    candidate.to_string_lossy()
                                )),
                                Err(restore_err) => io::Error::other(format!(
                                    "failed to inspect quarantined entry '{}': {err}; original preserved there because restore failed: {restore_err}",
                                    candidate.to_string_lossy()
                                )),
                            })
                        }
                    };
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted quarantine filename attempts in worktree directory",
        ))
    }

    #[cfg(windows)]
    fn restore_quarantined_windows(
        parent: &fs::File,
        quarantine_name: &std::ffi::OsStr,
        q_entry: &crate::utils::windows_fs::EntryIdentity,
        leaf: &std::ffi::OsStr,
    ) -> io::Result<()> {
        use crate::utils::windows_fs;

        if q_entry.reparse_point {
            windows_fs::rename_entry_beneath_parents(parent, quarantine_name, parent, leaf, false)
        } else {
            windows_fs::rename_file_at(parent, quarantine_name, q_entry.identity, parent, leaf)
        }
    }

    #[cfg(windows)]
    fn remove_quarantined_windows(
        parent: &fs::File,
        quarantine_name: &std::ffi::OsStr,
        q_entry: &crate::utils::windows_fs::EntryIdentity,
    ) -> io::Result<()> {
        crate::utils::windows_fs::remove_entry_at(
            parent,
            quarantine_name,
            q_entry.identity,
            q_entry.directory,
        )
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    fn replace_entry_windows(
        &self,
        parent: &fs::File,
        leaf: &std::ffi::OsStr,
        rel_path: &Path,
        temp_name: &std::ffi::OsStr,
        temp_identity: (u64, u64),
        temp_is_symlink: bool,
        expectation: Option<&AppliedPathExpectation>,
    ) -> io::Result<bool> {
        use crate::utils::windows_fs;

        let existing = match expectation {
            Some(expected) => {
                if !self
                    .verify_entry_matches_expectation_windows(parent, leaf, rel_path, expected)?
                {
                    return Ok(false);
                }
                match windows_fs::inspect_entry_at(parent, leaf) {
                    Ok(entry) if windows_entry_matches_expectation_kind(&entry, expected) => {
                        Some(entry)
                    }
                    Ok(_) => return Ok(false),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(err),
                }
            }
            None => match windows_fs::inspect_entry_at(parent, leaf) {
                Ok(entry) => {
                    if entry.directory && !entry.reparse_point {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("'{}' is a directory", rel_path.display()),
                        ));
                    }
                    Some(entry)
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(err) => return Err(err),
            },
        };

        let Some(entry) = existing else {
            return match Self::publish_noreplace_windows(
                parent,
                leaf,
                temp_name,
                temp_identity,
                temp_is_symlink,
            ) {
                Ok(true) => Ok(true),
                Ok(false) if expectation.is_some() => Ok(false),
                Ok(false) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("'{}' already exists", rel_path.display()),
                )),
                Err(err) => Err(err),
            };
        };

        let (quarantine_name, q_entry) =
            match Self::move_to_quarantine_windows(parent, leaf, &entry) {
                Ok(pair) => pair,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::InvalidData
                            | io::ErrorKind::NotFound
                            | io::ErrorKind::AlreadyExists
                    ) =>
                {
                    return Ok(false);
                }
                Err(err)
                    if windows_is_sharing_conflict(&err)
                        || windows_is_reparse_access_error(&err) =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(err),
            };

        let quarantine_rel = match rel_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                join_worktree_rel_path(parent, &quarantine_name)
            }
            _ => PathBuf::from(&quarantine_name),
        };
        let moved_identity_ok = q_entry.identity == entry.identity
            && q_entry.reparse_point == entry.reparse_point
            && q_entry.directory == entry.directory;
        let content_ok = if moved_identity_ok {
            match expectation {
                Some(expected) => match self.verify_entry_matches_expectation_windows(
                    parent,
                    &quarantine_name,
                    &quarantine_rel,
                    expected,
                ) {
                    Ok(matches) => matches,
                    Err(err) => {
                        let restore = Self::restore_quarantined_windows(
                            parent,
                            &quarantine_name,
                            &q_entry,
                            leaf,
                        );
                        return match restore {
                            Ok(()) => Err(err),
                            Err(restore_err) => Err(io::Error::other(format!(
                                "failed to verify quarantined entry '{}' for '{}': {err}; restore failed: {restore_err}",
                                quarantine_name.to_string_lossy(),
                                rel_path.display()
                            ))),
                        };
                    }
                },
                None => true,
            }
        } else {
            false
        };

        if !content_ok {
            let restore =
                Self::restore_quarantined_windows(parent, &quarantine_name, &q_entry, leaf);
            return match restore {
                Ok(()) => Ok(false),
                Err(restore_err) => Err(io::Error::other(format!(
                    "concurrent modification at '{}' was moved to '{}' but could not be restored: {restore_err}",
                    rel_path.display(),
                    quarantine_name.to_string_lossy()
                ))),
            };
        }

        match Self::publish_noreplace_windows(
            parent,
            leaf,
            temp_name,
            temp_identity,
            temp_is_symlink,
        ) {
            Ok(true) => {
                match Self::remove_quarantined_windows(parent, &quarantine_name, &q_entry) {
                    Ok(()) => Ok(true),
                    Err(err) => Err(io::Error::other(format!(
                        "replaced '{}' but failed to remove quarantined original '{}': {err}",
                        rel_path.display(),
                        quarantine_name.to_string_lossy()
                    ))),
                }
            }
            Ok(false) => {
                let restore =
                    Self::restore_quarantined_windows(parent, &quarantine_name, &q_entry, leaf);
                match restore {
                    Ok(()) => Ok(false),
                    Err(restore_err) => Err(io::Error::other(format!(
                        "concurrent creation at '{}' prevented replacement; original preserved at '{}' (restore failed: {restore_err})",
                        rel_path.display(),
                        quarantine_name.to_string_lossy()
                    ))),
                }
            }
            Err(err) => {
                let restore =
                    Self::restore_quarantined_windows(parent, &quarantine_name, &q_entry, leaf);
                match restore {
                    Ok(()) => Err(err),
                    Err(restore_err) => Err(io::Error::other(format!(
                        "failed to publish replacement for '{}': {err}; original preserved at '{}' (restore failed: {restore_err})",
                        rel_path.display(),
                        quarantine_name.to_string_lossy()
                    ))),
                }
            }
        }
    }

    #[cfg(unix)]
    fn dup_fd_cloexec(fd: std::os::fd::RawFd) -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd;

        // SAFETY: `fd` is a valid open file descriptor.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup` is a freshly allocated descriptor owned by us.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) })
    }

    #[cfg(unix)]
    fn fstatat_nofollow(
        dir_fd: std::os::fd::RawFd,
        name: &std::ffi::CStr,
    ) -> io::Result<libc::stat> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dir_fd` is open and `name` is a valid NUL-terminated path component.
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    #[cfg(unix)]
    fn fstat_fd(fd: std::os::fd::RawFd) -> io::Result<libc::stat> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is an open file descriptor.
        let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    #[cfg(unix)]
    fn is_symlink_component(
        dir_fd: std::os::fd::RawFd,
        comp: &std::ffi::CStr,
        open_err: &io::Error,
    ) -> bool {
        if open_err.raw_os_error() == Some(libc::ELOOP) {
            return true;
        }
        if open_err.raw_os_error() == Some(libc::ENOTDIR) {
            return Self::fstatat_nofollow(dir_fd, comp)
                .is_ok_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFLNK);
        }
        false
    }

    #[cfg(unix)]
    fn split_unix_components(
        rel_path: &Path,
    ) -> io::Result<(Vec<std::ffi::CString>, std::ffi::CString)> {
        use std::os::unix::ffi::OsStrExt;

        validate_safe_worktree_path(rel_path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{e:?}")))?;
        let mut comps = Vec::new();
        for comp in rel_path.components() {
            match comp {
                std::path::Component::Normal(os) => {
                    let c = std::ffi::CString::new(os.as_bytes()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path component")
                    })?;
                    comps.push(c);
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unsafe non-normal path component",
                    ));
                }
            }
        }
        let Some(leaf) = comps.pop() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty relative path",
            ));
        };
        Ok((comps, leaf))
    }

    #[cfg(unix)]
    fn walk_existing_dir(&self, parents: &[std::ffi::CString]) -> io::Result<DirWalkOutcome> {
        use std::{
            ffi::OsStr,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        let mut cur_fd = Self::dup_fd_cloexec(self.root_fd.as_raw_fd())?;
        let mut cur_rel = PathBuf::new();
        for comp in parents {
            cur_rel.push(OsStr::from_bytes(comp.as_bytes()));
            // SAFETY: `cur_fd` is a pinned directory fd and `comp` is one safe component.
            let next_raw = unsafe {
                libc::openat(
                    cur_fd.as_raw_fd(),
                    comp.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(DirWalkOutcome::Missing);
                }
                if Self::is_symlink_component(cur_fd.as_raw_fd(), comp, &err) {
                    return Ok(DirWalkOutcome::SymlinkAncestor(cur_rel));
                }
                if err.raw_os_error() == Some(libc::ENOTDIR) {
                    return Ok(DirWalkOutcome::NotDirectory);
                }
                return Err(err);
            }
            // SAFETY: `next_raw` is a newly opened directory descriptor.
            cur_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        }
        Ok(DirWalkOutcome::Found(cur_fd))
    }

    #[cfg(unix)]
    fn ensure_parent_dir(
        &self,
        parents: &[std::ffi::CString],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<std::os::fd::OwnedFd> {
        use std::{
            ffi::OsStr,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        let mut cur_fd = Self::dup_fd_cloexec(self.root_fd.as_raw_fd())?;
        let mut cur_rel = PathBuf::new();
        for comp in parents {
            cur_rel.push(OsStr::from_bytes(comp.as_bytes()));
            // SAFETY: `cur_fd` is a pinned directory fd and `comp` is one safe component.
            let next_raw = unsafe {
                libc::openat(
                    cur_fd.as_raw_fd(),
                    comp.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw >= 0 {
                // SAFETY: `next_raw` is a newly opened directory descriptor.
                cur_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
                continue;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                // SAFETY: `cur_fd` is pinned and `comp` is a valid single component.
                let mk_rc = unsafe { libc::mkdirat(cur_fd.as_raw_fd(), comp.as_ptr(), 0o777) };
                if mk_rc == 0 {
                    if !preexisting_dirs.contains(&cur_rel) && !created_dirs.contains(&cur_rel) {
                        created_dirs.push(cur_rel.clone());
                    }
                } else {
                    let mk_err = io::Error::last_os_error();
                    if mk_err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(mk_err);
                    }
                }
                // Re-open with O_DIRECTORY | O_NOFOLLOW to close any race between mkdirat and openat.
                let reopened = unsafe {
                    libc::openat(
                        cur_fd.as_raw_fd(),
                        comp.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if reopened < 0 {
                    let reopen_err = io::Error::last_os_error();
                    if Self::is_symlink_component(cur_fd.as_raw_fd(), comp, &reopen_err) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing to traverse symbolic link ancestor '{}'",
                                cur_rel.display()
                            ),
                        ));
                    }
                    return Err(reopen_err);
                }
                // SAFETY: `reopened` is a newly opened directory descriptor.
                cur_fd = unsafe { OwnedFd::from_raw_fd(reopened) };
            } else if Self::is_symlink_component(cur_fd.as_raw_fd(), comp, &err) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to traverse symbolic link ancestor '{}'",
                        cur_rel.display()
                    ),
                ));
            } else {
                return Err(err);
            }
        }
        Ok(cur_fd)
    }

    fn inspect_nofollow(&self, rel_path: &Path) -> io::Result<PinnedEntryKind> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                    return Ok(PinnedEntryKind::Missing);
                }
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            match Self::fstatat_nofollow(parent_fd.as_raw_fd(), &leaf) {
                Ok(st) => {
                    let kind = st.st_mode & libc::S_IFMT;
                    if kind == libc::S_IFLNK {
                        Ok(PinnedEntryKind::Symlink)
                    } else if kind == libc::S_IFDIR {
                        Ok(PinnedEntryKind::Directory)
                    } else if kind == libc::S_IFREG {
                        Ok(PinnedEntryKind::RegularFile {
                            mode: st.st_mode,
                            len: u64::try_from(st.st_size).unwrap_or(u64::MAX),
                        })
                    } else {
                        Ok(PinnedEntryKind::Other)
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(PinnedEntryKind::Missing)
                }
                Err(err) => Err(err),
            }
        }
        #[cfg(windows)]
        {
            use crate::utils::windows_fs;

            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Ok(PinnedEntryKind::Missing);
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let entry = match windows_fs::inspect_entry_at(&parent.dir, &leaf) {
                Ok(entry) => entry,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(PinnedEntryKind::Missing);
                }
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    return Ok(PinnedEntryKind::Other);
                }
                Err(err) => return Err(err),
            };
            if entry.reparse_point {
                return Ok(PinnedEntryKind::Symlink);
            }
            if entry.directory {
                return Ok(PinnedEntryKind::Directory);
            }
            let file = match windows_fs::open_at(&parent.dir, &leaf, false) {
                Ok(file) => file,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(PinnedEntryKind::Missing);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
                    ) =>
                {
                    return Ok(PinnedEntryKind::Other);
                }
                Err(err) => return Err(err),
            };
            if windows_fs::identity(&file)? != entry.identity {
                return Err(io::Error::other(format!(
                    "'{}' changed concurrently during inspection",
                    rel_path.display()
                )));
            }
            let meta = file.metadata()?;
            if meta.is_file() {
                Ok(PinnedEntryKind::RegularFile {
                    permissions: meta.permissions(),
                    len: meta.len(),
                })
            } else {
                Ok(PinnedEntryKind::Other)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = rel_path;
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(unix)]
    fn readlink_in_dir(dir_fd: std::os::fd::RawFd, name: &std::ffi::CStr) -> io::Result<PathBuf> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let mut size = 256usize;
        loop {
            let mut buf = vec![0u8; size];
            // SAFETY: `dir_fd` is pinned, `name` is a CString, and `buf` is writable for `size` bytes.
            let n = unsafe {
                libc::readlinkat(
                    dir_fd,
                    name.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let len = n as usize;
            if len < buf.len() {
                buf.truncate(len);
                return Ok(PathBuf::from(OsStr::from_bytes(&buf)));
            }
            if size >= 64 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "symlink target exceeds maximum length",
                ));
            }
            size = size.saturating_mul(2);
        }
    }

    fn readlink_nofollow(&self, rel_path: &Path) -> io::Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "symlink path not found",
                    ));
                }
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            Self::readlink_in_dir(parent_fd.as_raw_fd(), &leaf)
        }
        #[cfg(windows)]
        {
            let (target, _identity) = self.readlink_with_identity_nofollow(rel_path)?;
            Ok(target)
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = rel_path;
            Err(Self::non_unix_unsupported())
        }
    }

    fn readlink_with_identity_nofollow(
        &self,
        rel_path: &Path,
    ) -> io::Result<(PathBuf, Option<(u64, u64)>)> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "symlink path not found",
                    ));
                }
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let dfd = parent_fd.as_raw_fd();
            let st_before = Self::fstatat_nofollow(dfd, &leaf)?;
            if (st_before.st_mode & libc::S_IFMT) != libc::S_IFLNK {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("'{}' is not a symbolic link", rel_path.display()),
                ));
            }
            let target = Self::readlink_in_dir(dfd, &leaf)?;
            let st_after = Self::fstatat_nofollow(dfd, &leaf)?;
            if (st_after.st_mode & libc::S_IFMT) != libc::S_IFLNK
                || stat_identity(&st_before) != stat_identity(&st_after)
            {
                return Err(io::Error::other(format!(
                    "symlink '{}' changed concurrently during snapshot",
                    rel_path.display()
                )));
            }
            Ok((target, stat_identity(&st_after)))
        }
        #[cfg(windows)]
        {
            use crate::utils::windows_fs;

            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "symlink path not found",
                    ));
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let entry = windows_fs::inspect_entry_at(&parent.dir, &leaf)?;
            if !entry.reparse_point {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("'{}' is not a symbolic link", rel_path.display()),
                ));
            }
            let target = crate::utils::beneath::read_symlink_beneath(&self.root_dir, rel_path)?;
            let after = windows_fs::inspect_entry_at(&parent.dir, &leaf)?;
            if !after.reparse_point || after.identity != entry.identity {
                return Err(io::Error::other(format!(
                    "symlink '{}' changed concurrently during snapshot",
                    rel_path.display()
                )));
            }
            Ok((symlink_target_pathbuf(&target), Some(after.identity)))
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = rel_path;
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(unix)]
    fn open_regular_readonly_in_dir(
        dir_fd: std::os::fd::RawFd,
        name: &std::ffi::CStr,
        display_label: &str,
    ) -> io::Result<(fs::File, libc::stat)> {
        use std::os::fd::{AsRawFd, FromRawFd};

        // SAFETY: `dir_fd` is pinned; `O_NOFOLLOW | O_NONBLOCK` neither follows
        // symlinks nor blocks on FIFOs/devices.
        let raw_fd = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a newly opened descriptor owned by `file`.
        let file = unsafe { fs::File::from_raw_fd(raw_fd) };
        let st = Self::fstat_fd(file.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{display_label}' is not a regular file"),
            ));
        }
        // Clear O_NONBLOCK so normal reads behave synchronously on the verified regular file.
        // SAFETY: `file` is a valid open descriptor owned by us.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            // SAFETY: `file` is a valid open descriptor owned by us.
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((file, st))
    }

    #[cfg(unix)]
    fn open_regular_readonly(&self, rel_path: &Path) -> io::Result<(fs::File, libc::stat)> {
        use std::os::fd::AsRawFd;

        let (parents, leaf) = Self::split_unix_components(rel_path)?;
        let parent_fd = match self.walk_existing_dir(&parents)? {
            DirWalkOutcome::Found(fd) => fd,
            DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "file not found"));
            }
            DirWalkOutcome::SymlinkAncestor(anc) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to traverse symbolic link ancestor '{}'",
                        anc.display()
                    ),
                ));
            }
        };
        Self::open_regular_readonly_in_dir(
            parent_fd.as_raw_fd(),
            &leaf,
            &rel_path.display().to_string(),
        )
    }

    #[cfg(windows)]
    fn open_regular_readonly(&self, rel_path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
        use crate::utils::windows_fs;

        let (parents, leaf) = Self::split_windows_components(rel_path)?;
        let parent = match self.walk_existing_dir_windows(&parents)? {
            WindowsDirWalkOutcome::Found(parent) => parent,
            WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "file not found"));
            }
            WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to traverse symbolic link ancestor '{}'",
                        anc.display()
                    ),
                ));
            }
        };
        let entry = match windows_fs::inspect_entry_at(&parent.dir, &leaf) {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "file not found"));
            }
            Err(err) => return Err(err),
        };
        if entry.reparse_point || entry.directory {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{}' is not a regular file", rel_path.display()),
            ));
        }
        let file = windows_fs::open_at(&parent.dir, &leaf, false).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                io::Error::new(io::ErrorKind::NotFound, "file not found")
            } else if err.kind() == io::ErrorKind::InvalidData {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("'{}' is not a regular file", rel_path.display()),
                )
            } else {
                err
            }
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() || windows_fs::identity(&file)? != entry.identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "'{}' changed before it could be read as a regular file",
                    rel_path.display()
                ),
            ));
        }
        Ok((file, meta))
    }

    #[cfg(all(not(unix), not(windows)))]
    fn open_regular_readonly(&self, rel_path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
        let _ = rel_path;
        Err(Self::non_unix_unsupported())
    }

    #[cfg(any(unix, windows))]
    fn hash_regular_file_fd_bounded(
        file: &mut fs::File,
        st_len: u64,
        expected_len: u64,
    ) -> io::Result<Option<[u8; 32]>> {
        use io::Read as _;
        use sha2::Digest as _;

        if st_len != expected_len {
            return Ok(None);
        }
        let mut hasher = sha2::Sha256::new();
        let mut total = 0u64;
        let mut limited = file.take(expected_len.saturating_add(1));
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = read_full_chunk(&mut limited, &mut buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > expected_len {
                return Ok(None);
            }
            hasher.update(&buf[..n]);
        }
        if total != expected_len {
            return Ok(None);
        }
        Ok(Some(hasher.finalize().into()))
    }

    #[cfg(unix)]
    fn verify_dir_entry_matches_expectation(
        dir_fd: std::os::fd::RawFd,
        name: &std::ffi::CStr,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<bool> {
        let st = match Self::fstatat_nofollow(dir_fd, name) {
            Ok(st) => st,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(matches!(expectation, AppliedPathExpectation::Removed));
            }
            Err(err) => return Err(err),
        };
        let kind = st.st_mode & libc::S_IFMT;
        match expectation {
            AppliedPathExpectation::Removed => Ok(false),
            AppliedPathExpectation::RegularFile {
                sha256,
                len,
                applied_identity,
            } => {
                if kind != libc::S_IFREG {
                    return Ok(false);
                }
                if let Some(expected_id) = applied_identity
                    && stat_identity(&st) != Some(*expected_id)
                {
                    return Ok(false);
                }
                if u64::try_from(st.st_size).unwrap_or(u64::MAX) != *len {
                    return Ok(false);
                }
                let (mut file, open_st) =
                    match Self::open_regular_readonly_in_dir(dir_fd, name, &name.to_string_lossy())
                    {
                        Ok(pair) => pair,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                            ) =>
                        {
                            return Ok(false);
                        }
                        Err(e) => return Err(e),
                    };
                if let Some(expected_id) = applied_identity
                    && stat_identity(&open_st) != Some(*expected_id)
                {
                    return Ok(false);
                }
                let open_len = u64::try_from(open_st.st_size).unwrap_or(u64::MAX);
                match Self::hash_regular_file_fd_bounded(&mut file, open_len, *len)? {
                    Some(cur_sha) => Ok(cur_sha == *sha256),
                    None => Ok(false),
                }
            }
            AppliedPathExpectation::Symlink {
                target,
                applied_identity,
            } => {
                if kind != libc::S_IFLNK {
                    return Ok(false);
                }
                if let Some(expected_id) = applied_identity
                    && stat_identity(&st) != Some(*expected_id)
                {
                    return Ok(false);
                }
                match Self::readlink_in_dir(dir_fd, name) {
                    Ok(cur) => Ok(cur == *target),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                        ) =>
                    {
                        Ok(false)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    #[cfg(unix)]
    fn stage_temp_file_in_dir(
        parent_fd: std::os::fd::RawFd,
        reader: &mut impl io::Read,
        executable: bool,
        exact_mode: Option<libc::mode_t>,
    ) -> io::Result<(std::ffi::CString, Option<(u64, u64)>)> {
        use std::{
            io::Write as _,
            os::fd::{AsRawFd, FromRawFd},
            sync::atomic::Ordering,
        };

        let create_mode: libc::c_uint =
            crate::utils::worktree_blob::worktree_blob_create_mode(executable);
        let pid = std::process::id();

        let mut tmp_name = None;
        let mut tmp_file = None;
        for _ in 0..64 {
            let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = format!(".libra-cp-{pid}-{seq}");
            let c_tmp = std::ffi::CString::new(candidate.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid temp filename")
            })?;
            // SAFETY: `parent_fd` is a pinned directory fd; `O_EXCL | O_NOFOLLOW`
            // guarantees a fresh file created exclusively inside `parent_fd`.
            let fd = unsafe {
                libc::openat(
                    parent_fd,
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    create_mode,
                )
            };
            if fd >= 0 {
                tmp_name = Some(c_tmp);
                // SAFETY: `fd` is a newly created descriptor owned by `File`.
                tmp_file = Some(unsafe { fs::File::from_raw_fd(fd) });
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        let (Some(c_tmp), Some(mut file)) = (tmp_name, tmp_file) else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted temporary filename attempts in worktree directory",
            ));
        };
        let mut cleanup = PinnedTempCleanup {
            parent_fd,
            name: &c_tmp,
            armed: true,
        };

        io::copy(reader, &mut file)?;
        file.flush()?;
        if let Some(mode) = exact_mode {
            // SAFETY: `file` is open and owned by us; fchmod operates on the fd directly.
            let rc = unsafe { libc::fchmod(file.as_raw_fd(), mode & 0o7777) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let st = Self::fstat_fd(file.as_raw_fd())?;
        let identity = stat_identity(&st);
        drop(file);
        cleanup.armed = false;
        drop(cleanup);
        Ok((c_tmp, identity))
    }

    #[cfg(unix)]
    fn stage_temp_symlink_in_dir(
        parent_fd: std::os::fd::RawFd,
        target: &[u8],
    ) -> io::Result<(std::ffi::CString, Option<(u64, u64)>)> {
        use std::sync::atomic::Ordering;

        let c_target = std::ffi::CString::new(target).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "symlink target contains NUL")
        })?;
        let pid = std::process::id();

        let mut tmp_name = None;
        for _ in 0..64 {
            let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = format!(".libra-cplnk-{pid}-{seq}");
            let c_tmp = std::ffi::CString::new(candidate.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid temp symlink name")
            })?;
            // SAFETY: `parent_fd` is pinned and `c_target`/`c_tmp` are valid CStrings.
            let rc = unsafe { libc::symlinkat(c_target.as_ptr(), parent_fd, c_tmp.as_ptr()) };
            if rc == 0 {
                tmp_name = Some(c_tmp);
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }
        let Some(c_tmp) = tmp_name else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted temporary symlink filename attempts",
            ));
        };
        let mut cleanup = PinnedTempCleanup {
            parent_fd,
            name: &c_tmp,
            armed: true,
        };
        let st = Self::fstatat_nofollow(parent_fd, &c_tmp)?;
        let identity = stat_identity(&st);
        cleanup.armed = false;
        drop(cleanup);
        Ok((c_tmp, identity))
    }

    #[cfg(test)]
    fn write_file_atomic(
        &self,
        rel_path: &Path,
        content: &[u8],
        executable: bool,
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<Option<(u64, u64)>> {
        #[cfg(unix)]
        {
            let mut cursor = io::Cursor::new(content);
            self.write_file_from_reader_atomic(
                rel_path,
                &mut cursor,
                executable,
                None,
                preexisting_dirs,
                created_dirs,
            )
        }
        #[cfg(windows)]
        {
            let mut cursor = io::Cursor::new(content);
            self.write_file_from_reader_atomic(
                rel_path,
                &mut cursor,
                executable,
                None,
                preexisting_dirs,
                created_dirs,
            )
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (
                rel_path,
                content,
                executable,
                preexisting_dirs,
                created_dirs,
            );
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(test)]
    fn write_file_from_reader_atomic(
        &self,
        rel_path: &Path,
        reader: &mut impl io::Read,
        executable: bool,
        #[cfg(unix)] exact_mode: Option<libc::mode_t>,
        #[cfg(not(unix))] exact_permissions: Option<&fs::Permissions>,
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<Option<(u64, u64)>> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = self.ensure_parent_dir(&parents, preexisting_dirs, created_dirs)?;
            let (c_tmp, identity) = Self::stage_temp_file_in_dir(
                parent_fd.as_raw_fd(),
                reader,
                executable,
                exact_mode,
            )?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: parent_fd.as_raw_fd(),
                name: &c_tmp,
                armed: true,
            };

            // SAFETY: both names live in `parent_fd`; POSIX `renameat` atomically
            // replaces regular files/symlinks without following symlinks and fails
            // with `EISDIR` if `leaf` is an existing directory.
            let rc = unsafe {
                libc::renameat(
                    parent_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    parent_fd.as_raw_fd(),
                    leaf.as_ptr(),
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            cleanup.armed = false;
            Ok(identity)
        }
        #[cfg(windows)]
        {
            let _ = executable;
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent =
                self.ensure_parent_dir_windows(&parents, preexisting_dirs, created_dirs)?;
            let (temp_name, temp_identity) =
                Self::stage_temp_file_windows(&parent.dir, reader, exact_permissions)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: false,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                false,
                None,
            )? {
                cleanup.armed = false;
                Ok(Some(temp_identity))
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("'{}' could not be replaced", rel_path.display()),
                ))
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (
                rel_path,
                reader,
                executable,
                exact_permissions,
                preexisting_dirs,
                created_dirs,
            );
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(test)]
    fn write_symlink_atomic(
        &self,
        rel_path: &Path,
        target: &[u8],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<Option<(u64, u64)>> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = self.ensure_parent_dir(&parents, preexisting_dirs, created_dirs)?;
            let (c_tmp, identity) = Self::stage_temp_symlink_in_dir(parent_fd.as_raw_fd(), target)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: parent_fd.as_raw_fd(),
                name: &c_tmp,
                armed: true,
            };
            // SAFETY: both entries live in pinned `parent_fd`.
            let rc = unsafe {
                libc::renameat(
                    parent_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    parent_fd.as_raw_fd(),
                    leaf.as_ptr(),
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            cleanup.armed = false;
            Ok(identity)
        }
        #[cfg(windows)]
        {
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent =
                self.ensure_parent_dir_windows(&parents, preexisting_dirs, created_dirs)?;
            let (temp_name, temp_identity, temp_is_dir) =
                Self::stage_temp_symlink_windows(&parent.dir, target)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: temp_is_dir,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                true,
                None,
            )? {
                cleanup.armed = false;
                Ok(Some(temp_identity))
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("'{}' could not be replaced", rel_path.display()),
                ))
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, target, preexisting_dirs, created_dirs);
            Err(Self::non_unix_unsupported())
        }
    }

    /// Kernel-atomic no-replace file creation for paths captured as `Missing`
    /// (or `Directory` pruned during Pass 1). Fails atomically with
    /// [`ConditionalApplyWriteResult::ConcurrentConflict`] (`EEXIST`) if ANY
    /// entry exists at `rel_path`, leaving the concurrent entry untouched.
    fn write_file_atomic_noreplace(
        &self,
        rel_path: &Path,
        content: &[u8],
        executable: bool,
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<ConditionalApplyWriteResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = self.ensure_parent_dir(&parents, preexisting_dirs, created_dirs)?;
            let dfd = parent_fd.as_raw_fd();
            let mut cursor = io::Cursor::new(content);
            let (c_tmp, identity) =
                Self::stage_temp_file_in_dir(dfd, &mut cursor, executable, None)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };

            // SAFETY: both names live in pinned `dfd`; `linkat` atomically
            // fails with `EEXIST` if any entry exists at `leaf`.
            let rc = unsafe { libc::linkat(dfd, c_tmp.as_ptr(), dfd, leaf.as_ptr(), 0) };
            if rc == 0 {
                // `cleanup` unlinks `c_tmp` on drop, leaving `leaf` with nlink = 1.
                return Ok(ConditionalApplyWriteResult::Applied(identity));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
            }
            #[cfg(target_os = "linux")]
            if matches!(
                err.raw_os_error(),
                Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV | libc::EMLINK)
            ) {
                // SAFETY: `SYS_renameat2` with `RENAME_NOREPLACE` atomically fails
                // with `EEXIST` if `leaf` exists.
                let rn_rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dfd,
                        c_tmp.as_ptr(),
                        dfd,
                        leaf.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if rn_rc == 0 {
                    cleanup.armed = false;
                    return Ok(ConditionalApplyWriteResult::Applied(identity));
                }
                let rn_err = io::Error::last_os_error();
                if rn_err.kind() == io::ErrorKind::AlreadyExists {
                    return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
                }
                return Err(rn_err);
            }
            let _ = &mut cleanup;
            Err(err)
        }
        #[cfg(windows)]
        {
            let _ = executable;
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent =
                self.ensure_parent_dir_windows(&parents, preexisting_dirs, created_dirs)?;
            let mut cursor = io::Cursor::new(content);
            let (temp_name, temp_identity) =
                Self::stage_temp_file_windows(&parent.dir, &mut cursor, None)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: false,
                armed: true,
            };
            if Self::publish_noreplace_windows(
                &parent.dir,
                &leaf,
                &temp_name,
                temp_identity,
                false,
            )? {
                cleanup.armed = false;
                Ok(ConditionalApplyWriteResult::Applied(Some(temp_identity)))
            } else {
                Ok(ConditionalApplyWriteResult::ConcurrentConflict)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (
                rel_path,
                content,
                executable,
                preexisting_dirs,
                created_dirs,
            );
            Err(Self::non_unix_unsupported())
        }
    }

    /// Kernel-atomic no-replace symlink creation (`symlinkat`) for paths
    /// captured as `Missing` (or pruned `Directory`). Fails atomically with
    /// [`ConditionalApplyWriteResult::ConcurrentConflict`] (`EEXIST`) if ANY
    /// entry exists at `rel_path`.
    fn write_symlink_atomic_noreplace(
        &self,
        rel_path: &Path,
        target: &[u8],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<ConditionalApplyWriteResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let c_target = std::ffi::CString::new(target).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "symlink target contains NUL")
            })?;
            let parent_fd = self.ensure_parent_dir(&parents, preexisting_dirs, created_dirs)?;
            let dfd = parent_fd.as_raw_fd();
            // SAFETY: `dfd` is pinned and `c_target`/`leaf` are valid CStrings;
            // `symlinkat` atomically fails with `EEXIST` if any entry exists at `leaf`.
            let rc = unsafe { libc::symlinkat(c_target.as_ptr(), dfd, leaf.as_ptr()) };
            if rc == 0 {
                let identity = Self::fstatat_nofollow(dfd, &leaf)
                    .ok()
                    .filter(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFLNK)
                    .and_then(|st| stat_identity(&st));
                return Ok(ConditionalApplyWriteResult::Applied(identity));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
            }
            Err(err)
        }
        #[cfg(windows)]
        {
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent =
                self.ensure_parent_dir_windows(&parents, preexisting_dirs, created_dirs)?;
            let (temp_name, temp_identity, temp_is_dir) =
                Self::stage_temp_symlink_windows(&parent.dir, target)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: temp_is_dir,
                armed: true,
            };
            if Self::publish_noreplace_windows(&parent.dir, &leaf, &temp_name, temp_identity, true)?
            {
                cleanup.armed = false;
                Ok(ConditionalApplyWriteResult::Applied(Some(temp_identity)))
            } else {
                Ok(ConditionalApplyWriteResult::ConcurrentConflict)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, target, preexisting_dirs, created_dirs);
            Err(Self::non_unix_unsupported())
        }
    }

    /// Conditionally replace an existing regular file or symlink captured in
    /// `pre_expectation` by staging the new regular file inside `parent_fd` and
    /// executing kernel-atomic `RENAME_EXCHANGE` + post-swap verification. If a
    /// concurrent user modified or replaced `leaf` since snapshot, swaps their
    /// exact entry back with zero data loss and returns `ConcurrentConflict`.
    fn exchange_write_file_conditional(
        &self,
        rel_path: &Path,
        content: &[u8],
        executable: bool,
        pre_expectation: &AppliedPathExpectation,
    ) -> io::Result<ConditionalApplyWriteResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                    return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
                }
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let dfd = parent_fd.as_raw_fd();
            let mut cursor = io::Cursor::new(content);
            let (c_tmp, new_identity) =
                Self::stage_temp_file_in_dir(dfd, &mut cursor, executable, None)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };
            match self.exchange_staged_with_leaf_conditional(
                dfd,
                &c_tmp,
                &mut cleanup,
                &leaf,
                pre_expectation,
            )? {
                AtomicRollbackResult::Reverted => {
                    Ok(ConditionalApplyWriteResult::Applied(new_identity))
                }
                AtomicRollbackResult::PreservedConcurrent => {
                    Ok(ConditionalApplyWriteResult::ConcurrentConflict)
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = executable;
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let mut cursor = io::Cursor::new(content);
            let (temp_name, temp_identity) =
                Self::stage_temp_file_windows(&parent.dir, &mut cursor, None)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: false,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                false,
                Some(pre_expectation),
            )? {
                cleanup.armed = false;
                Ok(ConditionalApplyWriteResult::Applied(Some(temp_identity)))
            } else {
                Ok(ConditionalApplyWriteResult::ConcurrentConflict)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, content, executable, pre_expectation);
            Err(Self::non_unix_unsupported())
        }
    }

    /// Conditionally replace an existing regular file or symlink captured in
    /// `pre_expectation` with a new symlink via staged `RENAME_EXCHANGE` +
    /// post-swap verification. Swaps any concurrent modification back intact.
    fn exchange_write_symlink_conditional(
        &self,
        rel_path: &Path,
        target: &[u8],
        pre_expectation: &AppliedPathExpectation,
    ) -> io::Result<ConditionalApplyWriteResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => {
                    return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
                }
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let dfd = parent_fd.as_raw_fd();
            let (c_tmp, new_identity) = Self::stage_temp_symlink_in_dir(dfd, target)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };
            match self.exchange_staged_with_leaf_conditional(
                dfd,
                &c_tmp,
                &mut cleanup,
                &leaf,
                pre_expectation,
            )? {
                AtomicRollbackResult::Reverted => {
                    Ok(ConditionalApplyWriteResult::Applied(new_identity))
                }
                AtomicRollbackResult::PreservedConcurrent => {
                    Ok(ConditionalApplyWriteResult::ConcurrentConflict)
                }
            }
        }
        #[cfg(windows)]
        {
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Ok(ConditionalApplyWriteResult::ConcurrentConflict);
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let (temp_name, temp_identity, temp_is_dir) =
                Self::stage_temp_symlink_windows(&parent.dir, target)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: temp_is_dir,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                true,
                Some(pre_expectation),
            )? {
                cleanup.armed = false;
                Ok(ConditionalApplyWriteResult::Applied(Some(temp_identity)))
            } else {
                Ok(ConditionalApplyWriteResult::ConcurrentConflict)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, target, pre_expectation);
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(unix)]
    fn ensure_parent_dir_for_restore(
        &self,
        parents: &[std::ffi::CString],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<Option<std::os::fd::OwnedFd>> {
        use std::{
            ffi::OsStr,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        let mut cur_fd = Self::dup_fd_cloexec(self.root_fd.as_raw_fd())?;
        let mut cur_rel = PathBuf::new();
        for comp in parents {
            cur_rel.push(OsStr::from_bytes(comp.as_bytes()));
            // SAFETY: `cur_fd` is a pinned directory fd and `comp` is one safe component.
            let next_raw = unsafe {
                libc::openat(
                    cur_fd.as_raw_fd(),
                    comp.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_raw >= 0 {
                // SAFETY: `next_raw` is a newly opened directory descriptor.
                cur_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
                continue;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                // SAFETY: `cur_fd` is pinned and `comp` is a valid single component.
                let mk_rc = unsafe { libc::mkdirat(cur_fd.as_raw_fd(), comp.as_ptr(), 0o777) };
                if mk_rc == 0 {
                    if !preexisting_dirs.contains(&cur_rel) && !created_dirs.contains(&cur_rel) {
                        created_dirs.push(cur_rel.clone());
                    }
                } else {
                    let mk_err = io::Error::last_os_error();
                    if mk_err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(mk_err);
                    }
                }
                // SAFETY: `cur_fd` is pinned; reopen with O_DIRECTORY | O_NOFOLLOW.
                let reopened = unsafe {
                    libc::openat(
                        cur_fd.as_raw_fd(),
                        comp.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if reopened < 0 {
                    let reopen_err = io::Error::last_os_error();
                    if Self::is_symlink_component(cur_fd.as_raw_fd(), comp, &reopen_err)
                        || reopen_err.raw_os_error() == Some(libc::ENOTDIR)
                    {
                        return Ok(None);
                    }
                    return Err(reopen_err);
                }
                // SAFETY: `reopened` is a newly opened directory descriptor.
                cur_fd = unsafe { OwnedFd::from_raw_fd(reopened) };
            } else if Self::is_symlink_component(cur_fd.as_raw_fd(), comp, &err)
                || err.raw_os_error() == Some(libc::ENOTDIR)
            {
                return Ok(None);
            } else {
                return Err(err);
            }
        }
        Ok(Some(cur_fd))
    }

    /// Restore a regular file that cherry-pick removed (`AppliedPathExpectation::Removed`)
    /// using kernel-atomic non-overwriting creation (`linkat` + `unlinkat`, falling back
    /// to `renameat2(RENAME_NOREPLACE)` on Linux filesystems without hard-link support).
    /// Fails atomically with `PreservedConcurrent` if ANY entry already exists at `rel_path`.
    fn restore_removed_file_atomic_noreplace(
        &self,
        rel_path: &Path,
        reader: &mut impl io::Read,
        executable: bool,
        #[cfg(unix)] exact_mode: Option<libc::mode_t>,
        #[cfg(not(unix))] exact_permissions: Option<&fs::Permissions>,
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let Some(parent_fd) =
                self.ensure_parent_dir_for_restore(&parents, preexisting_dirs, created_dirs)?
            else {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            };
            let dfd = parent_fd.as_raw_fd();
            // Stage the complete backup (inline or spilled) into a private temp
            // name inside `parent_fd` BEFORE touching `leaf`.
            let (c_tmp, _) = Self::stage_temp_file_in_dir(dfd, reader, executable, exact_mode)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };

            // SAFETY: both names live in pinned `parent_fd`; `linkat` atomically
            // fails with `EEXIST` if any entry exists at `leaf`.
            let rc = unsafe { libc::linkat(dfd, c_tmp.as_ptr(), dfd, leaf.as_ptr(), 0) };
            if rc == 0 {
                // `cleanup` unlinks `c_tmp` on drop, leaving `leaf` with nlink = 1.
                return Ok(AtomicRollbackResult::Reverted);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            }
            #[cfg(target_os = "linux")]
            if matches!(
                err.raw_os_error(),
                Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EXDEV | libc::EMLINK)
            ) {
                // SAFETY: `SYS_renameat2` with `RENAME_NOREPLACE` atomically fails
                // with `EEXIST` if `leaf` exists.
                let rn_rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dfd,
                        c_tmp.as_ptr(),
                        dfd,
                        leaf.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if rn_rc == 0 {
                    cleanup.armed = false;
                    return Ok(AtomicRollbackResult::Reverted);
                }
                let rn_err = io::Error::last_os_error();
                if rn_err.kind() == io::ErrorKind::AlreadyExists {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
                return Err(rn_err);
            }
            let _ = &mut cleanup;
            Err(err)
        }
        #[cfg(windows)]
        {
            let _ = executable;
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let Some(parent) = self.ensure_parent_dir_for_restore_windows(
                &parents,
                preexisting_dirs,
                created_dirs,
            )?
            else {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            };
            let (temp_name, temp_identity) =
                Self::stage_temp_file_windows(&parent.dir, reader, exact_permissions)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: false,
                armed: true,
            };
            if Self::publish_noreplace_windows(
                &parent.dir,
                &leaf,
                &temp_name,
                temp_identity,
                false,
            )? {
                cleanup.armed = false;
                Ok(AtomicRollbackResult::Reverted)
            } else {
                Ok(AtomicRollbackResult::PreservedConcurrent)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (
                rel_path,
                reader,
                executable,
                exact_permissions,
                preexisting_dirs,
                created_dirs,
            );
            Err(Self::non_unix_unsupported())
        }
    }

    /// Restore a symlink that cherry-pick removed (`AppliedPathExpectation::Removed`)
    /// using kernel-atomic `symlinkat` (fails atomically with `EEXIST` if anything exists).
    fn restore_removed_symlink_atomic_noreplace(
        &self,
        rel_path: &Path,
        target: &[u8],
        preexisting_dirs: &HashSet<PathBuf>,
        created_dirs: &mut Vec<PathBuf>,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let c_target = std::ffi::CString::new(target).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "symlink target contains NUL")
            })?;
            let Some(parent_fd) =
                self.ensure_parent_dir_for_restore(&parents, preexisting_dirs, created_dirs)?
            else {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            };
            // SAFETY: `parent_fd` is pinned and `c_target`/`leaf` are valid CStrings;
            // `symlinkat` atomically fails with `EEXIST` if any entry exists at `leaf`.
            let rc =
                unsafe { libc::symlinkat(c_target.as_ptr(), parent_fd.as_raw_fd(), leaf.as_ptr()) };
            if rc == 0 {
                return Ok(AtomicRollbackResult::Reverted);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            }
            Err(err)
        }
        #[cfg(windows)]
        {
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let Some(parent) = self.ensure_parent_dir_for_restore_windows(
                &parents,
                preexisting_dirs,
                created_dirs,
            )?
            else {
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            };
            let (temp_name, temp_identity, temp_is_dir) =
                Self::stage_temp_symlink_windows(&parent.dir, target)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: temp_is_dir,
                armed: true,
            };
            if Self::publish_noreplace_windows(&parent.dir, &leaf, &temp_name, temp_identity, true)?
            {
                cleanup.armed = false;
                Ok(AtomicRollbackResult::Reverted)
            } else {
                Ok(AtomicRollbackResult::PreservedConcurrent)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, target, preexisting_dirs, created_dirs);
            Err(Self::non_unix_unsupported())
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_sigio_ignored_for_lease_breaks() -> io::Result<()> {
        static SIGIO_INIT: std::sync::OnceLock<Result<(), i32>> = std::sync::OnceLock::new();
        let res = *SIGIO_INIT.get_or_init(|| {
            // SAFETY: `libc::sigaction` is initialized with `SIG_IGN` and an
            // empty signal mask. Ignoring `SIGIO` prevents Linux lease-break
            // notifications from terminating the process (its default action)
            // while still causing `fcntl(fd, F_GETLEASE)` to transition away
            // from `F_RDLCK` when another process attempts a conflicting open.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = libc::SIG_IGN;
                if libc::sigemptyset(&mut sa.sa_mask) != 0 {
                    return Err(io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EINVAL));
                }
                sa.sa_flags = 0;
                if libc::sigaction(libc::SIGIO, &sa, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EINVAL));
                }
            }
            Ok(())
        });
        res.map_err(io::Error::from_raw_os_error)
    }

    #[cfg(target_os = "linux")]
    fn verify_and_retire_quarantined_entry_linux(
        &self,
        dir_fd: std::os::fd::RawFd,
        quarantine_name: &std::ffi::CStr,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<QuarantinedVerifyOutcome> {
        use std::os::fd::AsRawFd;

        match expectation {
            AppliedPathExpectation::Removed => {
                Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None })
            }
            AppliedPathExpectation::RegularFile {
                sha256,
                len,
                applied_identity,
            } => {
                // Open `quarantine_name` directly via `openat(O_RDONLY | O_NOFOLLOW |
                // O_NONBLOCK | O_CLOEXEC)` and verify `fstat(qfile)` matches a regular
                // file with the expected `(st_dev, st_ino)` and byte length.
                let (mut qfile, open_st) = match Self::open_regular_readonly_in_dir(
                    dir_fd,
                    quarantine_name,
                    &quarantine_name.to_string_lossy(),
                ) {
                    Ok(pair) => pair,
                    Err(_) => {
                        return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                            _held_lease: None,
                        });
                    }
                };
                if (open_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                if let Some(expected_id) = applied_identity
                    && stat_identity(&open_st) != Some(*expected_id)
                {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                let open_len = u64::try_from(open_st.st_size).unwrap_or(u64::MAX);
                if open_len != *len {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }

                // Codex R10 P1 #1: require a same-filesystem pinned quarantine
                // directory so retired regular files retain `st_nlink == 1`
                // instead of being unlinked into `nlink == 0`.
                let Some(qdir_fd) = self.quarantine_dir_fd.as_ref().map(AsRawFd::as_raw_fd) else {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                };

                // Codex R9 P1: ensure `SIGIO` is safely ignored BEFORE taking an
                // `F_RDLCK` lease so a competing writable open triggers lease break
                // (detectable via `F_GETLEASE`) instead of killing the process.
                if Self::ensure_sigio_ignored_for_lease_breaks().is_err() {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }

                // Acquire a kernel read lease (`F_SETLEASE(F_RDLCK)`) BEFORE hashing.
                // `F_RDLCK` allows concurrent `O_RDONLY` readers, and immediately fails
                // with `EAGAIN` if ANY process holds an open writable FD (`O_WRONLY` or
                // `O_RDWR`) to this inode. Fail closed on ANY lease error (`EAGAIN`,
                // `EACCES`, `EINVAL`, `EOPNOTSUPP`, etc.).
                // SAFETY: `qfile` is a valid open `O_RDONLY` regular-file fd owned by us.
                let lease_rc = unsafe {
                    libc::fcntl(
                        qfile.as_raw_fd(),
                        libc::F_SETLEASE,
                        libc::F_RDLCK as libc::c_int,
                    )
                };
                if lease_rc < 0 {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                let lease_guard = ReadLeaseGuard {
                    fd: qfile.as_raw_fd(),
                };

                // While still holding the `F_RDLCK` lease on `qfile`, hash and verify
                // `(len, sha256)` matches the pre-apply snapshot expectation.
                let hash_matched =
                    match Self::hash_regular_file_fd_bounded(&mut qfile, open_len, *len) {
                        Ok(Some(cur_sha)) => cur_sha == *sha256,
                        Ok(None) | Err(_) => false,
                    };
                if !hash_matched {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                        _held_lease: Some((lease_guard, qfile)),
                    });
                }

                // Verify the kernel read lease remained intact BEFORE retiring.
                // SAFETY: `qfile` is our valid open descriptor holding the read lease.
                let cur_lease = unsafe { libc::fcntl(qfile.as_raw_fd(), libc::F_GETLEASE) };
                if cur_lease != libc::F_RDLCK as libc::c_int {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                        _held_lease: Some((lease_guard, qfile)),
                    });
                }

                // Codex R10 P1 #1: NEVER `unlinkat` the old regular file into
                // `nlink == 0`. Atomically move `quarantine_name` out of the
                // worktree directory into `.libra/cherry-pick-quarantine/` via
                // `RENAME_NOREPLACE`, preserving `st_nlink == 1`. Then re-check
                // `F_GETLEASE` WHILE STILL HOLDING `ReadLeaseGuard`:
                // - If a racing writer hit `break_lease()` right across the
                //   rename, `st_nlink` is still 1 so we move it right back to
                //   `quarantine_name` and return `MismatchPreserve` WITH
                //   `_held_lease` so the caller swaps it back to `leaf` BEFORE
                //   releasing the lease!
                // - If the lease stayed intact, releasing `ReadLeaseGuard` still
                //   keeps the inode linked at `.libra/cherry-pick-quarantine/<q>`,
                //   so even a kernel-preempted late writer's bytes land in a
                //   recoverable linked file (cherry-pick never unlinks retired
                //   regular-file inodes online; cleanup is left to explicit
                //   offline maintenance).
                let now_secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let q_archive = Self::format_quarantine_entry_name(now_secs, *len, sha256)?;
                // SAFETY: `dir_fd` and `qdir_fd` are pinned directory fds on the
                // same filesystem and both names are single safe CStrings.
                let mv_rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dir_fd,
                        quarantine_name.as_ptr(),
                        qdir_fd,
                        q_archive.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if mv_rc < 0 {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                        _held_lease: Some((lease_guard, qfile)),
                    });
                }

                // Re-check `F_GETLEASE` AFTER moving into `qdir_fd` while STILL
                // holding `ReadLeaseGuard`.
                // SAFETY: `qfile` still holds our `F_RDLCK` lease.
                let post_mv_lease = unsafe { libc::fcntl(qfile.as_raw_fd(), libc::F_GETLEASE) };
                if post_mv_lease != libc::F_RDLCK as libc::c_int {
                    // Move back to `quarantine_name` while the writer is still
                    // blocked in `break_lease()`; caller will swap back to `leaf`
                    // BEFORE dropping `_held_lease`.
                    // SAFETY: both directory fds are pinned and same-mount.
                    let back_rc = unsafe {
                        libc::syscall(
                            libc::SYS_renameat2,
                            qdir_fd,
                            q_archive.as_ptr(),
                            dir_fd,
                            quarantine_name.as_ptr(),
                            libc::RENAME_NOREPLACE,
                        )
                    };
                    if back_rc == 0 {
                        return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                            _held_lease: Some((lease_guard, qfile)),
                        });
                    }
                    let back_err = io::Error::last_os_error();
                    drop(lease_guard);
                    drop(qfile);
                    return Err(io::Error::other(format!(
                        "failed to restore lease-broken quarantine entry '{}': {back_err}",
                        q_archive.to_string_lossy()
                    )));
                }

                drop(lease_guard);
                drop(qfile);
                Ok(QuarantinedVerifyOutcome::VerifiedAndRetired)
            }
            AppliedPathExpectation::Symlink {
                target,
                applied_identity,
            } => {
                let st = match Self::fstatat_nofollow(dir_fd, quarantine_name) {
                    Ok(st) => st,
                    Err(_) => {
                        return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                            _held_lease: None,
                        });
                    }
                };
                if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                if let Some(expected_id) = applied_identity
                    && stat_identity(&st) != Some(*expected_id)
                {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                let cur_target = match Self::readlink_in_dir(dir_fd, quarantine_name) {
                    Ok(cur) => cur,
                    Err(_) => {
                        return Ok(QuarantinedVerifyOutcome::MismatchPreserve {
                            _held_lease: None,
                        });
                    }
                };
                if cur_target != *target {
                    return Ok(QuarantinedVerifyOutcome::MismatchPreserve { _held_lease: None });
                }
                // SAFETY: `dir_fd` is pinned and `quarantine_name` is our verified
                // symlink (symlinks cannot be opened for writing via an open FD).
                let ul_rc = unsafe { libc::unlinkat(dir_fd, quarantine_name.as_ptr(), 0) };
                if ul_rc == 0 {
                    Ok(QuarantinedVerifyOutcome::VerifiedAndRetired)
                } else {
                    let ul_err = io::Error::last_os_error();
                    if ul_err.kind() == io::ErrorKind::NotFound {
                        Ok(QuarantinedVerifyOutcome::VerifiedAndRetired)
                    } else {
                        Err(ul_err)
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    fn exchange_staged_with_leaf_conditional(
        &self,
        dfd: std::os::fd::RawFd,
        c_tmp: &std::ffi::CStr,
        cleanup: &mut PinnedTempCleanup<'_>,
        leaf: &std::ffi::CStr,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: both names live in pinned `dfd`. `RENAME_EXCHANGE` atomically
            // installs our fully-staged backup at `leaf` AND preserves whatever was
            // at `leaf` at the exact instant of the swap at `c_tmp` without unlinking.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    dfd,
                    c_tmp.as_ptr(),
                    dfd,
                    leaf.as_ptr(),
                    libc::RENAME_EXCHANGE,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                ) {
                    // Fail closed when the filesystem does not support atomic
                    // `RENAME_EXCHANGE`: refuse destructive overwrite and preserve
                    // the existing entry with a warning.
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
                return Err(err);
            }
            // Disarm temp cleanup immediately while `c_tmp` holds the swapped-out
            // live entry so we never unlink a concurrent user modification or an
            // open-FD writer's inode on error.
            cleanup.armed = false;

            let _held_lease =
                match self.verify_and_retire_quarantined_entry_linux(dfd, c_tmp, expectation)? {
                    QuarantinedVerifyOutcome::VerifiedAndRetired => {
                        // Proven zero concurrent edit and zero open writable FDs
                        // under an intact `F_RDLCK` lease; `c_tmp` was retired
                        // into `.libra/cherry-pick-quarantine/` (or unlinked for
                        // symlinks), so keep `cleanup.armed = false`.
                        return Ok(AtomicRollbackResult::Reverted);
                    }
                    QuarantinedVerifyOutcome::MismatchPreserve { _held_lease } => _held_lease,
                };

            // Concurrent modification, active open writable FD, or lease break
            // detected! The user's exact live inode is intact at `c_tmp`;
            // atomically swap it right back to `leaf` BEFORE `_held_lease` drops.
            // SAFETY: both names live in pinned `dfd`.
            let back_rc = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    dfd,
                    c_tmp.as_ptr(),
                    dfd,
                    leaf.as_ptr(),
                    libc::RENAME_EXCHANGE,
                )
            };
            if back_rc == 0 {
                // `c_tmp` holds our unused backup again; re-arm cleanup to unlink it.
                cleanup.armed = true;
                drop(_held_lease);
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            }
            let back_err = io::Error::last_os_error();
            if back_err.kind() == io::ErrorKind::NotFound {
                // `leaf` was removed right after the exchange; restore the user's
                // entry via non-overwriting rename.
                // SAFETY: both names live in pinned `dfd`.
                let nr_rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dfd,
                        c_tmp.as_ptr(),
                        dfd,
                        leaf.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if nr_rc == 0 {
                    drop(_held_lease);
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            }
            drop(_held_lease);
            // Leave `cleanup.armed = false` so the user's entry at `c_tmp` is NEVER lost.
            Err(io::Error::other(format!(
                "failed to swap back concurrent modification from '{}': {back_err}",
                c_tmp.to_string_lossy()
            )))
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Codex R10 P1 #2: non-Linux Unix platforms lack atomic
            // `RENAME_EXCHANGE` and `F_SETLEASE`, so both regular-file AND
            // symlink check-then-rename would be non-atomic. Fail closed BEFORE
            // renaming any existing entry.
            let _ = (dfd, c_tmp, cleanup, leaf);
            match expectation {
                AppliedPathExpectation::RegularFile { .. }
                | AppliedPathExpectation::Symlink { .. } => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "safe atomic conditional worktree replacement requires Linux RENAME_EXCHANGE and F_SETLEASE",
                )),
                AppliedPathExpectation::Removed => Ok(AtomicRollbackResult::PreservedConcurrent),
            }
        }
    }

    /// Stage the entire pre-op regular file backup inside `parent_fd` first,
    /// then conditionally swap it onto `leaf` via `RENAME_EXCHANGE` (Linux)
    /// while verifying that the exact swapped-out entry matches `expectation`.
    fn exchange_restore_file_conditional(
        &self,
        rel_path: &Path,
        reader: &mut impl io::Read,
        executable: bool,
        #[cfg(unix)] exact_mode: Option<libc::mode_t>,
        #[cfg(not(unix))] exact_permissions: Option<&fs::Permissions>,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing
                | DirWalkOutcome::NotDirectory
                | DirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            let dfd = parent_fd.as_raw_fd();
            let (c_tmp, _) = Self::stage_temp_file_in_dir(dfd, reader, executable, exact_mode)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };
            self.exchange_staged_with_leaf_conditional(
                dfd,
                &c_tmp,
                &mut cleanup,
                &leaf,
                expectation,
            )
        }
        #[cfg(windows)]
        {
            let _ = executable;
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing
                | WindowsDirWalkOutcome::NotDirectory
                | WindowsDirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            let (temp_name, temp_identity) =
                Self::stage_temp_file_windows(&parent.dir, reader, exact_permissions)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: false,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                false,
                Some(expectation),
            )? {
                cleanup.armed = false;
                Ok(AtomicRollbackResult::Reverted)
            } else {
                Ok(AtomicRollbackResult::PreservedConcurrent)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, reader, executable, exact_permissions, expectation);
            Err(Self::non_unix_unsupported())
        }
    }

    /// Stage the pre-op symlink inside `parent_fd` first, then conditionally
    /// swap it onto `leaf` via `RENAME_EXCHANGE` (Linux) while verifying that
    /// the exact swapped-out entry matches `expectation`.
    fn exchange_restore_symlink_conditional(
        &self,
        rel_path: &Path,
        target: &[u8],
        expectation: &AppliedPathExpectation,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing
                | DirWalkOutcome::NotDirectory
                | DirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            let dfd = parent_fd.as_raw_fd();
            let (c_tmp, _) = Self::stage_temp_symlink_in_dir(dfd, target)?;
            let mut cleanup = PinnedTempCleanup {
                parent_fd: dfd,
                name: &c_tmp,
                armed: true,
            };
            self.exchange_staged_with_leaf_conditional(
                dfd,
                &c_tmp,
                &mut cleanup,
                &leaf,
                expectation,
            )
        }
        #[cfg(windows)]
        {
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing
                | WindowsDirWalkOutcome::NotDirectory
                | WindowsDirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            let (temp_name, temp_identity, temp_is_dir) =
                Self::stage_temp_symlink_windows(&parent.dir, target)?;
            let mut cleanup = PinnedWindowsTempCleanup {
                parent: &parent.dir,
                name: temp_name.clone(),
                identity: Some(temp_identity),
                directory: temp_is_dir,
                armed: true,
            };
            if self.replace_entry_windows(
                &parent.dir,
                &leaf,
                rel_path,
                &temp_name,
                temp_identity,
                true,
                Some(expectation),
            )? {
                cleanup.armed = false;
                Ok(AtomicRollbackResult::Reverted)
            } else {
                Ok(AtomicRollbackResult::PreservedConcurrent)
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, target, expectation);
            Err(Self::non_unix_unsupported())
        }
    }

    /// Conditionally remove a file or symlink that cherry-pick created at an
    /// originally-missing path by atomically moving `leaf` to a private
    /// quarantine name (`RENAME_NOREPLACE` on Linux), verifying `(dev, ino)` +
    /// content against `expectation`, and either unlinking the verified
    /// quarantine entry or restoring it back to `leaf` with zero data loss.
    fn quarantine_unlink_conditional(
        &self,
        rel_path: &Path,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<AtomicRollbackResult> {
        self.quarantine_unlink_conditional_inner(rel_path, expectation, true)
    }

    /// Conditionally remove a tracked file or symlink during APPLY, verifying
    /// that the quarantined entry STILL matches its snapshot `pre_expectation`.
    /// Unlike rollback, an unexpected absence (`NotFound`) is treated as a
    /// concurrent modification (`PreservedConcurrent`) rather than success.
    fn quarantine_remove_conditional(
        &self,
        rel_path: &Path,
        pre_expectation: &AppliedPathExpectation,
    ) -> io::Result<AtomicRollbackResult> {
        self.quarantine_unlink_conditional_inner(rel_path, pre_expectation, false)
    }

    fn quarantine_unlink_conditional_inner(
        &self,
        rel_path: &Path,
        expectation: &AppliedPathExpectation,
        allow_already_missing: bool,
    ) -> io::Result<AtomicRollbackResult> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing => {
                    return Ok(if allow_already_missing {
                        AtomicRollbackResult::Reverted
                    } else {
                        AtomicRollbackResult::PreservedConcurrent
                    });
                }
                DirWalkOutcome::NotDirectory | DirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            let dfd = parent_fd.as_raw_fd();

            #[cfg(target_os = "linux")]
            {
                use std::sync::atomic::Ordering;

                let pid = std::process::id();
                let mut quarantine_name = None;
                for _ in 0..64 {
                    let seq = PINNED_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let candidate = format!(".libra-cp-q-{pid}-{seq}");
                    let c_quar = std::ffi::CString::new(candidate.as_bytes()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid quarantine name")
                    })?;
                    // SAFETY: both names live in pinned `dfd`. `RENAME_NOREPLACE`
                    // moves `leaf` into a private quarantine name without unlinking
                    // it or clobbering any existing entry.
                    let rc = unsafe {
                        libc::syscall(
                            libc::SYS_renameat2,
                            dfd,
                            leaf.as_ptr(),
                            dfd,
                            c_quar.as_ptr(),
                            libc::RENAME_NOREPLACE,
                        )
                    };
                    if rc == 0 {
                        quarantine_name = Some(c_quar);
                        break;
                    }
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    if err.kind() == io::ErrorKind::NotFound {
                        return Ok(if allow_already_missing {
                            AtomicRollbackResult::Reverted
                        } else {
                            AtomicRollbackResult::PreservedConcurrent
                        });
                    }
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                    ) {
                        return Ok(AtomicRollbackResult::PreservedConcurrent);
                    }
                    return Err(err);
                }
                let Some(c_quar) = quarantine_name else {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "exhausted quarantine filename attempts during conditional removal",
                    ));
                };

                let _held_lease = match self.verify_and_retire_quarantined_entry_linux(
                    dfd,
                    &c_quar,
                    expectation,
                )? {
                    QuarantinedVerifyOutcome::VerifiedAndRetired => {
                        return Ok(AtomicRollbackResult::Reverted);
                    }
                    QuarantinedVerifyOutcome::MismatchPreserve { _held_lease } => _held_lease,
                };

                // Concurrent user modified/replaced `leaf`, holds an open
                // writable FD, or broke our lease! Move the exact live inode
                // right back to `leaf` BEFORE `_held_lease` drops.
                // SAFETY: both names live in pinned `dfd`.
                let back_rc = unsafe {
                    libc::syscall(
                        libc::SYS_renameat2,
                        dfd,
                        c_quar.as_ptr(),
                        dfd,
                        leaf.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                };
                if back_rc == 0 {
                    drop(_held_lease);
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
                let back_err = io::Error::last_os_error();
                drop(_held_lease);
                Err(io::Error::other(format!(
                    "failed to restore concurrent modification from quarantine '{}': {back_err}",
                    c_quar.to_string_lossy()
                )))
            }
            #[cfg(not(target_os = "linux"))]
            {
                // Codex R10 P1 #2: non-Linux Unix platforms lack atomic
                // `RENAME_NOREPLACE` quarantine and `F_SETLEASE`, so both
                // regular-file AND symlink check-then-unlink would be
                // non-atomic. Fail closed BEFORE unlinking any existing entry.
                let _ = (dfd, &leaf, allow_already_missing);
                match expectation {
                    AppliedPathExpectation::RegularFile { .. }
                    | AppliedPathExpectation::Symlink { .. } => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "safe atomic conditional worktree removal requires Linux RENAME_NOREPLACE and F_SETLEASE",
                    )),
                    AppliedPathExpectation::Removed => {
                        Ok(AtomicRollbackResult::PreservedConcurrent)
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            use crate::utils::windows_fs;

            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing => {
                    return Ok(if allow_already_missing {
                        AtomicRollbackResult::Reverted
                    } else {
                        AtomicRollbackResult::PreservedConcurrent
                    });
                }
                WindowsDirWalkOutcome::NotDirectory | WindowsDirWalkOutcome::SymlinkAncestor(_) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
            };
            if !self.verify_entry_matches_expectation_windows(
                &parent.dir,
                &leaf,
                rel_path,
                expectation,
            )? {
                // A missing entry during rollback (`allow_already_missing`) is
                // already in the desired state, mirroring the Unix quarantine
                // rename's `NotFound` path. Otherwise an existing entry simply
                // no longer matches the expectation and must be preserved.
                if matches!(
                    windows_fs::inspect_entry_at(&parent.dir, &leaf),
                    Err(ref err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        )
                ) {
                    return Ok(if allow_already_missing {
                        AtomicRollbackResult::Reverted
                    } else {
                        AtomicRollbackResult::PreservedConcurrent
                    });
                }
                return Ok(AtomicRollbackResult::PreservedConcurrent);
            }
            let entry = match windows_fs::inspect_entry_at(&parent.dir, &leaf) {
                Ok(entry) if windows_entry_matches_expectation_kind(&entry, expectation) => entry,
                Ok(_) => return Ok(AtomicRollbackResult::PreservedConcurrent),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(if allow_already_missing {
                        AtomicRollbackResult::Reverted
                    } else {
                        AtomicRollbackResult::PreservedConcurrent
                    });
                }
                Err(err) if windows_is_sharing_conflict(&err) => {
                    return Ok(AtomicRollbackResult::PreservedConcurrent);
                }
                Err(err) => return Err(err),
            };
            match windows_fs::remove_entry_at(&parent.dir, &leaf, entry.identity, entry.directory) {
                Ok(()) => Ok(AtomicRollbackResult::Reverted),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::InvalidData
                            | io::ErrorKind::DirectoryNotEmpty
                    ) || windows_is_sharing_conflict(&err) =>
                {
                    if err.kind() == io::ErrorKind::NotFound && allow_already_missing {
                        Ok(AtomicRollbackResult::Reverted)
                    } else {
                        Ok(AtomicRollbackResult::PreservedConcurrent)
                    }
                }
                Err(err) => Err(err),
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, expectation, allow_already_missing);
            Err(Self::non_unix_unsupported())
        }
    }

    fn path_matches_applied_expectation(
        &self,
        rel_path: &Path,
        expectation: &AppliedPathExpectation,
    ) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            if matches!(expectation, AppliedPathExpectation::Removed) {
                if !matches!(self.inspect_nofollow(rel_path)?, PinnedEntryKind::Missing) {
                    return Ok(false);
                }
                for anc in strict_ancestors(rel_path) {
                    match self.inspect_nofollow(&anc)? {
                        PinnedEntryKind::Directory | PinnedEntryKind::Missing => {}
                        PinnedEntryKind::RegularFile { .. }
                        | PinnedEntryKind::Symlink
                        | PinnedEntryKind::Other => return Ok(false),
                    }
                }
                return Ok(true);
            }
            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing
                | DirWalkOutcome::NotDirectory
                | DirWalkOutcome::SymlinkAncestor(_) => return Ok(false),
            };
            Self::verify_dir_entry_matches_expectation(parent_fd.as_raw_fd(), &leaf, expectation)
        }
        #[cfg(windows)]
        {
            if matches!(expectation, AppliedPathExpectation::Removed) {
                if !matches!(self.inspect_nofollow(rel_path)?, PinnedEntryKind::Missing) {
                    return Ok(false);
                }
                for anc in strict_ancestors(rel_path) {
                    match self.inspect_nofollow(&anc)? {
                        PinnedEntryKind::Directory | PinnedEntryKind::Missing => {}
                        PinnedEntryKind::RegularFile { .. }
                        | PinnedEntryKind::Symlink
                        | PinnedEntryKind::Other => return Ok(false),
                    }
                }
                return Ok(true);
            }
            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing
                | WindowsDirWalkOutcome::NotDirectory
                | WindowsDirWalkOutcome::SymlinkAncestor(_) => return Ok(false),
            };
            self.verify_entry_matches_expectation_windows(&parent.dir, &leaf, rel_path, expectation)
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = (rel_path, expectation);
            Err(Self::non_unix_unsupported())
        }
    }

    fn unlink_file(&self, rel_path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_path)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => return Ok(false),
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to unlink through symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            // SAFETY: `parent_fd` is pinned and `leaf` is a single safe component.
            let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), leaf.as_ptr(), 0) };
            if rc == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(false);
            }
            Err(err)
        }
        #[cfg(windows)]
        {
            use crate::utils::windows_fs;

            let (parents, leaf) = Self::split_windows_components(rel_path)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Ok(false);
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to unlink through symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let entry = match windows_fs::inspect_entry_at(&parent.dir, &leaf) {
                Ok(entry) => entry,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(err),
            };
            if entry.directory && !entry.reparse_point {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("'{}' is a directory", rel_path.display()),
                ));
            }
            match windows_fs::remove_entry_at(&parent.dir, &leaf, entry.identity, entry.directory) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = rel_path;
            Err(Self::non_unix_unsupported())
        }
    }

    fn remove_dir_if_empty(&self, rel_dir: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let (parents, leaf) = Self::split_unix_components(rel_dir)?;
            let parent_fd = match self.walk_existing_dir(&parents)? {
                DirWalkOutcome::Found(fd) => fd,
                DirWalkOutcome::Missing | DirWalkOutcome::NotDirectory => return Ok(false),
                DirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to remove directory through symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            // SAFETY: `parent_fd` is pinned; `AT_REMOVEDIR` only removes empty directories.
            let rc =
                unsafe { libc::unlinkat(parent_fd.as_raw_fd(), leaf.as_ptr(), libc::AT_REMOVEDIR) };
            if rc == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTEMPTY)
                || err.raw_os_error() == Some(libc::EEXIST)
            {
                return Ok(false);
            }
            Err(err)
        }
        #[cfg(windows)]
        {
            use crate::utils::windows_fs;

            let (parents, leaf) = Self::split_windows_components(rel_dir)?;
            let parent = match self.walk_existing_dir_windows(&parents)? {
                WindowsDirWalkOutcome::Found(parent) => parent,
                WindowsDirWalkOutcome::Missing | WindowsDirWalkOutcome::NotDirectory => {
                    return Ok(false);
                }
                WindowsDirWalkOutcome::SymlinkAncestor(anc) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to remove directory through symbolic link ancestor '{}'",
                            anc.display()
                        ),
                    ));
                }
            };
            let entry = match windows_fs::inspect_entry_at(&parent.dir, &leaf) {
                Ok(entry) => entry,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(err),
            };
            if entry.reparse_point || !entry.directory {
                return Ok(false);
            }
            match windows_fs::remove_entry_at(&parent.dir, &leaf, entry.identity, true) {
                Ok(()) => Ok(true),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::InvalidData
                            | io::ErrorKind::DirectoryNotEmpty
                    ) || err.raw_os_error() == Some(145) =>
                {
                    Ok(false)
                }
                Err(err) => Err(err),
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = rel_dir;
            Err(Self::non_unix_unsupported())
        }
    }

    fn prune_empty_ancestors(&self, rel_path: &Path) {
        let mut ancestors = strict_ancestors(rel_path);
        ancestors.reverse();
        for anc in ancestors {
            match self.remove_dir_if_empty(&anc) {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
        }
    }
}

/// Per-file inline threshold for worktree rollback snapshots (64 KiB).
const SNAPSHOT_INLINE_FILE_LIMIT: u64 = 64 * 1024;
/// Total inline RAM cap across all entries in one worktree rollback snapshot (4 MiB).
const SNAPSHOT_INLINE_TOTAL_LIMIT: u64 = 4 * 1024 * 1024;

enum SnapshotFileBackup {
    Inline(Vec<u8>),
    Spilled { path: PathBuf, len: u64 },
}

impl SnapshotFileBackup {
    fn len(&self) -> u64 {
        match self {
            Self::Inline(bytes) => bytes.len() as u64,
            Self::Spilled { len, .. } => *len,
        }
    }
}

enum WorktreeSnapshotKind {
    Missing,
    Directory,
    File {
        backup: SnapshotFileBackup,
        pre_sha256: [u8; 32],
        pre_len: u64,
        pre_identity: Option<(u64, u64)>,
        #[cfg(unix)]
        mode: libc::mode_t,
        #[cfg(not(unix))]
        permissions: fs::Permissions,
    },
    Symlink {
        target: PathBuf,
        pre_identity: Option<(u64, u64)>,
    },
}

impl WorktreeSnapshotKind {
    fn pre_apply_expectation(&self) -> Option<AppliedPathExpectation> {
        match self {
            Self::Missing | Self::Directory => None,
            Self::File {
                pre_sha256,
                pre_len,
                pre_identity,
                ..
            } => Some(AppliedPathExpectation::RegularFile {
                sha256: *pre_sha256,
                len: *pre_len,
                applied_identity: *pre_identity,
            }),
            Self::Symlink {
                target,
                pre_identity,
            } => Some(AppliedPathExpectation::Symlink {
                target: target.clone(),
                applied_identity: *pre_identity,
            }),
        }
    }
}

struct WorktreeSnapshotEntry {
    rel_path: PathBuf,
    kind: WorktreeSnapshotKind,
}

struct CherryPickWorktreeSnapshot {
    entries: Vec<WorktreeSnapshotEntry>,
    /// Ancestor directories of affected paths that already existed before mutation.
    preexisting_dirs: HashSet<PathBuf>,
    /// Private directory under `.libra/` for spilled large-file backups; cleaned up on Drop.
    _spill_dir: Option<tempfile::TempDir>,
}

impl CherryPickWorktreeSnapshot {
    fn entry_for(&self, rel_path: &Path) -> Option<&WorktreeSnapshotEntry> {
        self.entries.iter().find(|entry| entry.rel_path == rel_path)
    }
}

fn read_full_chunk(reader: &mut impl io::Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn streams_equal(a: &mut impl io::Read, b: &mut impl io::Read) -> io::Result<bool> {
    let mut buf_a = [0u8; 16 * 1024];
    let mut buf_b = [0u8; 16 * 1024];
    loop {
        let na = read_full_chunk(a, &mut buf_a)?;
        let nb = read_full_chunk(b, &mut buf_b)?;
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn spill_file_backup(
    spill_dir: &mut Option<tempfile::TempDir>,
    spill_parent: &Path,
    next_spill_id: &mut usize,
    prefix: &[u8],
    rest: &mut impl io::Read,
    rel_path: &Path,
) -> Result<(SnapshotFileBackup, [u8; 32], u64), CherryPickSingleError> {
    use std::io::Write as _;

    use sha2::Digest as _;

    let dir = match spill_dir {
        Some(dir) => dir,
        None => {
            let created = tempfile::Builder::new()
                .prefix("cherry-pick-snapshot-")
                .tempdir_in(spill_parent)
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to create snapshot spill directory in '{}': {e}",
                        spill_parent.display()
                    ))
                })?;
            spill_dir.insert(created)
        }
    };
    let id = *next_spill_id;
    *next_spill_id = next_spill_id.saturating_add(1);
    let spill_path = dir.path().join(format!("{id:08}.bin"));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut out = opts.open(&spill_path).map_err(|e| {
        CherryPickSingleError::SaveFailed(format!(
            "failed to create snapshot spill file for '{}': {e}",
            rel_path.display()
        ))
    })?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(prefix);
    out.write_all(prefix).map_err(|e| {
        CherryPickSingleError::SaveFailed(format!(
            "failed to write snapshot spill file for '{}': {e}",
            rel_path.display()
        ))
    })?;
    let mut total_len = prefix.len() as u64;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = read_full_chunk(rest, &mut buf).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!(
                "failed to stream snapshot spill file for '{}': {e}",
                rel_path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!(
                "failed to stream snapshot spill file for '{}': {e}",
                rel_path.display()
            ))
        })?;
        total_len = total_len.saturating_add(n as u64);
    }
    out.flush().map_err(|e| {
        CherryPickSingleError::SaveFailed(format!(
            "failed to flush snapshot spill file for '{}': {e}",
            rel_path.display()
        ))
    })?;
    let pre_sha256: [u8; 32] = hasher.finalize().into();
    Ok((
        SnapshotFileBackup::Spilled {
            path: spill_path,
            len: total_len,
        },
        pre_sha256,
        total_len,
    ))
}

/// Extract `(st_dev, st_ino)` identity from a Unix `stat` buffer.
#[cfg(unix)]
#[allow(clippy::useless_conversion)]
fn stat_identity(st: &libc::stat) -> Option<(u64, u64)> {
    let dev = u64::try_from(st.st_dev).ok()?;
    let ino = u64::try_from(st.st_ino).ok()?;
    Some((dev, ino))
}

/// Outcome of a kernel-atomic conditional rollback operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicRollbackResult {
    /// Entry matched cherry-pick's applied expectation (or was absent as expected)
    /// and was cleanly reverted.
    Reverted,
    /// A concurrent edit, replacement, or creation was detected; the concurrent
    /// user state was preserved intact.
    PreservedConcurrent,
}

/// Outcome of a kernel-atomic conditional apply write operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConditionalApplyWriteResult {
    /// Entry was atomically created (`noreplace`) or swapped (`RENAME_EXCHANGE`)
    /// after verifying the pre-apply snapshot expectation; carries the newly
    /// installed `(st_dev, st_ino)` / `(volume_serial, file_index)` identity.
    Applied(Option<(u64, u64)>),
    /// Concurrent creation (`EEXIST`) or concurrent modification/replacement
    /// detected; concurrent user state was preserved intact with zero data loss.
    ConcurrentConflict,
}

/// RAII exclusive per-worktree lock guard on `<gitdir>/worktree-tx.lock`.
///
/// Serializes cherry-pick worktree apply and worktree rollback operations
/// (always acquired BEFORE `IndexTxLock` so lock ordering is strictly total).
struct WorktreeTxLock {
    file: fs::File,
}

impl Drop for WorktreeTxLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn worktree_tx_lock_path(index_file: &Path) -> PathBuf {
    let parent = index_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join("worktree-tx.lock")
}

fn acquire_worktree_tx_lock(index_file: &Path) -> io::Result<WorktreeTxLock> {
    let lp = worktree_tx_lock_path(index_file);
    if let Some(parent) = lp.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(&lp)?;
    file.lock()?;
    Ok(WorktreeTxLock { file })
}

/// Verify the post-publish index hash on disk against `candidate_index_sha256`.
///
/// Rejects both a vanished index (`Ok(None)`) and an unexpected hash mismatch
/// (`Ok(Some(other))`), instructing the caller to fail closed while preserving
/// current on-disk index state.
fn verify_published_index_hash(
    post_publish_hash: Result<Option<[u8; 32]>, String>,
    candidate_index_sha256: [u8; 32],
) -> Result<[u8; 32], String> {
    match post_publish_hash {
        Ok(Some(hash)) if hash == candidate_index_sha256 => Ok(hash),
        Ok(Some(_other_hash)) => Err(
            "published index changed unexpectedly during post-publish verification; preserving on-disk index"
                .to_string(),
        ),
        Ok(None) => Err("published index disappeared during post-publish verification".to_string()),
        Err(e) => Err(format!("failed to verify published index: {e}")),
    }
}

/// Exact post-apply state recorded for every worktree path actually mutated
/// during cherry-pick application, so rollback only reverts writes that still
/// match what cherry-pick itself produced (both kernel `(st_dev, st_ino)` /
/// Windows `(volume_serial, file_index)` identity and content/target) and
/// preserves concurrent user edits.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppliedPathExpectation {
    Removed,
    RegularFile {
        sha256: [u8; 32],
        len: u64,
        applied_identity: Option<(u64, u64)>,
    },
    Symlink {
        target: PathBuf,
        applied_identity: Option<(u64, u64)>,
    },
}

#[derive(Debug, Default)]
struct WorktreeRestoreOutcome {
    errors: Vec<String>,
    warnings: Vec<String>,
}

fn hash_bytes_sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).into()
}

fn symlink_target_pathbuf(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Safely compute the SHA-256 of an on-disk regular file without following
/// symlinks or blocking on FIFOs/devices (`O_NOFOLLOW | O_NONBLOCK`), bounded
/// by `max_bytes`. Returns `Ok(None)` when `path` does not exist.
fn hash_file_nofollow_bounded(path: &Path, max_bytes: u64) -> Result<Option<[u8; 32]>, String> {
    #[cfg(unix)]
    let mut file = {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!(
                    "refusing to hash symbolic-link file '{}'",
                    path.display()
                ));
            }
            Err(err) => return Err(err.to_string()),
        };
        let meta = file.metadata().map_err(|err| err.to_string())?;
        if !meta.is_file() {
            return Err(format!("'{}' is not a regular file", path.display()));
        }
        if meta.len() > max_bytes {
            return Err(format!(
                "'{}' exceeds maximum size limit ({max_bytes} bytes)",
                path.display()
            ));
        }
        // SAFETY: `file` is a valid open regular-file descriptor owned by us;
        // clearing `O_NONBLOCK` restores synchronous read semantics.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        if flags & libc::O_NONBLOCK != 0 {
            // SAFETY: `file` is a valid open descriptor owned by us.
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        file
    };

    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };
        let meta = file.metadata().map_err(|err| err.to_string())?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "refusing to hash symbolic-link file '{}'",
                path.display()
            ));
        }
        if !meta.is_file() {
            return Err(format!("'{}' is not a regular file", path.display()));
        }
        if meta.len() > max_bytes {
            return Err(format!(
                "'{}' exceeds maximum size limit ({max_bytes} bytes)",
                path.display()
            ));
        }
        file
    };

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (path, max_bytes);
        return Err("safe no-follow file hashing is unsupported on this platform".to_string());
    }

    #[cfg(any(unix, windows))]
    {
        use io::Read as _;
        use sha2::Digest as _;

        let mut hasher = sha2::Sha256::new();
        let mut total = 0u64;
        let mut limited = (&mut file).take(max_bytes.saturating_add(1));
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = read_full_chunk(&mut limited, &mut buf).map_err(|err| err.to_string())?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Err(format!(
                    "'{}' exceeds maximum size limit ({max_bytes} bytes)",
                    path.display()
                ));
            }
            hasher.update(&buf[..n]);
        }
        Ok(Some(hasher.finalize().into()))
    }
}

fn compute_serialized_index_sha256(index: &Index, index_file: &Path) -> Result<[u8; 32], String> {
    use sha2::Digest as _;

    let bytes = crate::utils::index_tx::serialize_index_to_bytes(index, index_file)
        .map_err(|err| format!("failed to serialize index: {err}"))?;
    if bytes.len() as u64 > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
        return Err(format!(
            "'{}' exceeds maximum size limit ({} bytes)",
            index_file.display(),
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
        ));
    }
    Ok(sha2::Sha256::digest(&bytes).into())
}

/// Restore `index_file` to its pre-operation state while holding both `lock`
/// (`IndexTxLock`) and `git_lock` (`GitIndexLockGuard`).
///
/// - When `pre_index_sha256` is `None` (the index did not exist before the
///   cherry-pick started), removes `index_file` via
///   [`crate::utils::index_tx::remove_index_with_git_lock_locked`] (falling
///   back to [`crate::utils::index_tx::remove_index_file_direct_locked`] if
///   companion sidecars are obstructed) instead of writing an empty index file.
/// - When `pre_index_sha256` is `Some(_)`, tries full transactional publish of
///   `current_index` via
///   [`crate::utils::index_tx::publish_with_git_lock_locked_detailed`] first,
///   falling back to
///   [`crate::utils::index_tx::write_index_atomic_direct_locked`] if companion
///   sidecars are unwritable or obstructed.
fn rollback_index_locked(
    lock: &crate::utils::index_tx::IndexTxLock,
    git_lock: &crate::utils::index_tx::GitIndexLockGuard,
    current_index: &Index,
    index_file: &Path,
    pre_index_sha256: Option<[u8; 32]>,
) -> Result<(), String> {
    if pre_index_sha256.is_none() {
        return match crate::utils::index_tx::remove_index_with_git_lock_locked(
            lock, git_lock, index_file,
        ) {
            Ok(_) => Ok(()),
            Err(remove_err) => crate::utils::index_tx::remove_index_file_direct_locked(
                lock, git_lock, index_file,
            )
            .map_err(|err| {
                format!(
                    "failed to remove previously-absent index during rollback ({remove_err}); direct unlink failed: {err}"
                )
            }),
        };
    }

    let expected_restored_sha256 = compute_serialized_index_sha256(current_index, index_file).ok();
    match crate::utils::index_tx::publish_with_git_lock_locked_detailed(
        lock,
        git_lock,
        current_index,
        index_file,
        &[],
    ) {
        Ok(_) => Ok(()),
        Err(crate::utils::index_tx::LockedPublishError::AfterReplace(_)) => {
            // `index_file` was already atomically replaced with `current_index`,
            // and only a post-replace sidecar (e.g. `.index-tx-epoch`) failed.
            // Verify the bytes on disk match `current_index` / `pre_index_sha256`;
            // if not, fall back to a locked direct atomic write.
            let verified = hash_file_nofollow_bounded(
                index_file,
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
            )
            .ok()
            .flatten()
            .is_some_and(|disk| {
                Some(disk) == expected_restored_sha256 || Some(disk) == pre_index_sha256
            });
            if verified {
                Ok(())
            } else {
                crate::utils::index_tx::write_index_atomic_direct_locked(
                    lock,
                    git_lock,
                    current_index,
                    index_file,
                )
                .map_err(|err| format!("failed to serialize rollback index: {err}"))
            }
        }
        Err(crate::utils::index_tx::LockedPublishError::BeforeReplace(_)) => {
            crate::utils::index_tx::write_index_atomic_direct_locked(
                lock,
                git_lock,
                current_index,
                index_file,
            )
            .map_err(|err| format!("failed to serialize rollback index: {err}"))
        }
    }
}

fn entry_matches_pre_state(
    root: &PinnedWorktreeRoot,
    entry: &WorktreeSnapshotEntry,
) -> io::Result<bool> {
    match &entry.kind {
        WorktreeSnapshotKind::Missing => Ok(matches!(
            root.inspect_nofollow(&entry.rel_path)?,
            PinnedEntryKind::Missing
        )),
        WorktreeSnapshotKind::Directory => Ok(matches!(
            root.inspect_nofollow(&entry.rel_path)?,
            PinnedEntryKind::Directory
        )),
        WorktreeSnapshotKind::File {
            backup,
            #[cfg(unix)]
            mode,
            #[cfg(not(unix))]
            permissions,
            ..
        } => {
            match root.inspect_nofollow(&entry.rel_path)? {
                #[cfg(unix)]
                PinnedEntryKind::RegularFile {
                    mode: cur_mode,
                    len: cur_len,
                } if (cur_mode & 0o7777) == (*mode & 0o7777) && cur_len == backup.len() => {}
                #[cfg(not(unix))]
                PinnedEntryKind::RegularFile {
                    permissions: cur_perms,
                    len: cur_len,
                } if cur_perms == *permissions && cur_len == backup.len() => {}
                _ => return Ok(false),
            }
            let (mut disk_file, _) = match root.open_regular_readonly(&entry.rel_path) {
                Ok(pair) => pair,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                    ) =>
                {
                    return Ok(false);
                }
                Err(e) => return Err(e),
            };
            match backup {
                SnapshotFileBackup::Inline(bytes) => {
                    let mut cursor = io::Cursor::new(bytes.as_slice());
                    streams_equal(&mut disk_file, &mut cursor)
                }
                SnapshotFileBackup::Spilled { path, .. } => {
                    let mut spilled = fs::File::open(path)?;
                    streams_equal(&mut disk_file, &mut spilled)
                }
            }
        }
        WorktreeSnapshotKind::Symlink { target, .. } => {
            if !matches!(
                root.inspect_nofollow(&entry.rel_path)?,
                PinnedEntryKind::Symlink
            ) {
                return Ok(false);
            }
            match root.readlink_nofollow(&entry.rel_path) {
                Ok(cur) => Ok(cur == *target),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                    ) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        }
    }
}

fn path_matches_applied_expectation(
    root: &PinnedWorktreeRoot,
    rel_path: &Path,
    expectation: &AppliedPathExpectation,
) -> io::Result<bool> {
    root.path_matches_applied_expectation(rel_path, expectation)
}

impl CherryPickWorktreeSnapshot {
    /// Capture ONLY the exact `affected_paths` of `delta`, never reading
    /// unchanged tracked files. Large files stream into a private `TempDir`
    /// inside `spill_parent` (typically `.libra/`) so snapshot RAM stays bounded.
    fn capture_with_spill_parent(
        root: &PinnedWorktreeRoot,
        affected_paths: &BTreeSet<PathBuf>,
        spill_parent: &Path,
    ) -> Result<Self, CherryPickSingleError> {
        use std::io::Read as _;

        let mut preexisting_dirs: HashSet<PathBuf> = HashSet::new();
        for rel_path in affected_paths {
            for anc in strict_ancestors(rel_path) {
                if preexisting_dirs.contains(&anc) {
                    continue;
                }
                if matches!(root.inspect_nofollow(&anc), Ok(PinnedEntryKind::Directory)) {
                    preexisting_dirs.insert(anc);
                }
            }
        }

        let mut spill_dir: Option<tempfile::TempDir> = None;
        let mut next_spill_id: usize = 0;
        let mut inline_bytes_used: u64 = 0;
        let mut entries = Vec::with_capacity(affected_paths.len());

        for rel_path in affected_paths {
            let kind = match root.inspect_nofollow(rel_path) {
                Err(e) => {
                    return Err(CherryPickSingleError::SaveFailed(format!(
                        "failed to snapshot '{}': {e}",
                        rel_path.display()
                    )));
                }
                Ok(PinnedEntryKind::Missing) => WorktreeSnapshotKind::Missing,
                Ok(PinnedEntryKind::Directory) => WorktreeSnapshotKind::Directory,
                Ok(PinnedEntryKind::Symlink) => {
                    let (target, pre_identity) = root
                        .readlink_with_identity_nofollow(rel_path)
                        .map_err(|e| {
                            CherryPickSingleError::SaveFailed(format!(
                                "failed to snapshot symlink '{}': {e}",
                                rel_path.display()
                            ))
                        })?;
                    WorktreeSnapshotKind::Symlink {
                        target,
                        pre_identity,
                    }
                }
                Ok(PinnedEntryKind::RegularFile { .. }) => {
                    #[cfg(unix)]
                    let (mut file, declared_len, mode, pre_identity) = {
                        let (f, st) = root.open_regular_readonly(rel_path).map_err(|e| {
                            CherryPickSingleError::SaveFailed(format!(
                                "failed to open file '{}' for snapshot: {e}",
                                rel_path.display()
                            ))
                        })?;
                        (
                            f,
                            u64::try_from(st.st_size).unwrap_or(u64::MAX),
                            st.st_mode,
                            stat_identity(&st),
                        )
                    };
                    #[cfg(not(unix))]
                    let (mut file, declared_len, permissions, pre_identity) = {
                        let (f, meta) = root.open_regular_readonly(rel_path).map_err(|e| {
                            CherryPickSingleError::SaveFailed(format!(
                                "failed to open file '{}' for snapshot: {e}",
                                rel_path.display()
                            ))
                        })?;
                        #[cfg(windows)]
                        let pre_identity =
                            Some(crate::utils::windows_fs::identity(&f).map_err(|e| {
                                CherryPickSingleError::SaveFailed(format!(
                                    "failed to identify file '{}' for snapshot: {e}",
                                    rel_path.display()
                                ))
                            })?);
                        #[cfg(all(not(unix), not(windows)))]
                        let pre_identity = None;
                        (f, meta.len(), meta.permissions(), pre_identity)
                    };

                    let can_try_inline = declared_len <= SNAPSHOT_INLINE_FILE_LIMIT
                        && inline_bytes_used.saturating_add(declared_len)
                            <= SNAPSHOT_INLINE_TOTAL_LIMIT;
                    let (backup, pre_sha256, pre_len) = if can_try_inline {
                        let remaining =
                            SNAPSHOT_INLINE_TOTAL_LIMIT.saturating_sub(inline_bytes_used);
                        let cap = SNAPSHOT_INLINE_FILE_LIMIT.min(remaining);
                        let init_cap = usize::try_from(declared_len.min(cap)).unwrap_or(0);
                        let mut buf = Vec::with_capacity(init_cap);
                        (&mut file)
                            .take(cap.saturating_add(1))
                            .read_to_end(&mut buf)
                            .map_err(|e| {
                                CherryPickSingleError::SaveFailed(format!(
                                    "failed to snapshot file '{}': {e}",
                                    rel_path.display()
                                ))
                            })?;
                        if (buf.len() as u64) <= cap {
                            let pre_len = buf.len() as u64;
                            let pre_sha256 = hash_bytes_sha256(&buf);
                            inline_bytes_used = inline_bytes_used.saturating_add(pre_len);
                            (SnapshotFileBackup::Inline(buf), pre_sha256, pre_len)
                        } else {
                            spill_file_backup(
                                &mut spill_dir,
                                spill_parent,
                                &mut next_spill_id,
                                &buf,
                                &mut file,
                                rel_path,
                            )?
                        }
                    } else {
                        spill_file_backup(
                            &mut spill_dir,
                            spill_parent,
                            &mut next_spill_id,
                            &[],
                            &mut file,
                            rel_path,
                        )?
                    };

                    WorktreeSnapshotKind::File {
                        backup,
                        pre_sha256,
                        pre_len,
                        pre_identity,
                        #[cfg(unix)]
                        mode,
                        #[cfg(not(unix))]
                        permissions,
                    }
                }
                Ok(PinnedEntryKind::Other) => {
                    return Err(CherryPickSingleError::SaveFailed(format!(
                        "refusing to overwrite non-regular file '{}'",
                        rel_path.display()
                    )));
                }
            };
            entries.push(WorktreeSnapshotEntry {
                rel_path: rel_path.clone(),
                kind,
            });
        }

        Ok(Self {
            entries,
            preexisting_dirs,
            _spill_dir: spill_dir,
        })
    }

    fn capture(
        root: &PinnedWorktreeRoot,
        delta: &CherryPickWorktreeDelta,
    ) -> Result<Self, CherryPickSingleError> {
        let spill_parent = util::request_worktree_gitdir()
            .or_else(|_| util::try_get_storage_path(None))
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to locate repository metadata directory for snapshot: {e}"
                ))
            })?;
        Self::capture_with_spill_parent(root, &delta.affected_paths, &spill_parent)
    }

    fn restore(
        &self,
        root: &PinnedWorktreeRoot,
        created_dirs: &[PathBuf],
        applied_expectations: &HashMap<PathBuf, AppliedPathExpectation>,
    ) -> WorktreeRestoreOutcome {
        let mut outcome = WorktreeRestoreOutcome::default();
        let mut preserved_paths: HashSet<PathBuf> = HashSet::new();
        let mut preserved_ancestors: HashSet<PathBuf> = HashSet::new();

        // Pass 1: remove files/symlinks created by cherry-pick at previously-missing
        // paths (or over a previously-existing directory), deepest-first, ONLY when
        // the path was recorded in `applied_expectations` and still matches what
        // cherry-pick wrote. Any concurrent edit is preserved intact.
        let mut cleanup_entries: Vec<&WorktreeSnapshotEntry> = self
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind,
                    WorktreeSnapshotKind::Missing | WorktreeSnapshotKind::Directory
                ) && applied_expectations.contains_key(&entry.rel_path)
            })
            .collect();
        cleanup_entries.sort_by_key(|entry| Reverse(entry.rel_path.components().count()));
        for entry in cleanup_entries {
            let Some(expectation) = applied_expectations.get(&entry.rel_path) else {
                continue;
            };
            match entry_matches_pre_state(root, entry) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("inspect '{}': {e}", entry.rel_path.display()));
                    continue;
                }
            }
            match path_matches_applied_expectation(root, &entry.rel_path, expectation) {
                Ok(true) => {
                    match root.quarantine_unlink_conditional(&entry.rel_path, expectation) {
                        Ok(AtomicRollbackResult::Reverted) => {}
                        Ok(AtomicRollbackResult::PreservedConcurrent) => {
                            preserved_paths.insert(entry.rel_path.clone());
                            for anc in strict_ancestors(&entry.rel_path) {
                                preserved_ancestors.insert(anc);
                            }
                            outcome.warnings.push(format!(
                            "preserved concurrent modification at '{}' during worktree rollback",
                            entry.rel_path.display()
                        ));
                        }
                        Err(e) => {
                            outcome
                                .errors
                                .push(format!("remove '{}': {e}", entry.rel_path.display()));
                        }
                    }
                }
                Ok(false) => {
                    preserved_paths.insert(entry.rel_path.clone());
                    for anc in strict_ancestors(&entry.rel_path) {
                        preserved_ancestors.insert(anc);
                    }
                    outcome.warnings.push(format!(
                        "preserved concurrent modification at '{}' during worktree rollback",
                        entry.rel_path.display()
                    ));
                }
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("inspect '{}': {e}", entry.rel_path.display()));
                }
            }
        }

        // Pass 2: remove ONLY directories newly created during apply (never any
        // directory in `preexisting_dirs` or any parent of a preserved concurrent
        // edit), deepest-first via pinned AT_REMOVEDIR.
        let mut dirs_to_remove: Vec<PathBuf> = created_dirs
            .iter()
            .filter(|dir| {
                !self.preexisting_dirs.contains(*dir)
                    && !preserved_paths.contains(*dir)
                    && !preserved_ancestors.contains(*dir)
            })
            .cloned()
            .collect();
        dirs_to_remove.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| b.cmp(a))
        });
        dirs_to_remove.dedup();
        for dir in &dirs_to_remove {
            if let Err(e) = root.remove_dir_if_empty(dir) {
                outcome
                    .errors
                    .push(format!("remove dir '{}': {e}", dir.display()));
            }
        }

        // Pass 3: restore pre-existing files and symlinks ONLY for paths that
        // cherry-pick actually mutated (`applied_expectations`) using kernel-atomic
        // conditional operations (`linkat`/`symlinkat` for `Removed`, staged
        // `RENAME_EXCHANGE` + post-swap verification for `Written`) so any
        // concurrent user edit or recreation is preserved with zero data loss.
        let mut restore_created_dirs = Vec::new();
        for entry in &self.entries {
            if matches!(
                entry.kind,
                WorktreeSnapshotKind::Missing | WorktreeSnapshotKind::Directory
            ) {
                continue;
            }
            let Some(expectation) = applied_expectations.get(&entry.rel_path) else {
                continue;
            };
            if strict_ancestors(&entry.rel_path)
                .iter()
                .any(|anc| preserved_paths.contains(anc))
            {
                outcome.warnings.push(format!(
                    "skipped restoring '{}' to preserve concurrent modification at ancestor",
                    entry.rel_path.display()
                ));
                continue;
            }
            match entry_matches_pre_state(root, entry) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("inspect '{}': {e}", entry.rel_path.display()));
                    continue;
                }
            }
            match path_matches_applied_expectation(root, &entry.rel_path, expectation) {
                Ok(true) => {}
                Ok(false) => {
                    preserved_paths.insert(entry.rel_path.clone());
                    for anc in strict_ancestors(&entry.rel_path) {
                        preserved_ancestors.insert(anc);
                    }
                    outcome.warnings.push(format!(
                        "preserved concurrent modification at '{}' during worktree rollback",
                        entry.rel_path.display()
                    ));
                    continue;
                }
                Err(e) => {
                    outcome
                        .errors
                        .push(format!("inspect '{}': {e}", entry.rel_path.display()));
                    continue;
                }
            }
            let restore_res: io::Result<AtomicRollbackResult> = match (&entry.kind, expectation) {
                (WorktreeSnapshotKind::Missing | WorktreeSnapshotKind::Directory, _) => {
                    Ok(AtomicRollbackResult::Reverted)
                }
                (
                    WorktreeSnapshotKind::File {
                        backup,
                        #[cfg(unix)]
                        mode,
                        #[cfg(not(unix))]
                        permissions,
                        ..
                    },
                    AppliedPathExpectation::Removed,
                ) => {
                    #[cfg(unix)]
                    let executable = *mode & 0o111 != 0;
                    #[cfg(not(unix))]
                    let executable = false;
                    match backup {
                        SnapshotFileBackup::Inline(bytes) => {
                            let mut cursor = io::Cursor::new(bytes.as_slice());
                            #[cfg(unix)]
                            {
                                root.restore_removed_file_atomic_noreplace(
                                    &entry.rel_path,
                                    &mut cursor,
                                    executable,
                                    Some(*mode),
                                    &self.preexisting_dirs,
                                    &mut restore_created_dirs,
                                )
                            }
                            #[cfg(not(unix))]
                            {
                                root.restore_removed_file_atomic_noreplace(
                                    &entry.rel_path,
                                    &mut cursor,
                                    executable,
                                    Some(permissions),
                                    &self.preexisting_dirs,
                                    &mut restore_created_dirs,
                                )
                            }
                        }
                        SnapshotFileBackup::Spilled { path, .. } => match fs::File::open(path) {
                            Ok(mut spilled) => {
                                #[cfg(unix)]
                                {
                                    root.restore_removed_file_atomic_noreplace(
                                        &entry.rel_path,
                                        &mut spilled,
                                        executable,
                                        Some(*mode),
                                        &self.preexisting_dirs,
                                        &mut restore_created_dirs,
                                    )
                                }
                                #[cfg(not(unix))]
                                {
                                    root.restore_removed_file_atomic_noreplace(
                                        &entry.rel_path,
                                        &mut spilled,
                                        executable,
                                        Some(permissions),
                                        &self.preexisting_dirs,
                                        &mut restore_created_dirs,
                                    )
                                }
                            }
                            Err(e) => Err(e),
                        },
                    }
                }
                (
                    WorktreeSnapshotKind::File {
                        backup,
                        #[cfg(unix)]
                        mode,
                        #[cfg(not(unix))]
                        permissions,
                        ..
                    },
                    AppliedPathExpectation::RegularFile { .. }
                    | AppliedPathExpectation::Symlink { .. },
                ) => {
                    #[cfg(unix)]
                    let executable = *mode & 0o111 != 0;
                    #[cfg(not(unix))]
                    let executable = false;
                    match backup {
                        SnapshotFileBackup::Inline(bytes) => {
                            let mut cursor = io::Cursor::new(bytes.as_slice());
                            #[cfg(unix)]
                            {
                                root.exchange_restore_file_conditional(
                                    &entry.rel_path,
                                    &mut cursor,
                                    executable,
                                    Some(*mode),
                                    expectation,
                                )
                            }
                            #[cfg(not(unix))]
                            {
                                root.exchange_restore_file_conditional(
                                    &entry.rel_path,
                                    &mut cursor,
                                    executable,
                                    Some(permissions),
                                    expectation,
                                )
                            }
                        }
                        SnapshotFileBackup::Spilled { path, .. } => match fs::File::open(path) {
                            Ok(mut spilled) => {
                                #[cfg(unix)]
                                {
                                    root.exchange_restore_file_conditional(
                                        &entry.rel_path,
                                        &mut spilled,
                                        executable,
                                        Some(*mode),
                                        expectation,
                                    )
                                }
                                #[cfg(not(unix))]
                                {
                                    root.exchange_restore_file_conditional(
                                        &entry.rel_path,
                                        &mut spilled,
                                        executable,
                                        Some(permissions),
                                        expectation,
                                    )
                                }
                            }
                            Err(e) => Err(e),
                        },
                    }
                }
                (WorktreeSnapshotKind::Symlink { target, .. }, AppliedPathExpectation::Removed) => {
                    #[cfg(unix)]
                    let target_bytes = {
                        use std::os::unix::ffi::OsStrExt;
                        target.as_os_str().as_bytes()
                    };
                    #[cfg(not(unix))]
                    let target_bytes = target.as_os_str().as_encoded_bytes();
                    root.restore_removed_symlink_atomic_noreplace(
                        &entry.rel_path,
                        target_bytes,
                        &self.preexisting_dirs,
                        &mut restore_created_dirs,
                    )
                }
                (
                    WorktreeSnapshotKind::Symlink { target, .. },
                    AppliedPathExpectation::RegularFile { .. }
                    | AppliedPathExpectation::Symlink { .. },
                ) => {
                    #[cfg(unix)]
                    let target_bytes = {
                        use std::os::unix::ffi::OsStrExt;
                        target.as_os_str().as_bytes()
                    };
                    #[cfg(not(unix))]
                    let target_bytes = target.as_os_str().as_encoded_bytes();
                    root.exchange_restore_symlink_conditional(
                        &entry.rel_path,
                        target_bytes,
                        expectation,
                    )
                }
            };
            match restore_res {
                Ok(AtomicRollbackResult::Reverted) => {}
                Ok(AtomicRollbackResult::PreservedConcurrent) => {
                    preserved_paths.insert(entry.rel_path.clone());
                    for anc in strict_ancestors(&entry.rel_path) {
                        preserved_ancestors.insert(anc);
                    }
                    outcome.warnings.push(format!(
                        "preserved concurrent modification at '{}' during worktree rollback",
                        entry.rel_path.display()
                    ));
                }
                Err(e) => {
                    let label = match &entry.kind {
                        WorktreeSnapshotKind::Symlink { .. } => "restore symlink",
                        _ => "restore file",
                    };
                    outcome
                        .errors
                        .push(format!("{label} '{}': {e}", entry.rel_path.display()));
                }
            }
        }

        outcome
    }
}

#[derive(Debug, Default)]
struct RollbackReport {
    errors: Vec<String>,
    warnings: Vec<String>,
}

/// RAII rollback guard for an applied index + worktree delta.
///
/// While armed, calling [`Self::rollback`] (or dropping the guard without
/// calling [`Self::disarm`]) acquires `<gitdir>/worktree-tx.lock`, restores
/// every mutated worktree path that still matches what cherry-pick wrote via
/// kernel-atomic conditional operations, cleans up newly created parent
/// directories without removing pre-existing empty directories or parents of
/// preserved concurrent edits, and restores `.libra/index` (or removes it if it
/// did not exist before cherry-pick started) only when `.libra/index` still
/// matches `published_index_sha256` (preserving concurrent index writes).
/// Call [`Self::disarm`] once the accompanying ref update (or non-committing
/// staging/conflict write) has durably landed.
struct WorktreeIndexRollbackGuard<'a> {
    root: &'a PinnedWorktreeRoot,
    current_index: &'a Index,
    index_file: &'a Path,
    pre_index_sha256: Option<[u8; 32]>,
    published_index_sha256: [u8; 32],
    snapshot: CherryPickWorktreeSnapshot,
    created_dirs: Vec<PathBuf>,
    applied_expectations: HashMap<PathBuf, AppliedPathExpectation>,
    armed: bool,
}

impl WorktreeIndexRollbackGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn perform_rollback_with_wt_lock(
        &mut self,
        held_wt_lock: Option<&WorktreeTxLock>,
    ) -> RollbackReport {
        if !self.armed {
            return RollbackReport::default();
        }
        self.armed = false;
        let mut report = RollbackReport::default();

        // Hold `<gitdir>/worktree-tx.lock` around worktree rollback (reusing
        // the caller's lock when rolling back immediately inside apply).
        let owned_wt_lock = match held_wt_lock {
            Some(_) => Ok(None),
            None => acquire_worktree_tx_lock(self.index_file).map(Some),
        };
        match owned_wt_lock {
            Ok(wt_guard) => {
                let wt_outcome = self.snapshot.restore(
                    self.root,
                    &self.created_dirs,
                    &self.applied_expectations,
                );
                if !wt_outcome.errors.is_empty() {
                    report.errors.push(format!(
                        "worktree rollback failed: {}",
                        wt_outcome.errors.join("; ")
                    ));
                }
                report.warnings.extend(wt_outcome.warnings);
                drop(wt_guard);
            }
            Err(lock_err) => {
                report.errors.push(format!(
                    "worktree rollback failed to lock worktree: {lock_err}"
                ));
            }
        }

        match crate::utils::index_tx::acquire_lock(self.index_file) {
            Ok(lock) => match crate::utils::index_tx::acquire_git_index_lock(self.index_file) {
                Ok(git_index_lock) => {
                    match hash_file_nofollow_bounded(
                        self.index_file,
                        crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                    ) {
                        Ok(current_on_disk) => {
                            if current_on_disk == self.pre_index_sha256 {
                                // Already back at pre-operation index (including absent); nothing to restore.
                            } else if current_on_disk == Some(self.published_index_sha256) {
                                if let Err(idx_err) = rollback_index_locked(
                                    &lock,
                                    &git_index_lock,
                                    self.current_index,
                                    self.index_file,
                                    self.pre_index_sha256,
                                ) {
                                    report
                                        .errors
                                        .push(format!("index rollback failed: {idx_err}"));
                                }
                            } else {
                                report.warnings.push(format!(
                                    "preserved concurrent index modification at '{}' during rollback",
                                    self.index_file.display()
                                ));
                            }
                        }
                        Err(hash_err) => {
                            report.errors.push(format!(
                                "index rollback skipped: failed to inspect '{}': {hash_err}",
                                self.index_file.display()
                            ));
                        }
                    }
                    drop(git_index_lock);
                }
                Err(git_lock_err) => {
                    report.errors.push(format!(
                        "index rollback failed to lock git index: {git_lock_err}"
                    ));
                }
            },
            Err(lock_err) => {
                report
                    .errors
                    .push(format!("index rollback failed to lock index: {lock_err}"));
            }
        }
        report
    }

    fn perform_rollback(&mut self) -> RollbackReport {
        self.perform_rollback_with_wt_lock(None)
    }

    fn format_rollback_error(
        report: RollbackReport,
        primary_err: CherryPickSingleError,
    ) -> CherryPickSingleError {
        if report.errors.is_empty() && report.warnings.is_empty() {
            return primary_err;
        }
        let mut details = Vec::new();
        details.extend(report.errors.iter().cloned());
        details.extend(report.warnings.iter().cloned());
        let detail = details.join("; ");
        let primary_detail = match &primary_err {
            CherryPickSingleError::SaveFailed(msg) | CherryPickSingleError::LoadObject(msg) => {
                msg.clone()
            }
            other => format!("{other:?}"),
        };
        if !report.errors.is_empty() {
            tracing::error!("cherry-pick rollback failed after '{primary_detail}': {detail}");
        } else {
            tracing::warn!(
                "cherry-pick rollback preserved concurrent changes after '{primary_detail}': {detail}"
            );
        }
        CherryPickSingleError::SaveFailed(format!("{primary_detail}; {detail}"))
    }

    fn rollback_with_wt_lock(
        mut self,
        primary_err: CherryPickSingleError,
        wt_lock: &WorktreeTxLock,
    ) -> CherryPickSingleError {
        let report = self.perform_rollback_with_wt_lock(Some(wt_lock));
        Self::format_rollback_error(report, primary_err)
    }

    fn rollback(mut self, primary_err: CherryPickSingleError) -> CherryPickSingleError {
        let report = self.perform_rollback();
        Self::format_rollback_error(report, primary_err)
    }
}

impl Drop for WorktreeIndexRollbackGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let report = self.perform_rollback();
            if !report.errors.is_empty() {
                tracing::error!(
                    "cherry-pick guard drop rollback failed: {}",
                    report.errors.join("; ")
                );
            }
            if !report.warnings.is_empty() {
                tracing::warn!(
                    "cherry-pick guard drop rollback preserved concurrent changes: {}",
                    report.warnings.join("; ")
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_index_and_worktree_with_snapshot_locked<'a>(
    root: &'a PinnedWorktreeRoot,
    current_index: &'a Index,
    loaded_index_sha256: Option<[u8; 32]>,
    new_index: &Index,
    index_file: &'a Path,
    delta: &CherryPickWorktreeDelta,
    rendered_conflicts: &[RenderedConflictFile],
    snapshot: CherryPickWorktreeSnapshot,
    wt_lock: &WorktreeTxLock,
) -> Result<WorktreeIndexRollbackGuard<'a>, CherryPickSingleError> {
    let lock = crate::utils::index_tx::acquire_lock(index_file)
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to lock index: {e}")))?;
    let git_index_lock = crate::utils::index_tx::acquire_git_index_lock(index_file)
        .map_err(|e| CherryPickSingleError::SaveFailed(e.to_string()))?;
    let pre_index_sha256 =
        hash_file_nofollow_bounded(index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!("failed to hash existing index: {e}"))
            })?;
    if pre_index_sha256 != loaded_index_sha256 {
        return Err(CherryPickSingleError::SaveFailed(
            "index changed concurrently before cherry-pick could publish; refusing to overwrite newer staged state"
                .to_string(),
        ));
    }
    let candidate_index_sha256 =
        compute_serialized_index_sha256(new_index, index_file).map_err(|e| {
            CherryPickSingleError::SaveFailed(format!("failed to prepare candidate index: {e}"))
        })?;

    let published_index_sha256 = match crate::utils::index_tx::publish_with_git_lock_locked_detailed(
        &lock,
        &git_index_lock,
        new_index,
        index_file,
        &[],
    ) {
        Ok(_) => verify_published_index_hash(
            hash_file_nofollow_bounded(index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES),
            candidate_index_sha256,
        )
        .map_err(CherryPickSingleError::SaveFailed)?,
        Err(pub_err) => {
            let was_after_replace = matches!(
                pub_err,
                crate::utils::index_tx::LockedPublishError::AfterReplace(_)
            );
            let disk_sha256 = hash_file_nofollow_bounded(
                index_file,
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
            );
            let replaced_on_disk = match &disk_sha256 {
                Ok(Some(hash)) => {
                    (*hash == candidate_index_sha256 && Some(*hash) != pre_index_sha256)
                        || (was_after_replace && Some(*hash) != pre_index_sha256)
                }
                Ok(None) => false,
                Err(_) => was_after_replace,
            };
            let primary_err = pub_err.into_inner();
            if replaced_on_disk
                && let Err(rb_err) = rollback_index_locked(
                    &lock,
                    &git_index_lock,
                    current_index,
                    index_file,
                    pre_index_sha256,
                )
            {
                return Err(CherryPickSingleError::SaveFailed(format!(
                    "failed to save index: {primary_err}; index rollback failed: {rb_err}"
                )));
            }
            return Err(CherryPickSingleError::SaveFailed(format!(
                "failed to save index: {primary_err}"
            )));
        }
    };
    drop(git_index_lock);
    drop(lock);

    let mut guard = WorktreeIndexRollbackGuard {
        root,
        current_index,
        index_file,
        pre_index_sha256,
        published_index_sha256,
        snapshot,
        created_dirs: Vec::new(),
        applied_expectations: HashMap::new(),
        armed: true,
    };

    race_worktree_before_apply_failpoint();

    let apply_result: Result<(), CherryPickSingleError> = (|| {
        reset_workdir_tracked_only(
            guard.root,
            new_index,
            delta,
            &guard.snapshot,
            &mut guard.created_dirs,
            &mut guard.applied_expectations,
        )?;
        for rendered in rendered_conflicts {
            apply_conditional_write_file(
                guard.root,
                &rendered.path,
                &rendered.content,
                rendered.executable,
                &guard.snapshot,
                &mut guard.created_dirs,
                &mut guard.applied_expectations,
                "conflict markers",
            )?;
        }
        Ok(())
    })();

    if let Err(primary_err) = apply_result {
        return Err(guard.rollback_with_wt_lock(primary_err, wt_lock));
    }

    Ok(guard)
}

#[cfg(all(test, unix))]
#[allow(clippy::too_many_arguments)]
fn apply_index_and_worktree_with_snapshot<'a>(
    root: &'a PinnedWorktreeRoot,
    current_index: &'a Index,
    loaded_index_sha256: Option<[u8; 32]>,
    new_index: &Index,
    index_file: &'a Path,
    delta: &CherryPickWorktreeDelta,
    rendered_conflicts: &[RenderedConflictFile],
    snapshot: CherryPickWorktreeSnapshot,
) -> Result<WorktreeIndexRollbackGuard<'a>, CherryPickSingleError> {
    race_before_index_publish_failpoint(index_file);
    let wt_lock = acquire_worktree_tx_lock(index_file)
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to lock worktree: {e}")))?;
    apply_index_and_worktree_with_snapshot_locked(
        root,
        current_index,
        loaded_index_sha256,
        new_index,
        index_file,
        delta,
        rendered_conflicts,
        snapshot,
        &wt_lock,
    )
}

/// Re-verify under `WorktreeTxLock` immediately after capturing `snapshot` that
/// no untracked file/symlink appeared between preflight and snapshot capture,
/// and invoke the caller's dirty-tracked verifier so any edit arriving before
/// snapshot capture is rejected before index publication.
fn verify_snapshot_clean_after_capture(
    snapshot: &CherryPickWorktreeSnapshot,
    current_index: &Index,
    delta: &CherryPickWorktreeDelta,
) -> Result<(), CherryPickSingleError> {
    for entry in &snapshot.entries {
        let path_str = path_to_utf8(&entry.rel_path)?;
        let is_tracked_stage0 = current_index.get(path_str, 0).is_some();
        if !is_tracked_stage0 {
            match &entry.kind {
                WorktreeSnapshotKind::Missing => {}
                WorktreeSnapshotKind::Directory => {
                    let has_removed_child = delta.removed_paths.iter().any(|removed| {
                        removed.starts_with(&entry.rel_path) && removed != &entry.rel_path
                    });
                    if !has_removed_child {
                        return Err(CherryPickSingleError::UntrackedOverwrite(
                            entry.rel_path.display().to_string(),
                        ));
                    }
                }
                WorktreeSnapshotKind::File { .. } | WorktreeSnapshotKind::Symlink { .. } => {
                    return Err(CherryPickSingleError::UntrackedOverwrite(
                        entry.rel_path.display().to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Atomically publish `new_index` (only when `.libra/index` still matches
/// `loaded_index_sha256`), synchronize ONLY the affected tracked worktree
/// paths (`delta`) under `<gitdir>/worktree-tx.lock` using kernel-atomic
/// conditional primitives against the captured snapshot, and write any
/// pre-rendered conflict-marker files through `root` (pinned no-follow on
/// Unix), returning an armed [`WorktreeIndexRollbackGuard`] so callers can
/// also roll back both worktree and index if a subsequent ref or sequence
/// update fails before HEAD moves.
#[allow(clippy::too_many_arguments)]
fn apply_index_and_worktree_with_rollback_guard_verified<'a, F>(
    root: &'a PinnedWorktreeRoot,
    current_index: &'a Index,
    loaded_index_sha256: Option<[u8; 32]>,
    new_index: &Index,
    index_file: &'a Path,
    delta: &CherryPickWorktreeDelta,
    rendered_conflicts: &[RenderedConflictFile],
    recheck_dirty: F,
) -> Result<WorktreeIndexRollbackGuard<'a>, CherryPickSingleError>
where
    F: FnOnce() -> Result<(), CherryPickSingleError>,
{
    race_before_index_publish_failpoint(index_file);
    let wt_lock = acquire_worktree_tx_lock(index_file)
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to lock worktree: {e}")))?;
    let snapshot = CherryPickWorktreeSnapshot::capture(root, delta)?;
    verify_snapshot_clean_after_capture(&snapshot, current_index, delta)?;
    recheck_dirty()?;
    apply_index_and_worktree_with_snapshot_locked(
        root,
        current_index,
        loaded_index_sha256,
        new_index,
        index_file,
        delta,
        rendered_conflicts,
        snapshot,
        &wt_lock,
    )
}

/// Atomically publish `new_index` (only when `.libra/index` still matches
/// `loaded_index_sha256`), synchronize ONLY the affected tracked worktree
/// paths (`delta`), and write any pre-rendered conflict-marker files through
/// `root` (pinned no-follow on Unix), committing immediately when no
/// subsequent ref update needs rollback protection.
#[allow(clippy::too_many_arguments)]
fn publish_index_and_apply_worktree_verified<F>(
    root: &PinnedWorktreeRoot,
    current_index: &Index,
    loaded_index_sha256: Option<[u8; 32]>,
    new_index: &Index,
    index_file: &Path,
    delta: &CherryPickWorktreeDelta,
    rendered_conflicts: &[RenderedConflictFile],
    recheck_dirty: F,
) -> Result<(), CherryPickSingleError>
where
    F: FnOnce() -> Result<(), CherryPickSingleError>,
{
    let mut guard = apply_index_and_worktree_with_rollback_guard_verified(
        root,
        current_index,
        loaded_index_sha256,
        new_index,
        index_file,
        delta,
        rendered_conflicts,
        recheck_dirty,
    )?;
    guard.disarm();
    Ok(())
}

/// Pre-render Git-style conflict markers for a divergent path in memory.
///
/// When both sides and the base are UTF-8 text, this delegates to the shared
/// line-level renderer ([`merge::render_line_level_conflict_labeled`]) so the
/// conflict markers enclose only the diverging hunks, matching Git. A
/// delete/modify conflict (one side absent) or binary content falls back to a
/// whole-file presentation — ours between `<<<<<<< HEAD` and `=======`, theirs
/// up to `>>>>>>> <short-source>`.
#[allow(clippy::too_many_arguments)]
fn render_conflict_markers_file(
    candidate_index: &Index,
    path: &Path,
    ours_hash: &Option<ObjectHash>,
    their_hash: &Option<ObjectHash>,
    base_hash: &Option<ObjectHash>,
    labels: &merge::GitConflictLabels,
    conflict_style: merge::ConflictStyle,
    driver: merge::BuiltinMergeDriver,
) -> Result<RenderedConflictFile, CherryPickSingleError> {
    fn side_bytes(hash: &Option<ObjectHash>) -> Result<Option<Vec<u8>>, CherryPickSingleError> {
        Ok(match hash {
            Some(h) => Some(git_internal::internal::object::blob::Blob::load(h)?.data),
            None => None,
        })
    }
    let ours_bytes = side_bytes(ours_hash)?;
    let theirs_bytes = side_bytes(their_hash)?;
    let base_bytes = side_bytes(base_hash)?;

    // Line-level merge applies only when both sides are present and text; the
    // shared helper returns None otherwise so we fall back to whole-file markers.
    let binary_conflict = driver == merge::BuiltinMergeDriver::Binary
        || (driver == merge::BuiltinMergeDriver::Union
            && ours_bytes.is_some()
            && theirs_bytes.is_some()
            && [
                base_bytes.as_deref(),
                ours_bytes.as_deref(),
                theirs_bytes.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(merge::merge_input_is_binary));
    let content: Vec<u8> = if binary_conflict {
        // A binary modify/delete conflict keeps whichever complete side still
        // exists. Choosing only ours would turn an ours-deleted/theirs-modified
        // path into an empty worktree file even though stage 3 retained data.
        ours_bytes
            .clone()
            .or_else(|| theirs_bytes.clone())
            .unwrap_or_default()
    } else {
        match (&ours_bytes, &theirs_bytes) {
            (Some(ours), Some(theirs)) => super::merge::render_line_level_conflict_labeled(
                base_bytes.as_deref(),
                ours,
                theirs,
                labels,
                conflict_style,
            )
            .map_err(CherryPickSingleError::SaveFailed)?
            .unwrap_or_else(|| whole_file_conflict(ours, theirs, &labels.theirs)),
            _ => whole_file_conflict(
                ours_bytes.as_deref().unwrap_or(&[]),
                theirs_bytes.as_deref().unwrap_or(&[]),
                &labels.theirs,
            ),
        }
    };

    Ok(RenderedConflictFile {
        path: path.to_path_buf(),
        content,
        executable: index_entry_executable_in(candidate_index, path),
    })
}

/// Executable bit of the index entry for `path` (stage 2, else 3/0), used by
/// conflict-marker materialization (ADR-FM-02/03).
fn index_entry_executable_in(index: &Index, path: &Path) -> bool {
    let Some(name) = path.to_str() else {
        return false;
    };
    [2u8, 3, 0]
        .iter()
        .find_map(|stage| index.get(name, *stage))
        .is_some_and(|entry| entry.mode & 0o111 != 0)
}

/// Whole-file conflict presentation, used when a line-level merge does not apply
/// (a delete/modify conflict, or binary content): ours between `<<<<<<< HEAD`
/// and `=======`, theirs up to `>>>>>>> <short-source>`.
fn whole_file_conflict(ours: &[u8], theirs: &[u8], short_src: &str) -> Vec<u8> {
    // Preserve cherry-pick's established lossy binary/delete-modify fallback;
    // the shared renderer only owns marker framing and line endings here.
    let ours = String::from_utf8_lossy(ours);
    let theirs = String::from_utf8_lossy(theirs);
    merge::render_whole_file_conflict(ours.as_bytes(), theirs.as_bytes(), "HEAD", short_src)
}

/// Build (and persist) the nested tree for the current index, delegating to the
/// shared [`tree_plumbing::write_tree_from_index`] so cherry-pick, merge, and
/// `write-tree` share one tree-construction rule (and one bug-fix surface — the
/// shared builder handles intermediate directories the old per-command builder
/// dropped).
fn create_tree_from_index(index: &Index) -> Result<ObjectHash, CherryPickSingleError> {
    validate_index_paths(index)?;
    tree_plumbing::write_tree_from_index(index)
        .map_err(|e| CherryPickSingleError::SaveFailed(e.to_string()))
}

/// Refuse a pick that would overwrite an untracked working tree file or
/// traverse/clobber an untracked/ignored symlink standing in the way of any
/// affected path (written, conflicted, or removed). Callers run this before
/// saving the new index, so the refusal writes nothing (ADR-HF-04 U8-U10).
fn ensure_no_untracked_overwrite(
    root: &PinnedWorktreeRoot,
    current_index: &Index,
    new_index: &Index,
    delta: &CherryPickWorktreeDelta,
) -> Result<(), CherryPickSingleError> {
    // Pass 1: inspect every ancestor and target of every affected path without
    // following symlinks. This catches ignored or untracked symlinked parent
    // directories (`dir -> /outside`) and symlink leaves before untracked
    // scanning or any write/unlink can touch them.
    for rel_path in &delta.affected_paths {
        let is_written = delta.written_stage0_paths.contains(rel_path)
            || delta.conflict_paths.contains(rel_path);
        let mut all_ancestors_dirs = true;
        for anc in strict_ancestors(rel_path) {
            match root.inspect_nofollow(&anc) {
                Ok(PinnedEntryKind::Directory) => {}
                Ok(PinnedEntryKind::Missing) => {
                    all_ancestors_dirs = false;
                    break;
                }
                Ok(PinnedEntryKind::Symlink) => {
                    // Only permit a tracked symlink in `current_index` that
                    // this cherry-pick itself is removing to make room for a
                    // written path beneath it.
                    let tracked_symlink_being_replaced = is_written
                        && delta.removed_paths.contains(&anc)
                        && anc
                            .to_str()
                            .and_then(|s| current_index.get(s, 0))
                            .is_some_and(|e| e.mode & 0o170000 == 0o120000);
                    if tracked_symlink_being_replaced {
                        all_ancestors_dirs = false;
                        break;
                    }
                    return Err(CherryPickSingleError::UntrackedOverwrite(
                        anc.display().to_string(),
                    ));
                }
                Ok(PinnedEntryKind::RegularFile { .. } | PinnedEntryKind::Other) => {
                    all_ancestors_dirs = false;
                    break;
                }
                Err(err) => {
                    return Err(CherryPickSingleError::LoadObject(format!(
                        "failed to inspect '{}': {err}",
                        anc.display()
                    )));
                }
            }
        }
        if all_ancestors_dirs {
            match root.inspect_nofollow(rel_path) {
                Ok(PinnedEntryKind::Symlink) => {
                    let path_str = path_to_utf8(rel_path)?;
                    if !worktree::index_has_any_stage(current_index, path_str) {
                        return Err(CherryPickSingleError::UntrackedOverwrite(
                            rel_path.display().to_string(),
                        ));
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(CherryPickSingleError::LoadObject(format!(
                        "failed to inspect '{}': {err}",
                        rel_path.display()
                    )));
                }
            }
        }
    }

    // Pass 2: standard untracked-file overwrite check across stage-0 entries
    // and conflicted paths.
    let untracked_paths = worktree::untracked_workdir_paths(current_index).map_err(|e| {
        CherryPickSingleError::LoadObject(format!("failed to inspect untracked files: {e}"))
    })?;
    if let Some(path) = worktree::untracked_overwrite_path(&untracked_paths, new_index) {
        return Err(CherryPickSingleError::UntrackedOverwrite(
            path.display().to_string(),
        ));
    }
    for untracked_path in &untracked_paths {
        for conflict_path in &delta.conflict_paths {
            if worktree::paths_conflict(untracked_path, conflict_path) {
                return Err(CherryPickSingleError::UntrackedOverwrite(
                    untracked_path.display().to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Refuse a cherry-pick BEFORE mutating the index or worktree when any dirty
/// tracked working-tree path (unstaged modification or deletion) overlaps the
/// exact set of paths modified, added, removed, or conflicted by the pick.
/// Unstaged edits to unrelated tracked files are allowed and left untouched.
fn ensure_no_dirty_tracked_overwrite(
    current_index: &Index,
    delta: &CherryPickWorktreeDelta,
) -> Result<(), CherryPickSingleError> {
    if delta.affected_paths.is_empty() || current_index.tracked_files().is_empty() {
        return Ok(());
    }
    let unstaged = crate::command::status::changes_to_be_staged().map_err(|e| {
        CherryPickSingleError::LoadObject(format!(
            "failed to inspect local working-tree changes: {e}"
        ))
    })?;
    let mut overlapping: BTreeSet<String> = BTreeSet::new();
    for dirty_path in unstaged.modified.iter().chain(unstaged.deleted.iter()) {
        if delta
            .affected_paths
            .iter()
            .any(|affected| worktree::paths_conflict(dirty_path, affected))
        {
            overlapping.insert(dirty_path.display().to_string());
        }
    }
    if !overlapping.is_empty() {
        return Err(CherryPickSingleError::LocalChangesOverlap(
            overlapping.into_iter().collect(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_conditional_write_file(
    root: &PinnedWorktreeRoot,
    rel_path: &Path,
    content: &[u8],
    executable: bool,
    snapshot: &CherryPickWorktreeSnapshot,
    created_dirs: &mut Vec<PathBuf>,
    applied_expectations: &mut HashMap<PathBuf, AppliedPathExpectation>,
    label: &str,
) -> Result<(), CherryPickSingleError> {
    let snapshot_entry = snapshot.entry_for(rel_path).ok_or_else(|| {
        CherryPickSingleError::SaveFailed(format!(
            "missing worktree snapshot entry for '{}'; refusing unconditional write",
            rel_path.display()
        ))
    })?;
    let outcome = match snapshot_entry.kind.pre_apply_expectation() {
        None => root
            .write_file_atomic_noreplace(
                rel_path,
                content,
                executable,
                &snapshot.preexisting_dirs,
                created_dirs,
            )
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to write {label} '{}': {e}",
                    rel_path.display()
                ))
            })?,
        Some(pre_exp) => root
            .exchange_write_file_conditional(rel_path, content, executable, &pre_exp)
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to write {label} '{}': {e}",
                    rel_path.display()
                ))
            })?,
    };
    match outcome {
        ConditionalApplyWriteResult::Applied(applied_identity) => {
            applied_expectations.insert(
                rel_path.to_path_buf(),
                AppliedPathExpectation::RegularFile {
                    sha256: hash_bytes_sha256(content),
                    len: content.len() as u64,
                    applied_identity,
                },
            );
            Ok(())
        }
        ConditionalApplyWriteResult::ConcurrentConflict => {
            let reason = match snapshot_entry.kind {
                WorktreeSnapshotKind::Missing | WorktreeSnapshotKind::Directory => {
                    format!(
                        "refusing to overwrite concurrently created path '{}'",
                        rel_path.display()
                    )
                }
                WorktreeSnapshotKind::File { .. } | WorktreeSnapshotKind::Symlink { .. } => {
                    format!(
                        "refusing to overwrite concurrently modified path '{}'",
                        rel_path.display()
                    )
                }
            };
            Err(CherryPickSingleError::SaveFailed(reason))
        }
    }
}

fn apply_conditional_write_symlink(
    root: &PinnedWorktreeRoot,
    rel_path: &Path,
    target: &[u8],
    snapshot: &CherryPickWorktreeSnapshot,
    created_dirs: &mut Vec<PathBuf>,
    applied_expectations: &mut HashMap<PathBuf, AppliedPathExpectation>,
) -> Result<(), CherryPickSingleError> {
    let snapshot_entry = snapshot.entry_for(rel_path).ok_or_else(|| {
        CherryPickSingleError::SaveFailed(format!(
            "missing worktree snapshot entry for '{}'; refusing unconditional symlink write",
            rel_path.display()
        ))
    })?;
    let outcome = match snapshot_entry.kind.pre_apply_expectation() {
        None => root
            .write_symlink_atomic_noreplace(
                rel_path,
                target,
                &snapshot.preexisting_dirs,
                created_dirs,
            )
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to write symlink '{}': {e}",
                    rel_path.display()
                ))
            })?,
        Some(pre_exp) => root
            .exchange_write_symlink_conditional(rel_path, target, &pre_exp)
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to write symlink '{}': {e}",
                    rel_path.display()
                ))
            })?,
    };
    match outcome {
        ConditionalApplyWriteResult::Applied(applied_identity) => {
            applied_expectations.insert(
                rel_path.to_path_buf(),
                AppliedPathExpectation::Symlink {
                    target: symlink_target_pathbuf(target),
                    applied_identity,
                },
            );
            Ok(())
        }
        ConditionalApplyWriteResult::ConcurrentConflict => {
            let reason = match snapshot_entry.kind {
                WorktreeSnapshotKind::Missing | WorktreeSnapshotKind::Directory => {
                    format!(
                        "refusing to overwrite concurrently created path '{}'",
                        rel_path.display()
                    )
                }
                WorktreeSnapshotKind::File { .. } | WorktreeSnapshotKind::Symlink { .. } => {
                    format!(
                        "refusing to overwrite concurrently modified path '{}'",
                        rel_path.display()
                    )
                }
            };
            Err(CherryPickSingleError::SaveFailed(reason))
        }
    }
}

/// Sync ONLY the affected worktree paths in `delta` through the pinned
/// worktree root using kernel-atomic conditional primitives verified against
/// `snapshot`, recording an [`AppliedPathExpectation`] for every mutated path
/// so rollback only reverts untouched cherry-pick writes. Unchanged tracked
/// files are never touched, and concurrent creations or edits are preserved
/// intact with zero data loss.
fn reset_workdir_tracked_only(
    root: &PinnedWorktreeRoot,
    new_index: &Index,
    delta: &CherryPickWorktreeDelta,
    snapshot: &CherryPickWorktreeSnapshot,
    created_dirs: &mut Vec<PathBuf>,
    applied_expectations: &mut HashMap<PathBuf, AppliedPathExpectation>,
) -> Result<(), CherryPickSingleError> {
    // Pass 1: conditionally remove tracked paths deepest-first (and prune empty
    // parent dirs freed by those removals so directory->file replacements succeed).
    let mut removed: Vec<&PathBuf> = delta.removed_paths.iter().collect();
    removed.sort_by_key(|p| Reverse(p.components().count()));
    for rel_path in removed {
        let snapshot_entry = snapshot.entry_for(rel_path).ok_or_else(|| {
            CherryPickSingleError::SaveFailed(format!(
                "missing worktree snapshot entry for '{}'; refusing unconditional removal",
                rel_path.display()
            ))
        })?;
        match snapshot_entry.kind.pre_apply_expectation() {
            None => match &snapshot_entry.kind {
                WorktreeSnapshotKind::Missing => match root.inspect_nofollow(rel_path) {
                    Ok(PinnedEntryKind::Missing) => {}
                    Ok(_) => {
                        return Err(CherryPickSingleError::SaveFailed(format!(
                            "refusing to remove concurrently created path '{}'",
                            rel_path.display()
                        )));
                    }
                    Err(e) => {
                        return Err(CherryPickSingleError::SaveFailed(format!(
                            "failed to inspect '{}': {e}",
                            rel_path.display()
                        )));
                    }
                },
                WorktreeSnapshotKind::Directory => {
                    return Err(CherryPickSingleError::SaveFailed(format!(
                        "refusing to remove directory at tracked path '{}'",
                        rel_path.display()
                    )));
                }
                WorktreeSnapshotKind::File { .. } | WorktreeSnapshotKind::Symlink { .. } => {}
            },
            Some(pre_exp) => {
                match root
                    .quarantine_remove_conditional(rel_path, &pre_exp)
                    .map_err(|e| {
                        CherryPickSingleError::SaveFailed(format!(
                            "failed to remove file '{}': {e}",
                            rel_path.display()
                        ))
                    })? {
                    AtomicRollbackResult::Reverted => {
                        applied_expectations
                            .insert(rel_path.clone(), AppliedPathExpectation::Removed);
                        root.prune_empty_ancestors(rel_path);
                    }
                    AtomicRollbackResult::PreservedConcurrent => {
                        return Err(CherryPickSingleError::SaveFailed(format!(
                            "refusing to remove concurrently modified path '{}'",
                            rel_path.display()
                        )));
                    }
                }
            }
        }
    }

    // Pass 2: materialize ONLY stage-0 entries that were added or changed using
    // kernel-atomic `noreplace` (for `Missing`/`Directory`) or `RENAME_EXCHANGE`
    // against `snapshot` (for existing files/symlinks).
    for rel_path in &delta.written_stage0_paths {
        let path_str = path_to_utf8(rel_path)?;
        let Some(entry) = new_index.get(path_str, 0) else {
            continue;
        };
        if is_submodule_index_mode(entry.mode) {
            continue;
        }
        let blob = git_internal::internal::object::blob::Blob::load(&entry.hash)?;
        #[cfg(windows)]
        let write_as_symlink = entry.mode & 0o170000 == 0o120000 && root.symlinks_enabled;
        #[cfg(not(windows))]
        let write_as_symlink = entry.mode & 0o170000 == 0o120000;
        if write_as_symlink {
            apply_conditional_write_symlink(
                root,
                rel_path,
                &blob.data,
                snapshot,
                created_dirs,
                applied_expectations,
            )?;
        } else {
            #[cfg(windows)]
            let executable = entry.mode & 0o170000 != 0o120000 && entry.mode & 0o111 != 0;
            #[cfg(not(windows))]
            let executable = entry.mode & 0o111 != 0;
            apply_conditional_write_file(
                root,
                rel_path,
                &blob.data,
                executable,
                snapshot,
                created_dirs,
                applied_expectations,
                "file",
            )?;
        }
    }
    Ok(())
}

/// Whether an index stat mode records a `160000` gitlink (submodule) entry.
fn is_submodule_index_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o160000
}

fn path_to_utf8(path: &Path) -> Result<&str, CherryPickSingleError> {
    path.to_str().ok_or_else(|| {
        CherryPickSingleError::LoadObject(format!("invalid path encoding: {}", path.display()))
    })
}

fn open_index_nofollow_for_read(index_file: &Path) -> Result<Option<fs::File>, String> {
    #[cfg(unix)]
    {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(index_file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!(
                    "refusing to read symbolic-link index '{}': symbolic-link index file is not supported",
                    index_file.display()
                ));
            }
            Err(err) => return Err(err.to_string()),
        };
        let meta = file.metadata().map_err(|err| err.to_string())?;
        if !meta.is_file() {
            return Err(format!(
                "refusing to read non-regular index '{}': index path is not a regular file",
                index_file.display()
            ));
        }
        if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
            return Err(format!(
                "refusing to read oversized index '{}': index file exceeds maximum size limit ({} bytes)",
                index_file.display(),
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
            ));
        }
        // SAFETY: `file` is a valid open regular-file descriptor owned by us;
        // clearing `O_NONBLOCK` restores synchronous read semantics.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        if flags & libc::O_NONBLOCK != 0 {
            // SAFETY: `file` is a valid open descriptor owned by us.
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        Ok(Some(file))
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(index_file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.to_string()),
        };
        let meta = file.metadata().map_err(|err| err.to_string())?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "refusing to read symbolic-link index '{}': symbolic-link index file is not supported",
                index_file.display()
            ));
        }
        if !meta.is_file() {
            return Err(format!(
                "refusing to read non-regular index '{}': index path is not a regular file",
                index_file.display()
            ));
        }
        if meta.len() > crate::utils::index_tx::MAX_INDEX_LOAD_BYTES {
            return Err(format!(
                "refusing to read oversized index '{}': index file exceeds maximum size limit ({} bytes)",
                index_file.display(),
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES
            ));
        }
        Ok(Some(file))
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = index_file;
        Err("safe no-follow index loading is unsupported on this platform".to_string())
    }
}

/// Stream an already-opened regular index file into a private temporary file
/// while computing its exact raw-file SHA-256 under [`MAX_INDEX_LOAD_BYTES`].
fn copy_and_hash_index_to_tempfile(
    file: &mut fs::File,
    index_file: &Path,
) -> Result<(tempfile::NamedTempFile, [u8; 32]), String> {
    use std::io::{Read as _, Write as _};

    use sha2::Digest as _;

    let max_bytes = crate::utils::index_tx::MAX_INDEX_LOAD_BYTES;
    let mut tmp = tempfile::Builder::new()
        .prefix(".libra-cp-idxload-")
        .tempfile()
        .map_err(|err| err.to_string())?;
    let mut hasher = sha2::Sha256::new();
    let mut total = 0u64;
    let mut limited = file.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = read_full_chunk(&mut limited, &mut buf).map_err(|err| err.to_string())?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(format!(
                "refusing to read oversized index '{}': index file exceeds maximum size limit ({max_bytes} bytes)",
                index_file.display()
            ));
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n]).map_err(|err| err.to_string())?;
    }
    tmp.flush().map_err(|err| err.to_string())?;
    Ok((tmp, hasher.finalize().into()))
}

/// Open `index_file` ONCE (`O_NOFOLLOW | O_NONBLOCK`), hash its exact raw
/// bytes while copying bounded bytes into a private temp file, and parse
/// [`Index`] from those exact bytes. Returns `(Index::new(), None)` when
/// `index_file` does not exist.
fn load_index_with_baseline_sha256(index_file: &Path) -> Result<(Index, Option<[u8; 32]>), String> {
    let Some(mut file) = open_index_nofollow_for_read(index_file)? else {
        return Ok((Index::new(), None));
    };
    let (tmp, sha256) = copy_and_hash_index_to_tempfile(&mut file, index_file)?;
    let index = Index::load(tmp.path()).map_err(|err| err.to_string())?;
    Ok((index, Some(sha256)))
}

/// Like [`load_index_with_baseline_sha256`], returning two independent [`Index`]
/// instances parsed from the exact same single-open raw bytes so the baseline
/// and working candidate cannot diverge on concurrent writes.
fn load_index_pair_with_baseline_sha256(
    index_file: &Path,
) -> Result<(Index, Index, Option<[u8; 32]>), String> {
    let Some(mut file) = open_index_nofollow_for_read(index_file)? else {
        return Ok((Index::new(), Index::new(), None));
    };
    let (tmp, sha256) = copy_and_hash_index_to_tempfile(&mut file, index_file)?;
    let baseline = Index::load(tmp.path()).map_err(|err| err.to_string())?;
    let working = Index::load(tmp.path()).map_err(|err| err.to_string())?;
    Ok((baseline, working, Some(sha256)))
}

fn load_index_or_empty(index_file: &Path) -> Result<Index, String> {
    load_index_with_baseline_sha256(index_file).map(|(index, _)| index)
}

/// Restore the index and tracked/conflicted worktree entries to the canonical
/// empty unborn state without removing unrelated untracked files (SAA-06).
fn reset_unborn_index_and_worktree() -> Result<(), CherryPickError> {
    let index_file = path::index();
    let index = load_index_or_empty(&index_file)
        .map_err(|e| CherryPickError::LoadObject(format!("failed to load index: {e}")))?;
    validate_index_paths(&index).map_err(|e| map_single_error(e, ""))?;
    let workdir = util::working_dir();
    let root = PinnedWorktreeRoot::open_for_repo(&workdir, &util::storage_path())
        .map_err(|e| map_single_error(e, ""))?;
    let mut tracked_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for stage in 0..=3u8 {
        for entry in index.tracked_entries(stage) {
            if !is_submodule_index_mode(entry.mode) {
                tracked_paths.insert(PathBuf::from(&entry.name));
            }
        }
    }
    let mut sorted_paths: Vec<PathBuf> = tracked_paths.into_iter().collect();
    sorted_paths.sort_by_key(|p| Reverse(p.components().count()));
    for rel in &sorted_paths {
        match root.inspect_nofollow(rel) {
            Ok(PinnedEntryKind::RegularFile { .. } | PinnedEntryKind::Symlink) => {
                if root.unlink_file(rel).map_err(|e| {
                    CherryPickError::SaveFailed(format!(
                        "failed to remove '{}' while resetting unborn cherry-pick: {e}",
                        rel.display()
                    ))
                })? {
                    root.prune_empty_ancestors(rel);
                }
            }
            Ok(PinnedEntryKind::Missing | PinnedEntryKind::Directory | PinnedEntryKind::Other) => {}
            Err(err) => {
                return Err(CherryPickError::SaveFailed(format!(
                    "failed to inspect '{}' while resetting unborn cherry-pick: {err}",
                    rel.display()
                )));
            }
        }
    }
    let empty = Index::new();
    crate::utils::index_tx::publish(&empty, &index_file).map_err(|e| {
        CherryPickError::SaveFailed(format!("failed to write empty index for unborn reset: {e}"))
    })?;
    Ok(())
}

/// True when `current_index` has any staged entry (added, removed, modified
/// blob, or mode change) relative to `head_index` (SAA-06 / `DEFER-SA-22`).
fn index_differs_from_tree(current_index: &Index, head_index: &Index) -> bool {
    let current_files = current_index.tracked_files();
    let head_files = head_index.tracked_files();
    if current_files.len() != head_files.len() {
        return true;
    }
    for path_buf in &current_files {
        let Some(path_str) = path_buf.to_str() else {
            return true;
        };
        let cur = current_index.get(path_str, 0);
        let head = head_index.get(path_str, 0);
        match (cur, head) {
            (Some(c), Some(h)) if c.hash == h.hash && c.mode == h.mode => {}
            _ => return true,
        }
    }
    false
}

/// Refuse a fast-forward when a path changed or deleted by `head_index ->
/// target_index` has local unstaged working-tree edits (matching Git's
/// `checkout_fast_forward`, while permitting unstaged edits on untouched files).
fn ensure_no_dirty_ff_overwrite(
    root: &PinnedWorktreeRoot,
    head_index: &Index,
    current_index: &Index,
    target_index: &Index,
) -> Result<(), CherryPickSingleError> {
    for path_buf in head_index.tracked_files() {
        let path_str = path_to_utf8(&path_buf)?;
        let Some(head_entry) = head_index.get(path_str, 0) else {
            continue;
        };
        if is_submodule_index_mode(head_entry.mode) {
            continue;
        }
        let target_entry = target_index.get(path_str, 0);
        let touched = match target_entry {
            Some(target) => target.hash != head_entry.hash || target.mode != head_entry.mode,
            None => true,
        };
        if !touched {
            continue;
        }
        let Some(cur_entry) = current_index.get(path_str, 0) else {
            return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
        };
        match root.inspect_nofollow(&path_buf) {
            Ok(PinnedEntryKind::Missing) => {
                // Locally deleted file on a path the fast-forward modifies.
                if target_entry.is_some() {
                    return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
                }
            }
            Err(err) => {
                return Err(CherryPickSingleError::LoadObject(format!(
                    "failed to inspect '{}': {err}",
                    path_buf.display()
                )));
            }
            Ok(kind) => {
                let blob = Blob::load(&cur_entry.hash)?;
                let is_symlink_mode = cur_entry.mode & 0o170000 == 0o120000;
                #[cfg(windows)]
                let check_as_symlink = is_symlink_mode && root.symlinks_enabled;
                #[cfg(not(windows))]
                let check_as_symlink = is_symlink_mode;
                if check_as_symlink {
                    if !matches!(kind, PinnedEntryKind::Symlink) {
                        return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
                    }
                    let link_target = root.readlink_nofollow(&path_buf).map_err(|e| {
                        CherryPickSingleError::LoadObject(format!(
                            "failed to read symlink '{}': {e}",
                            path_buf.display()
                        ))
                    })?;
                    #[cfg(unix)]
                    let link_bytes = {
                        use std::os::unix::ffi::OsStrExt;
                        link_target.as_os_str().as_bytes().to_vec()
                    };
                    #[cfg(not(unix))]
                    let link_bytes = link_target.to_string_lossy().as_bytes().to_vec();
                    if link_bytes != blob.data {
                        return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
                    }
                } else {
                    if !matches!(kind, PinnedEntryKind::RegularFile { .. }) {
                        return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
                    }
                    let (mut file, _) = root.open_regular_readonly(&path_buf).map_err(|e| {
                        CherryPickSingleError::LoadObject(format!(
                            "failed to open '{}': {e}",
                            path_buf.display()
                        ))
                    })?;
                    let mut expected = io::Cursor::new(blob.data.as_slice());
                    let equal = streams_equal(&mut file, &mut expected).map_err(|e| {
                        CherryPickSingleError::LoadObject(format!(
                            "failed to read '{}': {e}",
                            path_buf.display()
                        ))
                    })?;
                    if !equal {
                        return Err(CherryPickSingleError::LocalChangesWouldBeOverwritten);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Build the atomic Redb CAS batch that advances the target ref while fencing
/// `LocalHead` inside the exact same write transaction.
///
/// - Attached branch (`Head::Branch(name)`): two CAS ops in one write txn —
///   1. Fence `LocalHead { worktree_id }` == `Symbolic(name)` (no-op value),
///      so a concurrent branch switch aborts the entire transaction even when
///      the old branch tip is unchanged.
///   2. Advance `LocalBranch { name }` from `parent_id` (`None` when unborn) to
///      `Direct(new_oid)` together with `HEAD` and `refs/heads/<name>` reflogs.
/// - Detached `HEAD` (`Head::Detached(expected_oid)`): single CAS op on
///   `LocalHead { worktree_id }` from `Direct(expected_oid)` to `Direct(new_oid)`.
async fn build_redb_head_advance_cas_ops(
    cfg_store: &dyn crate::storage::ConfigStore,
    expected_head: &Head,
    parent_id: Option<&ObjectHash>,
    new_oid: &str,
    context: &ReflogContext,
) -> Result<Vec<crate::storage::git_store::RefCasBatchOp>, CherryPickSingleError> {
    use crate::storage::git_store::{RefCasBatchOp, RefKey, RefTarget};

    let wt_id = crate::utils::util::current_worktree_id();
    let head_log =
        crate::internal::reflog::Reflog::build_reflog_write_with_store(cfg_store, context, "HEAD")
            .await
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!("failed to build reflog: {e}"))
            })?;

    match expected_head {
        Head::Branch(name) => {
            let branch_log = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                cfg_store,
                context,
                &format!("refs/heads/{name}"),
            )
            .await
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!("failed to build reflog: {e}"))
            })?;
            let head_target = RefTarget::Symbolic(name.clone());
            Ok(vec![
                RefCasBatchOp {
                    key: RefKey::LocalHead { worktree_id: wt_id },
                    expected: Some(head_target.clone()),
                    new_target: Some(head_target),
                    reflogs: Vec::new(),
                },
                RefCasBatchOp {
                    key: RefKey::LocalBranch { name: name.clone() },
                    expected: parent_id.map(|oid| RefTarget::Direct(oid.to_string())),
                    new_target: Some(RefTarget::Direct(new_oid.to_string())),
                    reflogs: vec![head_log, branch_log],
                },
            ])
        }
        Head::Detached(expected_oid) => {
            if let Some(parent) = parent_id
                && parent != expected_oid
            {
                return Err(CherryPickSingleError::SaveFailed(format!(
                    "concurrent modification while updating HEAD during cherry-pick (detached HEAD {expected_oid} does not match expected parent {parent})"
                )));
            }
            Ok(vec![RefCasBatchOp {
                key: RefKey::LocalHead { worktree_id: wt_id },
                expected: Some(RefTarget::Direct(expected_oid.to_string())),
                new_target: Some(RefTarget::Direct(new_oid.to_string())),
                reflogs: vec![head_log],
            }])
        }
    }
}

/// Fast-forward HEAD (attached branch — including unborn branch creation — or
/// detached HEAD) to `target_id` with a reflog entry on both SQLite and Redb.
async fn fast_forward_head(
    expected_head: &Head,
    parent_id: Option<&ObjectHash>,
    target_id: &ObjectHash,
    source_message: &str,
    expected_head_reflog_fence: &HeadReflogFence,
    expected_index_sha256: Option<(&Path, Option<[u8; 32]>)>,
) -> Result<(), CherryPickSingleError> {
    race_before_ref_update_failpoint().await;

    let context = ReflogContext {
        old_oid: parent_id.map_or_else(
            || ObjectHash::zero_str(git_internal::hash::get_hash_kind()),
            ObjectHash::to_string,
        ),
        new_oid: target_id.to_string(),
        action: ReflogAction::CherryPick {
            source_message: source_message.to_string(),
        },
    };
    let target_oid = target_id.to_string();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to detect backend: {e}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::RefBatchCasOutcome;

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!("failed to open git store: {e}"))
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!("failed to open config store: {e}"))
                })?;
            let cas_ops = build_redb_head_advance_cas_ops(
                &*cfg_store,
                expected_head,
                parent_id,
                &target_oid,
                &context,
            )
            .await?;
            before_ref_update_failpoint()?;
            verify_redb_head_reflog_fence(&*git_store, expected_head_reflog_fence).await?;
            let held_index_locks =
                lock_and_verify_published_index_for_ref_update(expected_index_sha256)?;
            let cas_outcome = git_store
                .update_refs_cas_batch_atomic(&cas_ops)
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to fast-forward branch and reflog: {e}"
                    ))
                });
            drop(held_index_locks);
            match cas_outcome? {
                RefBatchCasOutcome::Applied => Ok(()),
                RefBatchCasOutcome::CasConflict { index, actual } => {
                    let msg = if index == 0 && matches!(expected_head, Head::Branch(_)) {
                        format!(
                            "concurrent modification while fast-forwarding HEAD during cherry-pick (expected {expected_head:?}, found {actual:?})"
                        )
                    } else {
                        "concurrent modification while fast-forwarding branch during cherry-pick"
                            .to_string()
                    };
                    Err(CherryPickSingleError::SaveFailed(msg))
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            before_ref_update_failpoint()?;
            let held_index_locks =
                lock_and_verify_published_index_for_ref_update(expected_index_sha256)?;
            let expected_head_for_txn = expected_head.clone();
            let expected_old_for_txn = parent_id.copied();
            let expected_fence_for_txn = expected_head_reflog_fence.clone();
            let ref_update_res = with_reflog(
                context,
                move |txn| {
                    Box::pin(async move {
                        update_head(
                            txn,
                            &expected_head_for_txn,
                            expected_old_for_txn.as_ref(),
                            &expected_fence_for_txn,
                            &target_oid,
                        )
                        .await?;
                        Ok(())
                    })
                },
                true,
            )
            .await
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to fast-forward branch and reflog: {e}"
                ))
            });
            drop(held_index_locks);
            ref_update_res
        }
    }
}

/// Expand cherry-pick revision arguments:
/// - Plain commit arguments without range (`..`/`...`) or negative (`^`) syntax
///   are resolved literally in command-line order.
/// - Any range (`A..B`, `..B`, `A..`, `A...B`, `...B`, `A...`) or exclusion
///   (`^A B`) switches to Git's `rev-list --reverse` commit-date priority queue.
async fn expand_cherry_pick_commits(
    specs: &[String],
) -> Result<(Vec<ObjectHash>, Vec<String>), CherryPickError> {
    let uses_rev_walk = specs
        .iter()
        .any(|spec| spec.contains("..") || spec.starts_with('^'));
    if !uses_rev_walk {
        let mut commit_ids = Vec::with_capacity(specs.len());
        let mut labels = Vec::with_capacity(specs.len());
        for spec in specs {
            let id = resolve_commit(spec)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            commit_ids.push(id);
            labels.push(spec.clone());
        }
        return Ok((commit_ids, labels));
    }

    let mut positive: Vec<ObjectHash> = Vec::new();
    let mut negative: Vec<ObjectHash> = Vec::new();
    let mut symmetric_pairs: Vec<(ObjectHash, ObjectHash)> = Vec::new();

    for spec in specs {
        if let Some((left, right)) = spec.split_once("...") {
            if left.contains("..") || right.starts_with('.') || right.contains("..") {
                return Err(CherryPickError::InvalidCommit(spec.clone()));
            }
            let left_ref = if left.is_empty() { "HEAD" } else { left };
            let right_ref = if right.is_empty() { "HEAD" } else { right };
            let left_id = resolve_commit(left_ref)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            let right_id = resolve_commit(right_ref)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            positive.push(left_id);
            positive.push(right_id);
            symmetric_pairs.push((left_id, right_id));
        } else if let Some((from, to)) = spec.split_once("..") {
            if from.contains("..") || to.starts_with('.') || to.contains("..") {
                return Err(CherryPickError::InvalidCommit(spec.clone()));
            }
            let from_ref = if from.is_empty() { "HEAD" } else { from };
            let to_ref = if to.is_empty() { "HEAD" } else { to };
            let from_id = resolve_commit(from_ref)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            let to_id = resolve_commit(to_ref)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            negative.push(from_id);
            positive.push(to_id);
        } else if let Some(neg) = spec.strip_prefix('^') {
            if neg.is_empty() {
                return Err(CherryPickError::InvalidCommit(spec.clone()));
            }
            let neg_id = resolve_commit(neg)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            negative.push(neg_id);
        } else {
            let id = resolve_commit(spec)
                .await
                .map_err(|_| CherryPickError::InvalidCommit(spec.clone()))?;
            positive.push(id);
        }
    }

    let expanded = expand_rev_list_reverse(&positive, &negative, &symmetric_pairs)
        .map_err(|e| map_single_error(e, ""))?;
    let labels = expanded.iter().map(ObjectHash::to_string).collect();
    Ok((expanded, labels))
}

fn collect_ancestors(
    roots: &[ObjectHash],
    cache: &mut HashMap<ObjectHash, Commit>,
) -> Result<HashSet<ObjectHash>, CherryPickSingleError> {
    let mut visited = HashSet::new();
    let mut stack = roots.to_vec();
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let commit = load_commit_cached(&id, cache)?;
        for &parent in &commit.parent_commit_ids {
            stack.push(parent);
        }
    }
    Ok(visited)
}

fn load_commit_cached<'a>(
    id: &ObjectHash,
    cache: &'a mut HashMap<ObjectHash, Commit>,
) -> Result<&'a Commit, CherryPickSingleError> {
    if !cache.contains_key(id) {
        let commit: Commit = load_object(id).map_err(|error| {
            CherryPickSingleError::LoadObject(format!("failed to load commit {id}: {error}"))
        })?;
        cache.insert(*id, commit);
    }
    cache
        .get(id)
        .ok_or_else(|| CherryPickSingleError::LoadObject(format!("missing cached commit {id}")))
}

/// Git-compatible `rev-list --reverse` commit-date priority queue (SAA-04):
/// walks reachable commits from `positive` tips excluding ancestors of
/// `negative` tips (and common ancestors of any `A...B` symmetric pairs),
/// popping highest committer timestamp first with FIFO insertion tie-breaking,
/// then reversing so the oldest commit applies first.
fn expand_rev_list_reverse(
    positive: &[ObjectHash],
    negative: &[ObjectHash],
    symmetric_pairs: &[(ObjectHash, ObjectHash)],
) -> Result<Vec<ObjectHash>, CherryPickSingleError> {
    let mut cache: HashMap<ObjectHash, Commit> = HashMap::new();
    let mut excluded = collect_ancestors(negative, &mut cache)?;
    for &(left, right) in symmetric_pairs {
        let left_anc = collect_ancestors(&[left], &mut cache)?;
        let right_anc = collect_ancestors(&[right], &mut cache)?;
        for common in left_anc.intersection(&right_anc) {
            excluded.insert(*common);
        }
    }

    let mut heap: BinaryHeap<(usize, Reverse<u64>, ObjectHash)> = BinaryHeap::new();
    let mut enqueued: HashSet<ObjectHash> = HashSet::new();
    let mut seq: u64 = 0;

    for &tip in positive {
        if !excluded.contains(&tip) && enqueued.insert(tip) {
            let ts = load_commit_cached(&tip, &mut cache)?.committer.timestamp;
            heap.push((ts, Reverse(seq), tip));
            seq = seq.saturating_add(1);
        }
    }

    let mut walked = Vec::new();
    while let Some((_, _, id)) = heap.pop() {
        walked.push(id);
        let parents = load_commit_cached(&id, &mut cache)?
            .parent_commit_ids
            .clone();
        for parent in parents {
            if !excluded.contains(&parent) && enqueued.insert(parent) {
                let ts = load_commit_cached(&parent, &mut cache)?.committer.timestamp;
                heap.push((ts, Reverse(seq), parent));
                seq = seq.saturating_add(1);
            }
        }
    }
    walked.reverse();
    Ok(walked)
}

async fn resolve_commit(reference: &str) -> Result<ObjectHash, String> {
    util::get_commit_base(reference).await
}

fn heads_match(a: &Head, b: &Head) -> bool {
    match (a, b) {
        (Head::Branch(x), Head::Branch(y)) => x == y,
        (Head::Detached(x), Head::Detached(y)) => x == y,
        _ => false,
    }
}

async fn resolve_current_head_and_commit() -> Result<(Head, Option<ObjectHash>), String> {
    let head = Head::current_result()
        .await
        .map_err(|e| format!("failed to resolve HEAD: {e}"))?;
    let commit = match &head {
        Head::Branch(name) => Branch::find_branch_result(name, None)
            .await
            .map_err(|e| format!("failed to resolve branch '{name}': {e}"))?
            .map(|branch| branch.commit),
        Head::Detached(oid) => Some(*oid),
    };
    Ok((head, commit))
}

/// Fingerprint of the newest scoped `HEAD` reflog row on Redb.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeadReflogFingerprint {
    id: i64,
    old_oid: String,
    new_oid: String,
    timestamp: i64,
    action: String,
    message: String,
}

/// Generation fence over the current worktree's `HEAD` reflog so a
/// checkout-away-and-back ABA transition (`checkout other && checkout main`,
/// leaving `HEAD -> main` at the exact same parent OID) is detected and
/// rejected on both SQLite and Redb.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeadReflogFence {
    Sqlite {
        worktree_id: Option<String>,
        count: i64,
        max_id: i64,
    },
    Redb {
        worktree_id: Option<String>,
        count: usize,
        latest_fingerprint: Option<HeadReflogFingerprint>,
    },
}

async fn capture_sqlite_head_reflog_fence_with_conn<C: ConnectionTrait>(
    db: &C,
    worktree_id: Option<String>,
) -> Result<HeadReflogFence, sea_orm::DbErr> {
    use sea_orm::{DbBackend, Statement};

    let table_stmt = Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='reflog'",
        [],
    );
    let has_table = db
        .query_one_raw(table_stmt)
        .await?
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        .unwrap_or(0)
        > 0;
    if !has_table {
        return Ok(HeadReflogFence::Sqlite {
            worktree_id,
            count: 0,
            max_id: 0,
        });
    }
    let stmt = match &worktree_id {
        Some(wt) => Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM reflog WHERE ref_name = 'HEAD' AND worktree_id = ?",
            [wt.clone().into()],
        ),
        None => Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT COUNT(*), COALESCE(MAX(id), 0) FROM reflog WHERE ref_name = 'HEAD' AND worktree_id IS NULL",
            [],
        ),
    };
    let row = db.query_one_raw(stmt).await?.ok_or_else(|| {
        sea_orm::DbErr::Custom("failed to query HEAD reflog fence from SQLite".to_string())
    })?;
    let count: i64 = row.try_get_by_index(0)?;
    let max_id: i64 = row.try_get_by_index(1)?;
    Ok(HeadReflogFence::Sqlite {
        worktree_id,
        count,
        max_id,
    })
}

async fn capture_redb_head_reflog_fence_with_store(
    git_store: &dyn crate::storage::GitStore,
    worktree_id: Option<String>,
) -> Result<HeadReflogFence, CherryPickSingleError> {
    let (count, latest) = git_store
        .reflog_fence_summary("HEAD", worktree_id.as_deref())
        .await
        .map_err(|e| {
            CherryPickSingleError::SaveFailed(format!(
                "failed to read HEAD reflog fence from Redb: {e}"
            ))
        })?;
    let latest_fingerprint = latest.map(|entry| HeadReflogFingerprint {
        id: entry.id,
        old_oid: entry.old_oid,
        new_oid: entry.new_oid,
        timestamp: entry.timestamp,
        action: entry.action,
        message: entry.message,
    });
    Ok(HeadReflogFence::Redb {
        worktree_id,
        count,
        latest_fingerprint,
    })
}

async fn capture_head_reflog_fence() -> Result<HeadReflogFence, CherryPickSingleError> {
    let worktree_id = crate::internal::worktree_scope::WorktreeScope::current()
        .worktree_id()
        .map(str::to_string);
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| CherryPickSingleError::SaveFailed(format!("failed to detect backend: {e}")))?
    {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to open repository database for HEAD reflog fence: {e}"
                    ))
                })?;
            capture_sqlite_head_reflog_fence_with_conn(&db, worktree_id)
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to read HEAD reflog fence from SQLite: {e}"
                    ))
                })
        }
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| {
                    CherryPickSingleError::SaveFailed(format!(
                        "failed to open git store for HEAD reflog fence: {e}"
                    ))
                })?;
            capture_redb_head_reflog_fence_with_store(&*git_store, worktree_id).await
        }
    }
}

async fn verify_head_and_reflog_fence_unchanged(
    expected_head: &Head,
    expected_commit: Option<&ObjectHash>,
    expected_fence: &HeadReflogFence,
) -> Result<(), CherryPickSingleError> {
    let (current_head, current_commit) = resolve_current_head_and_commit()
        .await
        .map_err(CherryPickSingleError::SaveFailed)?;
    if !heads_match(&current_head, expected_head) {
        return Err(CherryPickSingleError::SaveFailed(format!(
            "concurrent modification while updating HEAD during cherry-pick (expected {expected_head:?}, found {current_head:?})"
        )));
    }
    if current_commit.as_ref() != expected_commit {
        return Err(CherryPickSingleError::SaveFailed(format!(
            "concurrent modification while updating branch during cherry-pick (expected {}, found {})",
            expected_commit.map_or_else(|| "<unborn>".to_string(), ObjectHash::to_string),
            current_commit
                .as_ref()
                .map_or_else(|| "<unborn>".to_string(), ObjectHash::to_string),
        )));
    }
    let current_fence = capture_head_reflog_fence().await?;
    if &current_fence != expected_fence {
        return Err(CherryPickSingleError::SaveFailed(format!(
            "concurrent modification: HEAD transition (ABA) detected during cherry-pick (expected {expected_fence:?}, found {current_fence:?})"
        )));
    }
    Ok(())
}

async fn verify_redb_head_reflog_fence(
    git_store: &dyn crate::storage::GitStore,
    expected_fence: &HeadReflogFence,
) -> Result<(), CherryPickSingleError> {
    let worktree_id = match expected_fence {
        HeadReflogFence::Redb { worktree_id, .. } => worktree_id.clone(),
        HeadReflogFence::Sqlite { .. } => {
            return Err(CherryPickSingleError::SaveFailed(
                "concurrent modification: HEAD reflog fence backend mismatch during Redb ref update"
                    .to_string(),
            ));
        }
    };
    let current_fence = capture_redb_head_reflog_fence_with_store(git_store, worktree_id).await?;
    if &current_fence != expected_fence {
        return Err(CherryPickSingleError::SaveFailed(format!(
            "concurrent modification: HEAD transition (ABA) detected during cherry-pick (expected {expected_fence:?}, found {current_fence:?})"
        )));
    }
    Ok(())
}

/// Holds both [`crate::utils::index_tx::IndexTxLock`] and
/// [`crate::utils::index_tx::GitIndexLockGuard`] across the ref-update DB
/// transaction so no concurrent Libra or `git` writer can mutate `.libra/index`
/// between verification and HEAD advancement.
///
/// Field declaration order is critical: Rust drops struct fields in declaration
/// order, so `_git_lock` (`.libra/index.lock`) is ALWAYS unlinked BEFORE
/// `_tx_lock` (`.libra/index.index-tx.lock`) is released.
struct HeldPublishedIndexLocks {
    _git_lock: crate::utils::index_tx::GitIndexLockGuard,
    _tx_lock: crate::utils::index_tx::IndexTxLock,
}

fn lock_and_verify_published_index_for_ref_update(
    expected_index_sha256: Option<(&Path, Option<[u8; 32]>)>,
) -> Result<Option<HeldPublishedIndexLocks>, CherryPickSingleError> {
    let Some((index_file, expected_sha)) = expected_index_sha256 else {
        return Ok(None);
    };
    let tx_lock = crate::utils::index_tx::acquire_lock(index_file).map_err(|e| {
        CherryPickSingleError::SaveFailed(format!("failed to lock index before ref update: {e}"))
    })?;
    let git_lock = crate::utils::index_tx::acquire_git_index_lock(index_file).map_err(|e| {
        CherryPickSingleError::SaveFailed(format!(
            "failed to lock git index before ref update: {e}"
        ))
    })?;
    let disk_sha =
        hash_file_nofollow_bounded(index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
            .map_err(|e| {
                CherryPickSingleError::SaveFailed(format!(
                    "failed to verify index before ref update: {e}"
                ))
            })?;
    if disk_sha != expected_sha {
        return Err(CherryPickSingleError::SaveFailed(
            "concurrent modification: index changed before ref update during cherry-pick"
                .to_string(),
        ));
    }
    Ok(Some(HeldPublishedIndexLocks {
        _git_lock: git_lock,
        _tx_lock: tx_lock,
    }))
}

async fn update_head<C: ConnectionTrait>(
    db: &C,
    expected_head: &Head,
    expected_old: Option<&ObjectHash>,
    expected_head_reflog_fence: &HeadReflogFence,
    commit_id: &str,
) -> Result<(), sea_orm::DbErr> {
    let current_head = Head::current_result_with_conn(db)
        .await
        .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
    if !heads_match(&current_head, expected_head) {
        return Err(sea_orm::DbErr::Custom(format!(
            "concurrent modification while updating HEAD during cherry-pick (expected {expected_head:?}, found {current_head:?})"
        )));
    }
    let worktree_id = match expected_head_reflog_fence {
        HeadReflogFence::Sqlite { worktree_id, .. } => worktree_id.clone(),
        HeadReflogFence::Redb { .. } => {
            return Err(sea_orm::DbErr::Custom(
                "concurrent modification: HEAD reflog fence backend mismatch during SQLite ref update"
                    .to_string(),
            ));
        }
    };
    let current_fence = capture_sqlite_head_reflog_fence_with_conn(db, worktree_id).await?;
    if &current_fence != expected_head_reflog_fence {
        return Err(sea_orm::DbErr::Custom(format!(
            "concurrent modification: HEAD transition (ABA) detected during cherry-pick (expected {expected_head_reflog_fence:?}, found {current_fence:?})"
        )));
    }
    match current_head {
        Head::Branch(name) => {
            let current_tip = Branch::find_branch_result_with_conn(db, &name, None)
                .await
                .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?
                .map(|branch| branch.commit);
            if current_tip.as_ref() != expected_old {
                return Err(sea_orm::DbErr::Custom(format!(
                    "concurrent modification while updating branch '{name}' during cherry-pick (expected {}, found {})",
                    expected_old.map_or_else(|| "<unborn>".to_string(), ObjectHash::to_string),
                    current_tip
                        .as_ref()
                        .map_or_else(|| "<unborn>".to_string(), ObjectHash::to_string),
                )));
            }
            Branch::update_branch_with_conn(db, &name, commit_id, None).await?;
        }
        Head::Detached(current_oid) => {
            if Some(&current_oid) != expected_old {
                return Err(sea_orm::DbErr::Custom(format!(
                    "concurrent modification while updating detached HEAD during cherry-pick (expected {}, found {current_oid})",
                    expected_old.map_or_else(|| "<unborn>".to_string(), ObjectHash::to_string),
                )));
            }
            // A detached pick advances the detached HEAD itself (no branch ref).
            let target = crate::internal::object_format::parse_repo_oid(commit_id)
                .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
            Head::update_for_scope_result_with_conn(
                db,
                Head::Detached(target),
                None,
                &crate::internal::worktree_scope::WorktreeScope::current(),
            )
            .await
            .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
        }
    }
    Ok(())
}

// ── Cherry-pick sequencer state (unified `sequence_state`, lore.md 2.6) ──

/// Best-effort restore of the pre-fast-forward sequencer row when index/worktree
/// application or `fast_forward_head` fails before HEAD moves, stripping any
/// `ff_landing` / `pending_advance` marker written beforehand.
async fn restore_pre_ff_sequence_row(clean_pre_row: Option<Option<SequenceState>>) {
    if let Some(prev_row) = clean_pre_row {
        match prev_row {
            Some(clean) => {
                let _ = sequencer::save(&clean).await;
            }
            None => {
                let _ = sequencer::clear(SequenceKind::CherryPick).await;
            }
        }
    }
}

/// Test-only concurrent-index simulator invoked after cherry-pick loads the
/// baseline index and immediately before it acquires `IndexTxLock` to publish
/// (gated on `LIBRA_TEST`).
fn race_before_index_publish_failpoint(index_file: &Path) {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return;
    }
    if let Ok(spec) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_INDEX_BEFORE_PUBLISH")
        && let Some((rel, content)) = spec.split_once('=')
        && validate_safe_worktree_path(Path::new(rel)).is_ok()
    {
        let blob = Blob::from_content_bytes(content.as_bytes().to_vec());
        if save_object(&blob, &blob.id).is_ok()
            && let Ok(mut idx) = load_index_or_empty(index_file)
        {
            let mut entry =
                IndexEntry::new_from_blob(rel.to_string(), blob.id, blob.data.len() as u32);
            entry.mode = 0o100644;
            idx.add(entry);
            let _ = crate::utils::index_tx::publish(&idx, index_file);
        }
    }
}

/// Test-only concurrent-worktree simulator invoked strictly AFTER snapshot
/// capture and index publication and immediately BEFORE conditional worktree
/// apply (gated on `LIBRA_TEST`).
fn race_worktree_before_apply_failpoint() {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return;
    }
    if let Ok(spec) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_BEFORE_APPLY") {
        let workdir = util::working_dir();
        for item in spec.split(';') {
            if let Some((rel, content)) = item.split_once('=') {
                let rel_path = Path::new(rel);
                if validate_safe_worktree_path(rel_path).is_ok() {
                    let full = workdir.join(rel_path);
                    if let Some(parent) = full.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::write(full, content.as_bytes());
                }
            }
        }
    }
}

/// Test-only concurrent-mutation simulator invoked after index & worktree
/// application and immediately before ref update (gated on `LIBRA_TEST`).
async fn race_before_ref_update_failpoint() {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return;
    }
    if let Ok(dir) = std::env::var("LIBRA_TEST_CHERRY_PICK_RENDEZVOUS_DIR")
        && !dir.is_empty()
    {
        let dir_path = Path::new(&dir);
        let _ = fs::write(dir_path.join("ready"), b"ready\n");
        let go_path = dir_path.join("go");
        for _ in 0..500 {
            if go_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    if let Ok(spec) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_EDIT") {
        let workdir = util::working_dir();
        for item in spec.split(';') {
            if let Some((rel, content)) = item.split_once('=') {
                let rel_path = Path::new(rel);
                if validate_safe_worktree_path(rel_path).is_ok() {
                    let full = workdir.join(rel_path);
                    if let Some(parent) = full.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::write(full, content.as_bytes());
                }
            }
        }
    }
    if let Ok(spec) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_INDEX_STAGE")
        && let Some((rel, content)) = spec.split_once('=')
        && validate_safe_worktree_path(Path::new(rel)).is_ok()
    {
        let blob = Blob::from_content_bytes(content.as_bytes().to_vec());
        if save_object(&blob, &blob.id).is_ok() {
            let index_file = path::index();
            if let Ok(mut idx) = load_index_or_empty(&index_file) {
                let mut entry =
                    IndexEntry::new_from_blob(rel.to_string(), blob.id, blob.data.len() as u32);
                entry.mode = 0o100644;
                idx.add(entry);
                let _ = crate::utils::index_tx::publish(&idx, &index_file);
            }
        }
    }
    if let Ok(other_branch) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_HEAD_ABA")
        && !other_branch.is_empty()
        && let Ok((Head::Branch(orig_branch), orig_commit)) =
            resolve_current_head_and_commit().await
        && orig_branch != other_branch
    {
        let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind());
        let orig_oid = orig_commit.map_or_else(|| zero.clone(), |h| h.to_string());
        let other_oid = Branch::find_branch_result(&other_branch, None)
            .await
            .ok()
            .flatten()
            .map_or_else(|| orig_oid.clone(), |b| b.commit.to_string());
        let ctx_away = ReflogContext {
            old_oid: orig_oid.clone(),
            new_oid: other_oid.clone(),
            action: ReflogAction::Checkout {
                from: orig_branch.clone(),
                to: other_branch.clone(),
            },
        };
        let ctx_back = ReflogContext {
            old_oid: other_oid,
            new_oid: orig_oid,
            action: ReflogAction::Checkout {
                from: other_branch.clone(),
                to: orig_branch.clone(),
            },
        };
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Sqlite) => {
                let other_for_txn = other_branch.clone();
                let orig_for_txn = orig_branch.clone();
                let scope1 = crate::internal::worktree_scope::WorktreeScope::current();
                let scope2 = crate::internal::worktree_scope::WorktreeScope::current();
                let _ = with_reflog(
                    ctx_away,
                    move |txn| {
                        Box::pin(async move {
                            Head::update_for_scope_result_with_conn(
                                txn,
                                Head::Branch(other_for_txn),
                                None,
                                &scope1,
                            )
                            .await
                            .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))
                        })
                    },
                    false,
                )
                .await;
                let _ = with_reflog(
                    ctx_back,
                    move |txn| {
                        Box::pin(async move {
                            Head::update_for_scope_result_with_conn(
                                txn,
                                Head::Branch(orig_for_txn),
                                None,
                                &scope2,
                            )
                            .await
                            .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))
                        })
                    },
                    false,
                )
                .await;
            }
            Ok(crate::storage::StorageBackendKind::Redb) => {
                use crate::storage::git_store::{RefKey, RefTarget};

                if let (Ok(git_store), Ok(cfg_store)) = (
                    crate::storage::runtime::open_current_git_store_read_write().await,
                    crate::storage::runtime::open_current_repo_config_store_read_write().await,
                ) {
                    let wt_id = crate::utils::util::current_worktree_id();
                    if let Ok(log_away) =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*cfg_store,
                            &ctx_away,
                            "HEAD",
                        )
                        .await
                    {
                        let _ = git_store
                            .update_ref_cas(
                                &RefKey::LocalHead {
                                    worktree_id: wt_id.clone(),
                                },
                                Some(&RefTarget::Symbolic(orig_branch.clone())),
                                Some(&RefTarget::Symbolic(other_branch.clone())),
                                &[log_away],
                            )
                            .await;
                    }
                    if let Ok(log_back) =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*cfg_store,
                            &ctx_back,
                            "HEAD",
                        )
                        .await
                    {
                        let _ = git_store
                            .update_ref_cas(
                                &RefKey::LocalHead { worktree_id: wt_id },
                                Some(&RefTarget::Symbolic(other_branch)),
                                Some(&RefTarget::Symbolic(orig_branch)),
                                &[log_back],
                            )
                            .await;
                    }
                }
            }
            Err(_) => {}
        }
    }
    if let Ok(branch_name) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_SWITCH_HEAD")
        && !branch_name.is_empty()
    {
        let _ = Head::update_result(Head::Branch(branch_name), None).await;
    }
    if let Ok(oid_str) = std::env::var("LIBRA_TEST_CHERRY_PICK_RACE_ADVANCE_REF")
        && !oid_str.is_empty()
    {
        match Head::current_result().await {
            Ok(Head::Branch(name)) => {
                let _ = Branch::update_branch(&name, &oid_str, None).await;
            }
            Ok(Head::Detached(_)) => {
                if let Ok(target) = crate::internal::object_format::parse_repo_oid(&oid_str) {
                    let _ = Head::update_result(Head::Detached(target), None).await;
                }
            }
            Err(_) => {}
        }
    }
}

/// Test-only interruption immediately before advancing the branch/HEAD ref
/// (simulating a CAS conflict or ref-update storage error after index and
/// worktree mutations have been applied; gated on `LIBRA_TEST`).
fn before_ref_update_failpoint() -> Result<(), CherryPickSingleError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE").is_some()
    {
        return Err(CherryPickSingleError::SaveFailed(
            "test-injected cherry-pick failure before ref update".to_string(),
        ));
    }
    Ok(())
}

/// Test-only interruption right after a pick moved HEAD, before any later
/// sequencer write (gated on the `LIBRA_TEST` sentinel like every failpoint).
fn after_head_move_failpoint() -> Result<(), CherryPickSingleError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_HEAD").is_some()
    {
        return Err(CherryPickSingleError::SaveFailed(
            "test-injected cherry-pick interruption after moving HEAD".to_string(),
        ));
    }
    Ok(())
}

/// Test-only interruption on Redb strictly between `update_ref_cas` and the
/// subsequent `sequencer::save`/`sequencer::clear`, leaving `pending_advance`
/// on disk for reconciliation testing (gated on `LIBRA_TEST`).
fn redb_after_ref_before_sequencer_failpoint() -> Result<(), CherryPickSingleError> {
    if std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_CHERRY_PICK_FAIL_REDB_POST_REF_ADVANCE").is_some()
    {
        return Err(CherryPickSingleError::SaveFailed(
            "test-injected Redb interruption after update_ref_cas before sequencer advance"
                .to_string(),
        ));
    }
    Ok(())
}

/// Reconcile any durable Redb two-phase `pending_advance` marker left in the
/// active cherry-pick sequencer row by a crash or error between `update_ref_cas`
/// (`git.redb`) and `sequencer::save`/`clear` (`git_state.redb`).
///
/// - If the sequence's target ref (current `HEAD` when on `head_name` or
///   detached, or `refs/heads/<head_name>` otherwise) already equals
///   `pending.landed_commit_oid`, complete `Save(next)` or `Clear` idempotently
///   and return the reconciled state (or `None` if cleared).
/// - Otherwise, the ref did not land: strip `pending_advance`, persist the
///   cleaned row, and return it so normal resume proceeds.
async fn reconcile_pending_cherry_pick_sequence() -> Result<Option<SequenceState>, String> {
    let Some(mut state) = sequencer::load().await? else {
        return Ok(None);
    };
    if state.kind != SequenceKind::CherryPick {
        return Ok(None);
    }
    let Ok(mut opts) = serde_json::from_str::<CherryPickOpts>(&state.payload) else {
        return Ok(Some(state));
    };
    let Some(pending) = opts.pending_advance.take() else {
        return Ok(Some(state));
    };

    let observed_head = if state.head_name == DETACHED_HEAD_SENTINEL {
        Head::current_commit_result().await
    } else {
        match Head::current_result().await {
            Ok(Head::Branch(name)) if name == state.head_name => {
                Head::current_commit_result().await
            }
            Ok(_) => Branch::find_branch_result(&state.head_name, None)
                .await
                .map(|branch| branch.map(|b| b.commit)),
            Err(err) => Err(err),
        }
    }
    .map_err(|e| format!("failed to resolve HEAD while reconciling cherry-pick sequence: {e}"))?;

    let landed = observed_head
        .as_ref()
        .is_some_and(|oid| oid.to_string() == pending.landed_commit_oid);
    if landed {
        match pending.next {
            PendingSequenceAction::Save {
                head_name,
                head_orig,
                current_oid,
                todo,
                payload,
            } => {
                let next = SequenceState {
                    kind: SequenceKind::CherryPick,
                    head_name,
                    head_orig,
                    current_oid,
                    todo,
                    payload,
                };
                sequencer::save(&next).await?;
                Ok(Some(next))
            }
            PendingSequenceAction::Clear => {
                sequencer::clear(SequenceKind::CherryPick).await?;
                Ok(None)
            }
        }
    } else {
        state.payload = serde_json::to_string(&opts)
            .map_err(|e| format!("failed to serialize cleaned cherry-pick options: {e}"))?;
        sequencer::save(&state).await?;
        Ok(Some(state))
    }
}

/// Sequencer row write committed in the same transaction as a pick's HEAD
/// move, so an interruption between the two can never leave `current_oid`
/// naming a commit that already landed (which `--continue` would replay).
#[derive(Debug, Clone)]
enum SequenceAdvance {
    /// No sequence row is involved (a single-commit or `--no-commit` pick).
    NoRow,
    /// Point the existing row at the next commit to attempt.
    Save(SequenceState),
    /// The landed commit was the last one: remove the row. Carries the row that
    /// names the landing commit, written first by a fast-forward pick.
    Clear(SequenceState),
}

impl SequenceAdvance {
    /// The row once `landing` (the commit ahead of `todo`) lands: the next
    /// commit with the conflict flag cleared (a later `--continue` re-attempts
    /// it), or no row.
    fn after(
        head_name: &str,
        head_orig: Option<ObjectHash>,
        landing: &ObjectHash,
        todo: &VecDeque<ObjectHash>,
        opts_json: &str,
    ) -> Self {
        let row = |current_oid: ObjectHash, todo: VecDeque<ObjectHash>| {
            CherryPickState {
                head_name: head_name.to_string(),
                head_orig,
                current_oid,
                stop_concluded: false,
                todo,
                opts_json: opts_json_with_conflict_flag(opts_json, false),
            }
            .to_sequence()
        };
        let mut rest = todo.clone();
        match rest.pop_front() {
            Some(next) => SequenceAdvance::Save(row(next, rest)),
            None => SequenceAdvance::Clear(row(*landing, VecDeque::new())),
        }
    }

    /// Encode this sequencer transition as a durable two-phase `PendingSequenceAdvance`
    /// keyed on `landed_commit_oid` (used on Redb before `update_ref_cas`).
    fn to_pending_advance(&self, landed_commit_oid: &ObjectHash) -> Option<PendingSequenceAdvance> {
        let next = match self {
            SequenceAdvance::NoRow => return None,
            SequenceAdvance::Save(next) => PendingSequenceAction::Save {
                head_name: next.head_name.clone(),
                head_orig: next.head_orig.clone(),
                current_oid: next.current_oid.clone(),
                todo: next.todo.clone(),
                payload: next.payload.clone(),
            },
            SequenceAdvance::Clear(_) => PendingSequenceAction::Clear,
        };
        Some(PendingSequenceAdvance {
            landed_commit_oid: landed_commit_oid.to_string(),
            next,
        })
    }

    /// Reconstruct the pre-advance row naming `source_commit_oid` as fallback
    /// when attaching `pending_advance`.
    fn pre_advance_row(&self, source_commit_oid: &ObjectHash) -> Option<SequenceState> {
        match self {
            SequenceAdvance::NoRow => None,
            SequenceAdvance::Save(next) => {
                let mut row = next.clone();
                row.todo.insert(0, row.current_oid.clone());
                row.current_oid = source_commit_oid.to_string();
                Some(row)
            }
            SequenceAdvance::Clear(landed) => Some(landed.clone()),
        }
    }

    /// The row naming `landing` itself, written before a fast-forward pick
    /// moves HEAD outside the transaction (HF-31 X2).
    fn landing_row(&self, landing: &ObjectHash) -> Option<SequenceState> {
        let mut row = match self {
            SequenceAdvance::NoRow => return None,
            SequenceAdvance::Save(next) => {
                let mut row = next.clone();
                row.todo.insert(0, row.current_oid.clone());
                row.current_oid = landing.to_string();
                row
            }
            SequenceAdvance::Clear(landed) => landed.clone(),
        };
        row.payload = opts_json_with_ff_landing(&row.payload, landing);
        Some(row)
    }

    /// Apply the transition when no HEAD transaction carries it: after a
    /// fast-forward's `reset --hard`, or for a pick dropped by `--empty=drop`
    /// (HF-31 X6).
    async fn apply_without_head_move(&self) -> Result<(), String> {
        match self {
            SequenceAdvance::NoRow => Ok(()),
            SequenceAdvance::Save(next) => sequencer::save(next).await,
            SequenceAdvance::Clear(_) => sequencer::clear(SequenceKind::CherryPick).await,
        }
    }
}

/// Upper bound on `todo` OIDs read back from a persisted state row. Guards
/// against an externally-corrupted `todo` column ballooning memory on load.
const CHERRY_PICK_TODO_CAP: usize = 10_000;

/// In-progress cherry-pick sequence persisted in the repo database.
///
/// Mirrors [`crate::command::rebase::RebaseState`]: the sequence lives ONLY in
/// the unified `sequence_state` table (there is no `.libra/CHERRY_PICK_HEAD`
/// file), matching the repository's metadata-in-SQLite convention. The
/// `_with_conn` variants accept any [`ConnectionTrait`] so a caller can wrap the
/// `DELETE`+`INSERT` save in one transaction; [`CherryPickState::save`] does
/// exactly that so a single sequencer write is never left half-applied.
#[derive(Debug, Clone)]
pub struct CherryPickState {
    /// Branch name HEAD pointed at when the sequence began.
    pub head_name: String,
    /// That branch's commit at sequence start — the `--abort` rollback target,
    /// or `None` when the sequence started on an unborn branch (serialized as
    /// the all-zero OID via `sequencer::encode_optional_oid`).
    pub head_orig: Option<ObjectHash>,
    /// The commit whose application is currently conflicted.
    pub current_oid: ObjectHash,
    /// #477 HF-01: the stopped item was concluded from outside (a later
    /// `reset`), recorded as `stop_concluded` in the row's serialized options.
    /// The remaining `todo` is kept; `current_oid` still names the stopped
    /// commit, which `--continue` must no longer record.
    /// Derived from `opts_json` when loading; `save()` persists `opts_json`,
    /// not changes made directly to this derived field.
    pub stop_concluded: bool,
    /// Remaining commits to pick, in order.
    pub todo: VecDeque<ObjectHash>,
    /// Serialized commit-modifier options (`-x`/`-s`/…) for the sequence.
    pub opts_json: String,
}

impl CherryPickState {
    /// Convert to the unified sequencer row (lore.md 2.6).
    fn to_sequence(&self) -> SequenceState {
        SequenceState {
            kind: SequenceKind::CherryPick,
            head_name: self.head_name.clone(),
            head_orig: sequencer::encode_optional_oid(
                git_internal::hash::get_hash_kind(),
                self.head_orig,
            ),
            current_oid: self.current_oid.to_string(),
            todo: self.todo.iter().map(|oid| oid.to_string()).collect(),
            payload: self.opts_json.clone(),
        }
    }

    /// Rebuild from a unified sequencer row, re-validating the OIDs and the
    /// todo cap through the existing parser.
    fn from_sequence(state: SequenceState) -> Result<Self, String> {
        let head_orig = sequencer::decode_optional_oid(
            git_internal::hash::get_hash_kind(),
            state.head_orig.trim(),
        )
        .map_err(|e| format!("invalid head_orig hash: {e}"))?;
        let current_oid = crate::internal::object_format::parse_repo_oid(state.current_oid.trim())
            .map_err(|e| format!("invalid current_oid hash: {e}"))?;
        // #477 HF-01: the external-conclusion marker rides in the options, so
        // the row itself stays valid for binaries that predate it.
        let stop_concluded = serde_json::from_str::<CherryPickOpts>(&state.payload)
            .map(|opts| opts.stop_concluded)
            .unwrap_or(false);
        let todo = VecDeque::from(Self::parse_todo(&state.todo.join("\n"))?);
        Ok(CherryPickState {
            head_name: state.head_name,
            head_orig,
            current_oid,
            stop_concluded,
            todo,
            opts_json: state.payload,
        })
    }

    /// Persist via the unified sequencer (atomic DELETE+INSERT txn).
    pub async fn save(&self) -> Result<(), String> {
        sequencer::save(&self.to_sequence()).await
    }

    /// Persist the FIRST write of a starting sequence as an atomic claim, so
    /// two starts racing in one worktree cannot both proceed (§C.4.4).
    pub async fn claim_start(&self) -> Result<(), String> {
        sequencer::claim_start(&self.to_sequence()).await
    }

    /// Load the active cherry-pick sequence, if the active sequence is a
    /// cherry-pick (the unified table holds at most one active op), first
    /// reconciling any durable Redb `pending_advance` intent.
    pub async fn load() -> Result<Option<Self>, String> {
        match reconcile_pending_cherry_pick_sequence().await? {
            Some(state) if state.kind == SequenceKind::CherryPick => {
                Ok(Some(Self::from_sequence(state)?))
            }
            _ => Ok(None),
        }
    }

    /// Clear the active sequence (idempotent; scoped to the cherry-pick kind).
    pub async fn clear() -> Result<(), String> {
        sequencer::clear(SequenceKind::CherryPick).await
    }

    /// Whether a cherry-pick specifically is in progress (after reconciling
    /// any durable Redb `pending_advance` intent).
    pub async fn is_in_progress() -> Result<bool, String> {
        Ok(matches!(
            reconcile_pending_cherry_pick_sequence().await?,
            Some(state) if state.kind == SequenceKind::CherryPick
        ))
    }

    fn parse_todo(raw: &str) -> Result<Vec<ObjectHash>, String> {
        let mut out = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if out.len() >= CHERRY_PICK_TODO_CAP {
                return Err(format!(
                    "cherry_pick_state todo exceeds {CHERRY_PICK_TODO_CAP} entries"
                ));
            }
            let oid = crate::internal::object_format::parse_repo_oid(trimmed)
                .map_err(|e| format!("invalid todo OID '{trimmed}': {e}"))?;
            out.push(oid);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use serial_test::serial;

    use super::*;

    /// Pin the `Display` format for every variant of [`CherryPickError`].
    /// These strings are used as the `CliError` message via
    /// `From<CherryPickError> for CliError` and surface in both human
    /// and `--json` envelopes for the `cherry-pick` subcommand.
    ///
    /// All variants are pinned because every variant carries either a
    /// static message or an explicit `{0}` field interpolation; none
    /// wrap an upstream source error directly.
    #[test]
    fn cherry_pick_error_display_pins_each_variant() {
        assert_eq!(
            CherryPickError::NotInRepo.to_string(),
            "not a libra repository",
        );
        assert_eq!(
            CherryPickError::InvalidCommit("deadbeef".to_string()).to_string(),
            "failed to resolve commit reference 'deadbeef'",
        );
        assert_eq!(
            CherryPickError::MergeCommitUnsupported.to_string(),
            "cherry-picking merge commits is not supported",
        );
        assert_eq!(
            CherryPickError::InvalidMainline("mainline 3 is out of range".to_string()).to_string(),
            "mainline 3 is out of range",
        );
        assert_eq!(
            CherryPickError::Unsupported("--cleanup".to_string()).to_string(),
            "unsupported cherry-pick option: --cleanup",
        );
        // ADR-MG-01: the refusal forwards the shared guard's wording verbatim
        // so `merge`, `rebase` and `cherry-pick` read identically.
        assert_eq!(
            CherryPickError::GitlinkUnsupported(
                "cherry-pick would have to merge the submodule (gitlink) entry 'vendor': Libra does not support submodules"
                    .to_string(),
            )
            .to_string(),
            "cherry-pick would have to merge the submodule (gitlink) entry 'vendor': Libra does not support submodules",
        );
        assert_eq!(
            CherryPickError::EmptyCommit("abc123".to_string()).to_string(),
            "commit abc123 is empty (its change set is empty)",
        );
        assert_eq!(
            CherryPickError::RedundantCommit("abc123".to_string()).to_string(),
            "The previous cherry-pick is now empty, possibly due to conflict resolution (commit abc123 became redundant after replay)",
        );
        assert_eq!(
            CherryPickError::EmptyMessage("abc123".to_string()).to_string(),
            "commit abc123 has an empty commit message",
        );
        assert_eq!(
            CherryPickError::Conflict {
                commit: "abc1234".to_string(),
                subject: "picked".to_string(),
                reason: "conflicts in 1 path(s)".to_string(),
            }
            .to_string(),
            "could not apply abc1234... picked",
        );
        assert_eq!(
            CherryPickError::UntrackedOverwrite {
                commit: "abc123".to_string(),
                path: "new.txt".to_string(),
                stop: UntrackedStop::BeforeAnyWrite,
            }
            .to_string(),
            "failed to cherry-pick abc123: untracked working tree file would be overwritten: new.txt",
        );
        assert_eq!(
            CherryPickError::UnmergedIndex(vec!["a.txt".to_string()]).to_string(),
            "cherry-pick is not possible because the index has unmerged entries",
        );
        assert_eq!(
            CherryPickError::NoCommitConflict {
                commit: "abc1234".to_string(),
                subject: "picked".to_string(),
                paths: 2,
            }
            .to_string(),
            "could not apply abc1234... picked",
        );
        assert_eq!(
            CherryPickError::InProgress { advise_skip: true }.to_string(),
            "a cherry-pick is already in progress",
        );
        assert_eq!(
            CherryPickError::UnbornAbort.to_string(),
            "cannot abort from a branch yet to be born",
        );
        assert_eq!(
            CherryPickError::CorruptState("bad".to_string()).to_string(),
            "cherry-pick state is inconsistent: bad",
        );
        assert_eq!(
            CherryPickError::LocalChangesWouldBeOverwritten.to_string(),
            "your local changes would be overwritten by cherry-pick",
        );
        assert_eq!(
            CherryPickError::LocalChangesOverlap(vec!["a.txt".to_string(), "b.txt".to_string()])
                .to_string(),
            "Your local changes to the following files would be overwritten by merge:\n\ta.txt\n\tb.txt",
        );
        assert_eq!(
            CherryPickError::UnsafePath(
                "'../escape.txt' contains an unsafe path component".to_string()
            )
            .to_string(),
            "refusing unsafe worktree path: '../escape.txt' contains an unsafe path component",
        );
        assert_eq!(
            CherryPickError::ControlPending(ControlPhase::Skip).to_string(),
            "an interrupted 'libra cherry-pick --skip' has not finished",
        );
        assert_eq!(
            CherryPickError::ControlPending(ControlPhase::Abort).to_string(),
            "an interrupted 'libra cherry-pick --abort' has not finished",
        );
        assert_eq!(
            CherryPickError::NoCherryPickInProgress.to_string(),
            "no cherry-pick in progress",
        );
        assert_eq!(
            CherryPickError::WrongBranch {
                current: "feature".to_string(),
                expected: "main".to_string(),
            }
            .to_string(),
            "the current branch 'feature' does not match the in-progress cherry-pick branch 'main'",
        );
        assert_eq!(
            CherryPickError::LoadObject("object not found".to_string()).to_string(),
            "failed to load cherry-pick state: object not found",
        );
        assert_eq!(
            CherryPickError::SaveFailed("disk full".to_string()).to_string(),
            "failed to update cherry-pick state: disk full",
        );
    }

    /// Pin the `stable_code()` mapping for every variant of
    /// [`CherryPickError`]. This is the second public surface contract:
    /// the [`StableErrorCode`] value is what `--json` consumers read
    /// from the `code` field of the error envelope and branch on
    /// (e.g. retry on `IoReadFailed`, surface a typed hint on
    /// `ConflictUnresolved`). A future refactor that re-routes a
    /// variant silently changes the wire surface unless every variant
    /// has its own guard.
    ///
    /// Enumerate every variant explicitly so adding a new variant
    /// trips the exhaustive match below (the compiler enforces it
    /// alongside the `stable_code()` match in the impl), and silently
    /// changing an existing variant's code trips the assertion.
    #[test]
    fn cherry_pick_error_stable_code_pins_each_variant() {
        assert_eq!(
            CherryPickError::NotInRepo.stable_code(),
            StableErrorCode::RepoNotFound,
        );
        assert_eq!(
            CherryPickError::InvalidCommit("deadbeef".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            CherryPickError::MergeCommitUnsupported.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            CherryPickError::InvalidMainline("out of range".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            CherryPickError::Unsupported("--cleanup".to_string()).stable_code(),
            StableErrorCode::Unsupported,
        );
        assert_eq!(
            CherryPickError::GitlinkUnsupported("vendor".to_string()).stable_code(),
            StableErrorCode::Unsupported,
        );
        assert_eq!(
            CherryPickError::EmptyCommit("abc123".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            CherryPickError::RedundantCommit("abc123".to_string()).stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::EmptyMessage("abc123".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            CherryPickError::Conflict {
                commit: "abc1234".to_string(),
                subject: "picked".to_string(),
                reason: "ignored".to_string(),
            }
            .stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::UntrackedOverwrite {
                commit: "abc123".to_string(),
                path: "new.txt".to_string(),
                stop: UntrackedStop::BeforeAnyWrite,
            }
            .stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::UnmergedIndex(vec!["a.txt".to_string()]).stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::NoCommitConflict {
                commit: "abc1234".to_string(),
                subject: "picked".to_string(),
                paths: 1,
            }
            .stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::InProgress { advise_skip: true }.stable_code(),
            StableErrorCode::ConflictOperationBlocked,
        );
        assert_eq!(
            CherryPickError::UnbornAbort.stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            CherryPickError::CorruptState("bad".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            CherryPickError::LocalChangesWouldBeOverwritten.stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::LocalChangesOverlap(vec!["a.txt".to_string()]).stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            CherryPickError::UnsafePath("bad".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            CherryPickError::ControlPending(ControlPhase::Skip).stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            CherryPickError::ControlPending(ControlPhase::Abort).stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            CherryPickError::NoCherryPickInProgress.stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            CherryPickError::WrongBranch {
                current: "feature".to_string(),
                expected: "main".to_string(),
            }
            .stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            CherryPickError::LoadObject("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            CherryPickError::SaveFailed("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
    }

    /// ADR-HF-04: the refusal names at most ten unmerged paths and counts the rest.
    #[test]
    fn unmerged_paths_hint_lists_at_most_ten_paths() {
        let paths: Vec<String> = (1..=12).map(|i| format!("p{i}.txt")).collect();
        assert_eq!(
            unmerged_paths_hint(&paths[..2]),
            "unmerged paths: p1.txt, p2.txt"
        );
        let hint = unmerged_paths_hint(&paths);
        assert!(
            hint.contains("p10.txt") && !hint.contains("p11.txt"),
            "{hint}"
        );
        assert!(hint.ends_with("(and 2 more)"), "{hint}");
    }

    /// ADR-HF-04: the unmerged-index refusal exits 128 with `LBR-CONFLICT-001`
    /// and lists the paths in a hint.
    #[test]
    fn unmerged_index_refusal_is_fatal_conflict_with_paths() {
        let error = CliError::from(CherryPickError::UnmergedIndex(vec!["a.txt".to_string()]));
        assert_eq!(error.exit_code(), 128);
        let rendered = error.render_json();
        assert!(rendered.contains("LBR-CONFLICT-001"), "{rendered}");
        assert!(rendered.contains("unmerged paths: a.txt"), "{rendered}");
    }

    /// M-UNMERGED U8-U10: the untracked-overwrite refusal says nothing was
    /// written and points at moving the file, never at `--continue`.
    #[test]
    fn untracked_overwrite_refusal_guides_to_move_the_file() {
        let error = CliError::from(CherryPickError::UntrackedOverwrite {
            commit: "abc123".to_string(),
            path: "new.txt".to_string(),
            stop: UntrackedStop::BeforeAnyWrite,
        });
        assert_eq!(error.exit_code(), 128);
        let rendered = error.render_json();
        assert!(rendered.contains("move or remove 'new.txt'"), "{rendered}");
        assert!(rendered.contains("nothing was written"), "{rendered}");
        assert!(!rendered.contains("--continue"), "{rendered}");
    }

    /// ADR-HF-04 U12-U14: an untracked stop inside a sequence points at
    /// `--continue`, and a partial `--no-commit` run says earlier picks stay staged.
    #[test]
    fn untracked_overwrite_hint_follows_the_stop() {
        let hint = |stop| {
            CliError::from(CherryPickError::UntrackedOverwrite {
                commit: "abc123".to_string(),
                path: "new.txt".to_string(),
                stop,
            })
            .render_json()
        };
        let sequence = hint(UntrackedStop::SequenceStopped);
        assert!(
            sequence.contains("libra cherry-pick --continue"),
            "{sequence}"
        );
        assert!(
            !sequence.contains("run the same command again"),
            "{sequence}"
        );
        let partial = hint(UntrackedStop::NoCommitPartial);
        assert!(partial.contains("stay staged"), "{partial}");
        assert!(!partial.contains("--continue"), "{partial}");
    }

    /// `--continue` re-attempts a non-conflict stop only when the persisted row
    /// carries the conflict flag; rows from older binaries keep finalizing.
    #[test]
    fn opts_json_conflict_flag_presence_distinguishes_legacy_rows() {
        let args = CherryPickArgs::try_parse_from(["cherry-pick", "abc"]).unwrap();
        let current = serde_json::to_string(&CherryPickOpts::from_args(&args)).unwrap();
        assert!(opts_json_has_conflict_flag(&current));
        assert!(!opts_json_has_conflict_flag(r#"{"signoff":false}"#));
        assert!(!opts_json_has_conflict_flag("not json"));
    }

    /// The row written with a landed pick names the next commit with the
    /// conflict flag cleared, or clears the sequence after the last commit; a
    /// fast-forward first writes the row naming the landing commit itself with
    /// the `ff_landing` marker (#477 HF-31).
    #[test]
    fn sequence_advance_points_at_next_commit_or_clears() {
        let oid = |c: char| {
            crate::internal::object_format::parse_repo_oid(&c.to_string().repeat(40)).unwrap()
        };
        let args = CherryPickArgs::try_parse_from(["cherry-pick", "abc"]).unwrap();
        let mut opts = CherryPickOpts::from_args(&args);
        opts.stopped_on_conflict = true;
        opts.control_phase = Some(ControlPhase::Skip);
        let opts_json = serde_json::to_string(&opts).unwrap();
        let todo = VecDeque::from([oid('b'), oid('c')]);
        let advance = SequenceAdvance::after("main", Some(oid('a')), &oid('d'), &todo, &opts_json);
        match &advance {
            SequenceAdvance::Save(row) => {
                assert_eq!(row.current_oid, oid('b').to_string());
                assert_eq!(row.todo, vec![oid('c').to_string()]);
                let saved: CherryPickOpts = serde_json::from_str(&row.payload).unwrap();
                assert!(!saved.stopped_on_conflict);
                assert_eq!(saved.control_phase, None);
                assert!(opts_json_has_conflict_flag(&row.payload));
            }
            other => panic!("expected Save, got {other:?}"),
        }
        let landing = advance
            .landing_row(&oid('d'))
            .expect("a row names the landing commit");
        assert_eq!(landing.current_oid, oid('d').to_string());
        assert_eq!(
            landing.todo,
            vec![oid('b').to_string(), oid('c').to_string()]
        );
        let marked: CherryPickOpts = serde_json::from_str(&landing.payload).unwrap();
        assert_eq!(marked.ff_landing, Some(oid('d').to_string()));
        let cleared: CherryPickOpts =
            serde_json::from_str(&opts_json_with_conflict_flag(&landing.payload, false)).unwrap();
        assert_eq!(cleared.ff_landing, None);

        let last = SequenceAdvance::after(
            "main",
            Some(oid('a')),
            &oid('d'),
            &VecDeque::new(),
            &opts_json,
        );
        match &last {
            SequenceAdvance::Clear(row) => {
                assert_eq!(row.current_oid, oid('d').to_string());
                assert!(row.todo.is_empty());
            }
            other => panic!("expected Clear, got {other:?}"),
        }
        assert!(SequenceAdvance::NoRow.landing_row(&oid('d')).is_none());
    }

    /// M-CRASH X5 (#477 HF-31): rows without a control phase (older binaries)
    /// report none, a marked row reports its verb, and a position write clears it.
    #[test]
    #[serial_test::serial(env)]
    fn control_phase_round_trips_and_legacy_rows_have_none() {
        let args = CherryPickArgs::try_parse_from(["cherry-pick", "abc"]).unwrap();
        let current = serde_json::to_string(&CherryPickOpts::from_args(&args)).unwrap();
        assert!(!current.contains("control_phase"), "{current}");
        assert_eq!(opts_json_control_phase(&current), None);
        assert_eq!(
            opts_json_control_phase(r#"{"stopped_on_conflict":true,"signoff":false}"#),
            None
        );
        let skipping = opts_json_with_control_phase(&current, ControlPhase::Skip).unwrap();
        assert_eq!(opts_json_control_phase(&skipping), Some(ControlPhase::Skip));
        assert_eq!(
            opts_json_control_phase(&opts_json_with_conflict_flag(&skipping, false)),
            None
        );
        assert!(opts_json_with_control_phase("not json", ControlPhase::Abort).is_none());
        let ff_args = CherryPickArgs::try_parse_from(["cherry-pick", "--ff", "abc"]).unwrap();
        let ff_opts = CherryPickOpts::from_args(&ff_args);
        assert!(ff_opts.ff, "--ff is persisted with the sequence");
        assert!(ff_opts.into_args().ff, "--ff is restored for resumed picks");
        let (stamped, needle) = opts_json_with_claim_token(&current);
        let needle = needle.expect("readable options get a claim token");
        assert!(stamped.contains(&needle), "{stamped}");
        assert!(
            opts_json_with_conflict_flag(&stamped, true).contains(&needle),
            "position writes keep the claim token"
        );
        assert_eq!(opts_json_with_claim_token("not json").1, None);
        let legacy: CherryPickOpts = serde_json::from_str(r#"{"signoff":false}"#).unwrap();
        assert!(!legacy.ff && legacy.ff_landing.is_none());
        assert_eq!(opts_json_control_phase("not json"), None);
    }

    /// HF-31: the refusal names the control verb to re-run.
    #[test]
    fn control_pending_names_the_verb_to_rerun() {
        for (phase, verb) in [
            (ControlPhase::Skip, "--skip"),
            (ControlPhase::Abort, "--abort"),
        ] {
            let rendered = CliError::from(CherryPickError::ControlPending(phase)).render_json();
            assert!(
                rendered.contains(&format!("libra cherry-pick {verb}")),
                "{rendered}"
            );
            assert!(rendered.contains("LBR-REPO-003"), "{rendered}");
        }
    }

    /// M-UNMERGED U5: a `--no-commit` conflict mentions neither a multi-commit
    /// sequence nor `--continue`; it points at `libra add` and `reset --hard`.
    #[test]
    fn no_commit_conflict_guides_to_add_instead_of_continue() {
        let error = CliError::from(CherryPickError::NoCommitConflict {
            commit: "abc1234".to_string(),
            subject: "picked".to_string(),
            paths: 1,
        });
        let rendered = error.render_json();
        assert!(!rendered.contains("multi-commit"), "{rendered}");
        assert!(!rendered.contains("--continue"), "{rendered}");
        assert!(!rendered.contains("--skip"), "{rendered}");
        assert!(
            rendered.contains("could not apply abc1234... picked"),
            "{rendered}"
        );
        assert!(rendered.contains("libra add"), "{rendered}");
        assert!(rendered.contains("libra reset --hard"), "{rendered}");
        assert!(rendered.contains("LBR-CONFLICT-001"), "{rendered}");
    }

    #[test]
    fn plm07_selective_skip_advice_and_trailer_footer_rules() {
        let with_skip = CliError::from(CherryPickError::InProgress { advise_skip: true }).render();
        assert!(with_skip.contains("--skip"), "{with_skip}");
        let without_skip =
            CliError::from(CherryPickError::InProgress { advise_skip: false }).render();
        assert!(!without_skip.contains("--skip"), "{without_skip}");

        assert!(!has_conforming_footer("one-liner"));
        assert!(!has_conforming_footer("subject\n\nplain body line"));
        assert!(has_conforming_footer(
            "subject\n\n(cherry picked from commit 0123456789abcdef)"
        ));
        assert!(has_conforming_footer(
            "subject\n\nSigned-off-by: Alice <a@example.com>"
        ));
        let mut msg = "subject\n\n(cherry picked from commit 0123456789abcdef)".to_string();
        append_trailer_line(&mut msg, "Signed-off-by: Bob <b@example.com>");
        assert_eq!(
            msg,
            "subject\n\n(cherry picked from commit 0123456789abcdef)\nSigned-off-by: Bob <b@example.com>"
        );
    }

    /// Every commit-shaping modifier must round-trip through `CherryPickOpts`
    /// serde (the `cherry_pick_state.opts_json` blob), so a conflict + resume
    /// replays the rest of the sequence with the same options. Guards against
    /// silently dropping a flag (e.g. `-S` producing unsigned commits, or `-m`
    /// failing a later merge commit) on `--continue`/`--skip`.
    #[test]
    fn cherry_pick_opts_round_trip_preserves_all_modifiers() {
        let args = CherryPickArgs {
            append_source: true,
            signoff: true,
            edit: true,
            allow_empty: true,
            allow_empty_message: true,
            keep_redundant_commits: true,
            gpg_sign: true,
            rerere_autoupdate: true,
            mainline: Some(2),
            cleanup: Some("strip".to_string()),
            empty: Some("drop".to_string()),
            strategy_option: vec![MergeFavor::Theirs, MergeFavor::Ours],
            ..Default::default()
        };
        let json = serde_json::to_string(&CherryPickOpts::from_args(&args)).unwrap();
        let rebuilt = serde_json::from_str::<CherryPickOpts>(&json)
            .unwrap()
            .into_args();
        assert!(rebuilt.append_source);
        assert!(rebuilt.signoff);
        assert!(rebuilt.edit);
        assert!(rebuilt.allow_empty);
        assert!(rebuilt.allow_empty_message);
        assert!(rebuilt.keep_redundant_commits);
        assert!(rebuilt.gpg_sign);
        assert!(rebuilt.rerere_autoupdate);
        assert!(!rebuilt.no_rerere_autoupdate);
        assert_eq!(rebuilt.mainline, Some(2));
        assert_eq!(rebuilt.cleanup.as_deref(), Some("strip"));
        assert_eq!(rebuilt.empty.as_deref(), Some("drop"));
        assert_eq!(rebuilt.strategy_option, vec![MergeFavor::Ours]);

        let old: CherryPickOpts = serde_json::from_str("{}")
            .expect("options written before rerere override remain readable");
        assert_eq!(old.rerere_autoupdate, None);
    }

    #[test]
    fn short_gpg_sign_flag_parses_as_enabled() {
        let args = CherryPickArgs::try_parse_from(["cherry-pick", "-S", "deadbeef"])
            .expect("valid cherry-pick arguments should parse");
        assert!(args.gpg_sign);
        assert!(!args.no_gpg_sign);
    }

    #[test]
    fn rerere_autoupdate_flags_are_last_wins_and_round_trip() {
        let args = CherryPickArgs::try_parse_from([
            "cherry-pick",
            "--rerere-autoupdate",
            "--no-rerere-autoupdate",
            "deadbeef",
        ])
        .expect("the last rerere toggle must win");
        assert_eq!(rerere_autoupdate_override(&args), Some(false));

        let rebuilt = CherryPickOpts::from_args(&args).into_args();
        assert!(!rebuilt.rerere_autoupdate);
        assert!(rebuilt.no_rerere_autoupdate);
    }

    #[test]
    fn validate_safe_worktree_path_rejects_unsafe_and_metadata_paths() {
        for bad in [
            "",
            ".",
            "..",
            "./file.txt",
            "../escape.txt",
            "a/../b",
            "a/./b",
            "/abs/path",
            "trailing/",
            "a//b",
            "bad\0name",
            ".libra",
            ".libra/pwned",
            "sub/.LIBRA/config",
            ".git",
            ".git/HEAD",
            "nested/.GiT/hooks",
        ] {
            assert!(
                validate_safe_worktree_path(Path::new(bad)).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        for good in [
            "file.txt",
            "a/b/c.txt",
            ".gitignore",
            ".libraignore",
            "dir/.hidden/file",
            "a..b/c.txt",
        ] {
            assert!(
                validate_safe_worktree_path(Path::new(good)).is_ok(),
                "expected '{good}' to be accepted"
            );
        }
        #[cfg(not(windows))]
        for good in [
            "LIBRA~1", "CON", "aux.txt", "con.rs", "foo.", "a:b", "a*b", "a?b", r"a\b",
        ] {
            assert!(
                validate_safe_worktree_path(Path::new(good)).is_ok(),
                "expected NTFS-portability-only name '{good}' to be accepted"
            );
        }
    }

    #[test]
    fn pending_advance_payload_is_backwards_compatible_and_cleared_on_position_write() {
        let legacy: CherryPickOpts =
            serde_json::from_str(r#"{"signoff":true,"stopped_on_conflict":false}"#)
                .expect("legacy payload without pending_advance must deserialize");
        assert!(legacy.pending_advance.is_none());

        let base = serde_json::to_string(&legacy).expect("serialize base");
        assert!(!base.contains("pending_advance"), "{base}");

        let pending = PendingSequenceAdvance {
            landed_commit_oid: "a".repeat(40),
            next: PendingSequenceAction::Clear,
        };
        let with_pending =
            opts_json_with_pending_advance(&base, &pending).expect("attach pending_advance");
        let parsed: CherryPickOpts =
            serde_json::from_str(&with_pending).expect("parse with pending_advance");
        assert_eq!(parsed.pending_advance, Some(pending));
        assert!(parsed.signoff);

        let cleared = opts_json_with_conflict_flag(&with_pending, false);
        let parsed_cleared: CherryPickOpts = serde_json::from_str(&cleared).expect("parse cleared");
        assert!(parsed_cleared.pending_advance.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_spills_large_files_and_preserves_preexisting_empty_dirs_on_rollback() {
        let workdir = tempfile::tempdir().expect("workdir");
        let spill_parent = tempfile::tempdir().expect("spill parent");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");

        // Pre-existing empty dir must survive rollback.
        let pre_empty = workdir.path().join("pre_empty");
        fs::create_dir(&pre_empty).expect("mkdir pre_empty");
        // Unchanged tracked file must never be snapshotted or rewritten.
        let untouched = workdir.path().join("untouched.txt");
        fs::write(&untouched, b"keep-me").expect("write untouched");
        // Large file (> 64 KiB) must spill to disk instead of inlining in RAM.
        let large_bytes = vec![b'X'; (SNAPSHOT_INLINE_FILE_LIMIT as usize) + 8192];
        fs::write(workdir.path().join("large.bin"), &large_bytes).expect("write large");

        let mut affected = BTreeSet::new();
        affected.insert(PathBuf::from("pre_empty/new_file.txt"));
        affected.insert(PathBuf::from("brand_new/nested/leaf.txt"));
        affected.insert(PathBuf::from("large.bin"));

        let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &affected,
            spill_parent.path(),
        )
        .expect("capture snapshot");

        // Confirm untouched.txt was NOT snapshotted and large.bin spilled to disk.
        assert!(
            snapshot
                .entries
                .iter()
                .all(|e| e.rel_path != Path::new("untouched.txt")),
            "unchanged tracked path must not be snapshotted"
        );
        let large_entry = snapshot
            .entries
            .iter()
            .find(|e| e.rel_path == Path::new("large.bin"))
            .expect("large.bin entry");
        assert!(
            matches!(
                large_entry.kind,
                WorktreeSnapshotKind::File {
                    backup: SnapshotFileBackup::Spilled { .. },
                    ..
                }
            ),
            "large file (> 64 KiB) must spill to private disk temp dir"
        );

        let mut created_dirs = Vec::new();
        let mut applied_expectations = HashMap::new();
        // Write a file inside pre_empty, overwrite large.bin, and create brand_new/nested
        // without creating leaf.txt (simulating leaf creation failure after mkdir).
        let pre_empty_id = root
            .write_file_atomic(
                Path::new("pre_empty/new_file.txt"),
                b"temp",
                false,
                &snapshot.preexisting_dirs,
                &mut created_dirs,
            )
            .expect("write inside pre_empty");
        applied_expectations.insert(
            PathBuf::from("pre_empty/new_file.txt"),
            AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"temp"),
                len: 4,
                applied_identity: pre_empty_id,
            },
        );
        let large_id = root
            .write_file_atomic(
                Path::new("large.bin"),
                b"corrupted",
                false,
                &snapshot.preexisting_dirs,
                &mut created_dirs,
            )
            .expect("overwrite large.bin");
        applied_expectations.insert(
            PathBuf::from("large.bin"),
            AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"corrupted"),
                len: 9,
                applied_identity: large_id,
            },
        );
        let (parents, _) =
            PinnedWorktreeRoot::split_unix_components(Path::new("brand_new/nested/leaf.txt"))
                .expect("split components");
        let _ = root
            .ensure_parent_dir(&parents, &snapshot.preexisting_dirs, &mut created_dirs)
            .expect("create brand_new/nested");
        assert!(workdir.path().join("brand_new/nested").is_dir());

        let outcome = snapshot.restore(&root, &created_dirs, &applied_expectations);
        assert!(
            outcome.errors.is_empty() && outcome.warnings.is_empty(),
            "restore snapshot must succeed cleanly: {outcome:?}"
        );

        assert!(
            pre_empty.is_dir(),
            "pre-existing empty directory must be preserved on rollback"
        );
        assert!(
            !workdir.path().join("pre_empty/new_file.txt").exists(),
            "newly created file inside pre_empty must be removed"
        );
        assert!(
            !workdir.path().join("brand_new").exists(),
            "newly created parent dirs must be cleaned up even when leaf was never created"
        );
        assert_eq!(
            fs::read(workdir.path().join("large.bin")).expect("read restored large.bin"),
            large_bytes,
            "spilled large file must restore byte-for-byte"
        );
        assert_eq!(
            fs::read(&untouched).expect("read untouched"),
            b"keep-me",
            "untouched file must remain intact"
        );

        let spill_dir_path = snapshot
            ._spill_dir
            .as_ref()
            .map(|d| d.path().to_path_buf())
            .expect("spill dir created");
        assert!(spill_dir_path.exists());
        drop(snapshot);
        assert!(
            !spill_dir_path.exists(),
            "spill tempdir must be cleaned up on Drop"
        );
    }

    #[cfg(all(not(unix), not(windows)))]
    #[test]
    fn pinned_worktree_root_fails_closed_on_non_unix() {
        let workdir = tempfile::tempdir().expect("workdir");
        let err = PinnedWorktreeRoot::open(workdir.path())
            .err()
            .expect("non-Unix PinnedWorktreeRoot::open must fail closed");
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("Unix openat/renameat")
            ),
            "unexpected error: {err:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn pinned_worktree_root_windows_primitives() {
        let workdir = tempfile::tempdir().expect("workdir");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let pre = HashSet::new();
        let mut created = Vec::new();

        // Worktree-relative index paths are `/`-separated even on Windows.
        // Missing nested parents must be created and recorded in canonical
        // `/`-separated form so rollback can remove them later.
        let first = root
            .write_file_atomic_noreplace(
                Path::new("nested/dir/leaf.txt"),
                b"one",
                false,
                &pre,
                &mut created,
            )
            .expect("create nested leaf");
        let ConditionalApplyWriteResult::Applied(applied_identity) = first else {
            panic!("nested file creation must apply");
        };
        assert_eq!(
            fs::read(workdir.path().join("nested").join("dir").join("leaf.txt"))
                .expect("read nested leaf"),
            b"one"
        );
        assert!(created.contains(&PathBuf::from("nested")));
        assert!(created.contains(&PathBuf::from("nested/dir")));

        // Existing target must produce ConcurrentConflict without changing bytes.
        let conflict = root
            .write_file_atomic_noreplace(
                Path::new("nested/dir/leaf.txt"),
                b"two",
                false,
                &pre,
                &mut created,
            )
            .expect("noreplace existing returns outcome");
        assert_eq!(
            conflict,
            ConditionalApplyWriteResult::ConcurrentConflict,
            "existing target must not be overwritten"
        );
        assert_eq!(
            fs::read(workdir.path().join("nested").join("dir").join("leaf.txt"))
                .expect("read unchanged leaf"),
            b"one"
        );

        // Inspection reports the actual kind/size without following reparse points.
        match root
            .inspect_nofollow(Path::new("nested/dir/leaf.txt"))
            .expect("inspect leaf")
        {
            PinnedEntryKind::RegularFile { len, .. } => assert_eq!(len, 3),
            other => panic!("expected regular file, got {other:?}"),
        }
        assert!(matches!(
            root.inspect_nofollow(Path::new("nested/dir"))
                .expect("inspect dir"),
            PinnedEntryKind::Directory
        ));
        assert!(matches!(
            root.inspect_nofollow(Path::new("missing/path"))
                .expect("inspect missing"),
            PinnedEntryKind::Missing
        ));

        // Conditional replacement applies when expected identity and content match.
        let pre_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"one"),
            len: 3,
            applied_identity,
        };
        let replaced = root
            .exchange_write_file_conditional(
                Path::new("nested/dir/leaf.txt"),
                b"three",
                false,
                &pre_exp,
            )
            .expect("conditional replace matching file");
        let ConditionalApplyWriteResult::Applied(replaced_identity) = replaced else {
            panic!("matching conditional replace must apply");
        };
        assert!(replaced_identity.is_some());
        assert_eq!(
            fs::read(workdir.path().join("nested").join("dir").join("leaf.txt"))
                .expect("read replaced leaf"),
            b"three"
        );

        // A concurrent edit makes the expectation stale: replacement must return
        // ConcurrentConflict and preserve the user's bytes untouched.
        fs::write(
            workdir.path().join("nested").join("dir").join("leaf.txt"),
            b"user-edited",
        )
        .expect("simulate concurrent edit");
        let stale_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"three"),
            len: 5,
            applied_identity: replaced_identity,
        };
        let conflict = root
            .exchange_write_file_conditional(
                Path::new("nested/dir/leaf.txt"),
                b"four",
                false,
                &stale_exp,
            )
            .expect("conditional replace detects concurrent edit");
        assert_eq!(
            conflict,
            ConditionalApplyWriteResult::ConcurrentConflict,
            "stale expectation must not overwrite user edit"
        );
        assert_eq!(
            fs::read(workdir.path().join("nested").join("dir").join("leaf.txt"))
                .expect("read preserved user edit"),
            b"user-edited"
        );

        // Test-only unconditional atomic writer replaces existing files.
        assert!(
            root.write_file_atomic(
                Path::new("unconditional.txt"),
                b"v1",
                false,
                &pre,
                &mut created,
            )
            .expect("write unconditional v1")
            .is_some()
        );
        assert!(
            root.write_file_atomic(
                Path::new("unconditional.txt"),
                b"v2",
                false,
                &pre,
                &mut created,
            )
            .expect("write unconditional v2")
            .is_some()
        );
        assert_eq!(
            fs::read(workdir.path().join("unconditional.txt")).expect("read unconditional"),
            b"v2"
        );

        // Unlink and prune empty ancestors work on `/`-separated internal paths.
        assert!(
            root.unlink_file(Path::new("nested/dir/leaf.txt"))
                .expect("unlink leaf")
        );
        assert!(
            !root
                .unlink_file(Path::new("nested/dir/leaf.txt"))
                .expect("unlink missing leaf")
        );
        root.prune_empty_ancestors(Path::new("nested/dir/leaf.txt"));
        assert!(!workdir.path().join("nested").join("dir").exists());
        assert!(!workdir.path().join("nested").exists());

        // remove_dir_if_empty removes only empty ordinary directories.
        fs::create_dir(workdir.path().join("empty_dir")).expect("mkdir empty_dir");
        assert!(
            root.remove_dir_if_empty(Path::new("empty_dir"))
                .expect("remove empty dir")
        );
        assert!(!workdir.path().join("empty_dir").exists());
        assert!(
            !root
                .remove_dir_if_empty(Path::new("empty_dir"))
                .expect("remove missing dir")
        );

        // No stray staging/quarantine entries remain in the worktree.
        for entry in fs::read_dir(workdir.path()).expect("read workdir") {
            let name = entry.expect("workdir entry").file_name();
            let text = name.to_string_lossy();
            assert!(
                !text.starts_with(".libra-cp"),
                "stray temp/quarantine entry left behind: {text}"
            );
        }

        drop(root);
        workdir.close().expect("cleanup workdir");
    }

    #[cfg(windows)]
    fn create_windows_directory_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .status()
            .expect("run mklink /J");
        assert!(status.success(), "mklink /J failed: {status}");
    }

    #[cfg(windows)]
    #[test]
    fn pinned_worktree_root_windows_rejects_junction_root_and_ancestor() {
        // 1. A junction used as the worktree root is rejected.
        let root_parent = tempfile::tempdir().expect("root parent");
        let target = root_parent.path().join("target");
        fs::create_dir(&target).expect("mkdir target");
        let junction_root = root_parent.path().join("junction-root");
        create_windows_directory_junction(&junction_root, &target);
        let err = PinnedWorktreeRoot::open(&junction_root)
            .err()
            .expect("junction root must be rejected");
        assert!(
            matches!(err, CherryPickSingleError::SaveFailed(ref msg) if !msg.is_empty()),
            "unexpected junction-root error: {err:?}"
        );
        fs::remove_dir(&junction_root).expect("remove junction root");
        root_parent.close().expect("cleanup root parent");

        // 2. A junction at an intermediate parent component must fail closed
        //    without traversing or mutating anything outside the worktree.
        let workdir = tempfile::tempdir().expect("workdir");
        let outside = tempfile::tempdir().expect("outside");
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, b"outside-original").expect("write outside");
        let junction = workdir.path().join("escape");
        create_windows_directory_junction(&junction, outside.path());

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let pre = HashSet::new();
        let mut created = Vec::new();
        let err = root
            .write_file_atomic_noreplace(
                Path::new("escape/secret.txt"),
                b"pwned",
                false,
                &pre,
                &mut created,
            )
            .expect_err("write through junction ancestor must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&outside_file).expect("outside intact after write attempt"),
            b"outside-original"
        );
        let err = root
            .unlink_file(Path::new("escape/secret.txt"))
            .expect_err("unlink through junction ancestor must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&outside_file).expect("outside intact after unlink attempt"),
            b"outside-original"
        );

        drop(root);
        fs::remove_dir(&junction).expect("remove junction");
        workdir.close().expect("cleanup workdir");
        outside.close().expect("cleanup outside");
    }

    #[cfg(windows)]
    #[test]
    fn pinned_worktree_root_windows_symlink_roundtrip_when_privileged() {
        let workdir = tempfile::tempdir().expect("workdir");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let pre = HashSet::new();
        let mut created = Vec::new();
        match root.write_symlink_atomic(Path::new("link"), b"target.txt", &pre, &mut created) {
            Ok(Some(_)) => {
                assert!(matches!(
                    root.inspect_nofollow(Path::new("link"))
                        .expect("inspect symlink"),
                    PinnedEntryKind::Symlink
                ));
                assert_eq!(
                    root.readlink_nofollow(Path::new("link"))
                        .expect("readlink symlink"),
                    PathBuf::from("target.txt")
                );
                assert!(root.unlink_file(Path::new("link")).expect("unlink symlink"));
            }
            Ok(None) => {}
            Err(err)
                if err.kind() == io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(1314) =>
            {
                // Creating symlinks needs Developer Mode or
                // SeCreateSymbolicLinkPrivilege; skip when unavailable.
            }
            Err(err) => panic!("unexpected symlink creation error: {err}"),
        }
        drop(root);
        workdir.close().expect("cleanup workdir");
    }

    #[cfg(windows)]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn cherry_pick_windows_subdirectory_add_modify_delete_end_to_end() {
        use crate::{
            command::{
                add::{AddArgs, execute_safe as add_safe},
                commit::{CommitArgs, execute_safe as commit_safe},
                switch::{SwitchArgs, execute_safe as switch_safe},
            },
            internal::head::Head,
            utils::{
                output::OutputConfig,
                test::{ChangeDirGuard, setup_with_new_libra_in},
            },
        };

        let repo = tempfile::tempdir().expect("repo");
        setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        let output = OutputConfig::default();

        let sub = repo.path().join("sub");
        fs::create_dir(&sub).expect("mkdir sub");
        fs::write(sub.join("base.txt"), b"base\n").expect("write base");
        add_safe(
            AddArgs {
                pathspec: vec!["sub/base.txt".to_string()],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("add base");
        commit_safe(
            CommitArgs {
                message: Some("base commit".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("commit base");

        let switch_args = |branch: Option<&str>, create: Option<&str>| SwitchArgs {
            branch: branch.map(str::to_string),
            create: create.map(str::to_string),
            force_create: None,
            orphan: None,
            detach: false,
            track: None,
            no_track: false,
            force: false,
            ignore_other_worktrees: false,
            guess: false,
            no_guess: false,
            no_progress: false,
        };

        switch_safe(switch_args(None, Some("topic")), &output)
            .await
            .expect("switch -c topic");

        fs::write(sub.join("added.txt"), b"added\n").expect("write added");
        add_safe(
            AddArgs {
                pathspec: vec!["sub/added.txt".to_string()],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("add added");
        commit_safe(
            CommitArgs {
                message: Some("add sub/added.txt".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("commit add");
        let add_oid = Head::current_commit()
            .await
            .expect("add commit oid")
            .to_string();

        fs::write(sub.join("base.txt"), b"modified\n").expect("modify base");
        add_safe(
            AddArgs {
                pathspec: vec!["sub/base.txt".to_string()],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("add modify");
        commit_safe(
            CommitArgs {
                message: Some("modify sub/base.txt".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("commit modify");
        let modify_oid = Head::current_commit()
            .await
            .expect("modify commit oid")
            .to_string();

        fs::remove_file(sub.join("base.txt")).expect("remove base");
        fs::remove_file(sub.join("added.txt")).expect("remove added");
        add_safe(
            AddArgs {
                all: true,
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("stage deletions");
        commit_safe(
            CommitArgs {
                message: Some("delete sub files".to_string()),
                no_verify: true,
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("commit delete");
        let delete_oid = Head::current_commit()
            .await
            .expect("delete commit oid")
            .to_string();

        switch_safe(switch_args(Some("main"), None), &output)
            .await
            .expect("switch main");

        execute_safe(
            CherryPickArgs {
                commits: vec![add_oid],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("cherry-pick add");
        assert_eq!(
            fs::read(sub.join("added.txt")).expect("read added after pick"),
            b"added\n"
        );
        assert_eq!(
            fs::read(sub.join("base.txt")).expect("read base after add pick"),
            b"base\n"
        );

        execute_safe(
            CherryPickArgs {
                commits: vec![modify_oid],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("cherry-pick modify");
        assert_eq!(
            fs::read(sub.join("base.txt")).expect("read modified base"),
            b"modified\n"
        );

        execute_safe(
            CherryPickArgs {
                commits: vec![delete_oid],
                ..Default::default()
            },
            &output,
        )
        .await
        .expect("cherry-pick delete");
        assert!(!sub.join("base.txt").exists());
        assert!(!sub.join("added.txt").exists());
        assert!(
            !sub.exists(),
            "empty subdirectory must be pruned after the deleting pick"
        );

        drop(_guard);
        crate::utils::beneath::clear_cached_root();
    }

    #[test]
    fn create_tree_from_index_rejects_unsafe_index_paths() {
        for bad in ["../evil.txt", ".libra/evil", ".git/HEAD", "/abs/file"] {
            let mut idx = Index::new();
            let entry = IndexEntry::new_from_blob(
                bad.to_string(),
                ObjectHash::zero_str(git_internal::hash::HashKind::Sha1)
                    .parse()
                    .expect("zero hash"),
                0,
            );
            idx.add(entry);
            let err = create_tree_from_index(&idx)
                .expect_err("create_tree_from_index must reject unsafe index paths");
            assert!(
                matches!(err, CherryPickSingleError::UnsafePath(_)),
                "expected UnsafePath for '{bad}', got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_index_or_empty_rejects_symlink_index() {
        let dir = tempfile::tempdir().expect("dir");
        let outside = tempfile::tempdir().expect("outside");
        let real_index = outside.path().join("real.index");
        let empty = Index::new();
        empty.save(&real_index).expect("save valid external index");

        let link_index = dir.path().join("index");
        std::os::unix::fs::symlink(&real_index, &link_index).expect("symlink index");

        let err = load_index_or_empty(&link_index)
            .err()
            .expect("symlink index must fail closed");
        assert!(
            err.contains("symbolic-link"),
            "expected symbolic-link diagnostic, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_worktree_root_refuses_symlink_ancestor_writes_and_unlinks() {
        let workdir = tempfile::tempdir().expect("workdir");
        let outside = tempfile::tempdir().expect("outside");
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, b"outside-original").expect("write outside");
        std::os::unix::fs::symlink(outside.path(), workdir.path().join("escape"))
            .expect("symlink escape");

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let pre = HashSet::new();
        let mut created = Vec::new();

        assert!(
            root.write_file_atomic(
                Path::new("escape/secret.txt"),
                b"pwned",
                false,
                &pre,
                &mut created
            )
            .is_err(),
            "write through symlink ancestor must fail"
        );
        assert!(
            root.unlink_file(Path::new("escape/secret.txt")).is_err(),
            "unlink through symlink ancestor must fail"
        );
        assert!(
            root.write_symlink_atomic(Path::new("escape/newlink"), b"target", &pre, &mut created)
                .is_err(),
            "symlink creation through symlink ancestor must fail"
        );
        assert_eq!(
            fs::read(&outside_file).expect("outside intact"),
            b"outside-original"
        );
        assert!(!outside.path().join("newlink").exists());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_rollback_preserves_concurrent_user_edits_and_reverts_untouched_writes() {
        let workdir = tempfile::tempdir().expect("workdir");
        let spill_parent = tempfile::tempdir().expect("spill parent");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");

        // Pre-operation files:
        // - existing_edited.txt: overwritten by cherry-pick, then edited concurrently by user
        // - existing_untouched.txt: overwritten by cherry-pick, untouched by user -> must revert
        // - removed_recreated.txt: removed by cherry-pick, then concurrently recreated by user
        // - removed_untouched.txt: removed by cherry-pick, stays missing -> must restore
        // - new_dir/added_edited.txt: created by cherry-pick, then edited by user -> must stay (+ dir!)
        // - new_dir/added_untouched.txt: created by cherry-pick, untouched -> must unlink
        // - untouched_dir/added_clean.txt: created in new dir, untouched -> both file & dir removed
        fs::write(workdir.path().join("existing_edited.txt"), b"orig-edited")
            .expect("write existing_edited");
        fs::write(
            workdir.path().join("existing_untouched.txt"),
            b"orig-untouched",
        )
        .expect("write existing_untouched");
        fs::write(
            workdir.path().join("removed_recreated.txt"),
            b"orig-removed-recreated",
        )
        .expect("write removed_recreated");
        fs::write(
            workdir.path().join("removed_untouched.txt"),
            b"orig-removed-untouched",
        )
        .expect("write removed_untouched");

        let affected: BTreeSet<PathBuf> = [
            "existing_edited.txt",
            "existing_untouched.txt",
            "removed_recreated.txt",
            "removed_untouched.txt",
            "new_dir/added_edited.txt",
            "new_dir/added_untouched.txt",
            "untouched_dir/added_clean.txt",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();

        let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &affected,
            spill_parent.path(),
        )
        .expect("capture snapshot");

        let mut created_dirs = Vec::new();
        let mut applied = HashMap::new();

        // Simulate cherry-pick mutations.
        for (rel, bytes) in [
            ("existing_edited.txt", b"cp-existing-edited".as_slice()),
            (
                "existing_untouched.txt",
                b"cp-existing-untouched".as_slice(),
            ),
            ("new_dir/added_edited.txt", b"cp-added-edited".as_slice()),
            (
                "new_dir/added_untouched.txt",
                b"cp-added-untouched".as_slice(),
            ),
            ("untouched_dir/added_clean.txt", b"cp-clean".as_slice()),
        ] {
            let applied_identity = root
                .write_file_atomic(
                    Path::new(rel),
                    bytes,
                    false,
                    &snapshot.preexisting_dirs,
                    &mut created_dirs,
                )
                .expect("apply write");
            applied.insert(
                PathBuf::from(rel),
                AppliedPathExpectation::RegularFile {
                    sha256: hash_bytes_sha256(bytes),
                    len: bytes.len() as u64,
                    applied_identity,
                },
            );
        }
        for rel in ["removed_recreated.txt", "removed_untouched.txt"] {
            assert!(root.unlink_file(Path::new(rel)).expect("unlink"));
            applied.insert(PathBuf::from(rel), AppliedPathExpectation::Removed);
        }

        // Simulate concurrent user edits between worktree apply and ref failure.
        fs::write(
            workdir.path().join("existing_edited.txt"),
            b"user-kept-existing",
        )
        .expect("concurrent edit existing");
        fs::write(
            workdir.path().join("new_dir/added_edited.txt"),
            b"user-kept-added",
        )
        .expect("concurrent edit added");
        fs::write(
            workdir.path().join("removed_recreated.txt"),
            b"user-recreated-file",
        )
        .expect("concurrent recreate removed");

        let outcome = snapshot.restore(&root, &created_dirs, &applied);
        assert!(
            outcome.errors.is_empty(),
            "no hard rollback errors expected: {:?}",
            outcome.errors
        );
        assert_eq!(
            outcome.warnings.len(),
            3,
            "expected warnings for all 3 preserved concurrent edits: {:?}",
            outcome.warnings
        );

        // Concurrent edits MUST be preserved intact.
        assert_eq!(
            fs::read(workdir.path().join("existing_edited.txt")).expect("read existing_edited"),
            b"user-kept-existing"
        );
        assert_eq!(
            fs::read(workdir.path().join("new_dir/added_edited.txt")).expect("read added_edited"),
            b"user-kept-added"
        );
        assert!(
            workdir.path().join("new_dir").is_dir(),
            "parent dir of preserved concurrent edit must NOT be removed"
        );
        assert_eq!(
            fs::read(workdir.path().join("removed_recreated.txt")).expect("read removed_recreated"),
            b"user-recreated-file"
        );

        // Untouched cherry-pick writes MUST be cleanly rolled back.
        assert_eq!(
            fs::read(workdir.path().join("existing_untouched.txt"))
                .expect("read existing_untouched"),
            b"orig-untouched"
        );
        assert_eq!(
            fs::read(workdir.path().join("removed_untouched.txt")).expect("read removed_untouched"),
            b"orig-removed-untouched"
        );
        assert!(
            !workdir.path().join("new_dir/added_untouched.txt").exists(),
            "untouched added file inside shared dir must still be unlinked"
        );
        assert!(
            !workdir.path().join("untouched_dir").exists(),
            "untouched newly-created dir and file must still be cleaned up"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_index_and_worktree_rolls_back_index_on_post_replace_epoch_obstacle() {
        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");

        let mut current_index = Index::new();
        current_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        crate::utils::index_tx::publish(&current_index, &index_file)
            .expect("publish initial index");
        let pre_hash =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash initial index")
                .expect("initial index exists");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        new_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));

        // Turn `<index>.index-tx-epoch` into a directory obstacle so `index_tx`
        // atomically replaces `.libra/index` with `new_index` and THEN fails
        // writing the epoch file (post-replace error!).
        let epoch_obstacle = crate::utils::index_tx::epoch_path(&index_file);
        if epoch_obstacle.exists() {
            fs::remove_file(&epoch_obstacle).expect("remove old epoch file");
        }
        fs::create_dir(&epoch_obstacle).expect("create epoch obstacle directory");

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let delta = CherryPickWorktreeDelta::default();
        let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir.path(),
        )
        .expect("capture snapshot");

        let err = apply_index_and_worktree_with_snapshot(
            &root,
            &current_index,
            Some(pre_hash),
            &new_index,
            &index_file,
            &delta,
            &[],
            snapshot,
        )
        .err()
        .expect("post-replace epoch obstacle must fail publish");
        assert!(
            matches!(err, CherryPickSingleError::SaveFailed(ref msg) if msg.contains("failed to save index")),
            "unexpected error: {err:?}"
        );

        let after_hash =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash rolled-back index")
                .expect("index still exists");
        assert_eq!(
            after_hash, pre_hash,
            "post-replace publish failure must roll back .libra/index to current_index"
        );
        let loaded = load_index_or_empty(&index_file).expect("load restored index");
        assert!(loaded.get("base.txt", 0).is_some());
        assert!(
            loaded.get("picked.txt", 0).is_none(),
            "candidate entry must not remain in index after post-replace rollback"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_guard_preserves_concurrent_index_update_instead_of_clobbering() {
        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");
        let hash_c: ObjectHash = "3".repeat(40).parse().expect("hash_c");

        let mut initial_index = Index::new();
        initial_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        crate::utils::index_tx::publish(&initial_index, &index_file)
            .expect("publish initial index");
        let (current_index, loaded_sha256) =
            load_index_with_baseline_sha256(&index_file).expect("load initial index with sha256");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        new_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let mut delta = CherryPickWorktreeDelta::default();
        delta.affected_paths.insert(PathBuf::from("conflict.txt"));
        let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir.path(),
        )
        .expect("capture snapshot");

        let rendered = vec![RenderedConflictFile {
            path: PathBuf::from("conflict.txt"),
            content: b"conflict-bytes".to_vec(),
            executable: false,
        }];
        let guard = apply_index_and_worktree_with_snapshot(
            &root,
            &current_index,
            loaded_sha256,
            &new_index,
            &index_file,
            &delta,
            &rendered,
            snapshot,
        )
        .expect("apply index and worktree");
        assert!(workdir.path().join("conflict.txt").is_file());

        // Simulate a concurrent `libra add` publishing another index before ref failure.
        let mut concurrent_index = Index::new();
        concurrent_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        concurrent_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));
        concurrent_index.add(IndexEntry::new_from_blob(
            "concurrent_staged.txt".to_string(),
            hash_c,
            10,
        ));
        crate::utils::index_tx::publish(&concurrent_index, &index_file)
            .expect("concurrent index publish");
        let concurrent_hash =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash concurrent index")
                .expect("concurrent index exists");

        let err = guard.rollback(CherryPickSingleError::SaveFailed(
            "simulated ref update failure".to_string(),
        ));
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("preserved concurrent index modification")
            ),
            "rollback error must report preserved concurrent index update: {err:?}"
        );

        // Concurrent index MUST remain intact, while untouched worktree write MUST still roll back.
        let after_hash =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash index after rollback")
                .expect("index exists");
        assert_eq!(
            after_hash, concurrent_hash,
            "concurrent index update must be preserved instead of overwritten"
        );
        let loaded = load_index_or_empty(&index_file).expect("load index");
        assert!(
            loaded.get("concurrent_staged.txt", 0).is_some(),
            "concurrently staged entry must survive rollback"
        );
        assert!(
            !workdir.path().join("conflict.txt").exists(),
            "untouched cherry-pick worktree write must still be rolled back"
        );
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn redb_head_advance_cas_batch_aborts_when_head_switches_without_mutating_old_branch() {
        use crate::{
            internal::db::schema::DatabaseRole,
            storage::{
                GitStore, RedbConfigStore, RedbGitStore, RefBatchCasOutcome, RefKey, RefTarget,
            },
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let git_store = RedbGitStore::create(dir.path().join("git.redb")).expect("create git.redb");
        let cfg_store =
            RedbConfigStore::create(dir.path().join("config.redb"), DatabaseRole::Repository)
                .expect("create config.redb");

        let old_oid: ObjectHash = "1".repeat(40).parse().expect("old_oid");
        let new_oid: ObjectHash = "2".repeat(40).parse().expect("new_oid");

        // Seed `main` and `other` at `old_oid`, with main worktree `LocalHead` on `main`.
        git_store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(old_oid.to_string())),
                &[],
            )
            .await
            .expect("seed main");
        git_store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "other".to_string(),
                },
                None,
                Some(&RefTarget::Direct(old_oid.to_string())),
                &[],
            )
            .await
            .expect("seed other");
        git_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                None,
                Some(&RefTarget::Symbolic("main".to_string())),
                &[],
            )
            .await
            .expect("seed HEAD -> main");

        let context = ReflogContext {
            old_oid: old_oid.to_string(),
            new_oid: new_oid.to_string(),
            action: ReflogAction::CherryPick {
                source_message: "picked commit".to_string(),
            },
        };
        let cas_ops = build_redb_head_advance_cas_ops(
            &cfg_store,
            &Head::Branch("main".to_string()),
            Some(&old_oid),
            &new_oid.to_string(),
            &context,
        )
        .await
        .expect("build atomic Redb CAS ops");
        assert_eq!(
            cas_ops.len(),
            2,
            "attached branch advance must fence LocalHead + LocalBranch"
        );

        // Concurrently switch LocalHead to `other` while keeping `main`'s tip at `old_oid`!
        git_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                Some(&RefTarget::Symbolic("main".to_string())),
                Some(&RefTarget::Symbolic("other".to_string())),
                &[],
            )
            .await
            .expect("concurrent HEAD switch to other");

        let outcome = git_store
            .update_refs_cas_batch_atomic(&cas_ops)
            .await
            .expect("execute atomic CAS batch");
        assert_eq!(
            outcome,
            RefBatchCasOutcome::CasConflict {
                index: 0,
                actual: Some(RefTarget::Symbolic("other".to_string())),
            },
            "atomic batch CAS must abort at op 0 (LocalHead fence) after concurrent HEAD switch"
        );
        assert_eq!(
            git_store
                .get_ref(&RefKey::LocalBranch {
                    name: "main".to_string(),
                })
                .await
                .expect("read main"),
            Some(RefTarget::Direct(old_oid.to_string())),
            "old branch `main` must NOT be mutated after HEAD switched to `other`"
        );
        assert_eq!(
            git_store
                .get_ref(&RefKey::LocalBranch {
                    name: "other".to_string(),
                })
                .await
                .expect("read other"),
            Some(RefTarget::Direct(old_oid.to_string())),
            "new branch `other` must remain untouched"
        );
        assert!(
            git_store
                .list_reflog("refs/heads/main", None, None)
                .await
                .expect("list main reflog")
                .is_empty(),
            "aborted atomic batch must append zero branch reflog entries"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_index_and_worktree_refuses_concurrent_index_modification_before_lock() {
        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");
        let hash_c: ObjectHash = "3".repeat(40).parse().expect("hash_c");

        // Sub-case A: index existed when loaded, then a concurrent writer staged
        // another file before `apply_index_and_worktree_with_snapshot` acquired `IndexTxLock`.
        let mut initial = Index::new();
        initial.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        crate::utils::index_tx::publish(&initial, &index_file).expect("publish initial index");

        let (current_index, loaded_sha256) =
            load_index_with_baseline_sha256(&index_file).expect("load baseline index");
        assert!(loaded_sha256.is_some());

        // Concurrent writer updates `.libra/index` after cherry-pick loaded it!
        let mut concurrent = Index::new();
        concurrent.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        concurrent.add(IndexEntry::new_from_blob(
            "newer_staged.txt".to_string(),
            hash_c,
            8,
        ));
        crate::utils::index_tx::publish(&concurrent, &index_file)
            .expect("publish concurrent newer index");
        let concurrent_sha256 =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash concurrent index")
                .expect("concurrent index exists");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        new_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let mut delta = CherryPickWorktreeDelta::default();
        delta.affected_paths.insert(PathBuf::from("conflict.txt"));
        let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir.path(),
        )
        .expect("capture snapshot");
        let rendered = vec![RenderedConflictFile {
            path: PathBuf::from("conflict.txt"),
            content: b"should-never-be-written".to_vec(),
            executable: false,
        }];

        let err = apply_index_and_worktree_with_snapshot(
            &root,
            &current_index,
            loaded_sha256,
            &new_index,
            &index_file,
            &delta,
            &rendered,
            snapshot,
        )
        .err()
        .expect("stale index publish must fail closed");
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("index changed concurrently before cherry-pick could publish")
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash index after refusal"),
            Some(concurrent_sha256),
            "newer concurrent index must NOT be overwritten"
        );
        assert!(
            !workdir.path().join("conflict.txt").exists(),
            "worktree must NOT be mutated when index baseline check fails"
        );

        // Sub-case B: index was ABSENT when loaded (`None`), then concurrently created before lock.
        let meta_dir_absent = tempfile::tempdir().expect("meta_dir_absent");
        let absent_index_file = meta_dir_absent.path().join("index");
        let (empty_index, absent_sha256) =
            load_index_with_baseline_sha256(&absent_index_file).expect("load absent index");
        assert_eq!(absent_sha256, None);

        crate::utils::index_tx::publish(&concurrent, &absent_index_file)
            .expect("concurrent writer creates index");
        let created_sha256 = hash_file_nofollow_bounded(
            &absent_index_file,
            crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
        )
        .expect("hash created index")
        .expect("created index exists");

        let snapshot_b = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir_absent.path(),
        )
        .expect("capture snapshot_b");
        let err_b = apply_index_and_worktree_with_snapshot(
            &root,
            &empty_index,
            absent_sha256,
            &new_index,
            &absent_index_file,
            &delta,
            &rendered,
            snapshot_b,
        )
        .err()
        .expect("concurrent index creation after absent load must fail closed");
        assert!(
            matches!(
                err_b,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("index changed concurrently before cherry-pick could publish")
            ),
            "unexpected error: {err_b:?}"
        );
        assert_eq!(
            hash_file_nofollow_bounded(
                &absent_index_file,
                crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
            )
            .expect("hash created index after refusal"),
            Some(created_sha256),
            "concurrently created index must NOT be overwritten"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kernel_atomic_rollback_preserves_concurrent_creations_edits_and_inode_replacements() {
        let workdir = tempfile::tempdir().expect("workdir");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let preexisting = HashSet::new();
        let mut created_dirs = Vec::new();

        // 1. Restoring a `Removed` regular file / symlink fails atomically with
        //    `PreservedConcurrent` (`EEXIST`) when a concurrent entry exists, and
        //    restores cleanly when absent.
        fs::write(workdir.path().join("removed_race.txt"), b"concurrent-new")
            .expect("write concurrent removed_race");
        let mut orig_cursor = io::Cursor::new(b"original-backup".as_slice());
        let res_exists = root
            .restore_removed_file_atomic_noreplace(
                Path::new("removed_race.txt"),
                &mut orig_cursor,
                false,
                Some(0o644),
                &preexisting,
                &mut created_dirs,
            )
            .expect("atomic noreplace restore");
        assert_eq!(res_exists, AtomicRollbackResult::PreservedConcurrent);
        assert_eq!(
            fs::read(workdir.path().join("removed_race.txt")).expect("read removed_race"),
            b"concurrent-new",
            "EEXIST must preserve concurrent file untouched"
        );

        let mut orig_clean = io::Cursor::new(b"restored-clean".as_slice());
        let res_clean = root
            .restore_removed_file_atomic_noreplace(
                Path::new("removed_clean.txt"),
                &mut orig_clean,
                false,
                Some(0o644),
                &preexisting,
                &mut created_dirs,
            )
            .expect("atomic noreplace restore clean");
        assert_eq!(res_clean, AtomicRollbackResult::Reverted);
        assert_eq!(
            fs::read(workdir.path().join("removed_clean.txt")).expect("read removed_clean"),
            b"restored-clean"
        );

        fs::write(workdir.path().join("removed_link_race"), b"concurrent-file")
            .expect("write concurrent at symlink path");
        let sym_exists = root
            .restore_removed_symlink_atomic_noreplace(
                Path::new("removed_link_race"),
                b"orig-target",
                &preexisting,
                &mut created_dirs,
            )
            .expect("atomic symlinkat restore");
        assert_eq!(sym_exists, AtomicRollbackResult::PreservedConcurrent);
        assert_eq!(
            fs::read(workdir.path().join("removed_link_race")).expect("read concurrent file"),
            b"concurrent-file"
        );

        // 2. Conditional `RENAME_EXCHANGE` rollback on a written regular file:
        //    (a) untouched write -> reverted to backup
        let untouched_id = root
            .write_file_atomic(
                Path::new("exchange_ok.txt"),
                b"cp-written",
                false,
                &preexisting,
                &mut created_dirs,
            )
            .expect("write exchange_ok");
        let untouched_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"cp-written"),
            len: 10,
            applied_identity: untouched_id,
        };
        let mut backup_ok = io::Cursor::new(b"orig-ok".as_slice());
        assert_eq!(
            root.exchange_restore_file_conditional(
                Path::new("exchange_ok.txt"),
                &mut backup_ok,
                false,
                Some(0o644),
                &untouched_exp,
            )
            .expect("exchange restore untouched"),
            AtomicRollbackResult::Reverted
        );
        assert_eq!(
            fs::read(workdir.path().join("exchange_ok.txt")).expect("read exchange_ok"),
            b"orig-ok"
        );

        //    (b) concurrent content edit -> swapped back intact!
        let edited_id = root
            .write_file_atomic(
                Path::new("exchange_edited.txt"),
                b"cp-written",
                false,
                &preexisting,
                &mut created_dirs,
            )
            .expect("write exchange_edited");
        let edited_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"cp-written"),
            len: 10,
            applied_identity: edited_id,
        };
        fs::write(
            workdir.path().join("exchange_edited.txt"),
            b"user-race-edit",
        )
        .expect("concurrent edit");
        let mut backup_ed = io::Cursor::new(b"orig-edited".as_slice());
        assert_eq!(
            root.exchange_restore_file_conditional(
                Path::new("exchange_edited.txt"),
                &mut backup_ed,
                false,
                Some(0o644),
                &edited_exp,
            )
            .expect("exchange restore detects concurrent edit"),
            AtomicRollbackResult::PreservedConcurrent
        );
        assert_eq!(
            fs::read(workdir.path().join("exchange_edited.txt")).expect("read preserved edit"),
            b"user-race-edit",
            "RENAME_EXCHANGE swap-back must preserve concurrent content edit"
        );

        //    (c) concurrent atomic replacement with a NEW inode (even with identical bytes!) -> swapped back intact!
        let replaced_id = root
            .write_file_atomic(
                Path::new("exchange_ino.txt"),
                b"cp-same-bytes",
                false,
                &preexisting,
                &mut created_dirs,
            )
            .expect("write exchange_ino");
        let replaced_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"cp-same-bytes"),
            len: 13,
            applied_identity: replaced_id,
        };
        let replacement_tmp = workdir.path().join("user_new_inode.tmp");
        fs::write(&replacement_tmp, b"cp-same-bytes").expect("write replacement tmp");
        fs::rename(&replacement_tmp, workdir.path().join("exchange_ino.txt"))
            .expect("atomically replace with new inode");
        let new_ino_meta =
            fs::symlink_metadata(workdir.path().join("exchange_ino.txt")).expect("stat new inode");
        let mut backup_ino = io::Cursor::new(b"orig-ino".as_slice());
        assert_eq!(
            root.exchange_restore_file_conditional(
                Path::new("exchange_ino.txt"),
                &mut backup_ino,
                false,
                Some(0o644),
                &replaced_exp,
            )
            .expect("exchange restore detects new inode"),
            AtomicRollbackResult::PreservedConcurrent
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::symlink_metadata(workdir.path().join("exchange_ino.txt"))
                .expect("stat after swap-back")
                .ino(),
            new_ino_meta.ino(),
            "concurrent inode replacement must be preserved even when content bytes match"
        );

        // 3. Quarantine-rename unlink for originally-missing file:
        //    (a) untouched write -> cleanly removed
        let added_ok_id = root
            .write_file_atomic(
                Path::new("quarantine_ok.txt"),
                b"cp-added",
                false,
                &preexisting,
                &mut created_dirs,
            )
            .expect("write quarantine_ok");
        let added_ok_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"cp-added"),
            len: 8,
            applied_identity: added_ok_id,
        };
        assert_eq!(
            root.quarantine_unlink_conditional(Path::new("quarantine_ok.txt"), &added_ok_exp)
                .expect("quarantine unlink untouched"),
            AtomicRollbackResult::Reverted
        );
        assert!(!workdir.path().join("quarantine_ok.txt").exists());

        //    (b) concurrent edit -> quarantined, detected, restored back to leaf with zero loss!
        let added_ed_id = root
            .write_file_atomic(
                Path::new("quarantine_edited.txt"),
                b"cp-added",
                false,
                &preexisting,
                &mut created_dirs,
            )
            .expect("write quarantine_edited");
        let added_ed_exp = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"cp-added"),
            len: 8,
            applied_identity: added_ed_id,
        };
        fs::write(
            workdir.path().join("quarantine_edited.txt"),
            b"user-edited-added",
        )
        .expect("concurrent edit added file");
        assert_eq!(
            root.quarantine_unlink_conditional(Path::new("quarantine_edited.txt"), &added_ed_exp)
                .expect("quarantine unlink preserves concurrent edit"),
            AtomicRollbackResult::PreservedConcurrent
        );
        assert_eq!(
            fs::read(workdir.path().join("quarantine_edited.txt")).expect("read restored added"),
            b"user-edited-added"
        );

        // Verify zero stray `.libra-cp-*` temp or quarantine files remain in workdir!
        for entry in fs::read_dir(workdir.path()).expect("read workdir") {
            let name = entry.expect("dir entry").file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with(".libra-cp"),
                "stray temp/quarantine entry left behind in workdir: {s}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rollback_removes_previously_absent_index_instead_of_writing_empty_file() {
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");
        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));

        // Sub-case A: WorktreeIndexRollbackGuard::rollback when index did not exist before apply.
        {
            let workdir = tempfile::tempdir().expect("workdir");
            let meta_dir = tempfile::tempdir().expect("meta_dir");
            let index_file = meta_dir.path().join("index");
            assert!(!index_file.exists(), "index must start absent");

            let (current_index, loaded_sha256) =
                load_index_with_baseline_sha256(&index_file).expect("load absent index");
            assert_eq!(loaded_sha256, None);

            let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
            let mut delta = CherryPickWorktreeDelta::default();
            delta.affected_paths.insert(PathBuf::from("conflict.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture snapshot");
            let rendered = vec![RenderedConflictFile {
                path: PathBuf::from("conflict.txt"),
                content: b"temp-conflict".to_vec(),
                executable: false,
            }];

            let guard = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &rendered,
                snapshot,
            )
            .expect("apply over absent index");
            assert!(index_file.exists(), "index should exist after publish");
            assert!(workdir.path().join("conflict.txt").exists());

            let _ = guard.rollback(CherryPickSingleError::SaveFailed(
                "simulated ref update failure".to_string(),
            ));
            assert!(
                !index_file.exists(),
                "rollback must remove previously-absent index completely instead of writing an empty index file"
            );
            assert!(
                !workdir.path().join("conflict.txt").exists(),
                "worktree write must also be rolled back"
            );
        }

        // Sub-case B: post-replace publish error (epoch obstacle dir) when index did not exist before.
        {
            let workdir = tempfile::tempdir().expect("workdir");
            let meta_dir = tempfile::tempdir().expect("meta_dir");
            let index_file = meta_dir.path().join("index");
            assert!(!index_file.exists(), "index must start absent");

            let epoch_obstacle = crate::utils::index_tx::epoch_path(&index_file);
            fs::create_dir(&epoch_obstacle).expect("create epoch obstacle dir");

            let (current_index, loaded_sha256) =
                load_index_with_baseline_sha256(&index_file).expect("load absent index");
            assert_eq!(loaded_sha256, None);

            let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
            let delta = CherryPickWorktreeDelta::default();
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture snapshot");

            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &[],
                snapshot,
            )
            .err()
            .expect("post-replace epoch obstacle must fail publish");
            assert!(
                matches!(err, CherryPickSingleError::SaveFailed(ref msg) if msg.contains("failed to save index")),
                "unexpected error: {err:?}"
            );
            assert!(
                !index_file.exists(),
                "post-replace publish error rollback must remove previously-absent index completely"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_index_lock_blocks_publish_and_rollback_without_mutating_index() {
        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");
        let git_lock_path = crate::utils::index_tx::git_lock_path(&index_file);

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");

        let mut initial = Index::new();
        initial.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        crate::utils::index_tx::publish(&initial, &index_file).expect("publish initial index");
        let (current_index, loaded_sha256) =
            load_index_with_baseline_sha256(&index_file).expect("load baseline index");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob("base.txt".to_string(), hash_a, 4));
        new_index.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_b,
            6,
        ));

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");
        let mut delta = CherryPickWorktreeDelta::default();
        delta.affected_paths.insert(PathBuf::from("conflict.txt"));
        let rendered = vec![RenderedConflictFile {
            path: PathBuf::from("conflict.txt"),
            content: b"conflict-data".to_vec(),
            executable: false,
        }];

        // Pre-existing `.libra/index.lock` simulates a concurrent `git` writer.
        fs::write(&git_lock_path, b"concurrent-git-lock").expect("create index.lock");
        let snapshot_blocked = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir.path(),
        )
        .expect("capture snapshot");
        let err = apply_index_and_worktree_with_snapshot(
            &root,
            &current_index,
            loaded_sha256,
            &new_index,
            &index_file,
            &delta,
            &rendered,
            snapshot_blocked,
        )
        .err()
        .expect("pre-existing index.lock must block index publication");
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("Unable to create") && msg.contains("File exists")
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash index after refusal"),
            loaded_sha256,
            "index must remain completely untouched while index.lock is held"
        );
        assert!(
            !workdir.path().join("conflict.txt").exists(),
            "worktree must remain untouched when index.lock blocks publish"
        );
        assert_eq!(
            fs::read(&git_lock_path).expect("pre-existing index.lock must survive"),
            b"concurrent-git-lock",
            "cherry-pick must never delete another process's index.lock"
        );

        // Once the external lock is released, publish succeeds and cleans up its own index.lock.
        fs::remove_file(&git_lock_path).expect("remove external index.lock");
        let snapshot_ok = CherryPickWorktreeSnapshot::capture_with_spill_parent(
            &root,
            &delta.affected_paths,
            meta_dir.path(),
        )
        .expect("capture snapshot ok");
        let guard = apply_index_and_worktree_with_snapshot(
            &root,
            &current_index,
            loaded_sha256,
            &new_index,
            &index_file,
            &delta,
            &rendered,
            snapshot_ok,
        )
        .expect("publish succeeds once index.lock is gone");
        assert!(
            !git_lock_path.exists(),
            "cherry-pick must unlink index.lock immediately after publish verification"
        );
        let published_hash =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash published index");

        // If another `git` process acquires index.lock before rollback, rollback refuses to
        // clobber `.libra/index` and leaves the external index.lock intact.
        fs::write(&git_lock_path, b"git-lock-during-rollback").expect("create rollback index.lock");
        let rb_err = guard.rollback(CherryPickSingleError::SaveFailed(
            "simulated ref failure".to_string(),
        ));
        assert!(
            matches!(
                rb_err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("failed to lock git index") && msg.contains("File exists")
            ),
            "rollback must report git index.lock contention: {rb_err:?}"
        );
        assert_eq!(
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash index after blocked rollback"),
            published_hash,
            "index must not be mutated during rollback while external index.lock exists"
        );
        assert_eq!(
            fs::read(&git_lock_path).expect("rollback external index.lock preserved"),
            b"git-lock-during-rollback"
        );
    }

    #[test]
    fn verify_published_index_hash_rejects_missing_mismatch_and_errors() {
        let expected = hash_bytes_sha256(b"candidate-index");
        let different = hash_bytes_sha256(b"different-index");

        assert_eq!(
            verify_published_index_hash(Ok(Some(expected)), expected),
            Ok(expected)
        );
        let missing_err = verify_published_index_hash(Ok(None), expected)
            .expect_err("Ok(None) must be rejected instead of silently succeeding");
        assert!(
            missing_err.contains("published index disappeared during post-publish verification"),
            "unexpected missing-index diagnostic: {missing_err}"
        );
        let mismatch_err = verify_published_index_hash(Ok(Some(different)), expected)
            .expect_err("hash mismatch must be rejected");
        assert!(
            mismatch_err.contains("published index changed unexpectedly"),
            "unexpected mismatch diagnostic: {mismatch_err}"
        );
        let io_err = verify_published_index_hash(Err("permission denied".to_string()), expected)
            .expect_err("I/O error must be rejected");
        assert!(
            io_err.contains("failed to verify published index: permission denied"),
            "unexpected I/O error diagnostic: {io_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn conditional_apply_preserves_concurrent_creation_and_tracked_edits() {
        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");

        let mut initial = Index::new();
        initial.add(IndexEntry::new_from_blob(
            "tracked.txt".to_string(),
            hash_a,
            4,
        ));
        initial.add(IndexEntry::new_from_blob(
            "to_remove.txt".to_string(),
            hash_a,
            8,
        ));
        crate::utils::index_tx::publish(&initial, &index_file).expect("publish initial index");
        let (current_index, loaded_sha256) =
            load_index_with_baseline_sha256(&index_file).expect("load baseline index");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob(
            "tracked.txt".to_string(),
            hash_b,
            9,
        ));

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");

        // Case 1: Path captured as `Missing` is concurrently created before apply -> EEXIST abort!
        {
            let mut delta = CherryPickWorktreeDelta::default();
            delta.affected_paths.insert(PathBuf::from("new_file.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture missing snapshot");

            fs::write(workdir.path().join("new_file.txt"), b"user-untracked-file")
                .expect("concurrently create new_file.txt");

            let rendered = vec![RenderedConflictFile {
                path: PathBuf::from("new_file.txt"),
                content: b"cherry-pick-should-not-overwrite".to_vec(),
                executable: false,
            }];
            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &rendered,
                snapshot,
            )
            .err()
            .expect("concurrent creation at Missing path must abort apply");
            assert!(
                matches!(
                    err,
                    CherryPickSingleError::SaveFailed(ref msg)
                        if msg.contains("refusing to overwrite concurrently created path 'new_file.txt'")
                ),
                "unexpected error: {err:?}"
            );
            assert_eq!(
                fs::read(workdir.path().join("new_file.txt")).expect("read preserved file"),
                b"user-untracked-file",
                "concurrently created file must remain 100% untouched"
            );
            assert_eq!(
                hash_file_nofollow_bounded(
                    &index_file,
                    crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                )
                .expect("hash rolled-back index"),
                loaded_sha256,
                "index must roll back cleanly after EEXIST abort"
            );
            fs::remove_file(workdir.path().join("new_file.txt")).expect("cleanup new_file");
        }

        // Case 2: Tracked file modified concurrently after snapshot -> RENAME_EXCHANGE swaps back!
        {
            fs::write(workdir.path().join("tracked.txt"), b"orig").expect("write tracked.txt");
            let mut delta = CherryPickWorktreeDelta::default();
            delta
                .affected_paths
                .insert(PathBuf::from("clean_first.txt"));
            delta.affected_paths.insert(PathBuf::from("tracked.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture tracked snapshot");

            // Concurrent edit after snapshot!
            fs::write(workdir.path().join("tracked.txt"), b"user-concurrent-edit")
                .expect("concurrently edit tracked.txt");

            let rendered = vec![
                RenderedConflictFile {
                    path: PathBuf::from("clean_first.txt"),
                    content: b"applied-before-race".to_vec(),
                    executable: false,
                },
                RenderedConflictFile {
                    path: PathBuf::from("tracked.txt"),
                    content: b"cp-replacement".to_vec(),
                    executable: false,
                },
            ];
            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &rendered,
                snapshot,
            )
            .err()
            .expect("concurrent modification of tracked file must abort apply");
            assert!(
                matches!(
                    err,
                    CherryPickSingleError::SaveFailed(ref msg)
                        if msg.contains("refusing to overwrite concurrently modified path 'tracked.txt'")
                ),
                "unexpected error: {err:?}"
            );
            assert_eq!(
                fs::read(workdir.path().join("tracked.txt")).expect("read swapped-back tracked"),
                b"user-concurrent-edit",
                "RENAME_EXCHANGE swap-back must preserve concurrent tracked edit intact"
            );
            assert!(
                !workdir.path().join("clean_first.txt").exists(),
                "earlier applied file must be rolled back when a later path hits concurrent edit"
            );
            assert_eq!(
                hash_file_nofollow_bounded(
                    &index_file,
                    crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                )
                .expect("hash rolled-back index"),
                loaded_sha256,
                "index must roll back cleanly after concurrent write conflict"
            );
        }

        // Case 3: Tracked file scheduled for removal is modified concurrently after snapshot ->
        // quarantine restores it untouched and aborts apply!
        {
            fs::write(workdir.path().join("to_remove.txt"), b"orig-del")
                .expect("write to_remove.txt");
            let mut delta = CherryPickWorktreeDelta::default();
            delta.removed_paths.insert(PathBuf::from("to_remove.txt"));
            delta.affected_paths.insert(PathBuf::from("to_remove.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture remove snapshot");

            // Concurrent edit after snapshot!
            fs::write(
                workdir.path().join("to_remove.txt"),
                b"user-keep-before-delete",
            )
            .expect("concurrently edit to_remove.txt");

            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &[],
                snapshot,
            )
            .err()
            .expect("concurrent modification of removed tracked file must abort apply");
            assert!(
                matches!(
                    err,
                    CherryPickSingleError::SaveFailed(ref msg)
                        if msg.contains("refusing to remove concurrently modified path 'to_remove.txt'")
                ),
                "unexpected error: {err:?}"
            );
            assert_eq!(
                fs::read(workdir.path().join("to_remove.txt")).expect("read restored to_remove"),
                b"user-keep-before-delete",
                "quarantine restore must preserve concurrent edit before removal with zero data loss"
            );
            assert_eq!(
                hash_file_nofollow_bounded(
                    &index_file,
                    crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                )
                .expect("hash rolled-back index"),
                loaded_sha256,
                "index must roll back cleanly after concurrent remove conflict"
            );
        }

        // Verify zero stray `.libra-cp-*` temp/quarantine files remain.
        for entry in fs::read_dir(workdir.path()).expect("read workdir") {
            let name = entry.expect("dir entry").file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with(".libra-cp"),
                "stray temp/quarantine entry left behind: {s}"
            );
        }
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    async fn redb_head_reflog_fence_detects_checkout_away_and_back_aba() {
        use crate::{
            internal::db::schema::DatabaseRole,
            storage::{GitStore, RedbConfigStore, RedbGitStore, RefKey, RefTarget},
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let git_store = RedbGitStore::create(dir.path().join("git.redb")).expect("create git.redb");
        let cfg_store =
            RedbConfigStore::create(dir.path().join("config.redb"), DatabaseRole::Repository)
                .expect("create config.redb");

        let old_oid: ObjectHash = "1".repeat(40).parse().expect("old_oid");
        git_store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(old_oid.to_string())),
                &[],
            )
            .await
            .expect("seed main");
        git_store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "other".to_string(),
                },
                None,
                Some(&RefTarget::Direct(old_oid.to_string())),
                &[],
            )
            .await
            .expect("seed other");
        git_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                None,
                Some(&RefTarget::Symbolic("main".to_string())),
                &[],
            )
            .await
            .expect("seed HEAD -> main");

        let fence_before = capture_redb_head_reflog_fence_with_store(&git_store, None)
            .await
            .expect("capture initial Redb HEAD reflog fence");

        // Simulate `checkout other && checkout main` away-and-back transition with reflogs!
        let ctx_away = ReflogContext {
            old_oid: old_oid.to_string(),
            new_oid: old_oid.to_string(),
            action: ReflogAction::Checkout {
                from: "main".to_string(),
                to: "other".to_string(),
            },
        };
        let log_away = crate::internal::reflog::Reflog::build_reflog_write_with_store(
            &cfg_store, &ctx_away, "HEAD",
        )
        .await
        .expect("build away reflog");
        git_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                Some(&RefTarget::Symbolic("main".to_string())),
                Some(&RefTarget::Symbolic("other".to_string())),
                &[log_away],
            )
            .await
            .expect("checkout other");

        let ctx_back = ReflogContext {
            old_oid: old_oid.to_string(),
            new_oid: old_oid.to_string(),
            action: ReflogAction::Checkout {
                from: "other".to_string(),
                to: "main".to_string(),
            },
        };
        let log_back = crate::internal::reflog::Reflog::build_reflog_write_with_store(
            &cfg_store, &ctx_back, "HEAD",
        )
        .await
        .expect("build back reflog");
        git_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                Some(&RefTarget::Symbolic("other".to_string())),
                Some(&RefTarget::Symbolic("main".to_string())),
                &[log_back],
            )
            .await
            .expect("checkout main");

        // `HEAD` is back on `main` at `old_oid`, yet the reflog fence MUST detect the ABA!
        assert_eq!(
            git_store
                .get_ref(&RefKey::LocalHead { worktree_id: None })
                .await
                .expect("read HEAD"),
            Some(RefTarget::Symbolic("main".to_string()))
        );
        let err = verify_redb_head_reflog_fence(&git_store, &fence_before)
            .await
            .expect_err("Redb HEAD reflog fence must detect away-and-back ABA");
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("HEAD transition (ABA)")
            ),
            "unexpected ABA error: {err:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_head_reflog_fence_detects_away_and_back_aba_and_worktree_scoping() {
        use sea_orm::{Database, DbBackend, Statement};

        let db = Database::connect("sqlite::memory:")
            .await
            .expect("connect sqlite::memory:");

        // Before `reflog` table exists -> (0, 0).
        let fence_no_table = capture_sqlite_head_reflog_fence_with_conn(&db, None)
            .await
            .expect("capture fence without table");
        assert_eq!(
            fence_no_table,
            HeadReflogFence::Sqlite {
                worktree_id: None,
                count: 0,
                max_id: 0,
            }
        );

        db.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "CREATE TABLE reflog (id INTEGER PRIMARY KEY AUTOINCREMENT, ref_name TEXT NOT NULL, worktree_id TEXT)".to_string(),
        ))
        .await
        .expect("create reflog table");

        let fence_initial = capture_sqlite_head_reflog_fence_with_conn(&db, None)
            .await
            .expect("capture initial fence");

        // Linked worktree HEAD reflog entry does NOT perturb main worktree fence.
        db.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO reflog (ref_name, worktree_id) VALUES ('HEAD', 'wt-linked')".to_string(),
        ))
        .await
        .expect("insert linked worktree HEAD reflog");
        assert_eq!(
            capture_sqlite_head_reflog_fence_with_conn(&db, None)
                .await
                .expect("re-check main fence"),
            fence_initial,
            "linked worktree HEAD reflog must not affect main worktree fence"
        );

        // Main worktree checkout away-and-back inserts 2 HEAD rows -> fence changes!
        db.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO reflog (ref_name, worktree_id) VALUES ('HEAD', NULL), ('HEAD', NULL)"
                .to_string(),
        ))
        .await
        .expect("insert main HEAD ABA rows");
        let fence_after_aba = capture_sqlite_head_reflog_fence_with_conn(&db, None)
            .await
            .expect("capture post-ABA fence");
        assert_ne!(
            fence_after_aba, fence_initial,
            "SQLite HEAD reflog fence must change after away-and-back transitions"
        );
        assert_eq!(
            fence_after_aba,
            HeadReflogFence::Sqlite {
                worktree_id: None,
                count: 2,
                max_id: 3,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn ref_update_index_locks_block_external_git_lock_and_release_cleanly() {
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");
        let tx_lock_path = crate::utils::index_tx::lock_path(&index_file);
        let git_lock_path = crate::utils::index_tx::git_lock_path(&index_file);

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");

        let mut published = Index::new();
        published.add(IndexEntry::new_from_blob(
            "picked.txt".to_string(),
            hash_a,
            4,
        ));
        crate::utils::index_tx::publish(&published, &index_file).expect("publish index");
        let published_sha =
            hash_file_nofollow_bounded(&index_file, crate::utils::index_tx::MAX_INDEX_LOAD_BYTES)
                .expect("hash published index");

        // 1. Pre-existing external `.libra/index.lock` right before ref update must
        //    block `lock_and_verify_published_index_for_ref_update` without advancing
        //    HEAD or deleting the external lock.
        let mut head_oid = hash_a;
        fs::write(&git_lock_path, b"external-git-lock-before-ref-update")
            .expect("create external index.lock");
        let blocked = (|| -> Result<(), CherryPickSingleError> {
            let held =
                lock_and_verify_published_index_for_ref_update(Some((&index_file, published_sha)))?;
            head_oid = hash_b;
            drop(held);
            Ok(())
        })();
        let err = blocked.expect_err("external index.lock must block ref-update phase");
        assert!(
            matches!(
                err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("failed to lock git index before ref update")
                        && msg.contains("File exists")
            ),
            "unexpected error when external index.lock exists: {err:?}"
        );
        assert_eq!(
            head_oid, hash_a,
            "HEAD must not advance when external index.lock blocks ref-update lock acquisition"
        );
        assert_eq!(
            fs::read(&git_lock_path).expect("external index.lock must remain intact"),
            b"external-git-lock-before-ref-update",
            "cherry-pick must never unlink an external index.lock"
        );
        // `IndexTxLock` must also have been cleanly released on failure.
        {
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tx_lock_path)
                .expect("open tx lock path");
            probe
                .try_lock()
                .expect("IndexTxLock must be released when GitIndexLockGuard acquisition fails");
            let _ = probe.unlock();
        }

        // 2. Once external lock is gone, acquiring `HeldPublishedIndexLocks` holds
        //    BOTH `IndexTxLock` and `GitIndexLockGuard` continuously across the ref
        //    update, blocking concurrent writers until dropped, then releases both cleanly.
        fs::remove_file(&git_lock_path).expect("remove external index.lock");
        let held =
            lock_and_verify_published_index_for_ref_update(Some((&index_file, published_sha)))
                .expect("lock and verify should succeed once external lock is removed")
                .expect("expected HeldPublishedIndexLocks");
        assert!(
            git_lock_path.exists(),
            "`.libra/index.lock` must be held continuously across the ref update"
        );
        assert_eq!(
            crate::utils::index_tx::acquire_git_index_lock(&index_file)
                .err()
                .expect("concurrent git lock must fail with AlreadyExists while held")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        {
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tx_lock_path)
                .expect("open tx lock while held");
            assert!(
                probe.try_lock().is_err(),
                "IndexTxLock must remain exclusively held across the ref update"
            );
        }
        // Advance HEAD while both locks are continuously held, then release both.
        head_oid = hash_b;
        drop(held);

        assert_eq!(head_oid, hash_b);
        assert!(
            !git_lock_path.exists(),
            "`.libra/index.lock` must be cleanly unlinked after ref update"
        );
        {
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tx_lock_path)
                .expect("open tx lock after drop");
            probe
                .try_lock()
                .expect("IndexTxLock must be cleanly released after HeldPublishedIndexLocks drop");
            let _ = probe.unlock();
        }

        // 3. Index drift detected under locks must reject AND release both locks cleanly.
        let mut drifted = Index::new();
        drifted.add(IndexEntry::new_from_blob(
            "drifted.txt".to_string(),
            hash_b,
            7,
        ));
        crate::utils::index_tx::publish(&drifted, &index_file).expect("publish drifted index");
        let drift_err =
            lock_and_verify_published_index_for_ref_update(Some((&index_file, published_sha)))
                .err()
                .expect("drifted index hash must fail verification");
        assert!(
            matches!(
                drift_err,
                CherryPickSingleError::SaveFailed(ref msg)
                    if msg.contains("concurrent modification: index changed before ref update")
            ),
            "unexpected drift error: {drift_err:?}"
        );
        assert!(
            !git_lock_path.exists(),
            "`.libra/index.lock` must be cleaned up when hash verification fails"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_writable_fd_blocks_quarantined_replace_and_remove_without_unlinking() {
        use std::{
            io::{Seek as _, Write as _},
            os::unix::fs::MetadataExt as _,
        };

        let workdir = tempfile::tempdir().expect("workdir");
        let meta_dir = tempfile::tempdir().expect("meta_dir");
        let index_file = meta_dir.path().join("index");

        let hash_a: ObjectHash = "1".repeat(40).parse().expect("hash_a");
        let hash_b: ObjectHash = "2".repeat(40).parse().expect("hash_b");

        let mut initial = Index::new();
        initial.add(IndexEntry::new_from_blob(
            "tracked_rw.txt".to_string(),
            hash_a,
            9,
        ));
        initial.add(IndexEntry::new_from_blob(
            "remove_rw.txt".to_string(),
            hash_a,
            10,
        ));
        crate::utils::index_tx::publish(&initial, &index_file).expect("publish initial index");
        let (current_index, loaded_sha256) =
            load_index_with_baseline_sha256(&index_file).expect("load baseline index");

        let mut new_index = Index::new();
        new_index.add(IndexEntry::new_from_blob(
            "tracked_rw.txt".to_string(),
            hash_b,
            14,
        ));

        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open root");

        // (a1) Open `O_RDWR` FD on an existing worktree file during
        //      `exchange_write_file_conditional` (exercised end-to-end via
        //      `apply_index_and_worktree_with_snapshot`): must reject, restore the
        //      exact original inode without unlinking it, roll back the index, and
        //      persist late bytes written through the open FD to the target path!
        {
            let target = workdir.path().join("tracked_rw.txt");
            fs::write(&target, b"orig-data").expect("seed tracked_rw.txt");
            let orig_meta = fs::symlink_metadata(&target).expect("stat tracked_rw.txt");
            let orig_id = (orig_meta.dev(), orig_meta.ino());

            let mut delta = CherryPickWorktreeDelta::default();
            delta.affected_paths.insert(PathBuf::from("tracked_rw.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture tracked_rw snapshot");

            // Hold an open `O_RDWR` FD without writing yet (content STILL matches snapshot!).
            let mut open_rw = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target)
                .expect("open tracked_rw.txt O_RDWR");

            let rendered = vec![RenderedConflictFile {
                path: PathBuf::from("tracked_rw.txt"),
                content: b"cp-replacement".to_vec(),
                executable: false,
            }];
            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &rendered,
                snapshot,
            )
            .err()
            .expect("open O_RDWR FD must block exchange_write_file_conditional");
            assert!(
                matches!(
                    err,
                    CherryPickSingleError::SaveFailed(ref msg)
                        if msg.contains("refusing to overwrite concurrently modified path 'tracked_rw.txt'")
                ),
                "unexpected error: {err:?}"
            );
            let after_meta = fs::symlink_metadata(&target).expect("stat restored tracked_rw.txt");
            assert_eq!(
                (after_meta.dev(), after_meta.ino()),
                orig_id,
                "original inode must be restored at target path, never unlinked"
            );
            assert_eq!(after_meta.nlink(), 1);
            assert_eq!(
                hash_file_nofollow_bounded(
                    &index_file,
                    crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                )
                .expect("hash rolled-back index"),
                loaded_sha256,
                "index must roll back cleanly after open-FD conflict"
            );

            // Late write through the already-open FD must persist directly to `target`.
            open_rw
                .seek(io::SeekFrom::End(0))
                .expect("seek open_rw to end");
            open_rw
                .write_all(b"+late-rw-write")
                .expect("write late bytes through open O_RDWR FD");
            open_rw.flush().expect("flush open_rw");
            drop(open_rw);
            assert_eq!(
                fs::read(&target).expect("read target after late O_RDWR write"),
                b"orig-data+late-rw-write",
                "late bytes written via open O_RDWR FD must persist at target path"
            );
        }

        // (a2) Open `O_WRONLY` FD during direct `exchange_write_file_conditional`.
        {
            let rel = Path::new("tracked_wo.txt");
            let target = workdir.path().join(rel);
            fs::write(&target, b"wo-orig").expect("seed tracked_wo.txt");
            let orig_meta = fs::symlink_metadata(&target).expect("stat tracked_wo.txt");
            let orig_id = (orig_meta.dev(), orig_meta.ino());
            let pre_exp = AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"wo-orig"),
                len: 7,
                applied_identity: Some(orig_id),
            };

            let mut open_wo = fs::OpenOptions::new()
                .write(true)
                .open(&target)
                .expect("open tracked_wo.txt O_WRONLY");

            let res = root
                .exchange_write_file_conditional(rel, b"cp-should-not-win", false, &pre_exp)
                .expect("exchange_write_file_conditional should return Ok(ConcurrentConflict)");
            assert_eq!(
                res,
                ConditionalApplyWriteResult::ConcurrentConflict,
                "open O_WRONLY FD must trigger ConcurrentConflict"
            );
            let after_meta = fs::symlink_metadata(&target).expect("stat restored tracked_wo.txt");
            assert_eq!((after_meta.dev(), after_meta.ino()), orig_id);
            assert_eq!(after_meta.nlink(), 1);

            open_wo
                .seek(io::SeekFrom::End(0))
                .expect("seek open_wo to end");
            open_wo
                .write_all(b"+late-wo")
                .expect("write late bytes via O_WRONLY");
            open_wo.flush().expect("flush open_wo");
            drop(open_wo);
            assert_eq!(
                fs::read(&target).expect("read target after late O_WRONLY write"),
                b"wo-orig+late-wo"
            );
        }

        // (b1) Open `O_RDWR` FD during `quarantine_remove_conditional` (end-to-end
        //      via `apply_index_and_worktree_with_snapshot`): must reject, restore
        //      exact original inode without unlinking it, roll back index, and
        //      persist late bytes written through the open FD!
        {
            let target = workdir.path().join("remove_rw.txt");
            fs::write(&target, b"remove-ori").expect("seed remove_rw.txt");
            let orig_meta = fs::symlink_metadata(&target).expect("stat remove_rw.txt");
            let orig_id = (orig_meta.dev(), orig_meta.ino());

            let mut delta = CherryPickWorktreeDelta::default();
            delta.removed_paths.insert(PathBuf::from("remove_rw.txt"));
            delta.affected_paths.insert(PathBuf::from("remove_rw.txt"));
            let snapshot = CherryPickWorktreeSnapshot::capture_with_spill_parent(
                &root,
                &delta.affected_paths,
                meta_dir.path(),
            )
            .expect("capture remove_rw snapshot");

            let mut open_rw = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target)
                .expect("open remove_rw.txt O_RDWR");

            let err = apply_index_and_worktree_with_snapshot(
                &root,
                &current_index,
                loaded_sha256,
                &new_index,
                &index_file,
                &delta,
                &[],
                snapshot,
            )
            .err()
            .expect("open O_RDWR FD must block quarantine_remove_conditional");
            assert!(
                matches!(
                    err,
                    CherryPickSingleError::SaveFailed(ref msg)
                        if msg.contains("refusing to remove concurrently modified path 'remove_rw.txt'")
                ),
                "unexpected error: {err:?}"
            );
            let after_meta = fs::symlink_metadata(&target).expect("stat restored remove_rw.txt");
            assert_eq!(
                (after_meta.dev(), after_meta.ino()),
                orig_id,
                "original inode must be restored at target path, never unlinked"
            );
            assert_eq!(after_meta.nlink(), 1);
            assert_eq!(
                hash_file_nofollow_bounded(
                    &index_file,
                    crate::utils::index_tx::MAX_INDEX_LOAD_BYTES,
                )
                .expect("hash rolled-back index"),
                loaded_sha256
            );

            open_rw
                .seek(io::SeekFrom::End(0))
                .expect("seek open_rw to end");
            open_rw
                .write_all(b"+kept-alive")
                .expect("write late bytes through open O_RDWR FD");
            open_rw.flush().expect("flush open_rw");
            drop(open_rw);
            assert_eq!(
                fs::read(&target).expect("read target after late remove O_RDWR write"),
                b"remove-ori+kept-alive"
            );
        }

        // (b2) Open `O_WRONLY` FD during direct `quarantine_remove_conditional`.
        {
            let rel = Path::new("remove_wo.txt");
            let target = workdir.path().join(rel);
            fs::write(&target, b"rem-wo").expect("seed remove_wo.txt");
            let orig_meta = fs::symlink_metadata(&target).expect("stat remove_wo.txt");
            let orig_id = (orig_meta.dev(), orig_meta.ino());
            let pre_exp = AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"rem-wo"),
                len: 6,
                applied_identity: Some(orig_id),
            };

            let mut open_wo = fs::OpenOptions::new()
                .write(true)
                .open(&target)
                .expect("open remove_wo.txt O_WRONLY");

            let res = root
                .quarantine_remove_conditional(rel, &pre_exp)
                .expect("quarantine_remove_conditional should return Ok(PreservedConcurrent)");
            assert_eq!(
                res,
                AtomicRollbackResult::PreservedConcurrent,
                "open O_WRONLY FD must preserve inode during quarantine_remove_conditional"
            );
            let after_meta = fs::symlink_metadata(&target).expect("stat restored remove_wo.txt");
            assert_eq!((after_meta.dev(), after_meta.ino()), orig_id);
            assert_eq!(after_meta.nlink(), 1);

            open_wo
                .seek(io::SeekFrom::End(0))
                .expect("seek open_wo to end");
            open_wo
                .write_all(b"+wo-kept")
                .expect("write late bytes via O_WRONLY");
            open_wo.flush().expect("flush open_wo");
            drop(open_wo);
            assert_eq!(
                fs::read(&target).expect("read target after late remove O_WRONLY write"),
                b"rem-wo+wo-kept"
            );
        }

        // (c) Concurrent `O_RDONLY` reader FD must NOT falsely block replacement OR removal!
        {
            let rel_rep = Path::new("ro_replace.txt");
            let rep_path = workdir.path().join(rel_rep);
            fs::write(&rep_path, b"ro-old").expect("seed ro_replace.txt");
            let rep_meta = fs::symlink_metadata(&rep_path).expect("stat ro_replace.txt");
            let rep_exp = AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"ro-old"),
                len: 6,
                applied_identity: Some((rep_meta.dev(), rep_meta.ino())),
            };
            let _ro_reader_rep = fs::OpenOptions::new()
                .read(true)
                .open(&rep_path)
                .expect("open ro_replace.txt O_RDONLY");
            let rep_res = root
                .exchange_write_file_conditional(rel_rep, b"ro-new-content", false, &rep_exp)
                .expect("O_RDONLY reader must not fail exchange_write_file_conditional");
            assert!(
                matches!(rep_res, ConditionalApplyWriteResult::Applied(_)),
                "concurrent O_RDONLY reader must NOT falsely block replacement: {rep_res:?}"
            );
            assert_eq!(
                fs::read(&rep_path).expect("read replaced ro_replace.txt"),
                b"ro-new-content"
            );

            let rel_rem = Path::new("ro_remove.txt");
            let rem_path = workdir.path().join(rel_rem);
            fs::write(&rem_path, b"ro-del").expect("seed ro_remove.txt");
            let rem_meta = fs::symlink_metadata(&rem_path).expect("stat ro_remove.txt");
            let rem_exp = AppliedPathExpectation::RegularFile {
                sha256: hash_bytes_sha256(b"ro-del"),
                len: 6,
                applied_identity: Some((rem_meta.dev(), rem_meta.ino())),
            };
            let _ro_reader_rem = fs::OpenOptions::new()
                .read(true)
                .open(&rem_path)
                .expect("open ro_remove.txt O_RDONLY");
            let rem_res = root
                .quarantine_remove_conditional(rel_rem, &rem_exp)
                .expect("O_RDONLY reader must not fail quarantine_remove_conditional");
            assert_eq!(
                rem_res,
                AtomicRollbackResult::Reverted,
                "concurrent O_RDONLY reader must NOT falsely block removal"
            );
            assert!(
                !rem_path.exists(),
                "ro_remove.txt must be unlinked even while an O_RDONLY reader is open"
            );
        }

        // Verify zero stray `.libra-cp-*` temp/quarantine entries remain.
        for entry in fs::read_dir(workdir.path()).expect("read workdir") {
            let name = entry.expect("dir entry").file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with(".libra-cp"),
                "stray temp/quarantine entry left behind: {s}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lease_break_sigio_does_not_terminate_and_reports_contention() {
        use std::{os::fd::AsRawFd, time::Duration};

        let workdir = tempfile::tempdir().expect("tempdir");
        let target = workdir.path().join("lease_target.txt");
        fs::write(&target, b"lease-data").expect("seed target");

        PinnedWorktreeRoot::ensure_sigio_ignored_for_lease_breaks()
            .expect("install SIG_IGN for SIGIO lease breaks");

        let qfile = fs::OpenOptions::new()
            .read(true)
            .open(&target)
            .expect("open target O_RDONLY");
        // SAFETY: `qfile` is a valid open `O_RDONLY` regular file owned by us.
        let rc = unsafe { libc::fcntl(qfile.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) };
        assert_eq!(
            rc,
            0,
            "F_SETLEASE(F_RDLCK) must succeed: {}",
            io::Error::last_os_error()
        );

        // Trigger a real competing writable open from another thread; the Linux
        // kernel delivers `SIGIO` to break our lease and blocks the opener
        // until we release the lease.
        let target_clone = target.clone();
        let opener = std::thread::spawn(move || {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&target_clone)
                .expect("competing O_WRONLY open after lease break");
            use std::io::Write as _;
            f.write_all(b"late-write").expect("write through opened fd");
        });

        let mut broken = false;
        for _ in 0..100 {
            // SAFETY: `qfile` is still open and valid.
            let cur = unsafe { libc::fcntl(qfile.as_raw_fd(), libc::F_GETLEASE) };
            if cur != libc::F_RDLCK {
                broken = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            broken,
            "competing O_WRONLY open must transition F_GETLEASE away from F_RDLCK without killing the process"
        );

        // Release the lease and close `qfile` so the competing opener completes cleanly.
        // SAFETY: `qfile` is still open and valid.
        unsafe {
            let _ = libc::fcntl(qfile.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK);
        }
        drop(qfile);
        opener
            .join()
            .expect("competing opener thread must complete cleanly");
        assert_eq!(
            fs::read(&target).expect("read late write"),
            b"late-write",
            "late writable opener must preserve its write cleanly"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retired_regular_file_stays_linked_in_quarantine_and_preserves_late_writes() {
        use std::os::unix::fs::MetadataExt;

        let workdir = tempfile::tempdir().expect("tempdir");
        let root = PinnedWorktreeRoot::open(workdir.path()).expect("open pinned root");
        let qdir = root
            .test_quarantine_subdir()
            .expect("linux test quarantine subdir");

        // 1. Replace and remove two files so both old inodes are retired into
        //    quarantine with `st_nlink == 1` (never unlinked into `nlink == 0`).
        let f1 = workdir.path().join("late_written.txt");
        fs::write(&f1, b"orig-one").expect("seed f1");
        let m1 = fs::symlink_metadata(&f1).expect("stat f1");
        let id1 = (m1.dev(), m1.ino());
        let exp1 = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"orig-one"),
            len: 8,
            applied_identity: Some(id1),
        };
        let r1 = root
            .exchange_write_file_conditional(
                Path::new("late_written.txt"),
                b"new-one",
                false,
                &exp1,
            )
            .expect("replace f1");
        assert!(matches!(r1, ConditionalApplyWriteResult::Applied(_)));
        assert_eq!(fs::read(&f1).expect("read new f1"), b"new-one");

        let f2 = workdir.path().join("untouched.txt");
        fs::write(&f2, b"orig-two").expect("seed f2");
        let m2 = fs::symlink_metadata(&f2).expect("stat f2");
        let id2 = (m2.dev(), m2.ino());
        let exp2 = AppliedPathExpectation::RegularFile {
            sha256: hash_bytes_sha256(b"orig-two"),
            len: 8,
            applied_identity: Some(id2),
        };
        let r2 = root
            .quarantine_remove_conditional(Path::new("untouched.txt"), &exp2)
            .expect("remove f2");
        assert_eq!(r2, AtomicRollbackResult::Reverted);
        assert!(!f2.exists());

        // 2. Verify zero stray temp entries remain in the worktree.
        for entry in fs::read_dir(workdir.path()).expect("read workdir") {
            let name = entry.expect("workdir entry").file_name();
            assert!(
                !name.to_string_lossy().starts_with(".libra-cp"),
                "stray temp file left in worktree: {name:?}"
            );
        }

        // 3. Locate both retired inodes in the quarantine directory; verify exact
        //    `(dev, ino)` and `st_nlink == 1`.
        let mut q1_path = None;
        let mut q2_path = None;
        for entry in fs::read_dir(&qdir).expect("read quarantine dir") {
            let p = entry.expect("q entry").path();
            let meta = fs::symlink_metadata(&p).expect("stat q entry");
            assert_eq!(
                meta.nlink(),
                1,
                "retired file must stay linked (nlink == 1)"
            );
            let id = (meta.dev(), meta.ino());
            if id == id1 {
                q1_path = Some(p);
            } else if id == id2 {
                q2_path = Some(p);
            }
        }
        let q1_path = q1_path.expect("retired inode 1 must remain linked in quarantine");
        let q2_path = q2_path.expect("retired inode 2 must remain linked in quarantine");

        // 4. Simulate a kernel-preempted late writer writing to retired inode 1
        //    after retirement; because it stayed linked (and cherry-pick never
        //    unlinks retired regular-file inodes online), the write persists.
        fs::write(&q1_path, b"late-writer-payload")
            .expect("simulate late write on retired inode 1");
        assert_eq!(
            fs::read(&q1_path).expect("read preserved late write"),
            b"late-writer-payload"
        );
        assert_eq!(
            fs::read(&q2_path).expect("read preserved retired inode 2"),
            b"orig-two"
        );
    }
}
