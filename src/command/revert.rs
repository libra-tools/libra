//! Implements the revert command by parsing targets, reversing commit changes into the index/worktree, and optionally creating a new commit.

use std::{
    collections::HashSet,
    fs,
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
use serde::{Deserialize, Serialize};

use crate::{
    command::{
        commit::{
            CleanupMode, cleanup_commit_message_with_comment_char, create_commit_signatures,
            parse_cleanup_mode,
        },
        editor, load_object,
        merge::{self, MergeFavor},
        save_object,
    },
    common_utils::{format_commit_msg, parse_commit_msg},
    internal::{branch::Branch, head::Head},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        object_ext::{BlobExt, TreeExt},
        output::{OutputConfig, emit_json_data},
        path,
        text::short_display_hash,
        util,
    },
};

const REVERT_EXAMPLES: &str = "\
EXAMPLES:
    libra revert HEAD                     Revert the most recent commit
    libra revert abc1234                  Revert a specific commit
    libra revert -n HEAD                  Revert without auto-committing
    libra revert -m 1 <merge>             Revert a merge commit relative to parent 1
    libra revert HEAD --edit              Edit the revert message in $EDITOR before committing
    libra revert HEAD --no-edit           Accept the default revert message (no editor)
    libra revert -X theirs HEAD           Favor inverse-side conflicting hunks
    libra revert --cleanup=scissors HEAD  Apply scissors cleanup to the message
    libra revert --json HEAD              Structured JSON output for agents";

// ── Typed error ──────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
enum RevertError {
    #[error("not a libra repository")]
    NotInRepo,

    /// SA-07a: a revert would check out the reversed tree over staged entries.
    #[error("your local changes would be overwritten by revert")]
    LocalChangesWouldBeOverwritten,

    #[error("failed to resolve commit reference '{0}'")]
    InvalidCommit(String),

    #[error("commit {0} is a merge but no -m option was given")]
    MainlineRequired(String),

    #[error("mainline was specified but commit {0} is not a merge")]
    MainlineForNonMerge(String),

    #[error("commit {commit} does not have a parent number {mainline} (it has {parents})")]
    InvalidMainline {
        commit: String,
        mainline: usize,
        parents: usize,
    },

    #[error("{}", format_could_not_revert(.commit, .subject))]
    Conflicts {
        commit: String,
        subject: String,
        #[allow(dead_code)]
        paths: String,
        no_commit: bool,
    },

    #[error(
        "a revert is already in progress; finish it with 'libra revert --continue', skip the current commit with '--skip', or cancel with '--abort'"
    )]
    RevertInProgress,

    #[error("no revert in progress")]
    NoRevertInProgress,

    #[error("unresolved conflict markers remain in '{0}'")]
    UnresolvedConflicts(String),

    /// ADR-HF-04: a new revert refuses to start while the index still has
    /// unmerged entries, before any index, worktree, ref or state write.
    #[error("revert is not possible because the index has unmerged entries")]
    UnmergedIndex(Vec<String>),

    #[error("failed to access revert state: {0}")]
    StateIo(String),

    #[error("failed to load object: {0}")]
    LoadObject(String),

    #[error("failed to read merge.default config: {0}")]
    MergeDriverConfigRead(String),

    #[error("unsupported merge.conflictStyle '{0}' (expected 'merge', 'diff3', or 'zdiff3')")]
    InvalidConflictStyle(String),

    #[error("failed to read merge.conflictStyle config: {0}")]
    ConflictStyleRead(String),

    #[error("failed to save object: {0}")]
    SaveObject(String),

    #[error("failed to write worktree: {0}")]
    WriteWorktree(String),

    #[error("failed to save index: {0}")]
    IndexSave(String),

    #[error("failed to load index: {0}")]
    IndexLoad(String),

    #[error("failed to update HEAD: {0}")]
    UpdateHead(String),

    #[error("failed to resolve committer identity for --signoff: {0}")]
    Signoff(String),

    #[error("failed to resolve commit identity: {0}")]
    Identity(String),

    #[error("{0}")]
    MultiCommitUnsupported(String),

    #[error("Aborting revert due to empty commit message")]
    EmptyMessage,

    #[error("invalid cleanup mode '{0}'")]
    InvalidCleanup(String),

    #[error("{0}")]
    InvalidConfig(String),

    #[error("{0}")]
    ConfigRead(String),

    #[error("{0}")]
    Editor(String),
}

fn format_could_not_revert(commit: &str, subject: &str) -> String {
    if subject.is_empty() {
        format!("could not revert {commit}...")
    } else {
        format!("could not revert {commit}... {subject}")
    }
}

fn revert_conflict_display(commit_id: &ObjectHash) -> (String, String) {
    let short_oid = short_display_hash(&commit_id.to_string()).to_string();
    let subject = load_object::<Commit>(commit_id)
        .ok()
        .and_then(|commit| {
            let (body, _) = parse_commit_msg(&commit.message);
            body.lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.trim().to_string())
        })
        .unwrap_or_default();
    (short_oid, subject)
}

/// `--edit`: open the configured editor on `initial` and return the raw edited
/// buffer. Cleanup is applied centrally afterward so `--cleanup=verbatim` and
/// `--cleanup=scissors` can preserve their documented behavior.
async fn edit_revert_message(initial: &str) -> Result<String, RevertError> {
    let Some(editor_cmd) = editor::resolve_editor().await else {
        return Err(RevertError::Editor(
            "no editor configured for --edit; set $GIT_EDITOR, core.editor, $VISUAL, or $EDITOR"
                .to_string(),
        ));
    };
    // Part C §C.4.3: transient per-worktree editor scratch — on shared storage
    // two worktrees composing a message concurrently would truncate each other's
    // buffer. Identical path for the main worktree (local == common storage).
    let path = util::request_worktree_gitdir_strict().join("REVERT_EDITMSG");
    let raw = editor::edit_message(&path, initial, &editor_cmd, true)
        .await
        .map_err(|e| RevertError::Editor(e.to_string()))?;
    Ok(raw)
}

fn parse_comment_char(raw: Option<&str>) -> char {
    let Some(value) = raw else {
        return '#';
    };
    if value == "auto" {
        return '#';
    }
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch != '\n' => ch,
        _ => '#',
    }
}

async fn resolve_comment_char_strict() -> Result<char, RevertError> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.commentChar",
    )
    .await
    .map_err(|error| {
        RevertError::ConfigRead(format!("failed to read config 'core.commentChar': {error}"))
    })?;
    Ok(parse_comment_char(raw.as_deref()))
}

async fn resolve_reference_abbrev_len(full_len: usize) -> Result<usize, RevertError> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.abbrev",
    )
    .await
    .map_err(|error| {
        RevertError::ConfigRead(format!("failed to read config 'core.abbrev': {error}"))
    })?;
    let Some(raw) = raw else {
        return Ok(crate::utils::text::SHORT_HASH_LEN.min(full_len));
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return Ok(full_len);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(crate::utils::text::SHORT_HASH_LEN.min(full_len));
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let parsed = trimmed.parse::<usize>().map_err(|_| {
            RevertError::InvalidConfig(format!("bad config value '{raw}' for 'core.abbrev'"))
        })?;
        if parsed == 0 {
            return Ok(full_len);
        }
        return Ok(parsed.min(full_len));
    }
    Err(RevertError::InvalidConfig(format!(
        "bad config value '{raw}' for 'core.abbrev'"
    )))
}

fn finalize_revert_message(
    message: &str,
    cleanup: Option<&str>,
    edited: bool,
    comment_char: char,
) -> Result<String, RevertError> {
    let cleaned = match cleanup {
        Some(raw) => {
            let mode = parse_cleanup_mode(raw)
                .ok_or_else(|| RevertError::InvalidCleanup(raw.to_string()))?;
            let mode = if !edited && matches!(mode, CleanupMode::Default | CleanupMode::Scissors) {
                CleanupMode::Whitespace
            } else {
                mode
            };
            cleanup_commit_message_with_comment_char(message, mode, comment_char)
        }
        None if edited => message
            .lines()
            .filter(|line| !line.starts_with(comment_char))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
        None => message.to_string(),
    };
    if cleaned.trim().is_empty() {
        return Err(RevertError::EmptyMessage);
    }
    Ok(cleaned)
}

/// Build the `Signed-off-by` trailer (prefixed with a blank line) for
/// `revert --signoff`, using the canonical committer identity. Returns an empty
/// string when `signoff` is false.
async fn signoff_trailer(signoff: bool) -> Result<String, RevertError> {
    if !signoff {
        return Ok(String::new());
    }
    let identity = crate::command::commit::resolve_committer_identity()
        .await
        .map_err(|e| RevertError::Signoff(e.to_string()))?;
    Ok(format!(
        "\n\nSigned-off-by: {} <{}>",
        identity.name, identity.email
    ))
}

impl RevertError {
    fn stable_code(&self) -> StableErrorCode {
        match self {
            Self::NotInRepo => StableErrorCode::RepoNotFound,
            Self::LocalChangesWouldBeOverwritten => StableErrorCode::ConflictUnresolved,
            Self::InvalidCommit(_) => StableErrorCode::CliInvalidTarget,
            Self::MainlineRequired(_)
            | Self::MainlineForNonMerge(_)
            | Self::InvalidMainline { .. } => StableErrorCode::CliInvalidArguments,
            Self::LoadObject(_) => StableErrorCode::IoReadFailed,
            Self::MergeDriverConfigRead(_) | Self::ConflictStyleRead(_) | Self::ConfigRead(_) => {
                StableErrorCode::IoReadFailed
            }
            Self::InvalidConflictStyle(_) => StableErrorCode::RepoStateInvalid,
            Self::SaveObject(_) => StableErrorCode::IoWriteFailed,
            Self::WriteWorktree(_) => StableErrorCode::IoWriteFailed,
            Self::IndexSave(_) => StableErrorCode::IoWriteFailed,
            Self::IndexLoad(_) => StableErrorCode::RepoCorrupt,
            Self::UpdateHead(_) => StableErrorCode::IoWriteFailed,
            Self::Signoff(_) => StableErrorCode::CliInvalidArguments,
            Self::Identity(_) => StableErrorCode::AuthMissingCredentials,
            Self::MultiCommitUnsupported(_) => StableErrorCode::CliInvalidArguments,
            Self::Conflicts { .. } | Self::UnresolvedConflicts(_) | Self::UnmergedIndex(_) => {
                StableErrorCode::ConflictUnresolved
            }
            Self::RevertInProgress | Self::NoRevertInProgress => StableErrorCode::RepoStateInvalid,
            Self::StateIo(_) => StableErrorCode::IoWriteFailed,
            Self::EmptyMessage
            | Self::InvalidCleanup(_)
            | Self::InvalidConfig(_)
            | Self::Editor(_) => StableErrorCode::CliInvalidArguments,
        }
    }
}

impl From<std::io::Error> for RevertError {
    fn from(error: std::io::Error) -> Self {
        RevertError::LoadObject(error.to_string())
    }
}

impl From<RevertError> for CliError {
    fn from(error: RevertError) -> Self {
        let stable_code = error.stable_code();
        let message = error.to_string();
        match error {
            RevertError::NotInRepo => CliError::repo_not_found(),
            RevertError::LocalChangesWouldBeOverwritten => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("commit or stash the staged changes before reverting"),
            RevertError::InvalidCommit(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("use 'libra log' to find valid commit references"),
            // Mainline usage errors mirror Git's exit 128 (the Cli category
            // would otherwise default to 129), so override explicitly.
            RevertError::MainlineRequired(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("pass '-m <parent-number>' (e.g. '-m 1') to revert a merge commit"),
            RevertError::MainlineForNonMerge(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("'-m' is only valid when reverting a merge commit"),
            RevertError::InvalidMainline { .. } => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_exit_code(128)
                .with_hint("choose a parent number within the merge commit's parent count"),
            RevertError::Conflicts { no_commit, .. } => {
                let err = CliError::failure(message)
                    .with_stable_code(stable_code)
                    .with_exit_code(1);
                if no_commit {
                    err.with_hint(
                        "after resolving the conflicts, mark the corrected paths with 'libra add <paths>' or 'libra rm <paths>'",
                    )
                } else {
                    err.with_hint(
                        "After resolving the conflicts, mark them with \"libra add/rm <pathspec>\", then run \"libra revert --continue\".",
                    )
                    .with_hint(
                        "You can instead skip this commit with \"libra revert --skip\", or abort with \"libra revert --abort\".",
                    )
                }
            }
            RevertError::InvalidCleanup(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("valid modes: strip, whitespace, verbatim, scissors, default"),
            RevertError::InvalidConflictStyle(_) => CliError::failure(message)
                .with_stable_code(stable_code)
                .with_hint("set merge.conflictStyle to 'merge' (default), 'diff3', or 'zdiff3'"),
            RevertError::ConflictStyleRead(_) => CliError::fatal(message)
                .with_stable_code(stable_code)
                .with_hint("check repository integrity and retry"),
            RevertError::UnmergedIndex(paths) => {
                crate::command::cherry_pick::unmerged_index_cli_error(message, &paths)
            }
            _ => CliError::fatal(message).with_stable_code(stable_code),
        }
    }
}

// ── Structured output ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RevertOutput {
    pub reverted_commit: String,
    pub short_reverted: String,
    pub new_commit: Option<String>,
    pub short_new: Option<String>,
    pub no_commit: bool,
    pub files_changed: usize,
}

// ── Entry points ─────────────────────────────────────────────────────

/// Arguments for the revert command.
/// Reverts the specified commit by creating a new commit that undoes the changes.
#[derive(Parser, Debug)]
#[command(about = "Revert some existing commits")]
#[command(after_help = REVERT_EXAMPLES)]
pub struct RevertArgs {
    /// Commits to revert, in order (commit hash, branch name, or HEAD). Multiple
    /// commits are reverted sequentially, each as its own revert commit.
    #[clap(required_unless_present_any = ["continue_revert", "abort", "skip"], num_args = 0..)]
    pub commit: Vec<String>,

    /// Continue an in-progress revert after resolving conflicts.
    #[clap(long = "continue", conflicts_with_all = ["abort", "skip", "no_commit", "mainline", "reference", "no_reference"])]
    pub continue_revert: bool,

    /// Abort an in-progress revert and restore the pre-revert state.
    #[clap(long, conflicts_with_all = ["continue_revert", "skip", "no_commit", "mainline", "reference", "no_reference"])]
    pub abort: bool,

    /// Skip the current (conflicted) commit and continue the revert sequence
    /// with the remaining commits, discarding the current commit's changes.
    #[clap(long, conflicts_with_all = ["continue_revert", "abort", "no_commit", "mainline", "reference", "no_reference"])]
    pub skip: bool,

    /// Don't automatically commit the revert, just stage the changes
    #[clap(short = 'n', long)]
    pub no_commit: bool,

    /// Parent number (1-based) to treat as the mainline when reverting a merge
    /// commit. Required for merge commits; rejected for non-merge commits.
    #[clap(short = 'm', long, value_name = "parent-number")]
    pub mainline: Option<usize>,

    /// Add a `Signed-off-by` trailer (using the committer identity) to the
    /// revert commit message.
    #[clap(short = 's', long)]
    pub signoff: bool,

    /// Use the `reference` pretty format (`<abbrev> (<subject>, <date>)`) in
    /// the generated revert commit message instead of the full commit hash.
    #[clap(
        long = "reference",
        overrides_with_all = ["reference", "no_reference"],
        conflicts_with_all = ["continue_revert", "abort", "skip"]
    )]
    pub reference: bool,

    /// Use the default full-hash revert message format, overriding
    /// `revert.reference` or an earlier `--reference`.
    #[clap(
        long = "no-reference",
        overrides_with_all = ["reference", "no_reference"],
        conflicts_with_all = ["continue_revert", "abort", "skip"]
    )]
    pub no_reference: bool,

    /// Open the editor on the auto-generated revert message before committing
    /// (`$GIT_EDITOR` / `core.editor` / `$VISUAL` / `$EDITOR`), like
    /// `git revert --edit`. Unlike Git, Libra's revert does NOT open an editor
    /// by default; pass `--edit` to opt in. Mutually exclusive with `--no-edit`.
    #[clap(short = 'e', long, conflicts_with = "no_edit")]
    pub edit: bool,

    /// Accept the auto-generated revert message without launching an editor.
    /// This is Libra's default behavior, so the flag is a no-op accepted for Git
    /// parity; pass `-e`/`--edit` to open the editor instead.
    #[clap(long = "no-edit")]
    pub no_edit: bool,

    /// How to clean up the generated (or edited) revert message
    /// (`strip`/`whitespace`/`verbatim`/`scissors`/`default`).
    #[clap(long = "cleanup", value_name = "mode")]
    pub cleanup: Option<String>,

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

    /// Do not update the rerere (reuse recorded resolution) index. Accepted for
    /// Git parity and is a no-op: `libra rerere` exists as a standalone command
    /// but is not yet auto-integrated into revert, so there is nothing to update
    /// here. (Git's `--rerere-autoupdate` is not exposed.)
    #[clap(long = "no-rerere-autoupdate")]
    pub no_rerere_autoupdate: bool,
}

pub async fn execute(args: RevertArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Reverses one or more commits by replaying their inverse
/// changes into the index/worktree and optionally creating new commits.
pub async fn execute_safe(args: RevertArgs, output: &OutputConfig) -> CliResult<()> {
    // Part C W1 (§C.4.2): revert is now safe in a LINKED worktree — its
    // in-progress state (`revert-state.json`) and editor buffer (`REVERT_EDITMSG`)
    // live in this worktree's own gitdir, the start-time mutex resolves it
    // per-worktree, and it replays onto THIS worktree's index and current
    // branch. So the `ensure_main_worktree` guard is lifted, matching
    // cherry-pick/am.
    //
    // Symmetric sequencer mutex (lore.md 2.6): refuse a NEW revert while any
    // OTHER sequence is unresolved. Control verbs are exempt; same-op falls
    // through to run_revert's own RevertInProgress check.
    if !(args.abort || args.continue_revert || args.skip) {
        crate::internal::sequencer::ensure_none_in_progress(
            crate::internal::sequencer::SequenceKind::Revert,
        )
        .await?;
    }
    let mut args = args;
    // SAA-05 (`DEFER-SA-10`): rewrite a leading `-` revision argument to
    // `@{-1}` via `switch::resolve_previous_checkout_target`, mirroring Git and
    // `cherry-pick -`.
    if !(args.abort || args.continue_revert || args.skip)
        && args.commit.first().is_some_and(|first| first == "-")
    {
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
        let target = crate::command::switch::resolve_previous_checkout_target()
            .await
            .map_err(CliError::from)?;
        let commit = match target {
            crate::command::switch::PreviousCheckoutTarget::Branch { commit, .. } => commit,
            crate::command::switch::PreviousCheckoutTarget::Detached { commit } => commit,
        };
        args.commit[0] = commit.to_string();
    }
    let result = run_revert(args).await.map_err(CliError::from)?;
    render_revert_output(&result, output)
}

// ── Core execution ───────────────────────────────────────────────────

async fn run_revert(args: RevertArgs) -> Result<RevertOutput, RevertError> {
    util::require_repo().map_err(|_| RevertError::NotInRepo)?;

    if let Some(raw) = &args.cleanup
        && parse_cleanup_mode(raw).is_none()
    {
        return Err(RevertError::InvalidCleanup(raw.clone()));
    }

    // Sequencer control verbs short-circuit the normal revert path.
    if args.abort {
        return run_revert_abort().await;
    }
    if args.continue_revert {
        return run_revert_continue().await;
    }
    if args.skip {
        return run_revert_skip().await;
    }

    // A conflicted revert must be resolved (`--continue`) or unwound (`--abort`)
    // before a new revert can start.
    if RevertState::load_optional()?.is_some() {
        return Err(RevertError::RevertInProgress);
    }

    // ADR-HF-04: refuse before resolving targets or writing anything while the
    // index still has unmerged entries (Git: "your index file is unmerged.").
    let unmerged =
        crate::command::cherry_pick::unmerged_index_paths().map_err(RevertError::IndexLoad)?;
    if !unmerged.is_empty() {
        return Err(RevertError::UnmergedIndex(unmerged));
    }

    // `--no-commit` and `-m` operate on a single revert; combining them with
    // multiple commits would need a full multi-commit sequencer, so reject the
    // combination rather than silently misbehave.
    if args.commit.len() > 1 {
        if args.no_commit {
            return Err(RevertError::MultiCommitUnsupported(
                "--no-commit cannot be combined with multiple commits".to_string(),
            ));
        }
        if args.mainline.is_some() {
            return Err(RevertError::MultiCommitUnsupported(
                "-m/--mainline cannot be combined with multiple commits".to_string(),
            ));
        }
    }

    // Resolve every commit spec to a stable commit ID up front (failing fast on
    // a bad ref before any revert is applied). The pending queue persisted on a
    // conflict then holds commit IDs, not refs — so a branch/`HEAD` that moves
    // while the revert is paused cannot make `--continue`/`--skip` revert a
    // different commit than the one originally named (matching Git's sequencer).
    let mut resolved: Vec<ObjectHash> = Vec::with_capacity(args.commit.len());
    for spec in &args.commit {
        let id = resolve_commit(spec)
            .await
            .map_err(|_| RevertError::InvalidCommit(spec.clone()))?;
        resolved.push(id);
    }

    // SA-07a: without `--no-commit` the reversal is committed, so refuse before
    // any write when the index differs from HEAD's tree (staged add/modify/delete).
    if !args.no_commit {
        let index =
            Index::load(path::index()).map_err(|e| RevertError::IndexLoad(e.to_string()))?;
        let index_tree = crate::utils::tree::create_tree_from_index(&index)
            .map_err(|e| RevertError::LoadObject(e.to_string()))?;
        let head = Head::current_commit()
            .await
            .ok_or_else(|| RevertError::InvalidCommit("HEAD".to_string()))?;
        let head_commit: Commit =
            load_object(&head).map_err(|e| RevertError::LoadObject(e.to_string()))?;
        if index_tree.id != head_commit.tree_id {
            return Err(RevertError::LocalChangesWouldBeOverwritten);
        }
    }

    let reference = if args.reference {
        true
    } else if args.no_reference {
        false
    } else {
        match crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "revert.reference",
        )
        .await
        {
            Ok(Some(raw)) => {
                crate::internal::config::parse_git_config_bool(&raw).ok_or_else(|| {
                    RevertError::InvalidConfig(format!(
                        "bad boolean config value '{raw}' for 'revert.reference'"
                    ))
                })?
            }
            Ok(None) => false,
            Err(error) => {
                return Err(RevertError::ConfigRead(format!(
                    "failed to read config 'revert.reference': {error}"
                )));
            }
        }
    };

    // Revert each commit in order; each revert is applied relative to (and
    // committed onto) the HEAD produced by the previous one. A conflict stops the
    // sequence and records state (with the still-pending commit IDs) so
    // `--continue`/`--skip` can finish the rest.
    let params = RevertParams {
        mainline: args.mainline,
        no_commit: args.no_commit,
        signoff: args.signoff,
        reference,
        edit: args.edit,
        cleanup: args.cleanup.clone(),
        strategy_option: args.strategy_option.last().copied(),
    };
    let outcome = revert_sequence(&resolved, &params, None, 0).await?;
    // A clean run leaves no in-progress state to clear (cleanup is a no-op then).
    RevertState::cleanup()?;
    let (commit_str, revert_commit_id, total_files_changed) = outcome.ok_or_else(|| {
        RevertError::LoadObject(
            "revert completed without processing the required commit list".to_string(),
        )
    })?;
    Ok(RevertOutput {
        reverted_commit: commit_str.clone(),
        short_reverted: short_display_hash(&commit_str).to_string(),
        new_commit: revert_commit_id.as_ref().map(|id| id.to_string()),
        short_new: revert_commit_id
            .as_ref()
            .map(|id| short_display_hash(&id.to_string()).to_string()),
        no_commit: args.no_commit,
        files_changed: total_files_changed,
    })
}

/// Revert the already-resolved commit `ids` in order against the current HEAD
/// using `params`. `seed` is the already-completed
/// `(reverted_commit, revert_commit_id)` from a resumed sequence (so an empty
/// `ids` after `--continue` still reports a result), and `seed_files_changed`
/// accumulates onto it.
///
/// The queue carries resolved [`ObjectHash`] values (never re-run through the ref
/// resolver) so a branch/tag that moves while the revert is paused cannot
/// redirect the operation. On the first conflict, persists [`RevertState`]
/// carrying the **still-pending** commit IDs (as hex strings) as `remaining` and
/// returns `Conflicts`. On full success returns
/// `Some((last_reverted, last_revert_commit, total_files_changed))`, or `None`
/// only when both `ids` and `seed` are empty.
/// Parse the persisted `remaining` queue (hex commit IDs) back into
/// [`ObjectHash`] values WITHOUT going through the ref resolver, so a branch/tag
/// created with the same name as a stored hash cannot redirect a resumed revert.
fn parse_remaining_ids(remaining: &[String]) -> Result<Vec<ObjectHash>, RevertError> {
    remaining
        .iter()
        .map(|s| {
            crate::internal::object_format::parse_repo_oid(s).map_err(|e| {
                RevertError::LoadObject(format!(
                    "invalid pending commit id '{s}' in revert state: {e}"
                ))
            })
        })
        .collect()
}

async fn revert_sequence(
    ids: &[ObjectHash],
    params: &RevertParams,
    seed: Option<(String, Option<ObjectHash>)>,
    seed_files_changed: usize,
) -> Result<Option<(String, Option<ObjectHash>, usize)>, RevertError> {
    let mut last = seed;
    let mut total_files_changed = seed_files_changed;
    for (i, commit_id) in ids.iter().enumerate() {
        let orig_head = Head::current_commit().await.map(|h| h.to_string());
        match revert_single_commit(commit_id, params).await? {
            SingleRevertOutcome::Committed {
                revert_commit_id,
                files_changed,
            } => {
                total_files_changed += files_changed;
                last = Some((commit_id.to_string(), revert_commit_id));
            }
            SingleRevertOutcome::Conflicted { conflicted_paths } => {
                let (short_oid, subject) = revert_conflict_display(commit_id);
                if !params.no_commit
                    && let Some(orig_head) = orig_head
                {
                    RevertState {
                        orig_head,
                        reverted_commit: commit_id.to_string(),
                        signoff: params.signoff,
                        reference: params.reference,
                        edit: params.edit,
                        cleanup: params.cleanup.clone(),
                        strategy_option: params.strategy_option,
                        remaining: ids[(i + 1)..].iter().map(|h| h.to_string()).collect(),
                        stop_concluded: false,
                        conflicted_paths: conflicted_paths.clone(),
                    }
                    .save()?;
                    write_revert_merge_msg(
                        commit_id,
                        params.signoff,
                        params.reference,
                        &conflicted_paths,
                    )
                    .await?;
                }
                return Err(RevertError::Conflicts {
                    commit: short_oid,
                    subject,
                    paths: conflicted_paths.join(", "),
                    no_commit: params.no_commit,
                });
            }
        }
    }
    Ok(last.map(|(c, id)| (c, id, total_files_changed)))
}

/// `revert --continue`: require every conflict resolved (no markers staged),
/// then create the revert commit from the resolved index and clear the state.
async fn run_revert_continue() -> Result<RevertOutput, RevertError> {
    refuse_ambiguous_common_state()?;
    let state = RevertState::load_optional()?.ok_or(RevertError::NoRevertInProgress)?;
    if state.stop_concluded {
        // #477 HF-02: a later reset/commit already concluded this stop. Do not
        // record the current index as that revert; drain the remaining commits.
        RevertState::cleanup()?;
        if state.remaining.is_empty() {
            let commit_str = state.reverted_commit.clone();
            return Ok(RevertOutput {
                reverted_commit: commit_str.clone(),
                short_reverted: short_display_hash(&commit_str).to_string(),
                new_commit: None,
                short_new: None,
                no_commit: false,
                files_changed: 0,
            });
        }
        let remaining = parse_remaining_ids(&state.remaining)?;
        let params = RevertParams::for_sequence(
            state.signoff,
            state.reference,
            state.edit,
            state.cleanup.clone(),
            state.strategy_option,
        );
        let outcome = revert_sequence(&remaining, &params, None, 0).await?;
        let (commit_str, last_revert_commit, total_files_changed) = outcome.ok_or_else(|| {
            RevertError::LoadObject(
                "revert continuation lost the remaining sequence result".to_string(),
            )
        })?;
        return Ok(RevertOutput {
            reverted_commit: commit_str.clone(),
            short_reverted: short_display_hash(&commit_str).to_string(),
            new_commit: last_revert_commit.as_ref().map(|id| id.to_string()),
            short_new: last_revert_commit
                .as_ref()
                .map(|id| short_display_hash(&id.to_string()).to_string()),
            no_commit: false,
            files_changed: total_files_changed,
        });
    }

    // Refuse to finish while unmerged entries or conflict markers remain in the
    // index (the user must resolve conflicts and stage with `libra add`/`rm`).
    let index = Index::load(path::index()).map_err(|e| RevertError::IndexSave(e.to_string()))?;
    let unmerged =
        crate::command::cherry_pick::unmerged_index_paths().map_err(RevertError::IndexLoad)?;
    if !unmerged.is_empty() {
        return Err(RevertError::UnmergedIndex(unmerged));
    }
    for path in index.tracked_files() {
        let Some(key) = path.to_str() else { continue };
        if let Some(hash) = index.get_hash(key, 0)
            && let Ok(blob) = load_object::<Blob>(&hash)
            && String::from_utf8_lossy(&blob.data).contains(CONFLICT_MARKER)
        {
            return Err(RevertError::UnresolvedConflicts(path.display().to_string()));
        }
    }

    let orig_head = crate::internal::object_format::parse_repo_oid(&state.orig_head)
        .map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let reverted_commit_id = crate::internal::object_format::parse_repo_oid(&state.reverted_commit)
        .map_err(|e| RevertError::LoadObject(e.to_string()))?;

    // Build the revert commit from the (resolved) index tree.
    let tree_items: std::collections::HashMap<PathBuf, ObjectHash> = index
        .tracked_files()
        .into_iter()
        .filter_map(|p| {
            let key = p.to_str()?;
            index.get_hash(key, 0).map(|h| (p.clone(), h))
        })
        .collect();
    let files_changed = tree_items.len();
    let tree_modes: std::collections::HashMap<PathBuf, TreeItemMode> = index
        .tracked_files()
        .into_iter()
        .filter_map(|path| {
            let key = path.to_str()?;
            index
                .get(key, 0)
                .map(|entry| (path.clone(), index_mode_to_tree_item(entry.mode)))
        })
        .collect();
    let tree_id = build_tree_from_map(tree_items, &tree_modes).await?;
    let message = resolve_revert_message(
        &reverted_commit_id,
        state.signoff,
        state.reference,
        state.edit,
        state.cleanup.as_deref(),
    )
    .await?;
    let revert_commit_id = create_revert_commit(&orig_head, &tree_id, &message).await?;

    // The conflicted commit is now finished. Clear its state BEFORE draining the
    // rest of the sequence: if a remaining commit fails with a non-conflict error
    // (bad ref, merge without `-m`, editor failure), we must not leave stale
    // state pointing at the already-committed conflict (which a retry would
    // re-process). A remaining *conflict* re-saves fresh state inside
    // `revert_sequence`; a clean drain leaves no state behind.
    RevertState::cleanup()?;
    let remaining = parse_remaining_ids(&state.remaining)?;
    let params = RevertParams::for_sequence(
        state.signoff,
        state.reference,
        state.edit,
        state.cleanup.clone(),
        state.strategy_option,
    );
    let seed = Some((state.reverted_commit.clone(), Some(revert_commit_id)));
    let outcome = revert_sequence(&remaining, &params, seed, files_changed).await?;

    let (commit_str, last_revert_commit, total_files_changed) = outcome.ok_or_else(|| {
        RevertError::LoadObject(
            "revert continuation lost the completed conflict result".to_string(),
        )
    })?;
    Ok(RevertOutput {
        reverted_commit: commit_str.clone(),
        short_reverted: short_display_hash(&commit_str).to_string(),
        new_commit: last_revert_commit.as_ref().map(|id| id.to_string()),
        short_new: last_revert_commit
            .as_ref()
            .map(|id| short_display_hash(&id.to_string()).to_string()),
        no_commit: false,
        files_changed: total_files_changed,
    })
}

/// `revert --skip`: discard the current (conflicted) commit's partial changes by
/// restoring the working tree/index to the commit's start point, then continue
/// the sequence with the remaining commits.
async fn run_revert_skip() -> Result<RevertOutput, RevertError> {
    refuse_ambiguous_common_state()?;
    let state = RevertState::load_optional()?.ok_or(RevertError::NoRevertInProgress)?;

    // Ordinarily HEAD is still at `orig_head` (the conflict stopped before
    // committing), so restoring its tree drops the conflict markers. #477 HF-01:
    // once a later `reset` concluded the stop, HEAD is wherever that reset left
    // it — restoring `orig_head` would silently undo the user's chosen target —
    // so the skip cleans against the CURRENT HEAD and the remainder applies on
    // top of it.
    let restore_target = if state.stop_concluded {
        Head::current_commit()
            .await
            .ok_or_else(|| RevertError::LoadObject("failed to resolve HEAD".to_string()))?
            .to_string()
    } else {
        state.orig_head.clone()
    };
    restore_to_orig_head(&restore_target).await?;

    // Clear the skipped commit's state before draining the rest, so a non-conflict
    // error among the remaining commits cannot leave stale state (see
    // `run_revert_continue`). A remaining conflict re-saves fresh state.
    RevertState::cleanup()?;

    if state.remaining.is_empty() {
        // Nothing left after the skipped commit: the sequence is complete.
        let commit_str = state.reverted_commit.clone();
        return Ok(RevertOutput {
            reverted_commit: commit_str.clone(),
            short_reverted: short_display_hash(&commit_str).to_string(),
            new_commit: None,
            short_new: None,
            no_commit: false,
            files_changed: 0,
        });
    }

    let remaining = parse_remaining_ids(&state.remaining)?;
    let params = RevertParams::for_sequence(
        state.signoff,
        state.reference,
        state.edit,
        state.cleanup.clone(),
        state.strategy_option,
    );
    let outcome = revert_sequence(&remaining, &params, None, 0).await?;

    let (commit_str, last_revert_commit, total_files_changed) = outcome.ok_or_else(|| {
        RevertError::LoadObject(
            "revert skip completed without processing the remaining commits".to_string(),
        )
    })?;
    Ok(RevertOutput {
        reverted_commit: commit_str.clone(),
        short_reverted: short_display_hash(&commit_str).to_string(),
        new_commit: last_revert_commit.as_ref().map(|id| id.to_string()),
        short_new: last_revert_commit
            .as_ref()
            .map(|id| short_display_hash(&id.to_string()).to_string()),
        no_commit: false,
        files_changed: total_files_changed,
    })
}

/// Reset the index and working tree to `orig_head`'s tree and point HEAD there.
/// Shared by `--abort` (which then clears state) and `--skip` (which then
/// continues with the remaining commits). HEAD is already `orig_head` during a
/// conflict, so the `update_head` is a no-op for `--skip` and the reset target
/// for `--abort`.
async fn restore_to_orig_head(orig_head_str: &str) -> Result<(), RevertError> {
    let orig_head = crate::internal::object_format::parse_repo_oid(orig_head_str)
        .map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let commit: Commit =
        load_object(&orig_head).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let tree: Tree =
        load_object(&commit.tree_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let mut guard_keys = Vec::new();
    collect_revert_tree_guard_keys(&tree, "", &mut guard_keys)?;
    libra_core::utils::path_ntfs::guard_worktree_paths(&util::working_dir(), &guard_keys)
        .await
        .map_err(|error| RevertError::WriteWorktree(error.to_string()))?;
    let mut new_index = Index::new();
    rebuild_index_from_tree(&tree, &mut new_index, "")?;
    let current_index =
        Index::load(path::index()).map_err(|e| RevertError::IndexLoad(e.to_string()))?;
    crate::utils::index_ext::preserve_skip_worktree_from(&current_index, &mut new_index);
    reset_workdir_safely(&current_index, &new_index).await?;
    crate::utils::index_tx::publish(&new_index, &path::index())
        .map_err(|e| RevertError::IndexSave(e.to_string()))?;
    update_head(orig_head_str).await
}

/// Refuse a control action on a COMMON-storage revert sidecar whose owner
/// cannot be established (§C.4.3).
///
/// For a linked worktree the sidecar is in its own gitdir and is unambiguously
/// its own. For MAIN the local gitdir IS common storage, so a sidecar there
/// could have been written by a linked worktree that has since been removed —
/// and `--continue`/`--abort` would reset main's HEAD, index and working tree
/// from that state and then delete it. Refused BEFORE the load, so nothing is
/// read and nothing is deleted.
fn refuse_ambiguous_common_state() -> Result<(), RevertError> {
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    if scope.is_linked() {
        return Ok(());
    }
    if !crate::command::maintenance::repository_had_linked_worktrees() {
        return Ok(());
    }
    let gitdir = util::request_worktree_gitdir().map_err(|error| {
        RevertError::StateIo(format!(
            "cannot resolve this worktree's gitdir to check for ambiguous shared state: {error}"
        ))
    })?;
    let sidecar = gitdir.join("revert-state.json");
    if !sidecar.exists() {
        return Ok(());
    }
    // W2: a sidecar whose writer recorded main's scope is PROVEN main's and
    // stays operable; only an unmarked (old-binary) file keeps W1's guess.
    match crate::internal::sequencer::sidecar_recorded_owner(&sidecar) {
        Ok(Some(owner)) if owner.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(error) => return Err(RevertError::StateIo(error)),
    }
    Err(RevertError::StateIo(format!(
        "a revert state file exists at '{}' in COMMON storage, and this repository has \
         linked-worktree history, so it cannot be proven to be the main worktree's — \
         continuing or aborting it would reset this worktree from another worktree's state. \
         Inspect it with `libra worktree doctor`; remove it manually once you have confirmed \
         it is stale.",
        sidecar.display()
    )))
}

/// `revert --abort`: reset HEAD/index/worktree to the pre-revert commit and clear
/// the state.
async fn run_revert_abort() -> Result<RevertOutput, RevertError> {
    refuse_ambiguous_common_state()?;
    let state = RevertState::load_optional()?.ok_or(RevertError::NoRevertInProgress)?;
    restore_to_orig_head(&state.orig_head).await?;
    RevertState::cleanup()?;

    let commit_str = state.reverted_commit.clone();
    Ok(RevertOutput {
        reverted_commit: commit_str.clone(),
        short_reverted: short_display_hash(&commit_str).to_string(),
        new_commit: None,
        short_new: None,
        no_commit: false,
        files_changed: 0,
    })
}

// ── Rendering ────────────────────────────────────────────────────────

fn render_revert_output(result: &RevertOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("revert", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    if let Some(short_new) = &result.short_new {
        println!("[{}] Revert commit {}", short_new, result.short_reverted,);
    } else if result.no_commit {
        // `-n`/`--no-commit`: the inverse changes are staged for a manual commit.
        println!("Changes staged for revert. Use 'libra commit' to finalize.");
    } else {
        // A control verb (`--abort`, or `--skip` with nothing left in the
        // sequence) finished without creating a revert commit.
        println!("Revert finished; no revert commit created.");
    }
    Ok(())
}

// ── Conflict-sequencer state ─────────────────────────────────────────

/// Conflict marker that introduces the "ours" side of a 3-way conflict.
const CONFLICT_MARKER: &str = "<<<<<<<";

/// Persisted state for an in-progress conflicted revert (`.libra/revert-state.json`),
/// mirroring merge's file-based state so `revert --continue`/`--abort` can finish
/// or unwind the revert.
/// This worktree's revert sidecar, for the §C.5 pseudo-ref projection:
/// `(ORIG_HEAD, REVERT_HEAD)`. Read-only; the tuple keeps `RevertState`
/// private, since the projection needs exactly these two fields.
/// The SEMANTIC OID fields of this gitdir's `revert-state.json`, for GC root
/// collection (plan-20260714 §C.4.3). Same contract as
/// `merge::merge_state_gc_oids`: typed fields only, never text.
pub(crate) fn revert_state_gc_oids(
    gitdir: &std::path::Path,
) -> Result<Option<Vec<(&'static str, String)>>, String> {
    Ok(
        revert_state_for_pseudo_refs(gitdir)?.map(|(orig_head, reverted_commit)| {
            vec![
                ("orig_head", orig_head),
                ("reverted_commit", reverted_commit),
            ]
        }),
    )
}

pub(crate) fn revert_state_for_pseudo_refs(
    gitdir: &std::path::Path,
) -> Result<Option<(String, String)>, String> {
    let path = gitdir.join("revert-state.json");
    if !path.exists() {
        return Ok(None);
    }
    let data = std::fs::read_to_string(&path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let state: RevertState = serde_json::from_str(&data)
        .map_err(|error| format!("failed to parse {}: {error}", path.display()))?;
    Ok(Some((state.orig_head, state.reverted_commit)))
}

#[derive(Debug, Serialize, Deserialize)]
struct RevertState {
    /// HEAD at the time the revert started — the `--abort` reset target and the
    /// parent of the eventual revert commit.
    orig_head: String,
    /// The commit being reverted (for the `--continue` revert message).
    reverted_commit: String,
    /// Whether `--signoff` was requested, so `--continue` reproduces the trailer.
    signoff: bool,
    /// Whether `--reference` / `revert.reference` was requested, so `--continue`,
    /// `--skip`, and conflict `commit -a` reproduce the reference message format.
    #[serde(default)]
    reference: bool,
    /// Whether `--edit` was requested, so `--continue` opens the editor too.
    #[serde(default)]
    edit: bool,
    /// Message-cleanup policy replayed by `--continue` and later commits.
    #[serde(default)]
    cleanup: Option<String>,
    /// Effective (last supplied) `-X` side preference.
    #[serde(default)]
    strategy_option: Option<MergeFavor>,
    /// Commit specs still to revert after the current (conflicted) one — drained
    /// by `--continue`/`--skip`. Empty when the conflict was the last in the
    /// sequence. `#[serde(default)]` keeps older state files loadable.
    #[serde(default)]
    remaining: Vec<String>,
    /// #477 HF-01: whether the stopped commit was concluded from outside the
    /// revert (a later `reset`, and from HF-29 a later `commit`). The remaining
    /// sequence is kept; `--continue` consuming this marker is HF-02.
    /// `#[serde(default)]` keeps older state files loadable.
    #[serde(default)]
    stop_concluded: bool,
    /// Paths left with conflict markers for the user to resolve.
    conflicted_paths: Vec<String>,
}

impl RevertState {
    fn path() -> PathBuf {
        // Part C W1 (§C.4.2/§C.4.3): an in-progress revert is per-worktree state
        // (it belongs to the worktree whose index holds the conflict), so it
        // lives in THIS worktree's gitdir. Identical path for the main worktree,
        // where local and common storage coincide — so an in-progress revert
        // started by an older binary (which wrote common storage) is still found
        // there after upgrade.
        util::request_worktree_gitdir_strict().join("revert-state.json")
    }

    fn load_optional() -> Result<Option<Self>, RevertError> {
        let path = Self::path();
        if !path.exists() {
            return Ok(None);
        }
        let data = fs::read_to_string(&path).map_err(|e| RevertError::StateIo(e.to_string()))?;
        serde_json::from_str(&data)
            .map(Some)
            .map_err(|e| RevertError::StateIo(e.to_string()))
    }

    fn save(&self) -> Result<(), RevertError> {
        let _lock = RevertStateLock::acquire().map_err(RevertError::StateIo)?;
        self.save_locked()
    }

    /// [`Self::save`] for a caller that already holds [`RevertStateLock`].
    fn save_locked(&self) -> Result<(), RevertError> {
        let path = Self::path();
        // Record the writer's scope (W2, ADR-0714-08) — see MergeState::save.
        let mut value =
            serde_json::to_value(self).map_err(|e| RevertError::StateIo(e.to_string()))?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "owner_scope".to_string(),
                serde_json::Value::String(
                    crate::internal::worktree_scope::WorktreeScope::for_request()
                        .storage_key()
                        .to_string(),
                ),
            );
        }
        let data =
            serde_json::to_vec_pretty(&value).map_err(|e| RevertError::StateIo(e.to_string()))?;
        // Atomic + fsynced write (lore.md §7.7): recovery-critical sequencer
        // state must never be left truncated by a crash.
        crate::utils::atomic_write::write_atomic(&path, &data, true)
            .map_err(|e| RevertError::StateIo(e.to_string()))
    }

    fn cleanup() -> Result<(), RevertError> {
        let _lock = RevertStateLock::acquire().map_err(RevertError::StateIo)?;
        Self::cleanup_locked()
    }

    /// [`Self::cleanup`] for a caller that already holds [`RevertStateLock`].
    fn cleanup_locked() -> Result<(), RevertError> {
        let path = Self::path();
        let existed = path.exists();
        // Durable (§C.10): a resurrected revert-state replays a revert the
        // user already concluded.
        crate::utils::atomic_write::remove_durably(&path)
            .map_err(|e| RevertError::StateIo(format!("{}: {e}", path.display())))?;
        if existed {
            remove_revert_merge_msg()?;
        }
        Ok(())
    }
}

fn revert_merge_msg_path() -> PathBuf {
    util::request_worktree_gitdir_strict().join("MERGE_MSG")
}

async fn write_revert_merge_msg(
    reverted_commit_id: &ObjectHash,
    signoff: bool,
    reference: bool,
    conflicted_paths: &[String],
) -> Result<(), RevertError> {
    let comment_char = resolve_comment_char_strict().await?;
    let mut message = build_revert_message(reverted_commit_id, signoff, reference).await?;
    if !message.ends_with('\n') {
        message.push('\n');
    }
    if !conflicted_paths.is_empty() {
        message.push('\n');
        message.push(comment_char);
        message.push_str(" Conflicts:\n");
        for path in conflicted_paths {
            message.push(comment_char);
            message.push('\t');
            message.push_str(path);
            message.push('\n');
        }
    }
    let path = revert_merge_msg_path();
    crate::utils::atomic_write::write_atomic(&path, message.as_bytes(), true)
        .map_err(|e| RevertError::StateIo(format!("{}: {e}", path.display())))
}

fn remove_revert_merge_msg() -> Result<(), RevertError> {
    let path = revert_merge_msg_path();
    if path.exists() {
        crate::utils::atomic_write::remove_durably(&path)
            .map_err(|e| RevertError::StateIo(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

/// Return the default revert commit message when this worktree holds an
/// active, non-concluded stopped revert (`SAA-05` / `t7512#42` TC-2807), or
/// `Ok(None)` when no revert stop is awaiting resolution.
pub(crate) async fn active_revert_default_message() -> Result<Option<String>, String> {
    refuse_ambiguous_common_state().map_err(|e| e.to_string())?;
    let Some(state) = RevertState::load_optional().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if state.stop_concluded {
        return Ok(None);
    }
    let reverted_commit_id = crate::internal::object_format::parse_repo_oid(&state.reverted_commit)
        .map_err(|e| {
            format!(
                "invalid reverted_commit '{}' in revert state: {e}",
                state.reverted_commit
            )
        })?;
    let msg = build_revert_message(&reverted_commit_id, state.signoff, state.reference)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(msg))
}

/// End the revert item a stopped sequence is sitting on, because a later
/// `reset` concluded it (ADR-HF-03 items 1 and 4, #477 HF-01).
///
/// Removes the sidecar when nothing remains to revert, otherwise keeps the
/// remaining commits and records `stop_concluded` (an additive
/// `#[serde(default)]` field, so older binaries still read the file).
/// Write raw sidecar bytes. Test-seam only: `reset`'s
/// `LIBRA_TEST_RESET_START_SEQUENCE_AFTER_RESET` uses it to simulate a revert
/// that starts after the reset finished.
pub(crate) fn write_state_for_test(bytes: &[u8]) -> Result<(), String> {
    let path = RevertState::path();
    let _lock = RevertStateLock::acquire()?;
    fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn snapshot_stopped_revert() -> Result<Option<Vec<u8>>, String> {
    // Reset must honor the same common-storage ownership rule as control verbs.
    refuse_ambiguous_common_state().map_err(|error| error.to_string())?;
    let path = RevertState::path();
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Conclude exactly the sidecar `snapshot` holds.
///
/// Two things make this a compare-and-swap rather than a check-then-act
/// (Codex R5/R6): the exclusive [`RevertStateLock`] is held across the whole
/// read/validate/write — and every other mutator ([`RevertState::save`],
/// [`RevertState::cleanup`]) takes the same lock, so no protocol participant
/// can interleave — and the file's bytes must still equal `snapshot`, so a
/// revert that started before we got the lock keeps its own state. The caller
/// snapshots BEFORE its reset, so a revert started after the reset is never
/// concluded by it.
pub(crate) async fn conclude_stopped_revert(
    snapshot: Vec<u8>,
) -> Result<crate::internal::sequencer::ExternalConclusion, String> {
    use crate::internal::sequencer::ExternalConclusion;

    let path = RevertState::path();
    let state: RevertState = serde_json::from_slice(&snapshot)
        .map_err(|e| format!("failed to read the stopped revert state: {e}"))?;
    if state.stop_concluded && !state.remaining.is_empty() {
        return Ok(ExternalConclusion::Marked);
    }
    conclude_ready_seam()?;
    let _lock = RevertStateLock::acquire()?;
    revert_reclaim_race_seam(&path)?;
    // Only a changed or vanished sidecar means someone else owns the revert
    // now. Any other read error is a real failure: it must reach `reset`'s
    // warning (naming `libra revert --abort`) rather than masquerade as
    // `Superseded` and leave the stop behind silently (Codex R8).
    match fs::read(&path) {
        Ok(current) if current == snapshot => {}
        Ok(_) => return Ok(ExternalConclusion::Superseded),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExternalConclusion::Superseded);
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    // Linked-worktree history can change while reset moves the tree. Recheck
    // ownership under the mutation lock after matching the original bytes.
    refuse_ambiguous_common_state().map_err(|error| error.to_string())?;
    // Revert records textual conflicts as unmerged stages 1/2/3 (or legacy
    // stage-0 marker blobs when a user stages unresolved markers). A soft reset
    // can leave those intact. Check the observed stop's paths while its sidecar
    // is locked, before removing the user's abort recovery or marking the item
    // concluded.
    let index = Index::load(path::index()).map_err(|error| {
        format!("could not read the index to check the stopped revert: {error}")
    })?;
    for conflict_path in &state.conflicted_paths {
        if index.get(conflict_path, 1).is_some()
            || index.get(conflict_path, 2).is_some()
            || index.get(conflict_path, 3).is_some()
        {
            return Err(format!(
                "unmerged entries remain in '{conflict_path}'; stopped revert was preserved. Resolve the conflict and stage it with 'libra add' before continuing"
            ));
        }
        let Some(hash) = index.get_hash(conflict_path, 0) else {
            // Removing the path from the index is a valid conflict resolution.
            continue;
        };
        let blob = load_object::<Blob>(&hash).map_err(|error| {
            format!(
                "could not read staged blob {hash} for '{conflict_path}': {error}; repair the missing or corrupt object before concluding the stopped revert"
            )
        })?;
        if String::from_utf8_lossy(&blob.data).contains(CONFLICT_MARKER) {
            return Err(format!(
                "staged conflict markers remain in '{conflict_path}'; stopped revert was preserved. Resolve the conflict and stage it with 'libra add' before continuing"
            ));
        }
    }
    if state.remaining.is_empty() {
        RevertState::cleanup_locked().map_err(|e| e.to_string())?;
        return Ok(ExternalConclusion::Cleared);
    }
    RevertState {
        stop_concluded: true,
        ..state
    }
    .save_locked()
    .map_err(|e| e.to_string())?;
    remove_revert_merge_msg().map_err(|e| e.to_string())?;
    Ok(ExternalConclusion::Marked)
}

/// Exclusive advisory lock for `revert-state.json`, held across every mutation
/// of the sidecar so the conclusion's validate-then-write cannot interleave
/// with a fresh revert's write (#477 HF-01, Codex R6/R9). It uses std file
/// locking — `flock` on Unix, `LockFileEx` on Windows — like
/// `internal::layer::layer_mutation_lock`, so the exclusion holds on every
/// release platform. A second acquisition, in this process or another, waits
/// for the guard to drop.
pub(crate) struct RevertStateLock {
    file: std::fs::File,
}

impl RevertStateLock {
    pub(crate) fn lock_path() -> PathBuf {
        RevertState::path().with_extension("lock")
    }

    fn open_lock_file() -> Result<std::fs::File, String> {
        let path = Self::lock_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(crate) fn acquire() -> Result<Self, String> {
        let file = Self::open_lock_file()?;
        file.lock()
            .map_err(|e| format!("failed to lock the revert state: {e}"))?;
        Ok(Self { file })
    }

    /// Non-blocking acquisition, used by the test that proves exclusion.
    #[cfg(test)]
    fn try_acquire() -> Result<Option<Self>, String> {
        let file = Self::open_lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(format!("failed to lock the revert state: {e}"))
            }
        }
    }
}

impl Drop for RevertStateLock {
    fn drop(&mut self) {
        // Closing the handle releases the lock too; unlocking first makes the
        // release explicit and immediate on every platform.
        let _ = self.file.unlock();
    }
}

/// `LIBRA_TEST`-gated seam: create the file named by
/// `LIBRA_TEST_REVERT_CONCLUDE_READY_FILE` once the snapshot is taken and just
/// before the lock is requested, so a cross-process test can hold the lock and
/// replace the sidecar knowing this conclusion already read the old one.
fn conclude_ready_seam() -> Result<(), String> {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return Ok(());
    }
    let Some(marker) = std::env::var_os("LIBRA_TEST_REVERT_CONCLUDE_READY_FILE") else {
        return Ok(());
    };
    fs::write(&marker, b"ready").map_err(|e| format!("{}: {e}", Path::new(&marker).display()))
}

/// `LIBRA_TEST`-gated seam that rewrites the sidecar between the conclusion's
/// read and its fenced write, making the quit/reclaim race deterministic.
fn revert_reclaim_race_seam(path: &Path) -> Result<(), String> {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return Ok(());
    }
    // Make the fenced re-read fail with a REAL I/O error (reading a directory
    // fails on every platform and even as root), so the error mapping above is
    // exercised through `fs::read` itself rather than a faked `Err`.
    if std::env::var_os("LIBRA_TEST_REVERT_UNREADABLE_BEFORE_CONCLUDE").is_some() {
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        return fs::create_dir(path).map_err(|e| format!("{}: {e}", path.display()));
    }
    let Some(contents) = std::env::var_os("LIBRA_TEST_REVERT_RECLAIM_BEFORE_CONCLUDE") else {
        return Ok(());
    };
    fs::write(path, contents.as_encoded_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Unmerged stage data and worktree marker payload for one conflicted path
/// produced by a 3-way revert (`GIC-04` / `#638` / `TC-2804`).
struct RevertConflictEntry {
    path: PathBuf,
    /// Stage 1 (base = reverted commit's blob & mode, if present).
    base: Option<(ObjectHash, TreeItemMode)>,
    /// Stage 2 (ours = current HEAD's blob & mode, if present).
    ours: Option<(ObjectHash, TreeItemMode)>,
    /// Stage 3 (theirs = parent commit's blob & mode, if present).
    theirs: Option<(ObjectHash, TreeItemMode)>,
    /// Rendered conflict-marker blob and mode materialized in the working tree.
    rendered_hash: ObjectHash,
    rendered_mode: TreeItemMode,
}

/// Result of reverting one commit against the current worktree.
enum SingleRevertOutcome {
    Committed {
        revert_commit_id: Option<ObjectHash>,
        files_changed: usize,
    },
    Conflicted {
        conflicted_paths: Vec<String>,
    },
}

/// Content-level 3-way merge for a path that diverged since the reverted commit:
/// base = the reverted commit's blob (or empty when that commit deleted the
/// path), ours = the current blob, and theirs = the parent's blob (the revert
/// target). Returns the resulting blob hash and whether it remains conflicted.
#[allow(clippy::too_many_arguments)]
fn three_way_revert_blob(
    path: &Path,
    reverted_hash: Option<ObjectHash>,
    current_hash: ObjectHash,
    parent_hash: Option<ObjectHash>,
    favor: Option<MergeFavor>,
    default_driver: Option<&str>,
    conflict_style: merge::ConflictStyle,
    labels: &merge::GitConflictLabels,
) -> Result<(ObjectHash, bool), RevertError> {
    let reverted_data = match reverted_hash {
        Some(reverted_hash) => {
            let reverted: Blob =
                load_object(&reverted_hash).map_err(|e| RevertError::LoadObject(e.to_string()))?;
            reverted.data
        }
        None => Vec::new(),
    };
    let current: Blob =
        load_object(&current_hash).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let parent_data = match parent_hash {
        Some(h) => {
            load_object::<Blob>(&h)
                .map_err(|e| RevertError::LoadObject(e.to_string()))?
                .data
        }
        None => Vec::new(),
    };
    let driver = merge::builtin_merge_driver_for_path(path, default_driver);
    let (bytes, conflicted) = match merge::merge_bytes_with_refined_driver_labeled(
        driver,
        &reverted_data,
        &current.data,
        &parent_data,
        favor,
        conflict_style,
        0,
        labels.as_marker_labels(),
    )
    .map_err(RevertError::SaveObject)?
    {
        merge::BuiltinMergeOutcome::Clean(bytes) => (bytes, false),
        merge::BuiltinMergeOutcome::Conflict(bytes) => (bytes, true),
    };
    let blob = Blob::from_content_bytes(bytes);
    save_object(&blob, &blob.id).map_err(|e| RevertError::SaveObject(e.to_string()))?;
    Ok((blob.id, conflicted))
}

// ── Internal logic ───────────────────────────────────────────────────

/// The per-commit knobs that drive a single revert, decoupled from `RevertArgs`
/// so the same logic serves the initial run and the `--continue`/`--skip`
/// sequence drain (where `mainline`/`no_commit` never apply and `signoff`/`edit`
/// come from the persisted [`RevertState`]).
#[derive(Clone)]
struct RevertParams {
    mainline: Option<usize>,
    no_commit: bool,
    signoff: bool,
    reference: bool,
    edit: bool,
    cleanup: Option<String>,
    strategy_option: Option<MergeFavor>,
}

impl RevertParams {
    /// Knobs for draining a `--continue`/`--skip` sequence: always commit, never
    /// a mainline, carrying the original `--signoff`/`--reference`/`--edit` choices.
    fn for_sequence(
        signoff: bool,
        reference: bool,
        edit: bool,
        cleanup: Option<String>,
        strategy_option: Option<MergeFavor>,
    ) -> Self {
        Self {
            mainline: None,
            no_commit: false,
            signoff,
            reference,
            edit,
            cleanup,
            strategy_option,
        }
    }
}

async fn revert_single_commit(
    commit_id: &ObjectHash,
    params: &RevertParams,
) -> Result<SingleRevertOutcome, RevertError> {
    let reverted_commit: Commit =
        load_object(commit_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let labels = merge::GitConflictLabels::for_revert(commit_id, &reverted_commit.message);

    // Select the baseline parent to diff against. A merge commit (>1 parent)
    // requires `-m <n>` to pick the mainline; a non-merge commit rejects `-m`.
    // The generated revert still records a single parent (the current HEAD).
    let parents = &reverted_commit.parent_commit_ids;
    let parent_commit_id = match (parents.len(), params.mainline) {
        (0, None) => return revert_root_commit(commit_id, params).await,
        (0, Some(_)) | (1, Some(_)) => {
            return Err(RevertError::MainlineForNonMerge(commit_id.to_string()));
        }
        (1, None) => parents[0],
        (_, None) => return Err(RevertError::MainlineRequired(commit_id.to_string())),
        (count, Some(mainline)) => {
            if mainline < 1 || mainline > count {
                return Err(RevertError::InvalidMainline {
                    commit: commit_id.to_string(),
                    mainline,
                    parents: count,
                });
            }
            parents[mainline - 1]
        }
    };

    let parent_commit: Commit =
        load_object(&parent_commit_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;

    let current_head_commit_id = Head::current_commit()
        .await
        .ok_or_else(|| RevertError::LoadObject("could not get current HEAD commit".into()))?;
    let current_commit: Commit =
        load_object(&current_head_commit_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;

    let current_tree: Tree =
        load_object(&current_commit.tree_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let reverted_tree: Tree = load_object(&reverted_commit.tree_id)
        .map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let parent_tree: Tree =
        load_object(&parent_commit.tree_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;

    let mut guard_keys = Vec::new();
    collect_revert_tree_guard_keys(&current_tree, "", &mut guard_keys)?;
    collect_revert_tree_guard_keys(&reverted_tree, "", &mut guard_keys)?;
    collect_revert_tree_guard_keys(&parent_tree, "", &mut guard_keys)?;
    libra_core::utils::path_ntfs::guard_worktree_paths(&util::working_dir(), &guard_keys)
        .await
        .map_err(|error| RevertError::WriteWorktree(error.to_string()))?;

    let mut current_files: std::collections::HashMap<_, _> =
        current_tree.get_plain_items()?.into_iter().collect();
    let reverted_files: std::collections::HashMap<_, _> =
        reverted_tree.get_plain_items()?.into_iter().collect();
    let parent_files: std::collections::HashMap<_, _> =
        parent_tree.get_plain_items()?.into_iter().collect();
    // Modes travel with the hashes: the revert result tree and the materialized
    // worktree must keep each entry's executable/symlink mode (plan issues/470
    // FM-02) instead of collapsing everything to a plain blob.
    let mut current_modes: std::collections::HashMap<PathBuf, TreeItemMode> = current_tree
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, _, mode)| (path, mode))
        .collect();
    let reverted_modes: std::collections::HashMap<PathBuf, TreeItemMode> = reverted_tree
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, _, mode)| (path, mode))
        .collect();
    let parent_modes: std::collections::HashMap<PathBuf, TreeItemMode> = parent_tree
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, _, mode)| (path, mode))
        .collect();

    let modifies_existing_path = reverted_files.iter().any(|(path, reverted_hash)| {
        let parent_hash = parent_files.get(path);
        Some(*reverted_hash) != parent_hash.copied()
            && current_files.get(path) != Some(reverted_hash)
            && current_files.contains_key(path)
    });
    let restores_divergent_deleted_path = parent_files.iter().any(|(path, parent_hash)| {
        !reverted_files.contains_key(path)
            && current_files
                .get(path)
                .is_some_and(|current_hash| current_hash != parent_hash)
    });
    let needs_content_driver = modifies_existing_path || restores_divergent_deleted_path;
    let default_driver = if needs_content_driver {
        merge::read_merge_default_driver()
            .await
            .map_err(RevertError::MergeDriverConfigRead)?
    } else {
        None
    };
    let (conflict_style, deferred_conflict_style_error) = if needs_content_driver {
        match merge::conflict_style_from_config().await {
            Ok(style) => (style, None),
            Err(error) => (merge::ConflictStyle::Merge, Some(error)),
        }
    } else {
        (merge::ConflictStyle::Merge, None)
    };

    let mut files_changed: usize = 0;
    let mut conflicted_paths: Vec<String> = Vec::new();
    let mut conflicted_entries: Vec<RevertConflictEntry> = Vec::new();

    for (path, &reverted_hash) in &reverted_files {
        let parent_hash = parent_files.get(path);

        if Some(&reverted_hash) == parent_hash {
            continue;
        }

        // A path that no longer matches the reverted commit diverged since: do a
        // content 3-way merge (base = reverted, ours = current, theirs = parent)
        // and record a conflict (with markers in the worktree) when both sides
        // touched overlapping regions.
        if current_files.get(path) != Some(&reverted_hash)
            && let Some(favor) = params.strategy_option
            && (!current_files.contains_key(path) || parent_hash.is_none())
        {
            let selected = match favor {
                MergeFavor::Ours => current_files.get(path).copied(),
                MergeFavor::Theirs => parent_hash.copied(),
            };
            let selected_mode = match favor {
                MergeFavor::Ours => current_modes.get(path).copied(),
                MergeFavor::Theirs => parent_modes.get(path).copied(),
            };
            let previous = match selected {
                Some(hash) => current_files.insert(path.clone(), hash),
                None => current_files.remove(path),
            };
            match selected_mode {
                Some(mode) if selected.is_some() => {
                    current_modes.insert(path.clone(), mode);
                }
                _ => {
                    current_modes.remove(path);
                }
            }
            if previous != selected {
                files_changed += 1;
            }
            continue;
        }

        if current_files.get(path) != Some(&reverted_hash) && current_files.contains_key(path) {
            let current_hash = current_files[path];
            let (merged_hash, conflicted) = three_way_revert_blob(
                path,
                Some(reverted_hash),
                current_hash,
                parent_hash.copied(),
                params.strategy_option,
                default_driver.as_deref(),
                conflict_style,
                &labels,
            )?;
            let merged_mode = merged_tree_mode(
                current_modes.get(path).copied(),
                reverted_modes.get(path).copied(),
                parent_modes.get(path).copied(),
            );
            let ours_mode = current_modes
                .get(path)
                .copied()
                .unwrap_or(TreeItemMode::Blob);
            let base_mode = reverted_modes
                .get(path)
                .copied()
                .unwrap_or(TreeItemMode::Blob);
            current_files.insert(path.clone(), merged_hash);
            current_modes.insert(path.clone(), merged_mode);
            files_changed += 1;
            if conflicted {
                conflicted_paths.push(path.display().to_string());
                conflicted_entries.push(RevertConflictEntry {
                    path: path.clone(),
                    base: Some((reverted_hash, base_mode)),
                    ours: Some((current_hash, ours_mode)),
                    theirs: parent_hash.copied().map(|hash| {
                        (
                            hash,
                            parent_modes
                                .get(path)
                                .copied()
                                .unwrap_or(TreeItemMode::Blob),
                        )
                    }),
                    rendered_hash: merged_hash,
                    rendered_mode: merged_mode,
                });
            }
            continue;
        }

        if let Some(parent_hash) = parent_hash {
            if current_files.insert(path.clone(), *parent_hash) != Some(*parent_hash) {
                files_changed += 1;
            }
            current_modes.insert(
                path.clone(),
                parent_modes
                    .get(path)
                    .copied()
                    .unwrap_or(TreeItemMode::Blob),
            );
        } else if current_files.remove(path).is_some() {
            current_modes.remove(path);
            files_changed += 1;
        }
    }

    for (path, &parent_hash) in &parent_files {
        if !reverted_files.contains_key(path) {
            let current_hash = current_files.get(path).copied();
            if let Some(current_hash) = current_hash
                && current_hash != parent_hash
            {
                let driver = merge::builtin_merge_driver_for_path(path, default_driver.as_deref());
                if driver != merge::BuiltinMergeDriver::Text {
                    let (merged_hash, conflicted) = three_way_revert_blob(
                        path,
                        None,
                        current_hash,
                        Some(parent_hash),
                        params.strategy_option,
                        default_driver.as_deref(),
                        conflict_style,
                        &labels,
                    )?;
                    let merged_mode = merged_tree_mode(
                        current_modes.get(path).copied(),
                        reverted_modes.get(path).copied(),
                        parent_modes.get(path).copied(),
                    );
                    let ours_mode = current_modes
                        .get(path)
                        .copied()
                        .unwrap_or(TreeItemMode::Blob);
                    let theirs_mode = parent_modes
                        .get(path)
                        .copied()
                        .unwrap_or(TreeItemMode::Blob);
                    current_files.insert(path.clone(), merged_hash);
                    current_modes.insert(path.clone(), merged_mode);
                    files_changed += 1;
                    if conflicted {
                        conflicted_paths.push(path.display().to_string());
                        conflicted_entries.push(RevertConflictEntry {
                            path: path.clone(),
                            base: None,
                            ours: Some((current_hash, ours_mode)),
                            theirs: Some((parent_hash, theirs_mode)),
                            rendered_hash: merged_hash,
                            rendered_mode: merged_mode,
                        });
                    }
                    continue;
                }
                // The implicit text fallback keeps the pre-MG-08 add/add
                // inverse behavior: -X ours retains current, otherwise the
                // deleted path is restored from the selected parent.
                if let Some(favor) = params.strategy_option {
                    if favor == MergeFavor::Theirs {
                        if current_files.insert(path.clone(), parent_hash) != Some(parent_hash) {
                            files_changed += 1;
                        }
                        current_modes.insert(
                            path.clone(),
                            parent_modes
                                .get(path)
                                .copied()
                                .unwrap_or(TreeItemMode::Blob),
                        );
                    }
                    continue;
                }
            }
            if current_files.insert(path.clone(), parent_hash) != Some(parent_hash) {
                files_changed += 1;
            }
            current_modes.insert(
                path.clone(),
                parent_modes
                    .get(path)
                    .copied()
                    .unwrap_or(TreeItemMode::Blob),
            );
        }
    }

    if !conflicted_paths.is_empty()
        && let Some(error) = deferred_conflict_style_error
    {
        return Err(match error {
            merge::ConflictStyleError::Invalid(value) => RevertError::InvalidConflictStyle(value),
            merge::ConflictStyleError::Read(detail) => RevertError::ConflictStyleRead(detail),
        });
    }

    let current_index =
        Index::load(path::index()).map_err(|e| RevertError::IndexLoad(e.to_string()))?;

    // Conflicts: record unmerged index stages 1/2/3 (base/ours/theirs) and write
    // conflict-marker blobs to the working tree; stop before committing so the
    // user can resolve and `--continue`.
    if !conflicted_entries.is_empty() {
        let conflicted_set: HashSet<PathBuf> = conflicted_entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let mut new_index = Index::new();
        let mut clean_paths: Vec<PathBuf> = current_files
            .keys()
            .filter(|path| !conflicted_set.contains(*path))
            .cloned()
            .collect();
        clean_paths.sort();
        for path in clean_paths {
            let hash = current_files[&path];
            let mode = current_modes
                .get(&path)
                .copied()
                .unwrap_or(TreeItemMode::Blob);
            add_index_entry_with_stage(&mut new_index, &path, hash, 0, mode)?;
        }
        for entry in &conflicted_entries {
            if let Some((hash, mode)) = entry.base {
                add_index_entry_with_stage(&mut new_index, &entry.path, hash, 1, mode)?;
            }
            if let Some((hash, mode)) = entry.ours {
                add_index_entry_with_stage(&mut new_index, &entry.path, hash, 2, mode)?;
            }
            if let Some((hash, mode)) = entry.theirs {
                add_index_entry_with_stage(&mut new_index, &entry.path, hash, 3, mode)?;
            }
        }
        crate::utils::index_ext::preserve_skip_worktree_from(&current_index, &mut new_index);
        reset_workdir_safely_with_conflicts(&current_index, &new_index, &conflicted_entries)
            .await?;
        crate::utils::index_tx::publish(&new_index, &path::index())
            .map_err(|e| RevertError::IndexSave(e.to_string()))?;
        return Ok(SingleRevertOutcome::Conflicted { conflicted_paths });
    }

    let final_tree_id = build_tree_from_map(current_files, &current_modes).await?;
    let final_tree: Tree =
        load_object(&final_tree_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;

    // Resolve the (possibly `--edit`-ed) commit message BEFORE mutating the
    // working tree, so an editor failure on a clean revert leaves nothing
    // applied. `--no-commit` needs no message.
    let prepared_message = if !params.no_commit {
        Some(
            resolve_revert_message(
                commit_id,
                params.signoff,
                params.reference,
                params.edit,
                params.cleanup.as_deref(),
            )
            .await?,
        )
    } else {
        None
    };

    validate_revert_tree_entries(&final_tree)?;
    let mut new_index = Index::new();
    rebuild_index_from_tree(&final_tree, &mut new_index, "")?;
    crate::utils::index_ext::preserve_skip_worktree_from(&current_index, &mut new_index);
    reset_workdir_safely(&current_index, &new_index).await?;
    crate::utils::index_tx::publish(&new_index, &path::index())
        .map_err(|e| RevertError::IndexSave(e.to_string()))?;

    let revert_commit_id = match prepared_message {
        Some(message) => {
            Some(create_revert_commit(&current_head_commit_id, &final_tree_id, &message).await?)
        }
        None => None, // `--no-commit`
    };
    Ok(SingleRevertOutcome::Committed {
        revert_commit_id,
        files_changed,
    })
}

async fn build_tree_from_map(
    files: std::collections::HashMap<PathBuf, ObjectHash>,
    modes: &std::collections::HashMap<PathBuf, TreeItemMode>,
) -> Result<ObjectHash, RevertError> {
    fn build_subtree(
        paths: &std::collections::HashMap<PathBuf, ObjectHash>,
        modes: &std::collections::HashMap<PathBuf, TreeItemMode>,
        current_dir: &PathBuf,
    ) -> Result<Tree, RevertError> {
        let mut tree_items = Vec::new();
        let mut subdirs = std::collections::HashMap::new();
        for (path, hash) in paths {
            if let Ok(relative_path) = path.strip_prefix(current_dir) {
                if relative_path.components().count() == 1 {
                    tree_items.push(git_internal::internal::object::tree::TreeItem {
                        mode: modes.get(path).copied().unwrap_or(TreeItemMode::Blob),
                        name: path_to_utf8(relative_path)?.to_string(),
                        id: *hash,
                    });
                } else {
                    let subdir_component = relative_path.components().next().ok_or_else(|| {
                        RevertError::LoadObject(format!(
                            "missing path component for {}",
                            path.display()
                        ))
                    })?;
                    let subdir = current_dir.join(subdir_component);
                    subdirs
                        .entry(subdir)
                        .or_insert_with(Vec::new)
                        .push((path.clone(), *hash));
                }
            }
        }
        for (subdir, subdir_files) in subdirs {
            let subdir_tree = build_subtree(&subdir_files.into_iter().collect(), modes, &subdir)?;
            // The root tree is stored by the caller. Every directory below it is a new
            // object whenever the revert changes a nested file, and the index rebuild
            // loads those trees by id. Leaving them unsaved makes `revert` of any
            // non-HEAD commit fail with "Can't find specific object".
            save_object(&subdir_tree, &subdir_tree.id)
                .map_err(|e| RevertError::SaveObject(e.to_string()))?;
            tree_items.push(git_internal::internal::object::tree::TreeItem {
                mode: git_internal::internal::object::tree::TreeItemMode::Tree,
                name: file_name_to_utf8(&subdir)?,
                id: subdir_tree.id,
            });
        }
        crate::utils::tree::sort_tree_items_for_git(&mut tree_items);
        Tree::from_tree_items(tree_items).map_err(|e| RevertError::SaveObject(e.to_string()))
    }

    let root_dir = PathBuf::new();
    let root_tree = build_subtree(&files, modes, &root_dir)?;
    save_object(&root_tree, &root_tree.id).map_err(|e| RevertError::SaveObject(e.to_string()))?;
    Ok(root_tree.id)
}

async fn revert_root_commit(
    commit_id: &ObjectHash,
    params: &RevertParams,
) -> Result<SingleRevertOutcome, RevertError> {
    let new_index = Index::new();
    let current_index =
        Index::load(path::index()).map_err(|e| RevertError::IndexLoad(e.to_string()))?;
    let files_changed = current_index.tracked_files().len();

    // Resolve the HEAD + (possibly `--edit`-ed) message BEFORE clearing the
    // working tree, so an editor failure leaves nothing applied.
    let prepared = if params.no_commit {
        None
    } else {
        let current_head = Head::current_commit()
            .await
            .ok_or_else(|| RevertError::LoadObject("failed to resolve current HEAD".into()))?;
        let message = resolve_root_revert_message(
            commit_id,
            params.signoff,
            params.reference,
            params.edit,
            params.cleanup.as_deref(),
        )
        .await?;
        Some((current_head, message))
    };

    reset_workdir_safely(&current_index, &new_index).await?;
    crate::utils::index_tx::publish(&new_index, &path::index())
        .map_err(|e| RevertError::IndexSave(e.to_string()))?;

    // Reverting the root commit clears the tree entirely; there is no parent to
    // conflict against, so it always completes cleanly.
    let revert_commit_id = match prepared {
        Some((current_head, message)) => {
            Some(create_empty_revert_commit(&current_head, &message).await?)
        }
        None => None,
    };
    Ok(SingleRevertOutcome::Committed {
        revert_commit_id,
        files_changed,
    })
}

fn rebuild_index_from_tree(
    tree: &Tree,
    index: &mut Index,
    prefix: &str,
) -> Result<(), RevertError> {
    for item in &tree.tree_items {
        let full_path = if prefix.is_empty() {
            PathBuf::from(&item.name)
        } else {
            PathBuf::from(prefix).join(&item.name)
        };

        if let TreeItemMode::Tree = item.mode {
            let subtree: Tree =
                load_object(&item.id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
            let full_path_str = full_path.to_str().ok_or_else(|| {
                RevertError::LoadObject(format!("failed to convert path to UTF-8: {full_path:?}"))
            })?;
            rebuild_index_from_tree(&subtree, index, full_path_str)?;
        } else {
            let blob = git_internal::internal::object::blob::Blob::load(&item.id)?;
            let mut entry = IndexEntry::new_from_blob(
                full_path
                    .to_str()
                    .ok_or_else(|| {
                        RevertError::LoadObject(format!(
                            "failed to convert path to UTF-8: {full_path:?}"
                        ))
                    })?
                    .to_string(),
                item.id,
                blob.data.len() as u32,
            );
            entry.mode = tree_mode_to_index_mode(item.mode);
            index.add(entry);
        }
    }
    Ok(())
}

/// Reverse of [`tree_mode_to_index_mode`] for index entries.
fn index_mode_to_tree_item(mode: u32) -> TreeItemMode {
    match mode & 0o170000 {
        0o120000 => TreeItemMode::Link,
        0o160000 => TreeItemMode::Commit,
        0o040000 => TreeItemMode::Tree,
        _ if mode & 0o111 != 0 => TreeItemMode::BlobExecutable,
        _ => TreeItemMode::Blob,
    }
}

/// Git's `merge_mode` behaviour for the revert 3-way merge (base = reverted
/// commit, ours = current, theirs = parent): a side matching the base yields to
/// the other side's mode; otherwise ours wins.
fn merged_tree_mode(
    ours: Option<TreeItemMode>,
    base: Option<TreeItemMode>,
    theirs: Option<TreeItemMode>,
) -> TreeItemMode {
    let ours = ours.unwrap_or(TreeItemMode::Blob);
    match (base, theirs) {
        (Some(base), Some(theirs)) if ours == base => theirs,
        (Some(base), Some(theirs)) if theirs == base => ours,
        _ => ours,
    }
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

fn add_index_entry_with_stage(
    index: &mut Index,
    path: &Path,
    hash: ObjectHash,
    stage: u8,
    mode: TreeItemMode,
) -> Result<(), RevertError> {
    let size = if mode == TreeItemMode::Commit {
        0
    } else {
        let blob: Blob = load_object(&hash).map_err(|e| RevertError::LoadObject(e.to_string()))?;
        blob.data.len() as u32
    };
    let mut entry = IndexEntry::new_from_blob(path_to_utf8(path)?.to_string(), hash, size);
    entry.mode = tree_mode_to_index_mode(mode);
    entry.flags.stage = stage;
    index.add(entry);
    Ok(())
}

fn write_worktree_blob_entry(
    target_path: &Path,
    hash: &ObjectHash,
    mode: u32,
) -> Result<(), RevertError> {
    let blob: Blob = load_object(hash).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    if mode & 0o170000 == 0o120000 {
        crate::utils::worktree_blob::write_worktree_symlink(target_path, &blob.data).map_err(
            |e| {
                RevertError::WriteWorktree(format!(
                    "failed to write symlink '{}': {e}",
                    target_path.display()
                ))
            },
        )?;
    } else {
        crate::utils::worktree_blob::write_worktree_blob(
            target_path,
            &blob.data,
            mode & 0o111 != 0,
        )
        .map_err(|e| {
            RevertError::WriteWorktree(format!("failed to write '{}': {e}", target_path.display()))
        })?;
    }
    Ok(())
}

fn collect_revert_tree_guard_keys(
    tree: &Tree,
    prefix: &str,
    keys: &mut Vec<String>,
) -> Result<(), RevertError> {
    for item in &tree.tree_items {
        libra_core::utils::path_ntfs::validate_tree_entry_name(&item.name).map_err(
            |violation| {
                RevertError::LoadObject(format!(
                    "unsafe tree entry name {:?}: {violation}",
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
            let subtree: Tree =
                load_object(&item.id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
            collect_revert_tree_guard_keys(&subtree, &key, keys)?;
        }
    }
    Ok(())
}

fn validate_revert_tree_entries(tree: &Tree) -> Result<(), RevertError> {
    for item in &tree.tree_items {
        libra_core::utils::path_ntfs::validate_tree_entry_name(&item.name).map_err(
            |violation| {
                RevertError::LoadObject(format!(
                    "unsafe tree entry name {:?}: {violation}",
                    item.name
                ))
            },
        )?;
        if item.mode == TreeItemMode::Tree {
            let subtree: Tree =
                load_object(&item.id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
            validate_revert_tree_entries(&subtree)?;
        }
    }
    Ok(())
}

async fn reset_workdir_safely(current_index: &Index, new_index: &Index) -> Result<(), RevertError> {
    reset_workdir_safely_with_conflicts(current_index, new_index, &[]).await
}

async fn reset_workdir_safely_with_conflicts(
    current_index: &Index,
    new_index: &Index,
    conflicts: &[RevertConflictEntry],
) -> Result<(), RevertError> {
    let workdir = util::working_dir();
    let new_files = new_index.tracked_files();
    let mut new_tracked_paths: HashSet<PathBuf> = new_files.iter().cloned().collect();
    for conflict in conflicts {
        new_tracked_paths.insert(conflict.path.clone());
    }

    let mut current_paths: HashSet<PathBuf> = HashSet::new();
    for stage in 0..=3 {
        for entry in current_index.tracked_entries(stage) {
            current_paths.insert(PathBuf::from(&entry.name));
        }
    }

    let mut guard_paths: Vec<String> = Vec::new();
    for stage in 0..=3 {
        guard_paths.extend(
            current_index
                .tracked_entries(stage)
                .into_iter()
                .map(|entry| entry.name.clone()),
        );
    }
    guard_paths.extend(
        new_files
            .iter()
            .map(|path| libra_core::utils::path_ntfs::relative_path_to_slash_key(path)),
    );
    guard_paths.extend(
        conflicts.iter().map(|conflict| {
            libra_core::utils::path_ntfs::relative_path_to_slash_key(&conflict.path)
        }),
    );
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &guard_paths)
        .await
        .map_err(|error| RevertError::WriteWorktree(error.to_string()))?;

    let rolled_back_paths: Vec<PathBuf> = current_paths
        .iter()
        .chain(new_tracked_paths.iter())
        .cloned()
        .collect();
    let rollback =
        crate::command::worktree_rollback::WorktreeRollback::capture(&workdir, rolled_back_paths)
            .map_err(|error| {
            RevertError::WriteWorktree(format!(
                "failed to snapshot worktree before revert: {error}"
            ))
        })?;

    let apply_result: Result<(), RevertError> = (|| {
        for path_buf in &current_paths {
            if !new_tracked_paths.contains(path_buf) {
                let full_path = workdir.join(path_buf);
                if let Ok(meta) = fs::symlink_metadata(&full_path)
                    && (!meta.is_dir()
                        || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta))
                {
                    crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(
                        |e| {
                            RevertError::WriteWorktree(format!(
                                "failed to remove '{}': {e}",
                                full_path.display()
                            ))
                        },
                    )?;
                }
            }
        }

        for path_buf in &new_files {
            let path_str = path_to_utf8(path_buf)?;
            if let Some(entry) = new_index.get(path_str, 0) {
                if entry.mode & 0o170000 == 0o160000 {
                    continue;
                }
                let target_path = workdir.join(path_str);
                write_worktree_blob_entry(&target_path, &entry.hash, entry.mode)?;
            }
        }

        for conflict in conflicts {
            let path_str = path_to_utf8(&conflict.path)?;
            let target_path = workdir.join(path_str);
            write_worktree_blob_entry(
                &target_path,
                &conflict.rendered_hash,
                tree_mode_to_index_mode(conflict.rendered_mode),
            )?;
        }
        Ok(())
    })();

    if let Err(error) = apply_result {
        return match rollback.rollback() {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(RevertError::WriteWorktree(format!(
                "{error}; rollback after failed revert write also failed: {rollback_error}"
            ))),
        };
    }
    Ok(())
}

fn path_to_utf8(path: &Path) -> Result<&str, RevertError> {
    path.to_str().ok_or_else(|| {
        RevertError::LoadObject(format!("invalid path encoding: {}", path.display()))
    })
}

fn file_name_to_utf8(path: &Path) -> Result<String, RevertError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            RevertError::LoadObject(format!("invalid file name encoding: {}", path.display()))
        })
}

/// Build the default `Revert "<subject>"` message for a commit (or Git's
/// `--reference` format), plus the `--signoff` trailer.
async fn build_revert_message(
    reverted_commit_id: &ObjectHash,
    signoff: bool,
    reference: bool,
) -> Result<String, RevertError> {
    let reverted_commit: Commit =
        load_object(reverted_commit_id).map_err(|e| RevertError::LoadObject(e.to_string()))?;
    let (message, _) = parse_commit_msg(&reverted_commit.message);
    let subject = message.lines().next().unwrap_or("").trim();
    let trailer = signoff_trailer(signoff).await?;
    if reference {
        let comment_char = resolve_comment_char_strict().await?;
        let full_hash = reverted_commit_id.to_string();
        let abbrev_len = resolve_reference_abbrev_len(full_hash.len()).await?;
        let short_hash: String = full_hash.chars().take(abbrev_len).collect();
        let date = crate::internal::log::formatter::format_timestamp_with_timezone(
            reverted_commit.author.timestamp as i64,
            &reverted_commit.author.timezone,
            "short",
        );
        return Ok(format!(
            "{comment_char} *** SAY WHY WE ARE REVERTING ON THE TITLE LINE ***\n\nThis reverts commit {short_hash} ({subject}, {date}).{trailer}"
        ));
    }
    Ok(format!(
        "Revert \"{}\"\n\nThis reverts commit {}.{}",
        subject, reverted_commit_id, trailer
    ))
}

/// Resolve the final revert message: the default message, with the editor
/// applied when `edit` is set. Callers run this BEFORE mutating the working
/// tree so an editor failure (no editor / abort / empty) cannot leave a
/// half-applied revert behind.
async fn resolve_revert_message(
    reverted_commit_id: &ObjectHash,
    signoff: bool,
    reference: bool,
    edit: bool,
    cleanup: Option<&str>,
) -> Result<String, RevertError> {
    let comment_char = resolve_comment_char_strict().await?;
    let mut message = build_revert_message(reverted_commit_id, signoff, reference).await?;
    if edit {
        message = edit_revert_message(&message).await?;
    }
    finalize_revert_message(&message, cleanup, edit, comment_char)
}

/// Build, optionally edit, and clean the root-revert message before any tree
/// mutation.
async fn resolve_root_revert_message(
    commit_id: &ObjectHash,
    signoff: bool,
    reference: bool,
    edit: bool,
    cleanup: Option<&str>,
) -> Result<String, RevertError> {
    let comment_char = resolve_comment_char_strict().await?;
    let mut message = if reference {
        build_revert_message(commit_id, signoff, true).await?
    } else {
        format!(
            "Revert root commit\n\nThis reverts the initial commit.{}",
            signoff_trailer(signoff).await?
        )
    };
    if edit {
        message = edit_revert_message(&message).await?;
    }
    finalize_revert_message(&message, cleanup, edit, comment_char)
}

async fn create_revert_commit(
    parent_id: &ObjectHash,
    tree_id: &ObjectHash,
    message: &str,
) -> Result<ObjectHash, RevertError> {
    let (author, committer, _identity) = create_commit_signatures(None, None)
        .await
        .map_err(|e| RevertError::Identity(e.to_string()))?;
    let commit = Commit::new(
        author,
        committer,
        *tree_id,
        vec![*parent_id],
        &format_commit_msg(message, None),
    );

    save_object(&commit, &commit.id).map_err(|e| RevertError::SaveObject(e.to_string()))?;
    update_head(&commit.id.to_string()).await?;
    Ok(commit.id)
}

async fn create_empty_revert_commit(
    parent_id: &ObjectHash,
    message: &str,
) -> Result<ObjectHash, RevertError> {
    // `Tree::from_tree_items` rejects an empty item list, but reverting a root
    // commit legitimately yields the empty tree (Git's well-known
    // 4b825dc642cb6eb9a060e54bf8d69288fbee4904). Build it directly from empty
    // bytes — `to_data()` serialises a zero-item tree fine — so the object is
    // stored under the canonical empty-tree id rather than erroring out.
    let empty_tree = empty_tree().map_err(RevertError::SaveObject)?;
    save_object(&empty_tree, &empty_tree.id).map_err(|e| RevertError::SaveObject(e.to_string()))?;

    let (author, committer, _identity) = create_commit_signatures(None, None)
        .await
        .map_err(|e| RevertError::Identity(e.to_string()))?;
    let commit = Commit::new(
        author,
        committer,
        empty_tree.id,
        vec![*parent_id],
        &format_commit_msg(message, None),
    );

    save_object(&commit, &commit.id).map_err(|e| RevertError::SaveObject(e.to_string()))?;
    update_head(&commit.id.to_string()).await?;
    Ok(commit.id)
}

/// Build Git's canonical empty tree (id `4b825dc642cb6eb9a060e54bf8d69288fbee4904`
/// under SHA-1). `Tree::from_tree_items` refuses a zero-length item list, so we
/// parse it from empty bytes instead — the resulting hash is computed from the
/// empty serialisation, matching what Git uses for an empty directory tree.
fn empty_tree() -> Result<Tree, String> {
    let empty_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
    Tree::from_bytes(&[], empty_id).map_err(|e| e.to_string())
}

async fn resolve_commit(reference: &str) -> Result<ObjectHash, String> {
    util::get_commit_base(reference).await
}

async fn update_head(commit_id: &str) -> Result<(), RevertError> {
    match Head::current().await {
        Head::Branch(name) => Branch::update_branch(&name, commit_id, None)
            .await
            .map_err(|e| RevertError::UpdateHead(e.to_string()))?,
        // SA-07: a detached HEAD commits onto the detached ref itself.
        Head::Detached(_) => {
            let oid: ObjectHash = commit_id
                .parse()
                .map_err(|e: String| RevertError::UpdateHead(e))?;
            Head::update_result(Head::Detached(oid), None)
                .await
                .map_err(|e| RevertError::UpdateHead(e.to_string()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod hf01_state_compat_tests {
    use super::RevertState;

    /// #477 HF-01 (ER-HF-02): a `revert-state.json` written before the marker
    /// existed still parses, with `stop_concluded` defaulting to false.
    #[test]
    fn revert_state_without_stop_concluded_still_parses() {
        let legacy = r#"{
            "orig_head": "1111111111111111111111111111111111111111",
            "reverted_commit": "2222222222222222222222222222222222222222",
            "signoff": false,
            "conflicted_paths": ["a.txt"]
        }"#;
        let state: RevertState = serde_json::from_str(legacy).expect("legacy sidecar parses");
        assert!(!state.stop_concluded, "the marker defaults to false");
        assert!(state.remaining.is_empty());
        assert_eq!(state.conflicted_paths, vec!["a.txt".to_string()]);
    }

    /// #477 HF-01 (Codex R6): the sidecar lock is a real mutual exclusion, so
    /// the conclusion's validate-then-write cannot interleave with the write of
    /// a freshly started revert — every mutator goes through this same lock.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn revert_state_lock_excludes_a_second_holder() {
        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        let tmp = tempfile::tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(setup_with_new_libra_in(tmp.path()));

        let held = super::RevertStateLock::acquire().expect("first holder");
        assert!(
            super::RevertStateLock::try_acquire()
                .expect("try")
                .is_none(),
            "a second acquisition must wait while the first holder lives"
        );
        drop(held);
        assert!(
            super::RevertStateLock::try_acquire()
                .expect("try")
                .is_some(),
            "the lock is released when the guard drops"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the `Display` format for every variant of [`RevertError`].
    /// The strings are surfaced as the `CliError` message via
    /// `From<RevertError> for CliError` and appear in both the human
    /// and `--json` envelopes for `libra revert`. Variants that wrap a
    /// `{0}` `String` use an "ignored" payload — every template ends
    /// with the bare interpolation, so the surface prefix is enough
    /// to lock the contract.
    #[test]
    fn revert_error_display_pins_each_variant() {
        assert_eq!(RevertError::NotInRepo.to_string(), "not a libra repository",);
        assert_eq!(
            RevertError::UnmergedIndex(vec!["a.txt".to_string()]).to_string(),
            "revert is not possible because the index has unmerged entries",
        );
        assert_eq!(
            RevertError::InvalidCommit("deadbeef".to_string()).to_string(),
            "failed to resolve commit reference 'deadbeef'",
        );
        assert_eq!(
            RevertError::MainlineRequired("deadbeef".to_string()).to_string(),
            "commit deadbeef is a merge but no -m option was given",
        );
        assert_eq!(
            RevertError::MainlineForNonMerge("deadbeef".to_string()).to_string(),
            "mainline was specified but commit deadbeef is not a merge",
        );
        assert_eq!(
            RevertError::InvalidMainline {
                commit: "deadbeef".to_string(),
                mainline: 3,
                parents: 2,
            }
            .to_string(),
            "commit deadbeef does not have a parent number 3 (it has 2)",
        );
        assert_eq!(
            RevertError::Conflicts {
                commit: "deadbee".to_string(),
                subject: "bad change".to_string(),
                paths: "src/main.rs".to_string(),
                no_commit: false,
            }
            .to_string(),
            "could not revert deadbee... bad change",
        );
        assert_eq!(
            RevertError::LoadObject("ignored".to_string()).to_string(),
            "failed to load object: ignored",
        );
        assert_eq!(
            RevertError::InvalidConflictStyle("bogus".to_string()).to_string(),
            "unsupported merge.conflictStyle 'bogus' (expected 'merge', 'diff3', or 'zdiff3')",
        );
        assert_eq!(
            RevertError::ConflictStyleRead("db locked".to_string()).to_string(),
            "failed to read merge.conflictStyle config: db locked",
        );
        assert_eq!(
            RevertError::SaveObject("ignored".to_string()).to_string(),
            "failed to save object: ignored",
        );
        assert_eq!(
            RevertError::WriteWorktree("ignored".to_string()).to_string(),
            "failed to write worktree: ignored",
        );
        assert_eq!(
            RevertError::IndexSave("ignored".to_string()).to_string(),
            "failed to save index: ignored",
        );
        assert_eq!(
            RevertError::IndexLoad("ignored".to_string()).to_string(),
            "failed to load index: ignored",
        );
        assert_eq!(
            RevertError::UpdateHead("ignored".to_string()).to_string(),
            "failed to update HEAD: ignored",
        );
    }

    /// Pin the `stable_code()` mapping for every variant of
    /// [`RevertError`]. The [`StableErrorCode`] is what `--json`
    /// consumers read from the error envelope and branch on
    /// (e.g. `IoWriteFailed` is the retry-on-disk-failure code).
    /// Enumerate every variant explicitly so a future refactor that
    /// reroutes any variant — for example flipping `IndexSave` from
    /// `IoWriteFailed` to `IoReadFailed` — trips this guard rather
    /// than silently changing the wire surface.
    #[test]
    fn revert_error_stable_code_pins_each_variant() {
        assert_eq!(
            RevertError::NotInRepo.stable_code(),
            StableErrorCode::RepoNotFound,
        );
        assert_eq!(
            RevertError::InvalidCommit("deadbeef".to_string()).stable_code(),
            StableErrorCode::CliInvalidTarget,
        );
        assert_eq!(
            RevertError::MainlineRequired("x".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RevertError::MainlineForNonMerge("x".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RevertError::InvalidMainline {
                commit: "x".to_string(),
                mainline: 3,
                parents: 2,
            }
            .stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RevertError::Conflicts {
                commit: "deadbee".to_string(),
                subject: "bad change".to_string(),
                paths: "ignored".to_string(),
                no_commit: false,
            }
            .stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            RevertError::UnmergedIndex(vec!["a.txt".to_string()]).stable_code(),
            StableErrorCode::ConflictUnresolved,
        );
        assert_eq!(
            RevertError::LoadObject("ignored".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            RevertError::InvalidConflictStyle("bogus".to_string()).stable_code(),
            StableErrorCode::RepoStateInvalid,
        );
        assert_eq!(
            RevertError::ConflictStyleRead("db locked".to_string()).stable_code(),
            StableErrorCode::IoReadFailed,
        );
        assert_eq!(
            RevertError::SaveObject("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            RevertError::WriteWorktree("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            RevertError::IndexSave("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        assert_eq!(
            RevertError::IndexLoad("ignored".to_string()).stable_code(),
            StableErrorCode::RepoCorrupt,
        );
        assert_eq!(
            RevertError::UpdateHead("ignored".to_string()).stable_code(),
            StableErrorCode::IoWriteFailed,
        );
        // `--edit` failure modes both surface as invalid-arguments.
        assert_eq!(
            RevertError::EmptyMessage.stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RevertError::Editor("no editor".to_string()).stable_code(),
            StableErrorCode::CliInvalidArguments,
        );
        assert_eq!(
            RevertError::EmptyMessage.to_string(),
            "Aborting revert due to empty commit message"
        );
    }
}
