//! Merge command orchestration that resolves base/target commits, performs recursive merge, stages results, and updates refs or surfaces conflicts.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

use clap::{Parser, ValueEnum};
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
        },
    },
};
use serde::{Deserialize, Serialize};

use super::{
    get_target_commit, load_object, load_object_raw, rename_detect, reset,
    restore::{self, RestoreArgs},
    save_object, status, switch,
};
use crate::{
    command::{
        commit::{CleanupMode, cleanup_commit_message_with_comment_char, parse_cleanup_mode},
        editor,
        merge_message::{MergeTarget, MergeTargetKind, decorated_label, format_default_subject},
    },
    common_utils::{format_commit_msg, parse_commit_msg},
    info_println,
    internal::{
        branch::{Branch, BranchStoreError},
        config::{ConfigKv, LocalIdentityTarget, read_cascaded_config_value_strict},
        db::get_db_conn_instance,
        head::Head,
        merge_base,
        reflog::{ReflogAction, ReflogContext, with_reflog},
        repo_hooks::{
            RepoHook, replay_repo_hook_output, run_advisory_repo_hook,
            run_repo_hook_with_io_and_env,
        },
        tree_plumbing,
    },
    utils::{
        attributes::{self, AttributeState},
        error::{CliError, CliResult, StableErrorCode},
        object_ext::TreeExt,
        output::OutputConfig,
        path, util, worktree,
    },
};

mod autostash;
mod conflict;
mod content;
mod output;
mod rename_merge;
mod signing;
mod state;
mod tree_merge;
mod virtual_base;
mod workdir;

// Preserve the existing command::merge type path for downstream callers.
#[allow(unused_imports)]
pub(crate) use autostash::StoppedMerge;
pub(crate) use autostash::{
    MergeAutostash, conclude_merge_after_commit, conclude_stopped_merge, snapshot_stopped_merge,
};
use autostash::{
    StoreAutostashReason, preflight_held_autostash, prepare_merge_autostash,
    resolve_pending_autostash, resolve_pending_autostash_with, store_pending_autostash,
    verify_autostash_ownership,
};
pub(crate) use conflict::*;
pub(crate) use content::*;
use output::*;
pub(crate) use output::{
    clear_squash_message, load_squash_message, merge_commit_message, merge_commit_parents,
};
pub(crate) use rename_merge::*;
pub(crate) use state::{MergeState, merge_in_progress, merge_state_gc_oids};
pub(crate) use tree_merge::*;
pub(crate) use virtual_base::*;
pub(crate) use workdir::*;

/// `--help` examples shown in `libra merge --help` output.
///
pub const MERGE_EXAMPLES: &str = "\
EXAMPLES:
    libra merge feature-x          Fast-forward current branch onto feature-x if possible
    libra merge origin/main        Fast-forward onto a remote-tracking branch
    libra merge -e feature-x         Edit the generated merge message before committing
    libra merge -F message.txt feature-x  Read the merge message from a file
    libra merge --verify-signatures feature-x  Require a valid PGP signature on the merged tip
    libra merge -X ours feature-x  Favor HEAD only where content conflicts
    libra merge -s resolve -s ort feature-x  Try resolve, then fall back to ort
    libra merge -s ours archive   Record archive as merged while retaining the HEAD tree
    libra merge topic-a topic-b topic-c  Create an octopus merge when every head merges cleanly
    libra merge --allow-unrelated-histories imported-root
                                     Merge a root with no common ancestor
    libra merge --log=10 feature-x  Include target subjects in the merge message
    libra merge --continue         Finish an in-progress merge after resolving conflicts
    libra merge --abort            Restore the pre-merge HEAD, index, and worktree
    libra merge --quit             Clear merge state and leave the current checkout unchanged
    libra merge --dry-run feature-x  Preview the outcome (ff/clean/conflict) writing nothing
    libra merge --restart          Abort the conflicted merge and re-run it fresh
    libra merge --json feature-x   Structured JSON output for agents

NOTES:
    Divergent single-head merges create a merge commit when paths do not
    conflict. Conflicts write markers and can be finished with --continue,
    restored with --abort, or left in place with --quit. Multi-head octopus merges are atomic: any
    conflict leaves HEAD, index, and worktree unchanged; merge those heads
    one at a time to resolve conflicts. --dry-run exits 1 when the merge
    would conflict (0 for ff/up-to-date/clean); --restart discards
    resolution work done so far, exactly like --abort, before re-running
    the recorded strategy.";

/// Merge strategies currently implemented by Libra.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeStrategy {
    /// The default merge-ort-compatible three-way implementation.
    Ort,
    /// Compatibility alias for `ort`; it uses the same implementation.
    Recursive,
    /// Conservative two-head merge: one base, no virtual ancestor, no renames.
    Resolve,
    /// Record the merge relationship while retaining the current HEAD tree.
    Ours,
    /// Git's octopus driver: multi-head staging, or a trivial single-head merge.
    Octopus,
}

/// CLI-requested merge strategy: either a built-in strategy or an external
/// `git-merge-<name>` executable resolved on `PATH` (MP2-20 / `#1027`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedMergeStrategy {
    Builtin(MergeStrategy),
    External(String),
}

impl RequestedMergeStrategy {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Builtin(strategy) => strategy.name(),
            Self::External(name) => name.as_str(),
        }
    }
}

pub(crate) fn parse_merge_strategy_cli(name: &str) -> Result<RequestedMergeStrategy, String> {
    use clap::ValueEnum as _;
    if let Ok(strategy) = MergeStrategy::from_str(name, true) {
        return Ok(RequestedMergeStrategy::Builtin(strategy));
    }
    let valid = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    if !valid {
        return Err(format!("invalid merge strategy name '{name}'"));
    }
    let executable = format!("git-merge-{name}");
    let found = crate::utils::path::find_executable_on_path(Path::new(&executable)).is_some();
    if !found {
        Err(format!("Could not find merge strategy '{name}'."))
    } else {
        Ok(RequestedMergeStrategy::External(name.to_string()))
    }
}

impl MergeStrategy {
    fn name(self) -> &'static str {
        match self {
            Self::Ort => "ort",
            Self::Recursive => "recursive",
            Self::Resolve => "resolve",
            Self::Ours => "ours",
            Self::Octopus => "octopus",
        }
    }

    fn folds_merge_bases(self) -> bool {
        matches!(self, Self::Ort | Self::Recursive)
    }

    fn detects_renames(self) -> bool {
        matches!(self, Self::Ort | Self::Recursive)
    }
}

/// Conflict-side preference accepted by the default three-way strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeFavor {
    /// Resolve only conflicting paths/hunks in favor of the current HEAD side.
    Ours,
    /// Resolve only conflicting paths/hunks in favor of the merged target side.
    Theirs,
}

/// Git-compatible options accepted by the default three-way strategy.
///
/// Favor, whitespace comparison, and renormalization are independent axes:
/// repeating `-X` may set one of each. The last favor and renormalize toggle
/// win, while whitespace flags compose by selecting the strongest requested
/// comparison rule (the same precedence `libra diff` uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MergeStrategyOption {
    Ours,
    Theirs,
    IgnoreSpaceChange,
    IgnoreAllSpace,
    IgnoreSpaceAtEol,
    IgnoreCrAtEol,
    Renormalize,
    NoRenormalize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeWhitespace {
    SpaceChange,
    AllSpace,
    SpaceAtEol,
    CrAtEol,
}

impl MergeWhitespace {
    fn priority(self) -> u8 {
        match self {
            Self::AllSpace => 4,
            Self::SpaceChange => 3,
            Self::SpaceAtEol => 2,
            Self::CrAtEol => 1,
        }
    }

    fn normalizer(self) -> fn(&str) -> String {
        match self {
            Self::AllSpace => crate::command::diff::normalize_ignore_all_space,
            Self::SpaceChange => crate::command::diff::normalize_ignore_space_change,
            Self::SpaceAtEol => crate::command::diff::normalize_ignore_space_at_eol,
            Self::CrAtEol => crate::command::diff::normalize_ignore_cr_at_eol,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MergeInputNormalization {
    pub(crate) whitespace: Option<MergeWhitespace>,
    pub(crate) renormalize: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ParsedMergeStrategyOptions {
    favor: Option<MergeFavor>,
    whitespace: Option<MergeWhitespace>,
    renormalize: Option<bool>,
}

fn parse_merge_strategy_options(options: &[MergeStrategyOption]) -> ParsedMergeStrategyOptions {
    let mut parsed = ParsedMergeStrategyOptions::default();
    for option in options {
        match option {
            MergeStrategyOption::Ours => parsed.favor = Some(MergeFavor::Ours),
            MergeStrategyOption::Theirs => parsed.favor = Some(MergeFavor::Theirs),
            MergeStrategyOption::IgnoreSpaceChange => {
                select_whitespace_mode(&mut parsed.whitespace, MergeWhitespace::SpaceChange)
            }
            MergeStrategyOption::IgnoreAllSpace => {
                select_whitespace_mode(&mut parsed.whitespace, MergeWhitespace::AllSpace)
            }
            MergeStrategyOption::IgnoreSpaceAtEol => {
                select_whitespace_mode(&mut parsed.whitespace, MergeWhitespace::SpaceAtEol)
            }
            MergeStrategyOption::IgnoreCrAtEol => {
                select_whitespace_mode(&mut parsed.whitespace, MergeWhitespace::CrAtEol)
            }
            MergeStrategyOption::Renormalize => parsed.renormalize = Some(true),
            MergeStrategyOption::NoRenormalize => parsed.renormalize = Some(false),
        }
    }
    parsed
}

fn select_whitespace_mode(current: &mut Option<MergeWhitespace>, candidate: MergeWhitespace) {
    if current.is_none_or(|selected| candidate.priority() > selected.priority()) {
        *current = Some(candidate);
    }
}

#[derive(Parser, Debug)]
#[command(after_help = MERGE_EXAMPLES)]
pub struct MergeArgs {
    /// One or more branches to merge into the current branch; each may be a
    /// remote-tracking branch. Multiple branches select the octopus path.
    #[arg(value_name = "BRANCH", num_args = 0..)]
    pub branch: Vec<String>,

    /// Continue an in-progress merge after resolving conflicts
    #[arg(long = "continue", conflicts_with = "abort")]
    pub continue_merge: bool,

    /// Abort an in-progress merge and restore the pre-merge state
    #[arg(long, conflicts_with = "continue_merge")]
    pub abort: bool,

    /// Forget an in-progress merge while preserving the index and working
    /// tree exactly as they are.
    #[arg(long, conflicts_with_all = [
        "branch", "continue_merge", "abort", "restart", "ff", "ff_only", "no_ff",
        "strategy", "strategy_option", "allow_unrelated_histories", "log", "no_log",
        "message", "file", "into_name", "cleanup", "edit", "squash", "no_squash", "no_commit",
        "no_verify", "autostash", "no_autostash", "no_edit", "stat", "no_stat",
        "no_progress", "verify_signatures",
        "no_verify_signatures", "rerere_autoupdate", "no_rerere_autoupdate", "gpg_sign", "no_gpg_sign",
        "signoff", "no_signoff", "dry_run",
    ])]
    pub quit: bool,

    /// Preview the merge outcome without writing anything (Libra extension —
    /// Git has no true merge dry-run): reports whether merging `<branch>` would
    /// fast-forward, already be up to date, merge cleanly, or conflict (and on
    /// which paths). No index, worktree, HEAD, reflog, object, or merge-state
    /// write happens. Exits 0 for a clean preview and 1 when the merge would
    /// conflict.
    #[arg(long = "dry-run", conflicts_with_all = ["continue_merge", "abort", "restart", "squash", "no_squash", "no_commit"])]
    pub dry_run: bool,

    /// Restart the in-progress conflicted merge from scratch (Libra extension,
    /// porting Lore's `branch merge restart`): abort it — restoring the
    /// pre-merge HEAD, index, and working tree exactly like `--abort`, which
    /// DISCARDS any conflict resolution done so far — then immediately re-run
    /// the same merge against the recorded target commit, regenerating fresh
    /// conflict markers. The re-run preserves the recovery-critical
    /// `--allow-unrelated-histories` permission but otherwise uses default
    /// merge options (an original `-m`/`--no-ff`/`--squash`/`--no-commit` is
    /// not replayed).
    #[arg(long, conflicts_with_all = ["branch", "continue_merge", "abort", "ff", "ff_only", "no_ff", "message", "file", "into_name", "cleanup", "edit", "squash", "no_squash", "no_commit", "verify_signatures"])]
    pub restart: bool,

    /// Refuse to merge unless the current branch can fast-forward to the
    /// target. A multi-branch octopus merge never fast-forwards.
    #[arg(long = "ff-only", overrides_with_all = ["ff_only", "ff", "no_ff"], conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub ff_only: bool,

    /// Allow fast-forwarding when possible, overriding `merge.ff`.
    #[arg(long, overrides_with_all = ["ff", "ff_only", "no_ff"], conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub ff: bool,

    /// Always create a merge commit, even when a fast-forward would be possible.
    #[arg(long = "no-ff", overrides_with_all = ["no_ff", "ff", "ff_only"], conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub no_ff: bool,

    /// Select one or more merge strategies in fallback order. `recursive` is
    /// an alias for `ort`; `resolve` disables recursive bases and renames.
    #[arg(short = 's', long = "strategy", value_parser = parse_merge_strategy_cli, action = clap::ArgAction::Append, conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub strategy: Vec<RequestedMergeStrategy>,

    /// Pass an option to the default three-way merge. Favor and renormalize
    /// toggles use their last value; whitespace comparison flags compose.
    #[arg(short = 'X', long = "strategy-option", value_enum, action = clap::ArgAction::Append, conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub strategy_option: Vec<MergeStrategyOption>,

    /// Permit a merge when the histories have no common ancestor.
    #[arg(long = "allow-unrelated-histories", conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub allow_unrelated_histories: bool,

    /// Append up to N target-side commit subjects to the generated merge
    /// message. Bare `--log` uses 20. With `-m`, an explicit `--log` still
    /// appends the shortlog; config-only `merge.log` remains suppressed.
    #[arg(long = "log", value_name = "N", num_args = 0..=1, require_equals = true, default_missing_value = "20", overrides_with = "no_log", conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub log: Option<usize>,

    /// Do not append target-side subjects to the merge message. Last one wins
    /// with `--log[=<N>]` and overrides `merge.log`.
    #[arg(long = "no-log", overrides_with = "log", conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub no_log: bool,

    /// Use the given message for the merge commit instead of the default. May
    /// also be given with `--continue` (a Libra extension — Git's
    /// `git merge --continue` takes no arguments and only lets you edit the
    /// stored message in an editor): it overrides the message recorded when the
    /// conflicted merge started, which is otherwise unreachable because Libra
    /// finalizes `--continue` without opening an editor.
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MSG",
        conflicts_with = "abort"
    )]
    pub message: Option<String>,

    /// Read the merge-commit message from a file. May be combined with
    /// `--edit`, but is mutually exclusive with `-m`/`--message`.
    #[arg(short = 'F', long = "file", value_name = "FILE", conflicts_with_all = ["message", "abort", "restart"])]
    pub file: Option<String>,

    /// Use NAME instead of the current branch name in an automatically
    /// generated merge message. Explicit `-m`/`-F` messages are unchanged.
    #[arg(long = "into-name", value_name = "NAME", conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub into_name: Option<String>,

    /// Clean the message using Git-compatible `strip`, `whitespace`,
    /// `verbatim`, `scissors`, or `default` behavior.
    #[arg(long = "cleanup", value_name = "MODE", conflicts_with_all = ["abort", "restart"])]
    pub cleanup: Option<String>,

    /// Open the configured editor on the resolved merge message before it is
    /// committed. Unlike Git, Libra does not open an editor by default.
    #[arg(short = 'e', long, conflicts_with_all = ["no_edit", "dry_run"])]
    pub edit: bool,

    /// Merge changes but stage the result without committing or moving HEAD
    /// (no merge info recorded); finalize with a normal `commit`.
    #[arg(long, overrides_with_all = ["squash", "no_squash"], conflicts_with_all = ["continue_merge", "abort"])]
    pub squash: bool,

    /// Perform a regular merge and commit the result, overriding `--squash`
    /// and `branch.<name>.mergeOptions`. Last one wins with `--squash`.
    #[arg(long = "no-squash", overrides_with_all = ["squash", "no_squash"], conflicts_with_all = ["continue_merge", "abort"])]
    pub no_squash: bool,

    /// Perform the merge and stage the result but stop before committing,
    /// recording merge state; finalize with `libra merge --continue`.
    #[arg(long = "no-commit", overrides_with = "commit", conflicts_with_all = ["squash", "no_squash", "continue_merge", "abort"])]
    pub no_commit: bool,

    /// Force the merge commit even when `branch.<name>.mergeOptions` asks to
    /// stop before committing (Git's `--commit`).
    #[arg(long = "commit", overrides_with = "no_commit", conflicts_with_all = ["continue_merge", "abort"])]
    pub commit: bool,

    /// Skip every `.libra/hooks` lifecycle hook for this merge. With
    /// `--continue`, this bypasses the pending commit/message/post hooks.
    #[arg(long = "no-verify", conflicts_with_all = ["abort", "restart"])]
    pub no_verify: bool,

    /// Automatically stash local changes before the merge and re-apply them
    /// when it concludes (also on failure to start). On a merge conflict the
    /// stash is HELD (not in `stash list`) and re-applied by `--continue` or
    /// `--abort`; `--quit` saves it to the stash list without re-applying it.
    /// If the re-apply itself conflicts, the stash is saved to the stash list
    /// and a notice is printed — changes are never lost. Config:
    /// `merge.autostash` (this flag and `--no-autostash` override it).
    #[arg(long = "autostash", overrides_with = "no_autostash", conflicts_with_all = ["continue_merge", "abort", "restart", "dry_run"])]
    pub autostash: bool,

    /// Disable autostash even when `merge.autostash` is configured.
    #[arg(long = "no-autostash", overrides_with = "autostash", conflicts_with_all = ["continue_merge", "abort", "restart"])]
    pub no_autostash: bool,

    /// Accept the resolved merge message without launching an editor.
    /// This is the default behavior; it is mutually exclusive with `--edit`.
    #[arg(long = "no-edit", conflicts_with = "edit")]
    pub no_edit: bool,

    /// Show a diffstat of the merge result at the end (what the merge changed,
    /// pre-merge HEAD vs the new commit). Git shows this by default; Libra
    /// defaults to no diffstat, so `--stat` opts in. Toggle pair with
    /// `--no-stat`/`-n`; the last one wins.
    #[arg(long = "stat", overrides_with_all = ["stat", "no_stat"])]
    pub stat: bool,

    /// Be verbose: print the merge's diffstat. Git passes `-v` through to the
    /// strategy, which renders the merge result's diffstat, so Libra maps it to
    /// the same output as `--stat` (the two are independent toggles that both
    /// enable the diffstat).
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Do not show a diffstat at the end of the merge (Libra's default).
    /// Accepted for Git parity. Toggle pair with `--stat`; the last one wins.
    #[arg(short = 'n', long = "no-stat", overrides_with_all = ["stat", "no_stat"])]
    pub no_stat: bool,

    /// Do not show a progress meter. Accepted for Git parity and is a no-op:
    /// Libra's merge never renders a progress meter, so there is nothing to
    /// suppress.
    #[arg(long = "no-progress")]
    pub no_progress: bool,

    /// Verify that every tip commit being merged carries a valid OpenPGP or SSH
    /// signature meeting the required trust floor (`max(gpg.minTrustLevel, marginal)`),
    /// aborting the merge if any tip is unsigned, bad, or insufficiently trusted.
    /// OpenPGP signatures are verified via `gpg.program` when configured or the
    /// repository vault PGP key otherwise; SSH signatures are verified via
    /// `gpg.ssh.program` (default `ssh-keygen`) against `gpg.ssh.allowedSignersFile`
    /// (honoring committer timestamp `-Overify-time` and `gpg.ssh.revocationFile`).
    #[arg(long = "verify-signatures", overrides_with = "no_verify_signatures", conflicts_with_all = ["continue_merge", "abort"])]
    pub verify_signatures: bool,

    /// Do not verify that the merged commits carry a valid signature (the
    /// default). The inverse of `--verify-signatures`; last one wins.
    #[arg(long = "no-verify-signatures", overrides_with = "verify_signatures")]
    pub no_verify_signatures: bool,

    /// Auto-stage rerere-replayed resolutions for this merge, overriding
    /// `rerere.autoUpdate`. The last rerere toggle wins.
    #[arg(long = "rerere-autoupdate", overrides_with = "no_rerere_autoupdate")]
    pub rerere_autoupdate: bool,

    /// Do not auto-stage rerere-replayed resolutions for this merge, overriding
    /// `rerere.autoUpdate`. The last rerere toggle wins.
    #[arg(long = "no-rerere-autoupdate", overrides_with = "rerere_autoupdate")]
    pub no_rerere_autoupdate: bool,

    /// Force cryptographic signing of the merge commit (using `gpg.program`,
    /// `gpg.format=ssh`, or the repository vault PGP key).
    #[arg(short = 'S', long = "gpg-sign", overrides_with = "no_gpg_sign", conflicts_with_all = ["abort", "restart", "squash", "no_squash", "dry_run"])]
    pub gpg_sign: bool,

    /// Do not sign the merge commit. This takes precedence over
    /// `commit.gpgSign` and explicit `vault.signing=true`.
    #[arg(long = "no-gpg-sign", overrides_with = "gpg_sign", conflicts_with_all = ["abort", "restart", "squash", "no_squash", "dry_run"])]
    pub no_gpg_sign: bool,

    /// Append a `Signed-off-by` trailer, using the resolved committer identity.
    /// Git reserves `-s` for selecting a merge strategy, so merge exposes no
    /// short spelling for this option.
    #[arg(
        long,
        overrides_with_all = ["signoff", "no_signoff"],
        conflicts_with_all = ["abort", "restart", "squash", "no_squash", "dry_run"]
    )]
    pub signoff: bool,

    /// Do not append a `Signed-off-by` trailer, overriding `--signoff`,
    /// `merge.signoff`, and `branch.<name>.mergeOptions`. Last one wins with
    /// `--signoff`.
    #[arg(
        long = "no-signoff",
        overrides_with_all = ["signoff", "no_signoff"],
        conflicts_with_all = ["abort", "restart", "squash", "no_squash", "dry_run"]
    )]
    pub no_signoff: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PullMergeSummary {
    pub strategy: String,
    /// Concrete backend selected for a public `libra merge`. This is additive:
    /// `strategy` retains its established outcome-category values for existing
    /// JSON consumers. Internal pull integrations leave it absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_strategy: Option<String>,
    /// The previous HEAD commit before merge (None for root commits).
    pub old_commit: Option<String>,
    pub commit: Option<String>,
    pub files_changed: usize,
    pub up_to_date: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicted_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub aborted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub continued: bool,
    /// `--dry-run`: this summary is a preview; nothing was written. Absent from
    /// JSON for every real merge (schema-frozen additive field).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    /// `--dry-run` only: the merge would stop on conflicts (in
    /// `conflicted_paths`). Absent from JSON for every real merge.
    #[serde(default, skip_serializing_if = "is_false")]
    pub would_conflict: bool,
    /// `--dry-run` only: the category of every would-be conflict (MG-04), so a
    /// caller can tell a `file-directory` collision — with the path the file
    /// would be moved to — from a `content` or `modify-delete` conflict. Absent
    /// whenever empty (schema-additive; every real merge omits it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_kinds: Vec<ConflictReport>,
    /// Autostash outcome (lore.md §1.8): `applied` (re-applied cleanly),
    /// `stashed` (re-apply conflicted; entry promoted to the stash list), or
    /// `kept` (held while merge state persists, e.g. `--no-commit`). Absent
    /// whenever autostash was off or the tree was clean (schema-additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autostash: Option<String>,
}

/// One would-be conflict in a `--dry-run` summary (MG-04).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ConflictReport {
    /// The path that will be unmerged — for a D/F collision, the path the file
    /// is moved to.
    pub path: String,
    /// `content` | `modify-delete` | `file-directory`.
    pub kind: String,
    /// D/F only: the colliding path the directory keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_path: Option<String>,
}

pub(crate) type MergeOutput = PullMergeSummary;

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod summary_serde_tests {
    use super::{ConflictReport, PullMergeSummary};

    fn idle_summary() -> PullMergeSummary {
        PullMergeSummary {
            strategy: "already-up-to-date".to_string(),
            selected_strategy: None,
            old_commit: Some("abc".to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: true,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        }
    }

    #[test]
    fn up_to_date_summary_keeps_null_commit_and_omits_idle_fields() {
        let value = serde_json::to_value(idle_summary()).expect("summary serializes");
        let object = value.as_object().expect("object");
        assert!(object.get("commit").is_some_and(serde_json::Value::is_null));
        assert_eq!(
            object.get("old_commit").and_then(|v| v.as_str()),
            Some("abc")
        );
        for absent in [
            "parents",
            "aborted",
            "continued",
            "selected_strategy",
            "conflicted_paths",
            "dry_run",
            "would_conflict",
            "conflict_kinds",
            "autostash",
        ] {
            assert!(object.get(absent).is_none(), "{absent} must be omitted");
        }
    }

    #[test]
    fn root_fast_forward_emits_null_old_commit() {
        let mut summary = idle_summary();
        summary.strategy = "fast-forward".to_string();
        summary.old_commit = None;
        summary.commit = Some("def".to_string());
        summary.up_to_date = false;
        let value = serde_json::to_value(summary).expect("summary serializes");
        let object = value.as_object().expect("object");
        assert!(
            object
                .get("old_commit")
                .is_some_and(serde_json::Value::is_null)
        );
        assert_eq!(object.get("commit").and_then(|v| v.as_str()), Some("def"));
    }

    #[test]
    fn abort_emits_aborted_and_keeps_null_commit() {
        let mut summary = idle_summary();
        summary.strategy = "abort".to_string();
        summary.aborted = true;
        summary.up_to_date = false;
        let value = serde_json::to_value(summary).expect("summary serializes");
        let object = value.as_object().expect("object");
        assert_eq!(object.get("aborted").and_then(|v| v.as_bool()), Some(true));
        assert!(object.get("continued").is_none());
        assert!(object.get("parents").is_none());
        assert!(object.get("commit").is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn conflict_report_omitted_original_path_defaults_to_none() {
        let report: ConflictReport =
            serde_json::from_str(r#"{"path":"a","kind":"content"}"#).expect("report deserializes");
        assert!(report.original_path.is_none());
    }
}

/// Git's `evaluate_result()` score: worktree/index differences plus unmerged
/// index entries. Lower is better; a later strategy wins a tie, matching
/// `builtin/merge.c` at git@3cb9185f6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StrategyEvaluationScore {
    differing_files: usize,
    unmerged_entries: usize,
}

impl StrategyEvaluationScore {
    fn total(self) -> usize {
        self.differing_files.saturating_add(self.unmerged_entries)
    }

    fn replaces(self, current: Self) -> bool {
        self.total() <= current.total()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StrategyEvaluationSink(Arc<Mutex<Option<StrategyEvaluationScore>>>);

impl StrategyEvaluationSink {
    fn record(&self, score: StrategyEvaluationScore) -> Result<(), PullMergeError> {
        let mut slot = self.0.lock().map_err(|_| {
            PullMergeError::History("merge-strategy evaluation state is unavailable".to_string())
        })?;
        *slot = Some(score);
        Ok(())
    }

    fn score(&self) -> Result<StrategyEvaluationScore, PullMergeError> {
        self.0
            .lock()
            .map_err(|_| {
                PullMergeError::History(
                    "merge-strategy evaluation state is unavailable".to_string(),
                )
            })?
            .as_ref()
            .copied()
            .ok_or_else(|| {
                PullMergeError::History(
                    "a conflicting strategy did not report its evaluation score".to_string(),
                )
            })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PullMergeOptions {
    pub ff_only: bool,
    /// Force a real merge commit even when the integration could fast-forward
    /// (`libra pull --no-ff`). When set, the fast-forward short-circuit is
    /// skipped and a two-parent merge commit is recorded instead.
    pub no_ff: bool,
    /// Explicit merge strategy. `None` uses the default three-way strategy.
    pub strategy: Option<MergeStrategy>,
    /// Conflict-side preference for the default three-way strategy.
    pub favor: Option<MergeFavor>,
    /// Strongest whitespace comparison option selected by public `merge -X`.
    /// `pull` has no strategy-option surface and leaves this unset.
    pub whitespace: Option<MergeWhitespace>,
    /// Explicit `-X renormalize|no-renormalize`; `None` reads
    /// `merge.renormalize` only if the operation reaches the three-way engine.
    pub renormalize: Option<bool>,
    /// Permit an empty merge base when histories are unrelated.
    pub allow_unrelated_histories: bool,
    /// Override the merge-commit message (`libra merge -m <msg>`). `None` uses
    /// the default `Merge <upstream> into <head>` message.
    pub message: Option<String>,
    /// Override the branch name in an auto-generated merge message. This is
    /// public-merge-only; pull leaves it unset.
    pub into_name: Option<String>,
    /// Optional Git-compatible cleanup mode for the resolved message.
    pub cleanup: Option<String>,
    /// Whether to open the configured editor on the resolved message. Public
    /// merge defaults to false and pull always leaves it false.
    pub edit: bool,
    /// `libra merge --squash`: produce the merged index/worktree but do NOT
    /// create a commit or move HEAD (and never fast-forward), leaving the result
    /// staged for a subsequent normal `commit`.
    pub squash: bool,
    /// `libra merge --no-commit`: perform the merge and stage the result (never
    /// fast-forward) but stop before committing, recording a MergeState so
    /// `libra merge --continue` can finalize the two-parent commit.
    pub no_commit: bool,
    /// Suppress repository hooks for this merge. Persisted into merge state so
    /// a conflict/no-commit continuation keeps the original trust decision.
    pub skip_hooks: bool,
    /// `libra merge --verify-signatures`: verify the resolved tip commit's PGP
    /// signature before mutating any state and abort if it is unsigned or invalid.
    /// Checked on the SAME loaded commit that is merged (no re-resolution), so the
    /// verified object is exactly the merged object. Always `false` for `pull`.
    pub verify_signatures: bool,
    /// Number of target-side subjects appended to an auto-generated merge
    /// message (`merge.log`). Always `0` for `pull`: its auto-merge keeps the
    /// plain message form; only `libra merge` reads the config.
    pub merge_log: usize,
    /// `libra merge --dry-run`: report the would-be outcome and write NOTHING —
    /// no index/worktree/HEAD/reflog/merge-state mutation and no object-store
    /// writes (auto-merged blobs are computed in memory only). Always `false`
    /// for `pull`.
    pub dry_run: bool,
    /// Append a `Signed-off-by` trailer to the merge commit after the final
    /// message-processing hooks have run. `pull` always leaves this false.
    pub signoff: bool,
    /// Resolved diffstat printing choice (`--stat` / `-n` / `branch.<name>.mergeOptions`
    /// / `merge.stat`), persisted in `MergeState` for `--continue` and `--restart`.
    pub show_stat: Option<bool>,
    /// Per-invocation rerere staging policy. `None` inherits
    /// `rerere.autoUpdate`; explicit values are persisted for conflict recovery.
    pub rerere_autoupdate: Option<bool>,
    /// The signing decision resolved before the merge begins. It is saved in
    /// `MergeState` so a later `--continue` and `--restart` preserve explicit
    /// `-S` / `--no-gpg-sign` choices. `None` is only accepted at the public
    /// pull boundary, where the shared runner resolves configuration before a
    /// merge can mutate state.
    pub signing_policy: Option<crate::command::history_config::CommitSigningPolicy>,
    /// `merge --autostash` (lore.md §1.8): `Some(true)` = --autostash,
    /// `Some(false)` = --no-autostash, `None` = resolve `merge.autostash`
    /// config (git-bool; an invalid value is a hard error). Under --dry-run a
    /// config-enabled autostash is silently suppressed (dry-run writes nothing).
    pub autostash: Option<bool>,
    /// `--restart` re-entry only: skip the stale-sidecar recovery so the HELD
    /// autostash of the restarted merge is preserved (not demoted to the
    /// stash list as stale).
    pub preserve_held_autostash: bool,
    /// Read-only sink used only while comparing repeated public `merge -s`
    /// strategies. Pull and ordinary one-strategy merges leave it absent.
    pub strategy_evaluation: Option<StrategyEvaluationSink>,
    /// True when invoked from `libra pull`, so fast-forward reflog entries use
    /// `ReflogAction::Pull` (`pull: fast-forward`) instead of `merge ...`.
    pub from_pull: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PullMergeError {
    #[error("merge requires a branch argument, --continue, --abort, or --quit")]
    MissingAction,
    #[error("merge accepts either a branch argument, --continue, --abort, or --quit")]
    ConflictingAction,
    /// The repository configures an unsupported `merge.conflictStyle` value.
    /// Surfaced only when a conflict actually needs rendering, and a hard error
    /// rather than a silent fall-back to the default style — a typo must not
    /// quietly change the conflict-marker format.
    #[error("unsupported merge.conflictStyle '{0}' (expected 'merge', 'diff3', or 'zdiff3')")]
    InvalidConflictStyle(String),
    /// The `merge.conflictStyle` config could not be read (config-store I/O
    /// failure) — surfaced as an I/O error, never a silent default-style
    /// fall-back that would ignore a configured `diff3`.
    #[error("failed to read merge.conflictStyle config: {0}")]
    ConflictStyleRead(String),
    /// Low-level merge-driver configuration could not be read. Unknown names
    /// are valid and fall back to text; only an actual config-store failure is
    /// an error.
    #[error("failed to read merge driver config: {0}")]
    MergeDriverConfigRead(String),
    /// A rename-detection config value Libra rejects (`merge.renames`,
    /// `merge.renameLimit`, `merge.directoryRenames`, and the applicable
    /// `diff.*` fall-backs). A typo must not silently change merge behavior.
    #[error("bad config value '{value}' for '{key}' (expected {expected})")]
    InvalidRenameConfig {
        key: String,
        value: String,
        expected: &'static str,
    },
    /// The rename-detection config could not be read (config-store I/O).
    #[error("failed to read rename config '{key}': {detail}")]
    RenameConfigRead { key: String, detail: String },
    /// `merge.renormalize` must be a Git boolean. It is read only for a real
    /// three-way merge, before autostash or any other repository mutation.
    #[error("unsupported merge.renormalize '{0}' (expected a boolean)")]
    InvalidRenormalizeConfig(String),
    #[error("failed to read merge.renormalize config: {0}")]
    RenormalizeConfigRead(String),
    /// Autostash creation/apply/bookkeeping failure. The stash commit (when
    /// one exists) is referenced by merge-autostash.json — never lost.
    #[error("merge --autostash failed: {0}")]
    Autostash(String),
    /// `merge.autostash` holds a value that is not a git-bool — hard error, a
    /// typo must not silently toggle stashing (same policy as conflictStyle).
    #[error("unsupported merge.autostash '{0}' (expected a boolean)")]
    InvalidAutostashConfig(String),
    #[error("{0} - not something we can merge")]
    InvalidTarget(String),
    #[error("{0}")]
    InvalidOptions(String),
    #[error("failed to load merge target '{commit_id}': {detail}")]
    TargetLoad { commit_id: String, detail: String },
    #[error("failed to load current commit '{commit_id}': {detail}")]
    CurrentLoad { commit_id: String, detail: String },
    #[error("failed to inspect merge history: {0}")]
    History(String),
    #[error("refusing to merge unrelated histories")]
    UnrelatedHistories,
    #[error("cannot merge multiple branches into an unborn HEAD; create the first commit first")]
    OctopusUnbornHead,
    #[error(
        "Automated merge with '{target}' did not work in {paths}. Should not be doing an octopus"
    )]
    OctopusConflict { target: String, paths: String },
    #[error(
        "Not handling anything other than two heads merge.\nMerge with strategy {strategy} failed."
    )]
    TwoHeadOnlyStrategyFailed { strategy: String },
    #[error("Merge with strategy octopus failed.")]
    OctopusMergeFailed,
    #[error("No merge strategy handled the merge.")]
    NoStrategyHandled,
    #[error("Merge with strategy {name} failed.")]
    ExternalStrategyFailed { name: String },
    #[error("Merge with strategy {name} failed.")]
    ExternalStrategyUnhandled { name: String },
    /// A three-way merge input carries a gitlink the merge would have to
    /// arbitrate. Refused before any index/worktree write (ADR-MG-01) rather
    /// than silently dropped from the merge result the way it used to be.
    #[error("{0}")]
    GitlinkUnsupported(GitlinkNotSupported),
    /// A sparse checkout (`core.sparseCheckout=true`) can only merge the
    /// directory-rename shape today; everything else stays fail-closed.
    #[allow(dead_code)]
    #[error(
        "this merge is not supported in a sparse checkout yet: only a directory \
         rename combined with additions on the other side can be merged"
    )]
    SparseMergeUnsupported,
    /// A promisor prefetch of the merge inputs failed.
    #[error("failed to fetch the objects this merge needs: {0}")]
    MergePrefetchFailed(String),
    /// The recursive virtual ancestor (MG-02) would have to nest deeper than
    /// [`MAX_VIRTUAL_ANCESTOR_DEPTH`]. Git recurses without a ceiling; Libra
    /// folds the bases with real recursion, so it stops with a message instead
    /// of risking a stack overflow on a pathological history.
    #[error(
        "merging these branches needs a virtual common ancestor nested more than \
         {MAX_VIRTUAL_ANCESTOR_DEPTH} levels deep, which Libra does not build"
    )]
    VirtualAncestorTooDeep,
    /// More merge bases than [`MAX_VIRTUAL_ANCESTOR_BASES`] at one level of
    /// the fold. Every base folded in costs another merge-base walk against
    /// every base already folded, so the fold's work grows with the SQUARE of
    /// the width; the ceiling keeps that bounded instead of letting a
    /// pathological history run for hours.
    #[error(
        "merging these branches needs a virtual common ancestor folded from {bases} merge \
         bases, more than the {MAX_VIRTUAL_ANCESTOR_BASES} Libra folds"
    )]
    VirtualAncestorTooWide { bases: usize },
    #[error("merge has conflicts in {paths}")]
    Conflicts { paths: String, squash: bool },
    #[error("no merge in progress")]
    NoMergeInProgress,
    /// `--restart` on an in-progress merge that has NO conflicts (a staged
    /// `--no-commit` merge). Restarting would silently discard the staged
    /// result and re-run with default options (possibly fast-forwarding), so
    /// it is refused — restart exists to redo a CONFLICTED merge.
    #[error("no conflicted merge to restart (the in-progress merge has no conflicts)")]
    RestartWithoutConflicts,
    #[error("merge already in progress")]
    MergeInProgress,
    #[error("you must resolve all merge conflicts before continuing")]
    UnresolvedConflicts,
    #[error("uncommitted changes, cannot merge")]
    ContinueDirty,
    #[error("{0}")]
    FastForwardRefusal(String),
    #[error(
        "cannot inspect worktree before merge: {0}; fix the unreadable or unsafe path and retry"
    )]
    WorktreeCheck(String),
    #[error("untracked working tree file would be overwritten by merge: {path}")]
    UntrackedOverwrite { path: String },
    #[error("Updating the following directories would lose untracked files in them:\n\t{dir}")]
    UntrackedDirectoryOverwrite { dir: String },
    #[error("non-fast-forward merge refused (current {current}, target {target})")]
    NonFastForward {
        current: String,
        target: String,
        show_advice: bool,
    },
    #[error("failed to load merge state: {0}")]
    StateLoad(String),
    #[error("failed to save merge state: {0}")]
    StateSave(String),
    #[error("failed to clean up merge state: {0}")]
    StateCleanup(String),
    #[error("failed to load index: {0}")]
    IndexLoad(String),
    #[error("failed to save index: {0}")]
    IndexSave(String),
    #[error("failed to create merge tree: {0}")]
    TreeCreate(String),
    #[error("failed to save merge commit: {0}")]
    CommitSave(String),
    #[error("failed to sign merge commit: {0}")]
    CommitSigning(String),
    #[error("failed to resolve the identity for the merge commit: {0}")]
    IdentityMissing(String),
    #[error("failed to reset working tree after merge: {0}")]
    WorkdirReset(String),
    #[error("failed to load tree '{tree_id}': {detail}")]
    TreeLoad { tree_id: String, detail: String },
    #[error("failed to load object '{object_id}': {detail}")]
    ObjectLoad { object_id: String, detail: String },
    #[error("failed to resolve HEAD state: {0}")]
    HeadResolve(String),
    #[error("failed to update HEAD during merge: {0}")]
    HeadUpdate(String),
    #[error("failed to restore working tree after merge: {0}")]
    Restore(String),
    #[error("commit {commit} does not have a GPG signature")]
    UnsignedMergeCommit { commit: String },
    #[error("commit {commit} has an untrusted GPG signature, allegedly by \"{signer}\"")]
    UntrustedMergeSignature { commit: String, signer: String },
    #[error("commit {commit} has a bad GPG signature")]
    BadMergeSignature { commit: String },
    #[error("failed to verify the signature of the merged commit: {0}")]
    SignatureCheck(String),
    #[error("{hook} hook failed: {detail}")]
    RepositoryHook { hook: &'static str, detail: String },
    #[error("failed to write merge commit message file '{path}': {detail}")]
    MessageFileWrite { path: String, detail: String },
    #[error("failed to read merge commit message file '{path}': {detail}")]
    MessageFileRead { path: String, detail: String },
    #[error("merge commit message is empty")]
    EmptyMessage,
    #[error(
        "invalid merge message cleanup mode '{0}' (expected strip/whitespace/verbatim/scissors/default)"
    )]
    InvalidCleanup(String),
    #[error("Not committing merge; use 'libra commit' to complete the merge.")]
    Editor(String),
    #[error("{}", format_dirty_merge_refusal(paths, strategy.as_deref()))]
    DirtyOverlap {
        paths: String,
        strategy: Option<String>,
    },
    #[error("{}", format_dirty_merge_refusal(paths, strategy.as_deref()))]
    DirtyStaged {
        paths: String,
        strategy: Option<String>,
    },
    #[error(transparent)]
    HistoryConfig(#[from] crate::command::history_config::HistoryConfigError),
}

fn format_dirty_merge_refusal(paths: &str, strategy: Option<&str>) -> String {
    match strategy {
        Some(strategy) => format!(
            "Your local changes to the following files would be overwritten by merge:\n  {paths}\nMerge with strategy {strategy} failed."
        ),
        None => format!(
            "Your local changes to the following files would be overwritten by merge:\n  {paths}"
        ),
    }
}

pub(crate) type MergeError = PullMergeError;

impl From<PullMergeError> for CliError {
    fn from(error: PullMergeError) -> Self {
        match &error {
            PullMergeError::MissingAction | PullMergeError::ConflictingAction => {
                CliError::command_usage(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            PullMergeError::InvalidTarget(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget),
            PullMergeError::InvalidOptions(_) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            PullMergeError::TargetLoad { .. }
            | PullMergeError::CurrentLoad { .. }
            | PullMergeError::History(..)
            | PullMergeError::TreeLoad { .. }
            | PullMergeError::ObjectLoad { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
            }
            PullMergeError::UnrelatedHistories => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            PullMergeError::OctopusUnbornHead => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("create an initial commit, then retry the multi-branch merge"),
            PullMergeError::OctopusConflict { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint(
                    "merge the branches one at a time so each conflict can be resolved and committed",
                ),
            PullMergeError::SparseMergeUnsupported => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::Unsupported)
                .with_hint(
                    "unset `core.sparseCheckout` (or add the missing directories to the cone) \
                     before merging",
                ),
            PullMergeError::MergePrefetchFailed(detail) => {
                CliError::failure(format!("{error}: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::ExternalStrategyFailed { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1),
            PullMergeError::ExternalStrategyUnhandled { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2),
            PullMergeError::NoStrategyHandled => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2),
            PullMergeError::TwoHeadOnlyStrategyFailed { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2),
            PullMergeError::OctopusMergeFailed => {
                CliError::failure(error.to_string())
                    .with_stable_code(StableErrorCode::Unsupported)
            }
            PullMergeError::VirtualAncestorTooDeep | PullMergeError::VirtualAncestorTooWide { .. } => {
                CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::Unsupported)
                .with_hint(
                    "merge the branches' common ancestors together first, so the history has a single merge base",
                )
                .with_hint("or record the merge with 'libra merge -s ours' and reconcile the tree by hand")
            }
            PullMergeError::GitlinkUnsupported(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::Unsupported)
                .with_hint(
                    "submodule merging is a permanent non-goal; resolve the submodule pointer outside Libra",
                )
                .with_hint(
                    "or drop the gitlink entry from the branches being merged so no submodule decision is needed",
                ),
            PullMergeError::UnsignedMergeCommit { .. }
            | PullMergeError::UntrustedMergeSignature { .. }
            | PullMergeError::BadMergeSignature { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("the tip commit signature could not be verified or did not meet the required trust level")
                .with_hint("re-run without --verify-signatures to merge without verification"),
            PullMergeError::SignatureCheck(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "ensure the repository vault is initialized and unsealed for signature verification",
                )
                .with_hint("re-run without --verify-signatures to merge without verification"),
            PullMergeError::RepositoryHook { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("use --no-verify to bypass repository hooks"),
            PullMergeError::MessageFileWrite { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoWriteFailed),
            PullMergeError::MessageFileRead { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoReadFailed),
            PullMergeError::InvalidCleanup(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("choose strip, whitespace, verbatim, scissors, or default"),
            PullMergeError::EmptyMessage => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("write a non-empty message in the editor, or pass -m/--message or -F/--file"),
            PullMergeError::Editor(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set GIT_EDITOR, core.editor, VISUAL, or EDITOR")
                .with_hint("or omit --edit to accept the resolved merge message"),
            PullMergeError::NonFastForward {
                show_advice: true, ..
            } => CliError::fatal(
                "Not possible to fast-forward, aborting.\n\nDiverging branches can't be fast-forwarded, you need to either:\n\n  git merge --no-ff\n  git rebase\n",
            )
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint("run 'libra pull' without --ff-only to allow a merge commit")
            .with_hint("or run 'libra pull --rebase' to replay local commits"),
            PullMergeError::NonFastForward {
                show_advice: false, ..
            } => CliError::fatal("Not possible to fast-forward, aborting.")
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            PullMergeError::Conflicts { squash: true, .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_hint("resolve conflicts, stage the resolved paths with 'libra add', then run 'libra commit'"),
            PullMergeError::Conflicts { squash: false, .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
                .with_hint("resolve conflicts, then run 'libra merge --continue'")
                .with_hint("or run 'libra merge --abort' to restore the pre-merge state"),
            PullMergeError::FastForwardRefusal(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1),
            PullMergeError::ContinueDirty => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            PullMergeError::DirtyOverlap { .. }
            | PullMergeError::DirtyStaged { .. }
            | PullMergeError::UntrackedOverwrite { .. }
            | PullMergeError::UntrackedDirectoryOverwrite { .. }
            | PullMergeError::MergeInProgress
            | PullMergeError::UnresolvedConflicts => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2),
            PullMergeError::NoMergeInProgress => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("start a merge with 'libra merge <branch>'"),
            PullMergeError::RestartWithoutConflicts => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("finish the staged merge with 'libra merge --continue'")
                .with_hint("or discard it with 'libra merge --abort'"),
            PullMergeError::Autostash(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_detail("phase", "autostash"),
            PullMergeError::InvalidAutostashConfig(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set merge.autostash to true/false (or remove it)"),
            PullMergeError::InvalidConflictStyle(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set merge.conflictStyle to 'merge' (default), 'diff3', or 'zdiff3'"),
            PullMergeError::ConflictStyleRead(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::MergeDriverConfigRead(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::InvalidRenameConfig { .. } => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set merge.renames to true/false and merge.renameLimit to an integer"),
            PullMergeError::RenameConfigRead { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::InvalidRenormalizeConfig(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set merge.renormalize to true/false (or remove it)"),
            PullMergeError::RenormalizeConfigRead(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Read { key, .. },
            ) => {
                let cli_err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::IoReadFailed);
                if key == "vault.signing" {
                    cli_err.with_hint("check vault configuration with 'libra config --list'")
                } else {
                    cli_err
                }
            }
            PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Invalid { .. },
            ) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("fix the offending value with 'libra config <key> <value>'"),
            PullMergeError::StateLoad(..) | PullMergeError::IndexLoad(..) | PullMergeError::WorktreeCheck(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::StateSave(..)
            | PullMergeError::StateCleanup(..)
            | PullMergeError::IndexSave(..)
            | PullMergeError::TreeCreate(..)
            | PullMergeError::CommitSave(..)
            | PullMergeError::WorkdirReset(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            PullMergeError::CommitSigning(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("check vault configuration with 'libra config --list'"),
            // Mirrors `CommitError::IdentityMissing`: a merge commit needs the same
            // identity as any other commit, so it fails the same way and offers the
            // same fix.
            PullMergeError::IdentityMissing(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("run 'libra config --global user.name \"Your Name\"' and 'libra config --global user.email \"you@example.com\"'")
                .with_hint("omit '--global' to set the identity only in this repository."),
            PullMergeError::HeadResolve(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullMergeError::HeadUpdate(..) | PullMergeError::Restore(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
        }
    }
}

pub async fn execute(args: MergeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Resolves and reads the current and target commits.
/// - Performs a fast-forward merge for supported cases.
/// - Updates HEAD/current branch and restores the working tree to the merged
///   tree state.
/// - Emits merge status text through [`OutputConfig`].
///
/// # Errors
/// Returns [`CliError`] when the target is invalid, histories are unrelated,
/// conflicts need resolution, objects cannot be read, or HEAD/worktree updates fail.
pub async fn execute_safe(args: MergeArgs, output: &OutputConfig) -> CliResult<()> {
    // Part C W1 (§C.4.2/§C.4.3): merge is now safe in a LINKED worktree — its
    // in-progress state (`merge-state.json`) and held autostash
    // (`merge-autostash.json`, still a fail-closed GC root, protected by GC's
    // multi-worktree prune skip) live in this worktree's own gitdir, the mutex
    // resolves the merge per-worktree, and it merges into THIS worktree's index
    // and current branch. So the `ensure_main_worktree` guard is lifted, matching
    // cherry-pick/am/revert. (`pull` remains guarded — it drives merge through an
    // internal path that has not yet been routed through a scoped API.)
    //
    // Symmetric sequencer mutex (lore.md 2.6): refuse a merge while ANY other
    // sequence (cherry-pick/revert/rebase) is unresolved. Same-op (a merge
    // already in progress) is intentionally deferred to merge's OWN typed
    // guard — `run_merge_for_pull_with_options` raises `MergeInProgress` when
    // `MergeState` is present — so this stays the cross-op mutex only.
    crate::internal::sequencer::ensure_none_in_progress(
        crate::internal::sequencer::SequenceKind::Merge,
    )
    .await?;
    let (result, show_stat) = run_merge(args, output).await.map_err(merge_error_to_cli)?;
    render_merge_output(&result, output)?;
    maybe_print_merge_stat(show_stat, &result, output).await;
    // `--dry-run` that would conflict: the summary (human or JSON) has been
    // rendered; exit 1 to signal the outcome — mirroring `merge-file`'s
    // conflict-with-output exit and `diff --exit-code`. Deliberately not the
    // 128 a REAL conflicting merge exits with: the preview succeeded and wrote
    // nothing, so this is an outcome signal, not an error.
    if result.dry_run && result.would_conflict {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// Check the worktree collision that must be rejected before the central
/// operation boundary captures a snapshot. The merge engine repeats this
/// check after computing its exact result; this cheap target-tree check only
/// protects the no-write contract without running the full merge twice.
pub(crate) async fn preflight_before_operation_boundary(
    args: &MergeArgs,
    _output: &OutputConfig,
) -> CliResult<()> {
    if let Some(into_name) = args.into_name.as_deref()
        && let Err(message) = crate::command::merge_message::validate_into_name(into_name)
    {
        return Err(CliError::from(PullMergeError::InvalidOptions(message)));
    }
    if args
        .strategy
        .iter()
        .any(|strategy| matches!(strategy, RequestedMergeStrategy::External(_)))
    {
        return Ok(());
    }
    if args.dry_run
        || args.continue_merge
        || args.abort
        || args.restart
        || args.quit
        || args
            .strategy
            .contains(&RequestedMergeStrategy::Builtin(MergeStrategy::Ours))
    {
        return Ok(());
    }

    let raw_targets: Vec<String> = if args.branch.is_empty() {
        match resolve_default_merge_upstream().await? {
            Some(upstream) => vec![upstream],
            None => return Ok(()),
        }
    } else {
        args.branch.clone()
    };
    let targets = expand_merge_branch_args(&raw_targets).await?;

    let current_index = Index::load(path::index()).map_err(|error| {
        CliError::fatal(format!("failed to load index: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for target_ref in &targets {
        let target_id = resolve_merge_target(target_ref).await?.oid;
        let target_commit: Commit =
            load_object(&target_id).map_err(|error| PullMergeError::TargetLoad {
                commit_id: target_id.to_string(),
                detail: error.to_string(),
            })?;
        let (target_items, target_gitlinks) = commit_tree_split_for_merge(&target_commit)?;
        let target_gitlink_paths: Vec<PathBuf> = target_gitlinks.keys().cloned().collect();
        if let Err(error) = ensure_no_untracked_conflicts(
            &current_index,
            &worktree_paths_to_write(&target_items),
            &target_gitlink_paths,
        ) {
            let fast_forward = match Head::current_commit().await {
                Some(current) => crate::internal::merge_base::merge_bases(&current, &target_id)
                    .map(|bases| bases.len() == 1 && bases[0] == current)
                    .unwrap_or(false),
                None => false,
            };
            let error = if fast_forward {
                PullMergeError::FastForwardRefusal(error.to_string())
            } else {
                error
            };
            return Err(CliError::from(error));
        }
    }
    Ok(())
}

/// `--stat`: print a Git-style diffstat of what the merge changed (pre-merge
/// HEAD vs the new commit). Human output only — `--json` already exposes
/// `files_changed`. Skipped when there is no completed new commit (up-to-date,
/// aborted, conflicted, or squash/no-commit that did not move HEAD). A failure
/// to compute the stat is non-fatal: the merge already succeeded.
async fn maybe_print_merge_stat(show_stat: bool, result: &MergeOutput, output: &OutputConfig) {
    if !show_stat || output.is_json() || output.quiet || !result.conflicted_paths.is_empty() {
        return;
    }
    let (Some(old), Some(new)) = (result.old_commit.as_deref(), result.commit.as_deref()) else {
        return;
    };
    let (Ok(old_hash), Ok(new_hash)) = (
        crate::internal::object_format::parse_repo_oid(old),
        crate::internal::object_format::parse_repo_oid(new),
    ) else {
        return;
    };
    match crate::command::diff::diff_stat_between_commits(&old_hash, &new_hash).await {
        Ok(stat) if !stat.trim().is_empty() => print!("{stat}"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "failed to compute merge diffstat"),
    }
}

async fn resolve_merge_show_stat(args: &MergeArgs) -> Result<bool, MergeError> {
    if args.stat {
        Ok(true)
    } else if args.no_stat {
        Ok(false)
    } else if args.verbose {
        Ok(true)
    } else {
        Ok(crate::command::history_config::merge_stat()
            .await?
            .unwrap_or(false))
    }
}

async fn resolve_merge_signoff(args: &MergeArgs) -> Result<bool, MergeError> {
    if args.signoff {
        Ok(true)
    } else if args.no_signoff {
        Ok(false)
    } else {
        Ok(crate::command::history_config::merge_signoff()
            .await?
            .unwrap_or(false))
    }
}

/// Map a remote ref (e.g. `refs/heads/main`) through configured `remote.<name>.fetch`
/// refspecs (e.g. `+refs/heads/*:refs/remotes/origin/*`) to its local tracking ref.
fn map_remote_ref_via_fetch_specs(remote_ref: &str, fetch_specs: &[String]) -> Option<String> {
    for raw_spec in fetch_specs {
        let spec = raw_spec.trim();
        if spec.is_empty() || spec.starts_with('^') {
            continue;
        }
        let spec = spec.strip_prefix('+').unwrap_or(spec);
        let Some((src, dst)) = spec.split_once(':') else {
            continue;
        };
        if dst.is_empty() {
            continue;
        }
        if let (Some((src_prefix, src_suffix)), Some((dst_prefix, dst_suffix))) =
            (src.split_once('*'), dst.split_once('*'))
        {
            if let Some(rest) = remote_ref.strip_prefix(src_prefix)
                && let Some(mid) = rest.strip_suffix(src_suffix)
            {
                return Some(format!("{dst_prefix}{mid}{dst_suffix}"));
            }
        } else if src == remote_ref {
            return Some(dst.to_string());
        }
    }
    None
}

/// Resolve Git's default upstream merge target (`builtin/merge.c::default_to_upstream`)
/// when `libra merge` is invoked without positional branch arguments.
async fn resolve_default_merge_upstream() -> Result<Option<String>, MergeError> {
    let branch_name = match Head::current_result()
        .await
        .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?
    {
        Head::Branch(name) => name,
        Head::Detached(_) => return Ok(None),
    };
    let Some(branch_config) = ConfigKv::branch_config(&branch_name)
        .await
        .map_err(|error| {
            PullMergeError::History(format!(
                "failed to read upstream config for branch '{branch_name}': {error}"
            ))
        })?
    else {
        return Ok(None);
    };
    let remote = branch_config.remote.trim();
    let merge = branch_config.merge.trim();
    if remote.is_empty() || merge.is_empty() {
        return Ok(None);
    }
    let full_remote_ref = if merge.starts_with("refs/") {
        merge.to_string()
    } else {
        format!("refs/heads/{merge}")
    };
    if remote == "." {
        return Ok(Some(full_remote_ref));
    }
    let fetch_key = format!("remote.{remote}.fetch");
    let fetch_specs: Vec<String> = ConfigKv::get_all(&fetch_key)
        .await
        .map_err(|error| {
            PullMergeError::History(format!(
                "failed to read remote fetch config '{fetch_key}': {error}"
            ))
        })?
        .into_iter()
        .map(|entry| entry.value)
        .collect();
    if let Some(mapped) = map_remote_ref_via_fetch_specs(&full_remote_ref, &fetch_specs) {
        return Ok(Some(mapped));
    }
    let short_merge = full_remote_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&full_remote_ref);
    Ok(Some(format!("refs/remotes/{remote}/{short_merge}")))
}

async fn run_merge(
    mut args: MergeArgs,
    output: &OutputConfig,
) -> Result<(MergeOutput, bool), MergeError> {
    // `--restart` operates on the saved merge state alone; clap guarantees no
    // branch positional or option flags accompany it (conflicts_with_all).
    if args.restart {
        return run_merge_restart(output).await;
    }
    // `--quit` deliberately touches only merge bookkeeping. In particular it
    // does not call the abort/reset path, because its contract is to retain
    // the current index stages and conflict-marked working tree.
    if args.quit {
        return Ok((run_merge_quit(output).await?, false));
    }
    if let Some(cleanup) = &args.cleanup
        && parse_cleanup_mode(cleanup).is_none()
    {
        return Err(MergeError::InvalidCleanup(cleanup.clone()));
    }
    // Read `-F` before any merge mutation. Clap already rejects `-F` with
    // `-m`; retaining a single resolved source lets an edited continuation
    // override the persisted message by either spelling.
    let message_override = match &args.file {
        Some(path) => Some(read_merge_message(Path::new(path))?),
        None => args.message.clone(),
    };
    // An explicit CLI request applies to an initial merge and may also replace
    // the saved decision while finalizing `--continue`. A plain continuation
    // deliberately uses its saved policy so a later config edit cannot erase
    // the original `-S` / `--no-gpg-sign` intent.
    let explicit_signing_policy = if args.gpg_sign || args.no_gpg_sign {
        Some(signing::resolve_signing_policy(args.gpg_sign, args.no_gpg_sign).await?)
    } else {
        None
    };
    let mut branch_args = args.branch.clone();
    if branch_args.is_empty()
        && !args.continue_merge
        && !args.abort
        && let Some(upstream) = resolve_default_merge_upstream().await?
    {
        branch_args.push(upstream);
    }
    match (branch_args.as_slice(), args.continue_merge, args.abort) {
        (raw_branches, false, false) if !raw_branches.is_empty() => {
            let expanded_branches = expand_merge_branch_args(raw_branches).await?;
            let branches = expanded_branches.as_slice();
            let current_branch = match Head::current_result()
                .await
                .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?
            {
                Head::Branch(name) => Some(name),
                Head::Detached(_) => None,
            };
            if let Some(branch) = current_branch.as_deref() {
                apply_branch_merge_options(&mut args, branch).await?;
            } else {
                validate_effective_merge_args(&args)?;
            }
            let show_stat = resolve_merge_show_stat(&args).await?;
            let signoff = resolve_merge_signoff(&args).await?;
            if let Some(cleanup) = &args.cleanup
                && parse_cleanup_mode(cleanup).is_none()
            {
                return Err(MergeError::InvalidCleanup(cleanup.clone()));
            }
            let message_override = match message_override {
                Some(msg) => Some(msg),
                None => match &args.file {
                    Some(path) => Some(read_merge_message(Path::new(path))?),
                    None => args.message.clone(),
                },
            };
            let explicit_signing_policy = match explicit_signing_policy {
                Some(policy) => Some(policy),
                None if args.gpg_sign || args.no_gpg_sign => {
                    Some(signing::resolve_signing_policy(args.gpg_sign, args.no_gpg_sign).await?)
                }
                None => None,
            };
            let requested_strategies = args.strategy.clone();
            let strategy_options = parse_merge_strategy_options(&args.strategy_option);
            let (ff_only, no_ff) = if args.ff_only {
                (true, false)
            } else if args.no_ff {
                (false, true)
            } else if args.ff {
                (false, false)
            } else {
                match crate::command::history_config::merge_fast_forward().await? {
                    Some(crate::command::history_config::MergeFastForward::Allow) | None => {
                        (false, false)
                    }
                    Some(crate::command::history_config::MergeFastForward::CreateMergeCommit) => {
                        (false, true)
                    }
                    Some(crate::command::history_config::MergeFastForward::Only) => (true, false),
                }
            };
            if args.squash && no_ff {
                return Err(PullMergeError::InvalidOptions(
                    "options '--squash' and '--no-ff.' cannot be used together".to_string(),
                ));
            }
            let verify_signatures = if args.verify_signatures {
                true
            } else if args.no_verify_signatures {
                false
            } else {
                crate::command::history_config::merge_verify_signatures()
                    .await?
                    .unwrap_or(false)
            };
            let merge_log = if let Some(limit) = args.log {
                limit
            } else if args.no_log || message_override.is_some() {
                0
            } else {
                crate::command::history_config::merge_log_limit().await?
            };
            let first_builtin = match requested_strategies.first() {
                Some(RequestedMergeStrategy::Builtin(builtin)) => Some(*builtin),
                _ => None,
            };
            let options = PullMergeOptions {
                ff_only,
                no_ff,
                strategy: first_builtin,
                favor: strategy_options.favor,
                whitespace: strategy_options.whitespace,
                renormalize: strategy_options.renormalize,
                allow_unrelated_histories: args.allow_unrelated_histories,
                message: message_override.clone(),
                into_name: args.into_name.clone(),
                cleanup: args.cleanup.clone(),
                edit: args.edit,
                squash: args.squash,
                no_commit: args.no_commit,
                skip_hooks: args.no_verify,
                // `--verify-signatures` is enforced inside the merge on the loaded
                // tip commit, so the verified object is exactly the merged object.
                verify_signatures,
                merge_log,
                dry_run: args.dry_run,
                signoff,
                show_stat: Some(show_stat),
                rerere_autoupdate: rerere_autoupdate_override(
                    args.rerere_autoupdate,
                    args.no_rerere_autoupdate,
                ),
                signing_policy: Some(match explicit_signing_policy {
                    Some(policy) => policy,
                    None => signing::resolve_signing_policy(false, false).await?,
                }),
                autostash: if args.autostash {
                    Some(true)
                } else if args.no_autostash {
                    Some(false)
                } else {
                    None
                },
                preserve_held_autostash: false,
                strategy_evaluation: None,
                from_pull: false,
            };
            let summary = if let [branch] = branches {
                if requested_strategies.len() > 1 {
                    run_merge_with_strategy_fallback(
                        branch,
                        branch,
                        output,
                        options,
                        &requested_strategies,
                        &args.strategy_option,
                    )
                    .await?
                } else {
                    match requested_strategies.first() {
                        Some(RequestedMergeStrategy::External(name)) => {
                            run_external_merge_strategy(
                                name,
                                branches,
                                &options,
                                &args.strategy_option,
                                output,
                                true,
                            )
                            .await?
                        }
                        Some(RequestedMergeStrategy::Builtin(selected)) => {
                            let summary =
                                run_merge_for_pull_with_options(branch, branch, output, options)
                                    .await?;
                            attach_selected_strategy(summary, selected.name())
                        }
                        None => {
                            let summary =
                                run_merge_for_pull_with_options(branch, branch, output, options)
                                    .await?;
                            attach_selected_strategy(summary, MergeStrategy::Ort.name())
                        }
                    }
                }
            } else {
                run_multi_head_merge(
                    branches,
                    output,
                    options,
                    &requested_strategies,
                    &args.strategy_option,
                )
                .await?
            };
            Ok((summary, show_stat))
        }
        ([], true, false) => {
            let show_stat_override = if args.stat {
                Some(true)
            } else if args.no_stat {
                Some(false)
            } else if args.verbose {
                Some(true)
            } else {
                None
            };
            let signoff_override = if args.signoff {
                Some(true)
            } else if args.no_signoff {
                Some(false)
            } else {
                None
            };
            run_merge_continue(
                output,
                args.no_verify,
                message_override,
                args.cleanup,
                args.edit,
                explicit_signing_policy,
                signoff_override,
                show_stat_override,
            )
            .await
        }
        ([], false, true) => Ok((run_merge_abort(output).await?, false)),
        ([], false, false) => Err(MergeError::MissingAction),
        _ => Err(MergeError::ConflictingAction),
    }
}

/// Expand any `"FETCH_HEAD"` merge argument into all mergeable entries from
/// `.libra/FETCH_HEAD` (CFP-25 / `#1000` / `DEFER-I976-01`).
///
/// - 0 mergeable entries -> `InvalidTarget("FETCH_HEAD")` (`not something we can merge`)
/// - 1 mergeable entry   -> preserves `"FETCH_HEAD"` for the standard 2-parent/FF path
/// - >=2 entries         -> expands into individual commit OIDs for octopus merge
async fn expand_merge_branch_args(raw: &[String]) -> Result<Vec<String>, PullMergeError> {
    let mut expanded = Vec::with_capacity(raw.len());
    for target in raw {
        if target == crate::internal::pseudo_ref::PseudoRef::FetchHead.name() {
            let entries = crate::internal::pseudo_ref::WorktreePseudoRefs::for_request()
                .resolve_fetch_head_all_mergeable()
                .map_err(PullMergeError::History)?;
            if entries.is_empty() {
                return Err(PullMergeError::InvalidTarget(target.clone()));
            }
            if entries.len() == 1 {
                expanded.push(target.clone());
            } else {
                for entry in entries {
                    expanded.push(entry.oid);
                }
            }
        } else {
            expanded.push(target.clone());
        }
    }
    Ok(expanded)
}

enum ExternalAttemptOutcome {
    Clean(MergeOutput),
    Conflict { score: StrategyEvaluationScore },
    Unhandled,
}

async fn rewind_tree_to_pristine_head() -> Result<(), PullMergeError> {
    let reset_args = <crate::command::reset::ResetArgs as clap::Parser>::try_parse_from([
        "reset", "--hard", "HEAD",
    ])
    .map_err(|error| PullMergeError::WorkdirReset(error.to_string()))?;
    let quiet = OutputConfig {
        quiet: true,
        ..Default::default()
    };
    crate::command::reset::execute_safe_internal(reset_args, &quiet)
        .await
        .map_err(|error| PullMergeError::WorkdirReset(error.render()))
}

fn score_external_conflict_index(current_commit: &Commit) -> StrategyEvaluationScore {
    let Ok(index) = Index::load(path::index()) else {
        return StrategyEvaluationScore {
            differing_files: usize::MAX / 2,
            unmerged_entries: usize::MAX / 2,
        };
    };
    let unmerged_entries = (1..=3)
        .map(|stage| index.tracked_entries(stage).len())
        .sum();
    let differing_files = commit_tree_items_with_gitlinks(current_commit)
        .ok()
        .map(|head_items| {
            let mut stage0 = HashMap::new();
            for entry in index.tracked_entries(0) {
                if let Ok(mode) = index_mode_to_tree_item_mode(entry.mode) {
                    stage0.insert(
                        PathBuf::from(&entry.name),
                        MergeTreeEntry {
                            hash: entry.hash,
                            mode,
                        },
                    );
                }
            }
            count_item_map_changes(&head_items, &stage0)
        })
        .unwrap_or(0);
    StrategyEvaluationScore {
        differing_files,
        unmerged_entries,
    }
}

async fn resolve_merge_message(
    current: &Commit,
    targets: &[(MergeTarget, Commit)],
    head_name: &str,
    settings: MergeMessageSettings<'_>,
    skip_hooks: bool,
    output: &OutputConfig,
) -> Result<String, PullMergeError> {
    let initial = if targets.len() == 1 {
        build_initial_merge_message(current.id, &targets[0].0, head_name, settings).await?
    } else {
        build_initial_octopus_message(current, targets, head_name, settings).await?
    };
    run_merge_message_lifecycle(
        &initial,
        settings.cleanup,
        settings.edit,
        skip_hooks,
        output,
    )
    .await
}

async fn run_external_merge_strategy(
    name: &str,
    branches: &[String],
    options: &PullMergeOptions,
    strategy_options: &[MergeStrategyOption],
    output: &OutputConfig,
    manage_autostash: bool,
) -> Result<MergeOutput, MergeError> {
    match attempt_external_merge_strategy(
        name,
        branches,
        options,
        strategy_options,
        output,
        true,
        manage_autostash,
    )
    .await?
    {
        ExternalAttemptOutcome::Clean(summary) => Ok(summary),
        ExternalAttemptOutcome::Conflict { .. } => Err(MergeError::ExternalStrategyFailed {
            name: name.to_string(),
        }),
        ExternalAttemptOutcome::Unhandled => Err(MergeError::ExternalStrategyUnhandled {
            name: name.to_string(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn attempt_external_merge_strategy(
    name: &str,
    branches: &[String],
    options: &PullMergeOptions,
    strategy_options: &[MergeStrategyOption],
    output: &OutputConfig,
    record_conflict_state: bool,
    manage_autostash: bool,
) -> Result<ExternalAttemptOutcome, MergeError> {
    if MergeState::load_optional_sync()
        .map_err(PullMergeError::StateLoad)?
        .is_some()
    {
        return Err(PullMergeError::MergeInProgress);
    }
    if branches.is_empty() {
        return Err(MergeError::MissingAction);
    }
    let current_id = Head::current_commit()
        .await
        .ok_or(MergeError::HeadResolve("HEAD is unborn".to_string()))?;
    let current_commit: Commit =
        load_object(&current_id).map_err(|error| MergeError::CurrentLoad {
            commit_id: current_id.to_string(),
            detail: error.to_string(),
        })?;
    let mut resolved_targets = Vec::with_capacity(branches.len());
    for branch in branches {
        let resolved = resolve_merge_target(branch).await?;
        let target_commit: Commit =
            load_object(&resolved.oid).map_err(|error| MergeError::TargetLoad {
                commit_id: resolved.oid.to_string(),
                detail: error.to_string(),
            })?;
        if options.verify_signatures {
            let signer = verify_merge_commit_signature(&target_commit).await?;
            if !output.quiet && !output.is_json() {
                println!(
                    "Commit {} has a good GPG signature by {signer}",
                    target_commit
                        .id
                        .to_string()
                        .chars()
                        .take(7)
                        .collect::<String>()
                );
            }
        }
        resolved_targets.push((resolved, target_commit));
    }

    let mut bases = if resolved_targets.len() == 1 {
        crate::internal::merge_base::merge_bases(&current_id, &resolved_targets[0].1.id)
            .map_err(|error| MergeError::History(error.to_string()))?
    } else {
        let mut tips = Vec::with_capacity(resolved_targets.len() + 1);
        tips.push(current_id);
        tips.extend(resolved_targets.iter().map(|(_, commit)| commit.id));
        crate::internal::merge_base::octopus_merge_bases(&tips)
            .map_err(|error| MergeError::History(error.to_string()))?
    };
    if bases.is_empty() && !options.allow_unrelated_histories {
        return Err(MergeError::UnrelatedHistories);
    }
    bases.sort_by_key(|base| base.to_string());

    if resolved_targets.len() == 1 {
        let target_commit = &resolved_targets[0].1;
        if bases.contains(&target_commit.id) {
            return Ok(ExternalAttemptOutcome::Clean(PullMergeSummary {
                strategy: "already-up-to-date".to_string(),
                selected_strategy: None,
                old_commit: Some(current_id.to_string()),
                commit: None,
                files_changed: 0,
                up_to_date: true,
                parents: Vec::new(),
                conflicted_paths: Vec::new(),
                aborted: false,
                continued: false,
                dry_run: options.dry_run,
                would_conflict: false,
                conflict_kinds: Vec::new(),
                autostash: None,
            }));
        }
        let head_is_sole_base = bases.len() == 1 && bases[0] == current_id;
        if head_is_sole_base && !options.no_ff && !options.squash && !options.no_commit {
            let files_changed = count_changed_files(Some(&current_commit), target_commit)?;
            if manage_autostash && !options.dry_run {
                prepare_merge_autostash(options, output).await?;
            }
            if !options.dry_run {
                apply_fast_forward_merge(
                    target_commit.clone(),
                    &branches[0],
                    options.from_pull,
                    output,
                )
                .await?;
            }
            let autostash = if manage_autostash && !options.dry_run {
                resolve_pending_autostash(output, false).await
            } else {
                None
            };
            return Ok(ExternalAttemptOutcome::Clean(PullMergeSummary {
                strategy: "fast-forward".to_string(),
                selected_strategy: None,
                old_commit: Some(current_id.to_string()),
                commit: Some(target_commit.id.to_string()),
                files_changed,
                up_to_date: false,
                parents: Vec::new(),
                conflicted_paths: Vec::new(),
                aborted: false,
                continued: false,
                dry_run: options.dry_run,
                would_conflict: false,
                conflict_kinds: Vec::new(),
                autostash,
            }));
        }
        if options.ff_only && !head_is_sole_base {
            let show_advice = crate::command::history_config::advice_diverging().await?;
            return Err(PullMergeError::NonFastForward {
                current: current_id.to_string(),
                target: target_commit.id.to_string(),
                show_advice,
            });
        }
    }

    let head_name = current_head_name().await?;
    let message_settings = MergeMessageSettings::from_pull_options(options);
    let initial_message = if resolved_targets.len() == 1 {
        build_initial_merge_message(
            current_id,
            &resolved_targets[0].0,
            &head_name,
            message_settings,
        )
        .await?
    } else {
        build_initial_octopus_message(
            &current_commit,
            &resolved_targets,
            &head_name,
            message_settings,
        )
        .await?
    };

    if manage_autostash && !options.dry_run {
        prepare_merge_autostash(options, output).await?;
    }

    let executable = format!("git-merge-{name}");
    let resolved = crate::utils::path::find_executable_on_path(Path::new(&executable))
        .unwrap_or_else(|| PathBuf::from(&executable));
    let mut strategy_args = Vec::new();
    for option in strategy_options {
        strategy_args.push(external_strategy_option_name(*option).to_string());
    }
    for base in &bases {
        strategy_args.push(base.to_string());
    }
    strategy_args.push("--".to_string());
    strategy_args.push("HEAD".to_string());
    for (_, target_commit) in &resolved_targets {
        strategy_args.push(target_commit.id.to_string());
    }
    let mut command =
        build_external_merge_strategy_command(&resolved, &strategy_args).map_err(|error| {
            MergeError::ExternalStrategyFailed {
                name: format!("{name} ({error})"),
            }
        })?;
    command
        .current_dir(util::working_dir())
        .env(
            crate::internal::operation::middleware::OPERATION_SCOPE_LEASE_HELD_ENV,
            "1",
        )
        .env(
            crate::internal::operation::middleware::REPOSITORY_REF_LEASE_HELD_ENV,
            "1",
        )
        .stdout(if output.is_json() || output.quiet {
            std::process::Stdio::null()
        } else {
            std::process::Stdio::inherit()
        })
        .stderr(if output.is_json() || output.quiet {
            std::process::Stdio::null()
        } else {
            std::process::Stdio::inherit()
        });
    let status = command
        .status()
        .map_err(|error| MergeError::ExternalStrategyFailed {
            name: format!("{name} ({error})"),
        })?;
    let primary_target_ref = branches[0].clone();
    let primary_target_id = resolved_targets[0].1.id;
    let extra_target_ids: Vec<String> = resolved_targets
        .iter()
        .skip(1)
        .map(|(_, commit)| commit.id.to_string())
        .collect();
    let extra_target_refs: Vec<String> = branches.iter().skip(1).cloned().collect();

    if !status.success() {
        if status.code() == Some(1) {
            if !record_conflict_state {
                let score = score_external_conflict_index(&current_commit);
                rewind_tree_to_pristine_head().await?;
                return Ok(ExternalAttemptOutcome::Conflict { score });
            }
            let conflict_message =
                finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
            let conflicted_paths = Index::load(path::index())
                .map(|index| unresolved_conflicted_paths(&index, &[]))
                .unwrap_or_default();
            let conflict_path_bufs: Vec<PathBuf> =
                conflicted_paths.iter().map(PathBuf::from).collect();
            let comment_char = merge_comment_char().await?;
            let use_scissors = merge_uses_scissors_for_conflicts(message_settings.cleanup).await?;
            let conflict_message = append_conflict_comments_with_options(
                &conflict_message,
                &conflict_path_bufs,
                comment_char,
                use_scissors,
            );
            let merge_state = MergeState {
                head_name,
                orig_head: current_id.to_string(),
                target: primary_target_id.to_string(),
                target_ref: primary_target_ref,
                targets: extra_target_ids,
                target_refs: extra_target_refs,
                base: bases.first().map(ToString::to_string),
                strategy: None,
                external_strategy: Some(name.to_string()),
                allow_unrelated_histories: options.allow_unrelated_histories,
                skip_hooks: options.skip_hooks,
                signing_policy: options.signing_policy,
                signoff: options.signoff,
                show_stat: options.show_stat,
                rerere_autoupdate: options.rerere_autoupdate,
                conflicted_paths,
                message: Some(conflict_message.clone()),
                auto_merge: None,
            };
            merge_state.save()?;
            if let Ok(msg_path) = merge_message_path() {
                write_merge_message(&msg_path, &conflict_message)?;
            }
            if manage_autostash && !options.dry_run {
                let _ = resolve_pending_autostash(output, false).await;
            }
            return Err(MergeError::ExternalStrategyFailed {
                name: name.to_string(),
            });
        }
        rewind_tree_to_pristine_head().await?;
        if manage_autostash && !options.dry_run {
            let _ = resolve_pending_autostash(output, false).await;
        }
        if record_conflict_state {
            return Err(MergeError::ExternalStrategyUnhandled {
                name: name.to_string(),
            });
        }
        return Ok(ExternalAttemptOutcome::Unhandled);
    }

    let index =
        Index::load(path::index()).map_err(|error| MergeError::IndexLoad(error.to_string()))?;
    let items = index_tree_items(&index)?;
    let tree_id = create_tree_from_items_map(&items).map_err(MergeError::TreeCreate)?;
    let files_changed =
        count_item_map_changes(&commit_tree_items_with_gitlinks(&current_commit)?, &items);

    let mut parent_ids = Vec::with_capacity(resolved_targets.len() + 1);
    parent_ids.push(current_id);
    parent_ids.extend(resolved_targets.iter().map(|(_, commit)| commit.id));

    if options.squash {
        let target_ids: Vec<ObjectHash> = resolved_targets
            .iter()
            .map(|(_, commit)| commit.id)
            .collect();
        let comment_char = merge_comment_char().await?;
        record_squash_message_for_targets(current_id, &target_ids, &[], comment_char, false)?;
        let autostash = if manage_autostash && !options.dry_run {
            resolve_pending_autostash(output, false).await
        } else {
            None
        };
        return Ok(ExternalAttemptOutcome::Clean(PullMergeSummary {
            strategy: "squash".to_string(),
            selected_strategy: Some(name.to_string()),
            old_commit: Some(current_id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash,
        }));
    }

    if options.no_commit {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        MergeState {
            head_name,
            orig_head: current_id.to_string(),
            target: primary_target_id.to_string(),
            target_ref: primary_target_ref,
            targets: extra_target_ids,
            target_refs: extra_target_refs,
            base: bases.first().map(ToString::to_string),
            strategy: None,
            external_strategy: Some(name.to_string()),
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: options.signing_policy,
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            conflicted_paths: Vec::new(),
            message: Some(resolved_message),
            auto_merge: None,
        }
        .save()?;
        let autostash = if manage_autostash && !options.dry_run {
            resolve_pending_autostash(output, false).await
        } else {
            None
        };
        return Ok(ExternalAttemptOutcome::Clean(PullMergeSummary {
            strategy: "no-commit".to_string(),
            selected_strategy: Some(name.to_string()),
            old_commit: Some(current_id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: parent_ids.iter().map(ToString::to_string).collect(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash,
        }));
    }

    if !options.skip_hooks {
        run_pre_merge_commit_hook(output).await?;
    }
    let message = resolve_merge_message(
        &current_commit,
        &resolved_targets,
        &head_name,
        message_settings,
        options.skip_hooks,
        output,
    )
    .await?;
    let policy = match options.signing_policy {
        Some(policy) => policy,
        None => signing::resolve_signing_policy(false, false).await?,
    };
    let merge_commit = build_merge_commit(
        tree_id,
        parent_ids.clone(),
        &message,
        policy,
        options.signoff,
    )
    .await?;
    save_object(&merge_commit, &merge_commit.id)
        .map_err(|error| MergeError::CommitSave(error.to_string()))?;
    let upstream = branches.join(", ");
    update_head_with_reflog(&head_name, merge_commit.id, &upstream, name).await?;
    reset_index_and_workdir_to_tree(&tree_id).await?;
    run_advisory_repo_hook(RepoHook::PostCommit, &[], None, output).await;
    let autostash = if manage_autostash && !options.dry_run {
        resolve_pending_autostash(output, false).await
    } else {
        None
    };
    Ok(ExternalAttemptOutcome::Clean(PullMergeSummary {
        strategy: "external".to_string(),
        selected_strategy: Some(name.to_string()),
        old_commit: Some(current_id.to_string()),
        commit: Some(merge_commit.id.to_string()),
        files_changed,
        up_to_date: false,
        parents: parent_ids.iter().map(ToString::to_string).collect(),
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash,
    }))
}

fn external_strategy_option_name(option: MergeStrategyOption) -> &'static str {
    match option {
        MergeStrategyOption::Ours => "--ours",
        MergeStrategyOption::Theirs => "--theirs",
        MergeStrategyOption::IgnoreSpaceChange => "--ignore-space-change",
        MergeStrategyOption::IgnoreAllSpace => "--ignore-all-space",
        MergeStrategyOption::IgnoreSpaceAtEol => "--ignore-space-at-eol",
        MergeStrategyOption::IgnoreCrAtEol => "--ignore-cr-at-eol",
        MergeStrategyOption::Renormalize => "--renormalize",
        MergeStrategyOption::NoRenormalize => "--no-renormalize",
    }
}

async fn merge_comment_char() -> Result<char, MergeError> {
    let value =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "core.commentChar")
            .await
            .map_err(|error| {
                MergeError::HistoryConfig(
                    crate::command::history_config::HistoryConfigError::Read {
                        key: "core.commentChar".to_string(),
                        detail: format!("{error:#}"),
                    },
                )
            })?;
    Ok(match value.as_deref() {
        None | Some("auto") => '#',
        Some(raw) => {
            let mut chars = raw.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) if ch != '\n' => ch,
                _ => '#',
            }
        }
    })
}

async fn merge_configured_cleanup() -> Result<Option<CleanupMode>, MergeError> {
    let value =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "commit.cleanup")
            .await
            .map_err(|error| {
                MergeError::HistoryConfig(
                    crate::command::history_config::HistoryConfigError::Read {
                        key: "commit.cleanup".to_string(),
                        detail: format!("{error:#}"),
                    },
                )
            })?;
    match value {
        Some(raw) => parse_cleanup_mode(&raw)
            .map(Some)
            .ok_or(MergeError::InvalidCleanup(raw)),
        None => Ok(None),
    }
}

async fn merge_uses_scissors_for_conflicts(cli_cleanup: Option<&str>) -> Result<bool, MergeError> {
    if let Some(raw) = cli_cleanup {
        let mode =
            parse_cleanup_mode(raw).ok_or_else(|| MergeError::InvalidCleanup(raw.to_string()))?;
        return Ok(mode == CleanupMode::Scissors);
    }
    Ok(merge_configured_cleanup().await? == Some(CleanupMode::Scissors))
}

fn validate_effective_merge_args(args: &MergeArgs) -> Result<(), MergeError> {
    if let Some(into_name) = args.into_name.as_deref() {
        crate::command::merge_message::validate_into_name(into_name)
            .map_err(MergeError::InvalidOptions)?;
    }
    if args.squash && args.no_commit {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--no-commit' cannot be used together".to_string(),
        ));
    }
    if args.squash && args.commit && !args.no_commit {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--commit.' cannot be used together".to_string(),
        ));
    }
    if args.squash && args.no_ff {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--no-ff.' cannot be used together".to_string(),
        ));
    }
    if args.squash && args.dry_run {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--dry-run' cannot be used together".to_string(),
        ));
    }
    if args.squash && (args.gpg_sign || args.no_gpg_sign) {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--gpg-sign'/'--no-gpg-sign' cannot be used together"
                .to_string(),
        ));
    }
    if args.squash && args.signoff {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--signoff' cannot be used together".to_string(),
        ));
    }
    if args.squash && args.no_signoff {
        return Err(MergeError::InvalidOptions(
            "options '--squash' and '--no-signoff' cannot be used together".to_string(),
        ));
    }
    if args.edit && args.dry_run {
        return Err(MergeError::InvalidOptions(
            "options '--edit' and '--dry-run' cannot be used together".to_string(),
        ));
    }
    if args.autostash && args.dry_run {
        return Err(MergeError::InvalidOptions(
            "options '--autostash' and '--dry-run' cannot be used together".to_string(),
        ));
    }
    Ok(())
}

fn merge_branch_options_into_args(args: &mut MergeArgs, cfg: MergeArgs) -> Result<(), MergeError> {
    // Precedence (ADR-I978-03): default < branch.<name>.mergeOptions < explicit CLI.
    if !args.ff && !args.no_ff && !args.ff_only {
        args.ff = cfg.ff;
        args.no_ff = cfg.no_ff;
        args.ff_only = cfg.ff_only;
    }
    if !args.squash && !args.no_squash {
        args.squash = cfg.squash;
        args.no_squash = cfg.no_squash;
    }
    if !args.commit && !args.no_commit {
        args.commit = cfg.commit;
        args.no_commit = cfg.no_commit;
    }
    if args.log.is_none() && !args.no_log {
        args.log = cfg.log;
        args.no_log = cfg.no_log;
    }
    if !args.edit && !args.no_edit {
        args.edit = cfg.edit;
        args.no_edit = cfg.no_edit;
    }
    if !args.stat && !args.no_stat {
        args.stat = cfg.stat;
        args.no_stat = cfg.no_stat;
    }
    if !args.verify_signatures && !args.no_verify_signatures {
        args.verify_signatures = cfg.verify_signatures;
        args.no_verify_signatures = cfg.no_verify_signatures;
    }
    if !args.autostash && !args.no_autostash {
        args.autostash = cfg.autostash;
        args.no_autostash = cfg.no_autostash;
    }
    if !args.rerere_autoupdate && !args.no_rerere_autoupdate {
        args.rerere_autoupdate = cfg.rerere_autoupdate;
        args.no_rerere_autoupdate = cfg.no_rerere_autoupdate;
    }
    if !args.gpg_sign && !args.no_gpg_sign {
        args.gpg_sign = cfg.gpg_sign;
        args.no_gpg_sign = cfg.no_gpg_sign;
    }
    if !args.signoff && !args.no_signoff {
        args.signoff = cfg.signoff;
        args.no_signoff = cfg.no_signoff;
    }
    if args.strategy.is_empty() {
        args.strategy = cfg.strategy;
    }
    if !cfg.strategy_option.is_empty() {
        let mut combined = cfg.strategy_option;
        combined.append(&mut args.strategy_option);
        args.strategy_option = combined;
    }
    if args.message.is_none() && args.file.is_none() {
        args.message = cfg.message;
        args.file = cfg.file;
    }
    if args.into_name.is_none() {
        args.into_name = cfg.into_name;
    }
    if args.cleanup.is_none() {
        args.cleanup = cfg.cleanup;
    }
    args.allow_unrelated_histories |= cfg.allow_unrelated_histories;
    args.no_verify |= cfg.no_verify;
    args.verbose |= cfg.verbose;
    args.no_progress |= cfg.no_progress;
    args.dry_run |= cfg.dry_run;

    validate_effective_merge_args(args)
}

async fn apply_branch_merge_options(args: &mut MergeArgs, branch: &str) -> Result<(), MergeError> {
    let tokens = crate::command::history_config::branch_merge_options(branch).await?;
    if tokens.is_empty() {
        return validate_effective_merge_args(args);
    }
    let key = format!("branch.{branch}.mergeOptions");
    let argv = std::iter::once("merge").chain(tokens.iter().map(String::as_str));
    let cfg = MergeArgs::try_parse_from(argv).map_err(|_| {
        MergeError::HistoryConfig(
            crate::command::history_config::HistoryConfigError::Invalid {
                key,
                value: tokens.join(" "),
                expected: "a space-separated option list",
            },
        )
    })?;
    merge_branch_options_into_args(args, cfg)
}

const fn rerere_autoupdate_override(enabled: bool, disabled: bool) -> Option<bool> {
    if enabled {
        Some(true)
    } else if disabled {
        Some(false)
    } else {
        None
    }
}

fn attach_selected_strategy(mut summary: PullMergeSummary, selected: &str) -> PullMergeSummary {
    if summary.selected_strategy.as_deref() == Some("in-index") {
        return summary;
    }
    if !matches!(
        summary.strategy.as_str(),
        "fast-forward" | "already-up-to-date" | "abort"
    ) {
        summary.selected_strategy = Some(selected.to_string());
    }
    summary
}

/// Try repeated `-s` values without letting a failed candidate touch the
/// repository. Each probe is the existing zero-write dry-run path; the first
/// clean strategy is then executed once for real. If every strategy conflicts,
/// the lowest Git `evaluate_result()` score is replayed, with the later
/// strategy winning a tie (`builtin/merge.c`, git@3cb9185f6).
fn strategy_unhandled(error: &PullMergeError) -> bool {
    matches!(
        error,
        PullMergeError::DirtyOverlap { .. }
            | PullMergeError::DirtyStaged { .. }
            | PullMergeError::UntrackedOverwrite { .. }
            | PullMergeError::UntrackedDirectoryOverwrite { .. }
            | PullMergeError::FastForwardRefusal(..)
            | PullMergeError::OctopusMergeFailed
            | PullMergeError::TwoHeadOnlyStrategyFailed { .. }
            | PullMergeError::ExternalStrategyUnhandled { .. }
    )
}

async fn validate_multi_head_targets_before_attempt(
    branches: &[String],
) -> Result<(), PullMergeError> {
    if MergeState::load_optional_sync()
        .map_err(PullMergeError::StateLoad)?
        .is_some()
    {
        return Err(PullMergeError::MergeInProgress);
    }
    let initial_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let unresolved = unresolved_conflicted_paths(&initial_index, &[]);
    if !unresolved.is_empty() {
        return Err(PullMergeError::Conflicts {
            paths: unresolved.join(", "),
            squash: true,
        });
    }
    let _current_id = Head::current_commit()
        .await
        .ok_or(PullMergeError::OctopusUnbornHead)?;
    for branch in branches {
        let resolved = resolve_merge_target(branch).await?;
        let _: Commit = load_object(&resolved.oid).map_err(|error| PullMergeError::TargetLoad {
            commit_id: resolved.oid.to_string(),
            detail: error.to_string(),
        })?;
    }
    Ok(())
}

/// Dispatch multi-head merges across default `octopus`, explicit single
/// strategies (failing two-head-only strategies with Git's exit-2 diagnostics
/// and autostash restoration, or running an external strategy across all
/// heads), and multi-`-s` fallback chains (MP2-18 / `#1025`, MP2-20 / `#1027`).
async fn run_multi_head_merge(
    branches: &[String],
    output: &OutputConfig,
    options: PullMergeOptions,
    requested_strategies: &[RequestedMergeStrategy],
    strategy_options: &[MergeStrategyOption],
) -> Result<PullMergeSummary, PullMergeError> {
    match requested_strategies {
        [] => {
            let summary = run_octopus_merge_with_autostash(branches, output, options, true).await?;
            Ok(attach_selected_strategy(summary, "octopus"))
        }
        [RequestedMergeStrategy::Builtin(MergeStrategy::Ours)] => {
            let summary = run_octopus_merge_with_autostash(branches, output, options, true).await?;
            Ok(attach_selected_strategy(summary, "ours"))
        }
        [RequestedMergeStrategy::Builtin(MergeStrategy::Octopus)] => {
            let summary = run_octopus_merge_with_autostash(branches, output, options, true).await?;
            Ok(attach_selected_strategy(summary, "octopus"))
        }
        [RequestedMergeStrategy::External(name)] => {
            run_external_merge_strategy(name, branches, &options, strategy_options, output, true)
                .await
        }
        [RequestedMergeStrategy::Builtin(strategy)] => {
            validate_multi_head_targets_before_attempt(branches).await?;
            if !options.dry_run {
                prepare_merge_autostash(&options, output).await?;
                let _ = resolve_pending_autostash(output, false).await;
            }
            Err(PullMergeError::TwoHeadOnlyStrategyFailed {
                strategy: strategy.name().to_string(),
            })
        }
        strategies => {
            run_multi_head_merge_with_strategy_fallback(
                branches,
                output,
                options,
                strategies,
                strategy_options,
            )
            .await
        }
    }
}

async fn run_multi_head_merge_with_strategy_fallback(
    branches: &[String],
    output: &OutputConfig,
    options: PullMergeOptions,
    strategies: &[RequestedMergeStrategy],
    strategy_options: &[MergeStrategyOption],
) -> Result<PullMergeSummary, PullMergeError> {
    validate_multi_head_targets_before_attempt(branches).await?;
    if !options.dry_run {
        prepare_merge_autostash(&options, output).await?;
    }
    let mut any_unhandled = false;
    let mut best_external_conflict: Option<(String, StrategyEvaluationScore)> = None;
    let mut outcome: Result<PullMergeSummary, PullMergeError> = Err(PullMergeError::History(
        "no merge strategy produced an outcome".to_string(),
    ));

    for (idx, strategy) in strategies.iter().enumerate() {
        if idx > 0 && !output.is_json() && !output.quiet {
            println!("Rewinding the tree to pristine...");
        }
        if !output.is_json() && !output.quiet {
            println!("Trying merge strategy {}...", strategy.name());
        }
        match strategy {
            RequestedMergeStrategy::Builtin(
                MergeStrategy::Ort | MergeStrategy::Recursive | MergeStrategy::Resolve,
            ) => {
                if !output.is_json() {
                    eprintln!("error: Not handling anything other than two heads merge.");
                }
                any_unhandled = true;
            }
            RequestedMergeStrategy::Builtin(
                builtin @ (MergeStrategy::Octopus | MergeStrategy::Ours),
            ) => {
                let mut attempt = options.clone();
                attempt.strategy = Some(*builtin);
                attempt.autostash = Some(false);
                match run_octopus_merge_with_autostash(branches, output, attempt, false).await {
                    Ok(summary) => {
                        outcome = Ok(attach_selected_strategy(summary, builtin.name()));
                        break;
                    }
                    Err(error)
                        if strategy_unhandled(&error)
                            || matches!(error, PullMergeError::OctopusConflict { .. }) =>
                    {
                        any_unhandled = true;
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            RequestedMergeStrategy::External(name) => {
                let mut attempt = options.clone();
                attempt.autostash = Some(false);
                match attempt_external_merge_strategy(
                    name,
                    branches,
                    &attempt,
                    strategy_options,
                    output,
                    false,
                    false,
                )
                .await
                {
                    Ok(ExternalAttemptOutcome::Clean(summary)) => {
                        outcome = Ok(summary);
                        break;
                    }
                    Ok(ExternalAttemptOutcome::Conflict { score }) => {
                        if best_external_conflict
                            .as_ref()
                            .is_none_or(|(_, current)| score.replaces(*current))
                        {
                            best_external_conflict = Some((name.clone(), score));
                        }
                    }
                    Ok(ExternalAttemptOutcome::Unhandled) => {
                        any_unhandled = true;
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
        }
    }

    if outcome.is_err() && matches!(&outcome, Err(PullMergeError::History(_))) {
        if let Some((name, _)) = best_external_conflict {
            if !output.is_json() && !output.quiet {
                println!("Using the {name} strategy to prepare resolving by hand.");
            }
            let mut selected = options.clone();
            selected.autostash = Some(false);
            outcome = run_external_merge_strategy(
                &name,
                branches,
                &selected,
                strategy_options,
                output,
                false,
            )
            .await;
        } else if any_unhandled {
            outcome = Err(PullMergeError::NoStrategyHandled);
        }
    }

    let autostash = if options.dry_run {
        None
    } else {
        resolve_pending_autostash(output, false).await
    };
    match outcome {
        Ok(mut summary) => {
            summary.autostash = autostash;
            Ok(summary)
        }
        Err(error) => Err(error),
    }
}

async fn run_merge_with_strategy_fallback(
    target_ref: &str,
    upstream: &str,
    output: &OutputConfig,
    options: PullMergeOptions,
    strategies: &[RequestedMergeStrategy],
    strategy_options: &[MergeStrategyOption],
) -> Result<PullMergeSummary, PullMergeError> {
    let manage_outer_autostash = !options.dry_run
        && strategies
            .iter()
            .any(|strategy| matches!(strategy, RequestedMergeStrategy::External(_)));
    if manage_outer_autostash {
        prepare_merge_autostash(&options, output).await?;
    }
    let mut best: Option<(RequestedMergeStrategy, StrategyEvaluationScore)> = None;
    let mut probe_output = output.clone();
    probe_output.quiet = true;
    let mut any_unhandled = false;
    let single_branch = [target_ref.to_string()];
    let mut outcome: Option<Result<PullMergeSummary, PullMergeError>> = None;

    for (idx, strategy) in strategies.iter().enumerate() {
        if idx > 0 && !output.is_json() && !output.quiet {
            println!("Rewinding the tree to pristine...");
        }
        if !output.is_json() && !output.quiet {
            println!("Trying merge strategy {}...", strategy.name());
        }
        match strategy {
            RequestedMergeStrategy::Builtin(builtin) => {
                let sink = StrategyEvaluationSink::default();
                let mut probe = options.clone();
                probe.strategy = Some(*builtin);
                probe.dry_run = true;
                probe.autostash = Some(false);
                probe.strategy_evaluation = Some(sink.clone());
                let summary = match run_merge_for_pull_with_options(
                    target_ref,
                    upstream,
                    &probe_output,
                    probe,
                )
                .await
                {
                    Ok(summary) => summary,
                    Err(error) if strategy_unhandled(&error) => {
                        any_unhandled = true;
                        continue;
                    }
                    Err(error) => {
                        outcome = Some(Err(error));
                        break;
                    }
                };
                if !summary.would_conflict {
                    let mut selected = options.clone();
                    selected.strategy = Some(*builtin);
                    if manage_outer_autostash {
                        selected.autostash = Some(false);
                    }
                    match run_merge_for_pull_with_options(
                        target_ref,
                        upstream,
                        &probe_output,
                        selected,
                    )
                    .await
                    {
                        Ok(summary) => {
                            outcome = Some(Ok(attach_selected_strategy(summary, builtin.name())));
                            break;
                        }
                        Err(error) if strategy_unhandled(&error) => {
                            any_unhandled = true;
                            continue;
                        }
                        Err(error) => {
                            outcome = Some(Err(error));
                            break;
                        }
                    }
                }

                let score = match sink.score() {
                    Ok(score) => score,
                    Err(error) => {
                        outcome = Some(Err(error));
                        break;
                    }
                };
                if best
                    .as_ref()
                    .is_none_or(|(_, current)| score.replaces(*current))
                {
                    best = Some((RequestedMergeStrategy::Builtin(*builtin), score));
                }
            }
            RequestedMergeStrategy::External(name) => {
                let mut attempt = options.clone();
                attempt.autostash = Some(false);
                match attempt_external_merge_strategy(
                    name,
                    &single_branch,
                    &attempt,
                    strategy_options,
                    output,
                    false,
                    false,
                )
                .await
                {
                    Ok(ExternalAttemptOutcome::Clean(summary)) => {
                        outcome = Some(Ok(summary));
                        break;
                    }
                    Ok(ExternalAttemptOutcome::Conflict { score }) => {
                        if best
                            .as_ref()
                            .is_none_or(|(_, current)| score.replaces(*current))
                        {
                            best = Some((RequestedMergeStrategy::External(name.clone()), score));
                        }
                    }
                    Ok(ExternalAttemptOutcome::Unhandled) => {
                        any_unhandled = true;
                    }
                    Err(error) => {
                        outcome = Some(Err(error));
                        break;
                    }
                }
            }
        }
    }

    let final_outcome = match outcome {
        Some(result) => result,
        None => {
            let Some((strategy, _)) = best else {
                let err = if any_unhandled {
                    PullMergeError::NoStrategyHandled
                } else {
                    PullMergeError::History("no merge strategy produced an outcome".to_string())
                };
                if manage_outer_autostash {
                    let _ = resolve_pending_autostash(output, false).await;
                }
                return Err(err);
            };
            if !output.is_json() && !output.quiet {
                println!(
                    "Using the {} strategy to prepare resolving by hand.",
                    strategy.name()
                );
            }
            match strategy {
                RequestedMergeStrategy::Builtin(builtin) => {
                    let mut selected = options;
                    selected.strategy = Some(builtin);
                    if manage_outer_autostash {
                        selected.autostash = Some(false);
                    }
                    run_merge_for_pull_with_options(target_ref, upstream, output, selected)
                        .await
                        .map(|summary| attach_selected_strategy(summary, builtin.name()))
                }
                RequestedMergeStrategy::External(name) => {
                    let mut selected = options;
                    selected.autostash = Some(false);
                    run_external_merge_strategy(
                        &name,
                        &single_branch,
                        &selected,
                        strategy_options,
                        output,
                        false,
                    )
                    .await
                }
            }
        }
    };

    if manage_outer_autostash {
        let autostash = resolve_pending_autostash(output, false).await;
        match final_outcome {
            Ok(mut summary) => {
                summary.autostash = autostash;
                Ok(summary)
            }
            Err(error) => Err(error),
        }
    } else {
        final_outcome
    }
}

/// Build a merge commit that carries the repository's configured identity.
///
/// `Commit::from_tree_id` hardcodes `mega <admin@mega.org>` as both author and
/// committer, so every merge commit built through it silently discards
/// `user.name` / `user.email` (and the `GIT_AUTHOR_*` / `GIT_COMMITTER_*`
/// overrides). A merge commit is an ordinary commit as far as authorship goes,
/// so it resolves its identity through the same path as `libra commit`.
async fn build_merge_commit(
    tree_id: ObjectHash,
    parent_commit_ids: Vec<ObjectHash>,
    message: &str,
    signing_policy: crate::command::history_config::CommitSigningPolicy,
    signoff: bool,
) -> Result<Commit, PullMergeError> {
    let (author, committer, _) = crate::command::commit::create_commit_signatures(None, None)
        .await
        .map_err(|error| PullMergeError::IdentityMissing(error.to_string()))?;
    // The common commit trailer engine owns blank-line and existing-trailer
    // block handling. Do this after every merge-message hook has finished so
    // a cleanup/editing step cannot separate the generated signoff from its
    // final trailer block.
    let message = if signoff {
        let trailer_value = format!("{} <{}>", committer.name, committer.email);
        let trailer = format!("Signed-off-by: {trailer_value}");
        if crate::internal::log::trailer::parse_trailers(message)
            .iter()
            .any(|existing| {
                existing.key_matches("Signed-off-by") && existing.value == trailer_value
            })
        {
            message.to_string()
        } else {
            crate::command::commit::append_trailers(message, &[trailer])
        }
    } else {
        message.to_string()
    };
    let map_sign_err = |error: crate::command::commit::CommitError| match error {
        crate::command::commit::CommitError::HistoryConfig(err) => {
            PullMergeError::HistoryConfig(err)
        }
        other => PullMergeError::CommitSigning(other.to_string()),
    };
    let gpg_signature = match signing_policy {
        crate::command::history_config::CommitSigningPolicy::Disable => None,
        crate::command::history_config::CommitSigningPolicy::Force => {
            crate::command::commit::vault_sign_commit(
                &tree_id,
                &parent_commit_ids,
                &author,
                &committer,
                &message,
                true,
            )
            .await
            .map_err(map_sign_err)?
        }
        crate::command::history_config::CommitSigningPolicy::InheritVault => {
            crate::command::commit::vault_sign_commit(
                &tree_id,
                &parent_commit_ids,
                &author,
                &committer,
                &message,
                false,
            )
            .await
            .map_err(map_sign_err)?
        }
    };
    Ok(Commit::new(
        author,
        committer,
        tree_id,
        parent_commit_ids,
        &format_commit_msg(&message, gpg_signature.as_deref()),
    ))
}

async fn run_pre_merge_commit_hook(output: &OutputConfig) -> Result<(), PullMergeError> {
    run_blocking_merge_hook(RepoHook::PreMergeCommit, &[], None, output).await
}

async fn run_blocking_merge_hook(
    hook: RepoHook,
    args: &[String],
    writable_message_file: Option<&Path>,
    output: &OutputConfig,
) -> Result<(), PullMergeError> {
    run_blocking_merge_hook_with_env(hook, args, writable_message_file, &[], output).await
}

async fn run_blocking_merge_hook_with_env(
    hook: RepoHook,
    args: &[String],
    writable_message_file: Option<&Path>,
    extra_env: &[(&str, &str)],
    output: &OutputConfig,
) -> Result<(), PullMergeError> {
    let Some(hook_output) =
        run_repo_hook_with_io_and_env(hook, args, None, writable_message_file, extra_env)
            .await
            .map_err(|error| PullMergeError::RepositoryHook {
                hook: hook.as_str(),
                detail: error.to_string(),
            })?
    else {
        return Ok(());
    };
    replay_repo_hook_output(&hook_output, output).map_err(|detail| {
        PullMergeError::RepositoryHook {
            hook: hook.as_str(),
            detail,
        }
    })?;
    if hook_output.timed_out {
        return Err(PullMergeError::RepositoryHook {
            hook: hook.as_str(),
            detail: format!(
                "hook '{}' exceeded the 15 minute timeout",
                hook_output.path.display()
            ),
        });
    }
    if hook_output.exit_code != 0 {
        return Err(PullMergeError::RepositoryHook {
            hook: hook.as_str(),
            detail: format!(
                "hook '{}' failed with exit code {}",
                hook_output.path.display(),
                hook_output.exit_code
            ),
        });
    }
    Ok(())
}

/// Run the Git merge message lifecycle in exact order:
/// 1. Write initial merge message to `MERGE_MSG`.
/// 2. Run `prepare-commit-msg <MERGE_MSG> merge` (even with `--no-verify`;
///    skipped only by `LIBRA_NO_HOOKS=1`), passing `GIT_EDITOR=:` when `!edit`
///    or the resolved editor command when `edit`.
/// 3. If `edit`, open the editor on the hook-prepared `MERGE_MSG`.
/// 4. Run cleanup (`finalize_merge_message`) and persist the finalized message.
/// 5. Unless `skip_commit_msg_hook` (`--no-verify`), run `commit-msg <MERGE_MSG>`.
async fn run_merge_message_lifecycle(
    initial_message: &str,
    cleanup: Option<&str>,
    edit: bool,
    skip_commit_msg_hook: bool,
    output: &OutputConfig,
) -> Result<String, PullMergeError> {
    let message_path = merge_message_path()?;
    write_merge_message(&message_path, initial_message)?;
    let message_path_arg = message_path
        .to_str()
        .ok_or_else(|| PullMergeError::RepositoryHook {
            hook: RepoHook::PrepareCommitMsg.as_str(),
            detail: format!(
                "merge commit message path '{}' is not valid UTF-8",
                message_path.display()
            ),
        })?
        .to_string();

    let resolved_editor = if edit {
        editor::resolve_editor().await
    } else {
        None
    };
    let mut prepare_env: Vec<(&str, &str)> = Vec::new();
    if edit {
        if let Some(cmd) = resolved_editor.as_deref() {
            prepare_env.push(("GIT_EDITOR", cmd));
        }
    } else {
        prepare_env.push(("GIT_EDITOR", ":"));
    }

    run_blocking_merge_hook_with_env(
        RepoHook::PrepareCommitMsg,
        &[message_path_arg.clone(), "merge".to_string()],
        Some(&message_path),
        &prepare_env,
        output,
    )
    .await?;
    let prepared = read_merge_message(&message_path)?;
    let edited = if edit {
        edit_merge_message(&prepared).await?
    } else {
        prepared
    };
    let cleaned = finalize_merge_message(&edited, cleanup, edit).await?;
    write_merge_message(&message_path, &cleaned)?;
    if !skip_commit_msg_hook {
        run_blocking_merge_hook(
            RepoHook::CommitMsg,
            &[message_path_arg],
            Some(&message_path),
            output,
        )
        .await?;
        let final_msg = read_merge_message(&message_path)?;
        if final_msg.trim().is_empty() {
            return Err(PullMergeError::RepositoryHook {
                hook: RepoHook::CommitMsg.as_str(),
                detail: "hook left the merge commit message empty".to_string(),
            });
        }
        return Ok(final_msg);
    }
    Ok(cleaned)
}

/// Verify `commit`'s OpenPGP or SSH signature for a `--verify-signatures`
/// merge, enforcing both `gpg.minTrustLevel` and merge's built-in `marginal`
/// floor (whichever is stricter). Run on the already-loaded tip commit (before
/// any state mutation) so the verified object is exactly the one being merged.
async fn verify_merge_commit_signature(commit: &Commit) -> Result<String, MergeError> {
    use crate::command::{
        commit::{CommitSignatureStatus, SignatureTrustLevel, verify_commit_signature_detailed},
        history_config::{HistoryConfigError, gpg_min_trust_level},
    };

    let configured_min_trust = match gpg_min_trust_level().await {
        Ok(level) => level,
        Err(HistoryConfigError::Invalid { value, .. }) => {
            return Err(MergeError::InvalidOptions(format!(
                "invalid value for 'gpg.mintrustlevel': '{value}'"
            )));
        }
        Err(err) => return Err(MergeError::HistoryConfig(err)),
    };
    let required_min_trust = configured_min_trust
        .unwrap_or(SignatureTrustLevel::Undefined)
        .max(SignatureTrustLevel::Marginal);

    let verification = verify_commit_signature_detailed(commit)
        .await
        .map_err(|error| MergeError::SignatureCheck(error.to_string()))?;
    for warning in verification.warnings {
        eprintln!("warning: {warning}");
    }
    match verification.status {
        CommitSignatureStatus::Good { trust } if trust >= required_min_trust => Ok(verification
            .signer
            .unwrap_or_else(|| "unknown signer".to_string())),
        CommitSignatureStatus::Good { .. } => Err(MergeError::UntrustedMergeSignature {
            commit: commit.id.to_string(),
            signer: verification
                .signer
                .unwrap_or_else(|| "unknown signer".to_string()),
        }),
        CommitSignatureStatus::Bad => Err(MergeError::BadMergeSignature {
            commit: commit.id.to_string(),
        }),
        CommitSignatureStatus::Unsigned => Err(MergeError::UnsignedMergeCommit {
            commit: commit.id.to_string(),
        }),
    }
}

/// Parent OIDs for a user `commit` that finishes this merge: HEAD plus every
/// recorded target (ADR-HF-21 / #477 HF-27).
/// Default message replayed by `commit` when no `-m`/`-F` is given.
fn squash_message_path() -> PathBuf {
    util::request_worktree_gitdir_strict().join("SQUASH_MSG")
}

/// Git's `SQUASH_MSG` analog: a squash merge writes this, `commit` reads it,
/// and a successful commit deletes it (MC12).
struct OctopusTree {
    items: HashMap<PathBuf, MergeTreeEntry>,
    blobs: VirtualBlobs,
    rename_outcomes: Vec<(String, RenameOutcome)>,
}

enum OctopusTreeOutcome {
    Clean(OctopusTree),
    Conflict {
        target: String,
        conflicts: Vec<(PathBuf, ConflictKind)>,
    },
}

async fn run_octopus_merge_with_autostash(
    branches: &[String],
    output: &OutputConfig,
    options: PullMergeOptions,
    manage_autostash: bool,
) -> Result<PullMergeSummary, PullMergeError> {
    if MergeState::load_optional_sync()
        .map_err(PullMergeError::StateLoad)?
        .is_some()
    {
        return Err(PullMergeError::MergeInProgress);
    }
    let initial_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let unresolved = unresolved_conflicted_paths(&initial_index, &[]);
    if !unresolved.is_empty() {
        return Err(PullMergeError::Conflicts {
            paths: unresolved.join(", "),
            squash: true,
        });
    }

    let current_id = Head::current_commit()
        .await
        .ok_or(PullMergeError::OctopusUnbornHead)?;
    let current: Commit =
        load_object(&current_id).map_err(|error| PullMergeError::CurrentLoad {
            commit_id: current_id.to_string(),
            detail: error.to_string(),
        })?;
    let mut requested = Vec::with_capacity(branches.len());
    for branch in branches {
        let resolved = resolve_merge_target(branch).await?;
        let id = resolved.oid;
        let commit: Commit = load_object(&id).map_err(|error| PullMergeError::TargetLoad {
            commit_id: id.to_string(),
            detail: error.to_string(),
        })?;
        if options.verify_signatures {
            let signer = verify_merge_commit_signature(&commit).await?;
            if !output.quiet && !output.is_json() {
                println!(
                    "Commit {} has a good GPG signature by {signer}",
                    commit.id.to_string().chars().take(7).collect::<String>()
                );
            }
        }
        requested.push((resolved, commit));
    }

    // Git's `reduce_parents`: reduce HEAD and every requested tip together,
    // then retain the surviving remote tips in their original command-line
    // order. Octopus is NO_FAST_FORWARD, so HEAD is reinserted as the first
    // parent even when a target subsumes it.
    let mut all_heads = Vec::with_capacity(requested.len() + 1);
    all_heads.push(current.id);
    all_heads.extend(requested.iter().map(|(_, commit)| commit.id));
    let reduced = merge_base::reduce_heads(&all_heads)
        .map_err(|error| PullMergeError::History(error.to_string()))?;
    let reduced_set: HashSet<ObjectHash> = reduced.into_iter().collect();
    let mut selected_ids = HashSet::new();
    let resolved_targets: Vec<(MergeTarget, Commit)> = requested
        .into_iter()
        .filter(|(_, commit)| {
            commit.id != current.id
                && reduced_set.contains(&commit.id)
                && selected_ids.insert(commit.id)
        })
        .collect();
    let targets: Vec<(String, Commit)> = resolved_targets
        .iter()
        .map(|(target, commit)| (target.literal.clone(), commit.clone()))
        .collect();

    if targets.is_empty() {
        return Ok(PullMergeSummary {
            strategy: "already-up-to-date".to_string(),
            selected_strategy: None,
            old_commit: Some(current.id.to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: true,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: options.dry_run,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }
    if !options.allow_unrelated_histories {
        let mut tips = Vec::with_capacity(targets.len() + 1);
        tips.push(current.id);
        tips.extend(targets.iter().map(|(_, commit)| commit.id));
        let global_bases = merge_base::octopus_merge_bases(&tips)
            .map_err(|error| PullMergeError::History(error.to_string()))?;
        if global_bases.is_empty() {
            return Err(PullMergeError::UnrelatedHistories);
        }
    }
    if options.ff_only {
        let show_advice = crate::command::history_config::advice_diverging().await?;
        return Err(PullMergeError::NonFastForward {
            current: current.id.to_string(),
            target: targets
                .iter()
                .map(|(_, commit)| commit.id.to_string())
                .collect::<Vec<_>>()
                .join(","),
            show_advice,
        });
    }

    let head_name = current_head_name().await?;
    let target_refs: Vec<String> = targets.iter().map(|(name, _)| name.clone()).collect();
    let upstream = target_refs.join(", ");
    let message_settings = MergeMessageSettings::from_pull_options(&options);
    let initial_message =
        build_initial_octopus_message(&current, &resolved_targets, &head_name, message_settings)
            .await?;

    let tree_outcome = if options.strategy == Some(MergeStrategy::Ours) {
        let (mut items, gitlinks) = commit_tree_split_for_merge(&current)?;
        for (path, hash) in gitlinks {
            items.insert(
                path,
                MergeTreeEntry {
                    hash,
                    mode: TreeItemMode::Commit,
                },
            );
        }
        OctopusTreeOutcome::Clean(OctopusTree {
            items,
            blobs: VirtualBlobs::new(),
            rename_outcomes: Vec::new(),
        })
    } else {
        prepare_octopus_tree(&current, &targets, output, &options).await?
    };
    let tree = match tree_outcome {
        OctopusTreeOutcome::Clean(tree) => tree,
        OctopusTreeOutcome::Conflict {
            target: _,
            conflicts,
        } if options.dry_run => {
            let conflicted_paths = conflicts
                .iter()
                .map(|(path, _)| display_repo_path(path))
                .collect();
            let conflict_kinds = conflicts
                .iter()
                .map(|(path, kind)| ConflictReport {
                    path: display_repo_path(path),
                    kind: conflict_kind_name(kind).to_string(),
                    original_path: None,
                })
                .collect();
            return Ok(PullMergeSummary {
                strategy: "octopus".to_string(),
                selected_strategy: None,
                old_commit: Some(current.id.to_string()),
                commit: None,
                files_changed: 0,
                up_to_date: false,
                parents: Vec::new(),
                conflicted_paths,
                aborted: false,
                continued: false,
                dry_run: true,
                would_conflict: true,
                conflict_kinds,
                autostash: None,
            });
        }
        OctopusTreeOutcome::Conflict { target, conflicts } => {
            return Err(PullMergeError::OctopusConflict {
                target,
                paths: conflicts
                    .iter()
                    .map(|(path, _)| display_repo_path(path))
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }
    };
    let files_changed =
        count_item_map_changes(&commit_tree_items_with_gitlinks(&current)?, &tree.items);

    if options.dry_run {
        for (branch, outcome) in &tree.rename_outcomes {
            announce_rename_notices(&outcome.notes, &outcome.limited, branch, output);
        }
        return Ok(PullMergeSummary {
            strategy: if options.strategy == Some(MergeStrategy::Ours) {
                "ours"
            } else {
                "octopus"
            }
            .to_string(),
            selected_strategy: None,
            old_commit: Some(current.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: true,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    // No target has touched the repository yet. Only now, after every round is
    // known to be clean, may autostash reset the worktree for the real apply.
    if manage_autostash {
        prepare_merge_autostash(&options, output).await?;
    }
    let octopus_strategy = if options.strategy == Some(MergeStrategy::Ours) {
        "ours"
    } else {
        "octopus"
    };
    let result: Result<PullMergeSummary, PullMergeError> = async {
        ensure_no_staged_changes_before_merge(Some(octopus_strategy)).await?;
        let current_index = Index::load(path::index())
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        let paths_to_write = worktree_paths_to_write(&tree.items);
        let gitlink_paths: Vec<PathBuf> = tree
            .items
            .iter()
            .filter(|(_, entry)| entry.mode == TreeItemMode::Commit)
            .map(|(path, _)| path.clone())
            .collect();
        ensure_no_untracked_conflicts(&current_index, &paths_to_write, &gitlink_paths)?;
        let removals: Vec<PathBuf> = current_index
            .tracked_files()
            .into_iter()
            .filter(|path| !tree.items.contains_key(path))
            .filter(|path| !is_gitlink_index_path(&current_index, path).unwrap_or(false))
            .collect();
        refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &removals)?;
        ensure_no_overlapping_unstaged(
            &current_index,
            &tree.items,
            &removals,
            &[],
            Some(octopus_strategy),
        )?;
        for (branch, outcome) in &tree.rename_outcomes {
            announce_rename_notices(&outcome.notes, &outcome.limited, branch, output);
        }
        persist_virtual_blobs(&tree.blobs)?;
        let tree_id =
            create_tree_from_items_map(&tree.items).map_err(PullMergeError::TreeCreate)?;

        if options.squash {
            let resolved_message =
                finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
            reset_index_and_workdir_to_tree(&tree_id).await?;
            record_squash_message(&resolved_message)?;
            let summary = PullMergeSummary {
                strategy: "squash".to_string(),
                selected_strategy: None,
                old_commit: Some(current.id.to_string()),
                commit: None,
                files_changed,
                up_to_date: false,
                parents: Vec::new(),
                conflicted_paths: Vec::new(),
                aborted: false,
                continued: false,
                dry_run: false,
                would_conflict: false,
                conflict_kinds: Vec::new(),
                autostash: None,
            };
            return Ok(summary);
        }

        let target_ids: Vec<ObjectHash> = targets.iter().map(|(_, commit)| commit.id).collect();
        let primary_target = target_ids.first().copied().ok_or_else(|| {
            PullMergeError::History("octopus target reduction produced no target".to_string())
        })?;
        let mut parent_ids = Vec::with_capacity(target_ids.len() + 1);
        parent_ids.push(current.id);
        parent_ids.extend(target_ids.iter().copied());
        if options.no_commit {
            let resolved_message =
                finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
            reset_index_and_workdir_to_tree(&tree_id).await?;
            MergeState {
                head_name: head_name.clone(),
                orig_head: current.id.to_string(),
                target: primary_target.to_string(),
                target_ref: upstream,
                targets: target_ids.iter().map(ToString::to_string).collect(),
                target_refs,
                base: None,
                strategy: options.strategy,
                allow_unrelated_histories: options.allow_unrelated_histories,
                skip_hooks: options.skip_hooks,
                signing_policy: options.signing_policy,
                signoff: options.signoff,
                show_stat: options.show_stat,
                rerere_autoupdate: options.rerere_autoupdate,
                conflicted_paths: Vec::new(),
                message: Some(resolved_message),
                external_strategy: None,
                auto_merge: None,
            }
            .save()?;
            let summary = PullMergeSummary {
                strategy: "no-commit".to_string(),
                selected_strategy: None,
                old_commit: Some(current.id.to_string()),
                commit: None,
                files_changed,
                up_to_date: false,
                parents: parent_ids.iter().map(ToString::to_string).collect(),
                conflicted_paths: Vec::new(),
                aborted: false,
                continued: false,
                dry_run: false,
                would_conflict: false,
                conflict_kinds: Vec::new(),
                autostash: None,
            };
            return Ok(summary);
        }

        if !options.skip_hooks {
            run_pre_merge_commit_hook(output).await?;
            ensure_no_staged_changes_before_merge(Some(octopus_strategy)).await?;
            let hooked_index = Index::load(path::index())
                .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
            refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &removals)?;
            ensure_no_overlapping_unstaged(
                &hooked_index,
                &tree.items,
                &removals,
                &[],
                Some(octopus_strategy),
            )?;
            ensure_no_untracked_conflicts(&hooked_index, &paths_to_write, &gitlink_paths)?;
        }
        let message = run_merge_message_lifecycle(
            &initial_message,
            message_settings.cleanup,
            message_settings.edit,
            options.skip_hooks,
            output,
        )
        .await?;
        ensure_no_staged_changes_before_merge(Some(octopus_strategy)).await?;
        let hooked_index = Index::load(path::index())
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &removals)?;
        ensure_no_overlapping_unstaged(
            &hooked_index,
            &tree.items,
            &removals,
            &[],
            Some(octopus_strategy),
        )?;
        ensure_no_untracked_conflicts(&hooked_index, &paths_to_write, &gitlink_paths)?;
        let merge_commit = build_merge_commit(
            tree_id,
            parent_ids.clone(),
            &message,
            signing_policy_from_options(&options)?,
            options.signoff,
        )
        .await?;
        save_object(&merge_commit, &merge_commit.id)
            .map_err(|error| PullMergeError::CommitSave(error.to_string()))?;
        let strategy = if options.strategy == Some(MergeStrategy::Ours) {
            "ours"
        } else {
            "octopus"
        };
        update_head_with_reflog(
            &head_name,
            merge_commit.id,
            &target_refs.join(", "),
            strategy,
        )
        .await?;
        reset_index_and_workdir_to_tree(&tree_id).await?;
        run_advisory_repo_hook(RepoHook::PostCommit, &[], None, output).await;

        Ok(PullMergeSummary {
            strategy: strategy.to_string(),
            selected_strategy: None,
            old_commit: Some(current.id.to_string()),
            commit: Some(merge_commit.id.to_string()),
            files_changed,
            up_to_date: false,
            parents: parent_ids.iter().map(ToString::to_string).collect(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        })
    }
    .await;
    let autostash = if manage_autostash {
        resolve_pending_autostash(output, false).await
    } else {
        None
    };
    match result {
        Ok(mut summary) => {
            summary.autostash = autostash;
            if merge_completed_for_post_hook(&summary) {
                let squash = if summary.strategy == "squash" {
                    "1"
                } else {
                    "0"
                };
                run_advisory_repo_hook(RepoHook::PostMerge, &[squash.to_string()], None, output)
                    .await;
            }
            Ok(summary)
        }
        Err(error) => Err(error),
    }
}

async fn build_initial_octopus_message(
    current: &Commit,
    targets: &[(MergeTarget, Commit)],
    head_name: &str,
    settings: MergeMessageSettings<'_>,
) -> Result<String, PullMergeError> {
    if let Some(raw) = settings.cleanup
        && parse_cleanup_mode(raw).is_none()
    {
        return Err(MergeError::InvalidCleanup(raw.to_string()));
    }
    let names = if targets.len() >= 2
        && targets
            .iter()
            .all(|(target, _)| target.kind == MergeTargetKind::Branch)
    {
        let quoted: Vec<String> = targets
            .iter()
            .map(|(target, _)| format!("'{}'", target.name))
            .collect();
        let branch_list = match quoted.as_slice() {
            [one, two] => format!("{one} and {two}"),
            many => match many.split_last() {
                Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
                None => String::new(),
            },
        };
        format!("branches {branch_list}")
    } else {
        targets
            .iter()
            .map(|(target, _)| decorated_label(&target.kind, &target.name))
            .collect::<Vec<String>>()
            .join(", ")
    };
    let destination = settings.into_name.unwrap_or(head_name);
    let suppress = merge_should_suppress_destination(head_name, settings.into_name).await?;
    let default_message = if suppress {
        format!("Merge {names}")
    } else {
        format!("Merge {names} into {destination}")
    };
    let mut message = settings
        .message_override
        .cloned()
        .unwrap_or(default_message);
    for (target, _) in targets {
        message = crate::command::merge_message::append_shortlog(
            message,
            current.id,
            target,
            settings.merge_log,
        )
        .map_err(PullMergeError::History)?;
    }
    Ok(message)
}

fn commit_tree_items_with_gitlinks(
    commit: &Commit,
) -> Result<HashMap<PathBuf, MergeTreeEntry>, PullMergeError> {
    let (mut items, gitlinks) = commit_tree_split_for_merge(commit)?;
    for (path, hash) in gitlinks {
        items.insert(
            path,
            MergeTreeEntry {
                hash,
                mode: TreeItemMode::Commit,
            },
        );
    }
    Ok(items)
}

fn persist_virtual_blobs(blobs: &VirtualBlobs) -> Result<(), PullMergeError> {
    for (expected, content) in blobs {
        let blob = Blob::from_content_bytes(content.clone());
        if blob.id != *expected {
            return Err(PullMergeError::TreeCreate(format!(
                "in-memory merged blob id changed from {expected} to {}",
                blob.id
            )));
        }
        save_object(&blob, &blob.id)
            .map_err(|error| PullMergeError::TreeCreate(error.to_string()))?;
    }
    Ok(())
}

async fn prepare_octopus_tree(
    current: &Commit,
    targets: &[(String, Commit)],
    output: &OutputConfig,
    options: &PullMergeOptions,
) -> Result<OctopusTreeOutcome, PullMergeError> {
    let rename_config = merge_rename_config().await?;
    let default_driver = read_merge_default_driver()
        .await
        .map_err(PullMergeError::MergeDriverConfigRead)?;
    let external_runtime = read_external_merge_runtime()
        .await
        .map_err(PullMergeError::MergeDriverConfigRead)?;
    let input_normalization = MergeInputNormalization {
        whitespace: options.whitespace,
        renormalize: resolve_merge_renormalize(options.renormalize).await?,
    };
    let (conflict_style, mut deferred_style_error) = match conflict_style_from_config().await {
        Ok(style) => (style, None),
        Err(error) => (ConflictStyle::Merge, Some(error)),
    };
    let compute_options = ThreeWayMergeOptions {
        message_override: None,
        merge_log: 0,
        into_name: None,
        cleanup: None,
        edit: false,
        squash: false,
        no_commit: false,
        skip_hooks: options.skip_hooks,
        signing_policy: signing_policy_from_options(options)?,
        signoff: false,
        show_stat: options.show_stat,
        rerere_autoupdate: options.rerere_autoupdate,
        // Every blob remains in `VirtualBlobs` until all heads are clean.
        dry_run: true,
        strategy: None,
        strategy_evaluation: None,
        favor: options.favor,
        allow_unrelated_histories: options.allow_unrelated_histories,
        fast_forwardable: false,
        rename_config: Some(rename_config.clone()),
        merge_default_driver: default_driver.clone(),
        external_merge_runtime: external_runtime.clone(),
        input_normalization,
        output,
    };
    let (mut ours, mut our_gitlinks) = commit_tree_split_for_merge(current)?;
    let mut processed = vec![current.id];
    let mut non_ff = false;
    let mut blobs = VirtualBlobs::new();
    let mut rename_outcomes = Vec::new();

    for (branch, target) in targets {
        let base_ids = merge_base::merge_bases_many(&target.id, &processed)
            .map_err(|error| PullMergeError::History(error.to_string()))?;
        if base_ids.contains(&target.id) {
            continue;
        }
        if !non_ff && processed.as_slice() == base_ids.as_slice() {
            (ours, our_gitlinks) = commit_tree_split_for_merge(target)?;
            processed.clear();
            processed.push(target.id);
            continue;
        }
        non_ff = true;
        if base_ids.is_empty() && !options.allow_unrelated_histories {
            return Err(PullMergeError::UnrelatedHistories);
        }
        let base_commits: Vec<Commit> = base_ids
            .iter()
            .map(load_merge_commit)
            .collect::<Result<_, _>>()?;
        let (mut theirs, their_gitlinks) = commit_tree_split_for_merge(target)?;
        let passthrough =
            ensure_merge_gitlinks_uniform(&base_commits, &our_gitlinks, &their_gitlinks)?;
        let mut base = match base_commits.as_slice() {
            [] => HashMap::new(),
            [base] => commit_tree_split_for_merge(base)?.0,
            _ => {
                if let Some(error) = deferred_style_error.take() {
                    return Err(pull_conflict_style_error(error));
                }
                fold_merge_bases(
                    &base_ids,
                    &passthrough,
                    1,
                    &mut blobs,
                    VirtualFold {
                        persist: false,
                        conflict_style,
                        rename_config: &rename_config,
                        default_driver: default_driver.as_deref(),
                        external_merge_runtime: external_runtime.clone(),
                        input_normalization,
                    },
                )?
            }
        };
        let outcome = detect_and_apply_renames(
            &mut base,
            &mut ours,
            &mut theirs,
            &rename_config,
            conflict_style,
            ("HEAD", branch),
            &mut TreeMergeContext::top_level_with_options(
                &compute_options,
                conflict_style,
                branch,
                &mut blobs,
            ),
        )?;
        let mut merged = merge_tree_items(
            &base,
            &ours,
            &theirs,
            &mut TreeMergeContext::top_level_with_options(
                &compute_options,
                conflict_style,
                branch,
                &mut blobs,
            ),
        )?;
        for (path, kind) in &outcome.forced {
            merged.merged_items.remove(path);
            merged.conflicts.retain(|(other, _)| other != path);
            merged.conflicts.push((path.clone(), *kind));
        }
        if !merged.conflicts.is_empty() {
            if let Some(error) = deferred_style_error.take() {
                return Err(pull_conflict_style_error(error));
            }
            merged
                .conflicts
                .sort_by(|(left, _), (right, _)| left.cmp(right));
            return Ok(OctopusTreeOutcome::Conflict {
                target: branch.clone(),
                conflicts: merged.conflicts,
            });
        }
        ours = merged.merged_items;
        our_gitlinks = passthrough;
        processed.push(target.id);
        rename_outcomes.push((branch.clone(), outcome));
    }

    for (path, hash) in our_gitlinks {
        ours.insert(
            path,
            MergeTreeEntry {
                hash,
                mode: TreeItemMode::Commit,
            },
        );
    }
    Ok(OctopusTreeOutcome::Clean(OctopusTree {
        items: ours,
        blobs,
        rename_outcomes,
    }))
}

pub(crate) async fn run_merge_for_pull_with_options(
    target_ref: &str,
    upstream: &str,
    output: &OutputConfig,
    options: PullMergeOptions,
) -> Result<PullMergeSummary, PullMergeError> {
    // Pull has no positive signing flag, so its unset policy is resolved at
    // the same pre-mutation boundary as public merge. Callers that replay a
    // saved state provide `Some` and keep that durable decision instead.
    let options = PullMergeOptions {
        signing_policy: Some(match options.signing_policy {
            Some(policy) => policy,
            None => signing::resolve_signing_policy(false, false).await?,
        }),
        ..options
    };
    if MergeState::load_optional_sync()
        .map_err(PullMergeError::StateLoad)?
        .is_some()
    {
        return Err(PullMergeError::MergeInProgress);
    }

    // A squash leaves conflict stages but deliberately no merge sidecar.
    // Git checks the index even for an otherwise up-to-date merge, before
    // autostash or any other operation can replace the unresolved entries.
    let index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let unresolved = unresolved_conflicted_paths(&index, &[]);
    if !unresolved.is_empty() {
        return Err(PullMergeError::Conflicts {
            paths: unresolved.join(", "),
            squash: true,
        });
    }

    // Resolve and load the merge target up front so `--verify-signatures` /
    // `merge.verifySignatures` runs BEFORE any mutation — including autostash
    // object writes and stale-sidecar recovery below. The loaded commit is
    // passed through to the merge itself, so the verified object is exactly
    // the merged object (no time-of-check/time-of-use re-resolution gap).
    let resolved_target = resolve_merge_target(target_ref).await?;
    let commit_hash = resolved_target.oid;
    let target_commit: Commit =
        load_object(&commit_hash).map_err(|error| PullMergeError::TargetLoad {
            commit_id: commit_hash.to_string(),
            detail: error.to_string(),
        })?;
    if options.verify_signatures {
        let signer = verify_merge_commit_signature(&target_commit).await?;
        if !output.quiet && !output.is_json() {
            println!(
                "Commit {} has a good GPG signature by {signer}",
                target_commit
                    .id
                    .to_string()
                    .chars()
                    .take(7)
                    .collect::<String>()
            );
        }
    }
    // ADR-MG-01: refuse a submodule-arbitrating merge here, ahead of the
    // autostash below — its stash commit, sidecar and worktree reset are
    // writes, and the card requires a refused merge to make none.
    preflight_merge_gitlinks(&target_commit, &options).await?;
    preflight_sparse_merge(&target_commit, &options).await?;

    // MG-05 (Codex R7 and R8): the rename config is STRICT, so an unusable
    // `merge.renames` must be refused before ANY repository mutation — before
    // the stale-sidecar recovery below, which promotes a leftover stash into
    // the stash list and deletes its sidecar, and before the autostash that
    // follows it, which writes a stash commit, a durable sidecar and resets the
    // worktree. Only the three-way path is preflighted, matching exactly where
    // Git parses the value at all.
    let reaches_three_way = merge_reaches_three_way_engine(&target_commit, &options).await;
    let preflighted_rename_config = if reaches_three_way {
        Some(
            if options
                .strategy
                .is_some_and(|strategy| !strategy.detects_renames())
            {
                MergeRenameConfig {
                    enabled: false,
                    ..MergeRenameConfig::default()
                }
            } else {
                merge_rename_config().await?
            },
        )
    } else {
        None
    };
    let preflighted_default_driver = if reaches_three_way {
        read_merge_default_driver()
            .await
            .map_err(PullMergeError::MergeDriverConfigRead)?
    } else {
        None
    };
    let preflighted_external_drivers = if reaches_three_way {
        read_external_merge_runtime()
            .await
            .map_err(PullMergeError::MergeDriverConfigRead)?
    } else {
        Arc::new(ExternalMergeRuntime::default())
    };
    let preflighted_input_normalization = if reaches_three_way {
        MergeInputNormalization {
            whitespace: options.whitespace,
            renormalize: resolve_merge_renormalize(options.renormalize).await?,
        }
    } else {
        MergeInputNormalization::default()
    };
    let preflighted_three_way = PreflightedThreeWayInputs {
        rename_config: preflighted_rename_config,
        default_driver: preflighted_default_driver,
        external_drivers: preflighted_external_drivers,
        input_normalization: preflighted_input_normalization,
    };

    // Shared with octopus: all strict semantic preflights complete before the
    // durable objects -> sidecar -> worktree-reset autostash sequence begins.
    prepare_merge_autostash(&options, output).await?;

    let dry_run = options.dry_run;
    let squash_requested = options.squash;
    let squash_is_fast_forward = if squash_requested {
        match (Head::current_commit().await, target_commit.id) {
            (Some(current), target) => crate::internal::merge_base::merge_bases(&current, &target)
                .map(|bases| bases.len() == 1 && bases[0] == current)
                .unwrap_or(false),
            _ => false,
        }
    } else {
        false
    };
    let result = run_merge_for_pull_inner(
        target_commit,
        &resolved_target,
        upstream,
        output,
        options,
        preflighted_three_way,
    )
    .await;
    // Uniform finalize: applies when no merge state persists (clean success,
    // up-to-date, squash, or a start failure), holds while state exists
    // (conflict / --no-commit). The merge outcome itself is never changed.
    // Skipped for `--dry-run`, which took no autostash and must not apply or
    // promote a held one either.
    let keep_for_squash_commit = squash_requested
        && !dry_run
        && !squash_is_fast_forward
        && (matches!(&result, Err(PullMergeError::Conflicts { squash: true, .. }))
            || matches!(&result, Ok(summary) if summary.strategy == "squash"));
    let autostash_outcome = if dry_run || keep_for_squash_commit {
        None
    } else {
        resolve_pending_autostash(
            output,
            matches!(&result, Err(PullMergeError::Conflicts { squash: true, .. })),
        )
        .await
    };
    match result {
        Ok(mut summary) => {
            summary.autostash = autostash_outcome;
            if merge_completed_for_post_hook(&summary) {
                let squash = if summary.strategy == "squash" {
                    "1"
                } else {
                    "0"
                };
                run_advisory_repo_hook(RepoHook::PostMerge, &[squash.to_string()], None, output)
                    .await;
            }
            Ok(summary)
        }
        Err(error) => Err(error),
    }
}

/// The rename configuration for a three-way merge — read strictly, EXCEPT on a
/// merge that is only here because `--squash` or `--no-commit` skipped the
/// fast-forward branch. There the result is the target tree whatever rename
/// detection decides, and Git never parses the value; reading it strictly
/// would refuse a merge Git performs.
async fn three_way_rename_config(
    options: &ThreeWayMergeOptions<'_>,
) -> Result<MergeRenameConfig, PullMergeError> {
    if options.fast_forwardable {
        return Ok(MergeRenameConfig {
            enabled: false,
            ..MergeRenameConfig::default()
        });
    }
    if let Some(config) = &options.rename_config {
        return Ok(config.clone());
    }
    merge_rename_config().await
}

/// Will this merge reach the three-way engine, the only path that reads the
/// rename configuration?
///
/// The rename config is STRICT (MG-05): an unusable value is a hard error. It
/// must therefore be refused before the repository is mutated, and autostash
/// mutates more than the virtual-ancestor fold Codex R5 closed — it writes a
/// stash commit, a durable sidecar and resets the worktree. But the refusal
/// must land exactly where Git's does and nowhere else: measured on git 2.50.1
/// with `merge.renames = not-a-bool`, a fast-forward merge and an
/// already-up-to-date merge both succeed (the value is never parsed), `-s ours`
/// succeeds, and `--ff-only` on a diverged history reports the non-fast-forward
/// error rather than the config error; only a real three-way merge fails with
/// `fatal: bad boolean config value`. This predicate answers "yes" for that
/// last case alone, and answers "no" whenever it cannot tell — the merge itself
/// then reports its own error, unchanged.
async fn merge_reaches_three_way_engine(
    target_commit: &Commit,
    options: &PullMergeOptions,
) -> bool {
    if options.strategy == Some(MergeStrategy::Ours) {
        return false;
    }
    let Some(current_commit_id) = Head::current_commit().await else {
        return false;
    };
    let Ok(current_commit) = load_object::<Commit>(&current_commit_id) else {
        return false;
    };
    let Ok(bases) = merge_base_commits_for_strategy(&current_commit, target_commit, options) else {
        return false;
    };
    if bases.is_empty() && !options.allow_unrelated_histories {
        return false;
    }
    if merge_is_up_to_date(bases.as_slice(), target_commit) {
        return false;
    }
    // Fast-forwardable is not a three-way merge, and stays that way under
    // `--squash` and `--no-commit`: measured on git 2.50.1 with
    // `merge.renames=not-a-bool`, `git merge --squash` and `git merge
    // --no-commit` both print "Updating .. Fast-forward" and succeed, while
    // `git merge --no-ff` on the SAME history fails with `fatal: bad boolean
    // config value`. `--ff-only` on a diverged history is the non-fast-forward
    // error, which Git reports in preference to the config error.
    if merge_head_is_sole_base(bases.as_slice(), &current_commit) {
        return options.no_ff;
    }
    if options.ff_only {
        return false;
    }
    true
}

/// Whether the target is already reachable from HEAD — nothing to merge.
/// Shared by the merge itself and by [`preflight_merge_gitlinks`] so the two can
/// never disagree about which merges arbitrate anything (GC-02).
///
/// Phrased over the merge-base SET (MG-02): a commit that is an ancestor of the
/// other dominates every other common ancestor, so "already merged" is exactly
/// the shape where the target is the ONE merge base. A criss-cross history with
/// several bases is never up to date and never fast-forwardable.
fn merge_is_up_to_date(bases: &[Commit], target_commit: &Commit) -> bool {
    matches!(bases, [base] if base.id == target_commit.id)
}

/// Whether a merge run with `options` would fold several merge bases into a
/// virtual ancestor at all. Shared by the preflight and the engine so the width
/// ceiling can never fire for a merge that decides the shape some other way.
fn merge_options_will_fold(options: &PullMergeOptions) -> bool {
    options
        .strategy
        .unwrap_or(MergeStrategy::Ort)
        .folds_merge_bases()
        && !options.ff_only
}

/// Whether HEAD is the sole merge base — the shape a fast-forward (and
/// `--ff-only`) requires.
fn merge_head_is_sole_base(bases: &[Commit], current_commit: &Commit) -> bool {
    matches!(bases, [base] if base.id == current_commit.id)
}

/// The merge base recorded in `merge-state.json`.
///
/// `None` for an unrelated-history merge (virtual empty base) AND for a
/// criss-cross merge, whose base is the recursive virtual ancestor: a one-shot
/// object that is deliberately not a GC root (ADR-MG-04). Recording it would
/// pin the very object `maintenance gc` is meant to be free to reclaim, and
/// nothing needs it — `--continue` finishes from the index, and `--restart`
/// recomputes the ancestor from the real bases.
fn recorded_merge_base(bases: &[Commit]) -> Option<ObjectHash> {
    match bases {
        [base] => Some(base.id),
        _ => None,
    }
}

/// Whether the merge will fast-forward: HEAD is the merge base and no option
/// forces a merge commit. A fast-forward adopts the target tree wholesale, so
/// it decides nothing — gitlinks included. Shared with
/// [`preflight_merge_gitlinks`] (GC-02).
fn merge_is_fast_forward(
    bases: &[Commit],
    current_commit: &Commit,
    options: &PullMergeOptions,
) -> bool {
    merge_head_is_sole_base(bases, current_commit)
        && options.strategy != Some(MergeStrategy::Ours)
        && !options.no_ff
        && !options.squash
}

/// Sparse-checkout / promisor gate for the merge WRAPPER.
///
/// A sparse checkout only supports the directory-rename shape (CL-20) and every
/// merge in a partial clone needs the other side's blobs, which are fetched in
/// ONE batch before the engine runs. Shapes that settle without arbitrating
/// (unborn HEAD, up-to-date, fast-forward, `-s ours`) are left alone.
async fn preflight_sparse_merge(
    target_commit: &Commit,
    options: &PullMergeOptions,
) -> Result<(), PullMergeError> {
    if options.strategy == Some(MergeStrategy::Ours) {
        return Ok(());
    }
    let Some(current_commit_id) = Head::current_commit().await else {
        return Ok(());
    };
    let current_commit: Commit =
        load_object(&current_commit_id).map_err(|error| PullMergeError::CurrentLoad {
            commit_id: current_commit_id.to_string(),
            detail: error.to_string(),
        })?;
    let bases = merge_base_commits_for_strategy(&current_commit, target_commit, options)?;
    if bases.is_empty() && !options.allow_unrelated_histories {
        return Ok(());
    }
    if options.ff_only && !merge_head_is_sole_base(&bases, &current_commit) {
        return Ok(());
    }
    if merge_is_up_to_date(&bases, target_commit)
        || merge_is_fast_forward(&bases, &current_commit, options)
    {
        return Ok(());
    }
    ensure_sparse_merge_supported(&current_commit, target_commit, &bases).await
}

/// ADR-MG-01 gate for the merge WRAPPER, ahead of every mutation it performs.
///
/// `perform_three_way_merge` has its own gate, but by the time it runs the
/// autostash has already written a stash commit, an fsynced sidecar, and reset
/// the working tree — writes the card requires a refused merge not to make.
/// This mirrors the placement `--verify-signatures` already uses for the same
/// reason. Only a merge that will actually ARBITRATE is checked: an
/// up-to-date, fast-forward, unborn-HEAD or `-s ours` merge adopts a tree
/// wholesale and never decides anything about a submodule.
async fn preflight_merge_gitlinks(
    target_commit: &Commit,
    options: &PullMergeOptions,
) -> Result<(), PullMergeError> {
    if options.strategy == Some(MergeStrategy::Ours) {
        return Ok(());
    }
    let Some(current_commit_id) = Head::current_commit().await else {
        return Ok(());
    };
    let current_commit: Commit =
        load_object(&current_commit_id).map_err(|error| PullMergeError::CurrentLoad {
            commit_id: current_commit_id.to_string(),
            detail: error.to_string(),
        })?;
    let bases = merge_base_commits_for_strategy(&current_commit, target_commit, options)?;
    // Every shape the engine settles WITHOUT arbitrating is skipped here, so a
    // gitlink refusal can never pre-empt the engine's own verdict:
    //   * unrelated histories the user did not opt into are rejected outright;
    //   * `--ff-only` on a genuinely diverged history is rejected outright;
    //   * an up-to-date or fast-forward merge adopts a tree wholesale.
    if bases.is_empty() && !options.allow_unrelated_histories {
        return Ok(());
    }
    if options.ff_only && !merge_head_is_sole_base(&bases, &current_commit) {
        return Ok(());
    }
    if merge_is_up_to_date(&bases, target_commit)
        || merge_is_fast_forward(&bases, &current_commit, options)
    {
        return Ok(());
    }
    if bases.len() <= 1 && incremental_tree_walk_enabled() {
        // MG-03: the same read-only gate the engine runs, on the trees — no
        // flattening, so the preflight's reads are bounded like the merge's.
        let root = |id: ObjectHash| WalkEntry {
            id,
            mode: TreeItemMode::Tree,
        };
        let mut source = ObjectStoreTrees::new();
        // Root trees through `refs/replace`, as the flattening path's root
        // `load_object` does (see `perform_incremental_three_way_merge`).
        return incremental_gitlink_gate(
            &mut source,
            &[
                bases
                    .first()
                    .map(|base| root(super::replace::resolve(base.tree_id))),
                Some(root(super::replace::resolve(current_commit.tree_id))),
                Some(root(super::replace::resolve(target_commit.tree_id))),
            ],
        )
        .map(|_| ());
    }
    ensure_merge_gitlinks_uniform(
        &bases,
        &commit_gitlink_entries(&current_commit)?,
        &commit_gitlink_entries(target_commit)?,
    )
    .map(|_| ())
}

/// ADR-MG-01 for a merge with any number of merge bases (MG-00 × MG-02).
///
/// EVERY merge base has to agree with both sides about every gitlink, not just
/// the one that happens to sort first: with a criss-cross history the fold
/// merges the bases against each other first, so a gitlink two bases disagree
/// about would be arbitrated inside the virtual ancestor — before the outer
/// merge ever looked at it. Asking the question once per base is the same
/// fail-closed rule applied to every input the merge actually reads, and it
/// runs BEFORE the fold writes anything.
///
/// Returns the pass-through set (identical for every base, since passing
/// requires all three sides to carry the same object id).
fn ensure_merge_gitlinks_uniform(
    bases: &[Commit],
    our_gitlinks: &GitlinkEntries,
    their_gitlinks: &GitlinkEntries,
) -> Result<GitlinkEntries, PullMergeError> {
    if bases.is_empty() {
        return ensure_gitlinks_not_arbitrated(
            "merge",
            &GitlinkEntries::new(),
            our_gitlinks,
            their_gitlinks,
        )
        .map_err(PullMergeError::GitlinkUnsupported);
    }
    let mut passthrough = GitlinkEntries::new();
    for base in bases {
        passthrough = ensure_gitlinks_not_arbitrated(
            "merge",
            &commit_gitlink_entries(base)?,
            our_gitlinks,
            their_gitlinks,
        )
        .map_err(PullMergeError::GitlinkUnsupported)?;
    }
    Ok(passthrough)
}

fn merge_completed_for_post_hook(summary: &PullMergeSummary) -> bool {
    !summary.dry_run
        && !summary.aborted
        && !summary.up_to_date
        && summary.conflicted_paths.is_empty()
        && (summary.commit.is_some() || summary.strategy == "squash")
}

struct PreflightedThreeWayInputs {
    rename_config: Option<MergeRenameConfig>,
    default_driver: Option<String>,
    external_drivers: SharedExternalMergeRuntime,
    input_normalization: MergeInputNormalization,
}

async fn run_merge_for_pull_inner(
    // Pre-resolved and (when requested) signature-verified by
    // `run_merge_for_pull_with_options` BEFORE autostash/recovery mutations;
    // reusing the same loaded object keeps verify-and-merge TOCTOU-free.
    target_commit: Commit,
    resolved_target: &MergeTarget,
    upstream: &str,
    output: &OutputConfig,
    options: PullMergeOptions,
    // Validated by the caller BEFORE it mutated anything (MG-05, Codex R7/R8);
    // carried here so the engines never read the keys a second time, where a
    // transient failure or a concurrent edit could refuse the merge after the
    // autostash had already saved and reset the tree (Codex R9).
    preflighted: PreflightedThreeWayInputs,
) -> Result<PullMergeSummary, PullMergeError> {
    let Some(current_commit_id) = Head::current_commit().await else {
        let files_changed = count_changed_files(None, &target_commit)?;
        // `--dry-run`: report the fast-forward preview without applying it
        // (count_changed_files is read-only).
        if !options.dry_run {
            apply_fast_forward_merge(target_commit.clone(), upstream, options.from_pull, output)
                .await?;
        }
        return Ok(PullMergeSummary {
            strategy: "fast-forward".to_string(),
            selected_strategy: None,
            old_commit: None,
            commit: Some(target_commit.id.to_string()),
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: options.dry_run,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    };
    let current_commit: Commit =
        load_object(&current_commit_id).map_err(|error| PullMergeError::CurrentLoad {
            commit_id: current_commit_id.to_string(),
            detail: error.to_string(),
        })?;

    let bases = merge_base_commits_for_strategy(&current_commit, &target_commit, &options)?;

    if bases.is_empty() && !options.allow_unrelated_histories {
        return Err(PullMergeError::UnrelatedHistories);
    }

    if merge_is_up_to_date(&bases, &target_commit) {
        return Ok(PullMergeSummary {
            strategy: "already-up-to-date".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit_id.to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: true,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: options.dry_run,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if merge_is_fast_forward(&bases, &current_commit, &options) {
        let files_changed = count_changed_files(Some(&current_commit), &target_commit)?;
        // `--dry-run`: report the fast-forward preview without applying it.
        if !options.dry_run {
            apply_fast_forward_merge(target_commit.clone(), upstream, options.from_pull, output)
                .await?;
        }
        return Ok(PullMergeSummary {
            strategy: "fast-forward".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit_id.to_string()),
            commit: Some(target_commit.id.to_string()),
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: options.dry_run,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    // The pull surface rejects `--no-ff` with `--ff-only` at the clap layer;
    // the merge surface resolves the last FF flag before reaching this point.
    // `ff_only` (flag or `merge.ff=only`) must reject only a genuinely diverged
    // history: a fast-forwardable `--squash`/`--no-commit` merely skipped the
    // fast-forward branch above and is allowed (Git accepts `merge.ff=only` +
    // `--squash` when the target is fast-forwardable).
    if options.ff_only && !merge_head_is_sole_base(&bases, &current_commit) {
        let show_advice = crate::command::history_config::advice_diverging().await?;
        return Err(PullMergeError::NonFastForward {
            current: current_commit.id.to_string(),
            target: target_commit.id.to_string(),
            show_advice,
        });
    }

    let merge_options = ThreeWayMergeOptions {
        message_override: options.message.clone(),
        merge_log: options.merge_log,
        into_name: options.into_name.clone(),
        cleanup: options.cleanup.clone(),
        edit: options.edit,
        squash: options.squash,
        no_commit: options.no_commit,
        skip_hooks: options.skip_hooks,
        signing_policy: signing_policy_from_options(&options)?,
        signoff: options.signoff,
        show_stat: options.show_stat,
        rerere_autoupdate: options.rerere_autoupdate,
        dry_run: options.dry_run,
        strategy: options.strategy,
        strategy_evaluation: options.strategy_evaluation,
        favor: options.favor,
        allow_unrelated_histories: options.allow_unrelated_histories,
        fast_forwardable: merge_head_is_sole_base(&bases, &current_commit) && !options.no_ff,
        rename_config: preflighted.rename_config,
        merge_default_driver: preflighted.default_driver,
        external_merge_runtime: preflighted.external_drivers,
        input_normalization: preflighted.input_normalization,
        output,
    };
    match options.strategy {
        Some(MergeStrategy::Ours) => {
            perform_ours_merge(
                current_commit,
                target_commit,
                resolved_target,
                upstream,
                merge_options,
            )
            .await
        }
        None
        | Some(
            MergeStrategy::Ort
            | MergeStrategy::Recursive
            | MergeStrategy::Resolve
            | MergeStrategy::Octopus,
        ) => {
            perform_three_way_merge(
                current_commit,
                target_commit,
                resolved_target,
                bases,
                upstream,
                merge_options,
            )
            .await
        }
    }
}

pub(crate) struct ThreeWayMergeResult {
    merged_items: HashMap<PathBuf, MergeTreeEntry>,
    conflicts: Vec<(PathBuf, ConflictKind)>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct MergeTreeEntry {
    pub(crate) hash: ObjectHash,
    pub(crate) mode: TreeItemMode,
}

impl MergeTreeEntry {
    pub(crate) fn new(hash: ObjectHash, mode: TreeItemMode) -> Self {
        Self { hash, mode }
    }
}

#[derive(Clone)]
struct ThreeWayMergeOptions<'a> {
    message_override: Option<String>,
    merge_log: usize,
    into_name: Option<String>,
    cleanup: Option<String>,
    edit: bool,
    squash: bool,
    no_commit: bool,
    skip_hooks: bool,
    signing_policy: crate::command::history_config::CommitSigningPolicy,
    signoff: bool,
    show_stat: Option<bool>,
    rerere_autoupdate: Option<bool>,
    /// Preview only: compute the outcome, write nothing (lore.md §1.3).
    dry_run: bool,
    /// Explicit backend name. `None` is the historical default ort path and
    /// keeps legacy summary/reflog/state values backward compatible.
    strategy: Option<MergeStrategy>,
    /// Present only for the read-only probes used by repeated `merge -s`.
    strategy_evaluation: Option<StrategyEvaluationSink>,
    /// Resolve otherwise-conflicting paths in favor of one side.
    favor: Option<MergeFavor>,
    /// Persisted in recovery state for unrelated-history restart.
    allow_unrelated_histories: bool,
    /// HEAD is an ancestor of the target and `--no-ff` was not asked for, so
    /// this merge only reaches the three-way engine because `--squash` or
    /// `--no-commit` skipped the fast-forward branch. The result is the target
    /// tree either way, so rename arbitration cannot change it — and Git,
    /// which takes its own fast-forward path here, never parses the rename
    /// config (measured: `git merge --squash` and `--no-commit` succeed with
    /// `merge.renames=not-a-bool`, while `--no-ff` on the same history fails).
    fast_forwardable: bool,
    /// The rename configuration the wrapper already validated, before the
    /// stale-sidecar recovery and the autostash it guards. Reading it again in
    /// the engine would reopen the window those refusals exist to close.
    rename_config: Option<MergeRenameConfig>,
    merge_default_driver: Option<String>,
    external_merge_runtime: SharedExternalMergeRuntime,
    input_normalization: MergeInputNormalization,
    output: &'a OutputConfig,
}

/// Open the configured editor on a per-worktree merge message buffer.
async fn edit_merge_message(initial: &str) -> Result<String, MergeError> {
    let Some(editor_cmd) = editor::resolve_editor().await else {
        return Err(MergeError::Editor(
            "no editor configured for --edit; set $GIT_EDITOR, core.editor, $VISUAL, or $EDITOR"
                .to_string(),
        ));
    };
    let path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
    editor::edit_message(&path, initial, &editor_cmd, true)
        .await
        .map_err(|error| MergeError::Editor(error.to_string()))
}

/// The outcome of applying the shared three-way tree engine to one rebase
/// replay step.  The caller owns the rebase sequencer and rewritten commit;
/// this module owns every tree-level decision and conflict materialization.
pub(crate) enum RebaseTreeMergeOutcome {
    Clean { tree_id: ObjectHash },
    Conflicted { paths: Vec<PathBuf> },
}

/// Apply the merge command's tree engine to a rebase replay step.
///
/// Rebase supplies the original parent(s) as `base_commits`, its rewritten tip
/// as `ours`, and the commit being replayed as `theirs`.  Keeping this adapter
/// in `merge` prevents rebase from growing a second tree walker: rename
/// arbitration, driver dispatch, recursive virtual ancestors, conflict
/// refinement, D/F placement, index stages, and worktree conflict files all
/// use the same implementation as `libra merge`.
pub(crate) async fn merge_rebase_trees(
    base_commits: &[Commit],
    ours: &Commit,
    theirs: &Commit,
) -> Result<RebaseTreeMergeOutcome, PullMergeError> {
    let output = OutputConfig::default();
    let rename_config = merge_rename_config().await?;
    let options = ThreeWayMergeOptions {
        message_override: None,
        merge_log: 0,
        into_name: None,
        cleanup: None,
        edit: false,
        squash: true,
        no_commit: false,
        skip_hooks: false,
        signing_policy: crate::command::history_config::CommitSigningPolicy::Disable,
        signoff: false,
        show_stat: None,
        rerere_autoupdate: None,
        dry_run: false,
        strategy: None,
        strategy_evaluation: None,
        favor: None,
        allow_unrelated_histories: false,
        fast_forwardable: false,
        rename_config: Some(rename_config.clone()),
        merge_default_driver: read_merge_default_driver()
            .await
            .map_err(PullMergeError::MergeDriverConfigRead)?,
        external_merge_runtime: read_external_merge_runtime()
            .await
            .map_err(PullMergeError::MergeDriverConfigRead)?,
        input_normalization: MergeInputNormalization {
            whitespace: None,
            renormalize: resolve_merge_renormalize(None).await?,
        },
        output: &output,
    };
    let replay_label = short_object_id(&theirs.id);
    let (mut our_items, our_gitlinks) = commit_tree_split_for_merge(ours)?;
    let (mut their_items, their_gitlinks) = commit_tree_split_for_merge(theirs)?;
    let passthrough_gitlinks =
        ensure_merge_gitlinks_uniform(base_commits, &our_gitlinks, &their_gitlinks)?;

    let (conflict_style, mut deferred_conflict_style_error) =
        match conflict_style_from_config().await {
            Ok(style) => (style, None),
            Err(error) => (ConflictStyle::Merge, Some(error)),
        };
    if base_commits.len() > 1
        && let Some(error) = deferred_conflict_style_error.take()
    {
        return Err(pull_conflict_style_error(error));
    }

    let (mut base_items, mut virtual_blobs) = match base_commits {
        [] => (HashMap::new(), VirtualBlobs::new()),
        [base] => (commit_tree_split_for_merge(base)?.0, VirtualBlobs::new()),
        bases => {
            let base_ids: Vec<ObjectHash> = bases.iter().map(|base| base.id).collect();
            let ancestor = virtual_merge_base(
                &base_ids,
                &passthrough_gitlinks,
                VirtualFold {
                    persist: true,
                    conflict_style,
                    rename_config: &rename_config,
                    default_driver: options.merge_default_driver.as_deref(),
                    external_merge_runtime: options.external_merge_runtime.clone(),
                    input_normalization: options.input_normalization,
                },
            )?;
            (ancestor.items, ancestor.blobs)
        }
    };
    let rename_report = detect_and_apply_renames(
        &mut base_items,
        &mut our_items,
        &mut their_items,
        &rename_config,
        conflict_style,
        ("HEAD", replay_label.as_str()),
        &mut TreeMergeContext::top_level_with_options(
            &options,
            conflict_style,
            &replay_label,
            &mut virtual_blobs,
        ),
    )?;
    let mut merge_result = merge_tree_items(
        &base_items,
        &our_items,
        &their_items,
        &mut TreeMergeContext::top_level_with_options(
            &options,
            conflict_style,
            &replay_label,
            &mut virtual_blobs,
        ),
    )?;
    apply_forced_rename_conflicts(
        &rename_report.forced,
        options.dry_run,
        &base_items,
        &our_items,
        &their_items,
        &mut merge_result.merged_items,
        &mut merge_result.conflicts,
    );
    apply_blocked_rename_content_conflicts(
        &rename_report.blocked_merges,
        &mut merge_result.merged_items,
        &mut merge_result.conflicts,
    );
    for (path, gitlink) in &passthrough_gitlinks {
        merge_result.merged_items.insert(
            path.clone(),
            MergeTreeEntry {
                hash: *gitlink,
                mode: TreeItemMode::Commit,
            },
        );
    }
    merge_result
        .conflicts
        .sort_by(|(left, _), (right, _)| left.cmp(right));
    let placements = conflict_placements(
        &merge_result.conflicts,
        &df_occupied_names_if_needed(
            &[&base_items, &our_items, &their_items],
            &merge_result.merged_items,
            &merge_result.conflicts,
        ),
        &replay_label,
    );

    if !merge_result.conflicts.is_empty() {
        if let Some(error) = deferred_conflict_style_error.take() {
            return Err(pull_conflict_style_error(error));
        }
        let paths = placements.iter().map(|(path, _, _)| path.clone()).collect();
        // `squash` deliberately reuses merge's materializer without creating a
        // MergeState. Rebase persists its own state immediately after this
        // function reports the conflict.
        write_conflicted_merge_state(MergeConflictInput {
            head_name: String::new(),
            message: String::new(),
            squash: true,
            upstream: replay_label.clone(),
            marker_labels: GitConflictLabels::for_rebase_replay(&replay_label),
            rename_labels: HashMap::new(),
            comment_char: merge_comment_char().await?,
            use_scissors: false,
            base: recorded_merge_base(base_commits),
            allow_unrelated_histories: false,
            skip_hooks: false,
            signing_policy: crate::command::history_config::CommitSigningPolicy::Disable,
            signoff: false,
            show_stat: None,
            rerere_autoupdate: None,
            strategy: None,
            ours: ours.id,
            theirs: theirs.id,
            merged_items: merge_result.merged_items,
            placements,
            base_items,
            our_items,
            their_items,
            conflict_style,
        })
        .await?;
        return Ok(RebaseTreeMergeOutcome::Conflicted { paths });
    }

    let tree_id = create_tree_from_items_map(&merge_result.merged_items)
        .map_err(PullMergeError::TreeCreate)?;
    Ok(RebaseTreeMergeOutcome::Clean { tree_id })
}

/// The message-related knobs shared by every merge backend. Keeping them
/// together prevents message compatibility from making strategy APIs brittle.
#[derive(Clone, Copy)]
struct MergeMessageSettings<'a> {
    message_override: Option<&'a String>,
    merge_log: usize,
    into_name: Option<&'a str>,
    cleanup: Option<&'a str>,
    edit: bool,
}

impl<'a> MergeMessageSettings<'a> {
    fn from_pull_options(options: &'a PullMergeOptions) -> Self {
        Self {
            message_override: options.message.as_ref(),
            merge_log: options.merge_log,
            into_name: options.into_name.as_deref(),
            cleanup: options.cleanup.as_deref(),
            edit: options.edit,
        }
    }

    fn from_three_way_options(options: &'a ThreeWayMergeOptions<'_>) -> Self {
        Self {
            message_override: options.message_override.as_ref(),
            merge_log: options.merge_log,
            into_name: options.into_name.as_deref(),
            cleanup: options.cleanup.as_deref(),
            edit: options.edit,
        }
    }
}

/// Apply an explicitly requested cleanup mode (or `commit.cleanup` config
/// fallback) honoring `core.commentChar`. The result is validated before merge
/// state is written so a later `--continue` never inherits an empty message.
fn finalize_merge_message_with_config(
    message: &str,
    cleanup: Option<&str>,
    configured_cleanup: Option<CleanupMode>,
    comment_char: char,
    edited: bool,
) -> Result<String, MergeError> {
    let (mode, cleanup_is_explicit) = match cleanup {
        Some(raw) => (
            parse_cleanup_mode(raw).ok_or_else(|| MergeError::InvalidCleanup(raw.to_string()))?,
            true,
        ),
        None => (configured_cleanup.unwrap_or(CleanupMode::Default), false),
    };
    let effective_mode = if !edited {
        match mode {
            CleanupMode::Default => CleanupMode::Whitespace,
            CleanupMode::Scissors if !cleanup_is_explicit => CleanupMode::Whitespace,
            other => other,
        }
    } else {
        mode
    };
    let mut cleaned =
        cleanup_commit_message_with_comment_char(message, effective_mode, comment_char);
    if cleaned.trim().is_empty() {
        return Err(MergeError::EmptyMessage);
    }
    if effective_mode != CleanupMode::Verbatim && !cleaned.ends_with('\n') {
        cleaned.push('\n');
    }
    Ok(cleaned)
}

async fn finalize_merge_message(
    message: &str,
    cleanup: Option<&str>,
    edited: bool,
) -> Result<String, MergeError> {
    let comment_char = merge_comment_char().await?;
    let configured_cleanup = if cleanup.is_none() {
        merge_configured_cleanup().await?
    } else {
        None
    };
    finalize_merge_message_with_config(message, cleanup, configured_cleanup, comment_char, edited)
}

async fn build_initial_merge_message(
    current: ObjectHash,
    target: &MergeTarget,
    head_name: &str,
    settings: MergeMessageSettings<'_>,
) -> Result<String, PullMergeError> {
    if let Some(raw) = settings.cleanup
        && parse_cleanup_mode(raw).is_none()
    {
        return Err(MergeError::InvalidCleanup(raw.to_string()));
    }
    match settings.message_override {
        Some(message) => crate::command::merge_message::append_shortlog(
            message.clone(),
            current,
            target,
            settings.merge_log,
        )
        .map_err(PullMergeError::History),
        None => {
            let destination = settings.into_name.unwrap_or(head_name);
            let suppress = merge_should_suppress_destination(head_name, settings.into_name).await?;
            crate::command::merge_message::default_message(
                current,
                target,
                (!suppress).then_some(destination),
                settings.merge_log,
            )
            .map_err(PullMergeError::History)
        }
    }
}

async fn merge_should_suppress_destination(
    head_name: &str,
    into_name: Option<&str>,
) -> Result<bool, PullMergeError> {
    let destination = into_name.unwrap_or(head_name);
    crate::command::merge_message::should_suppress_destination(destination)
        .await
        .map_err(|detail| {
            PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Read {
                    key: "merge.suppressDest".to_string(),
                    detail,
                },
            )
        })
}

/// Git's `ours` merge strategy records the target as a second parent while
/// keeping the current HEAD tree byte-for-byte. It is distinct from `-X ours`:
/// the latter keeps all non-conflicting target changes and favors ours only
/// where the default three-way merge would conflict.
async fn perform_ours_merge(
    current_commit: Commit,
    target_commit: Commit,
    resolved_target: &MergeTarget,
    upstream: &str,
    options: ThreeWayMergeOptions<'_>,
) -> Result<PullMergeSummary, PullMergeError> {
    if !options.dry_run {
        ensure_no_staged_changes_before_merge(Some("ours")).await?;
        let current_index = Index::load(path::index())
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        let (mut ours_items, ours_gitlinks) = commit_tree_split_for_merge(&current_commit)?;
        for (path, hash) in ours_gitlinks {
            ours_items.insert(
                path,
                MergeTreeEntry {
                    hash,
                    mode: TreeItemMode::Commit,
                },
            );
        }
        ensure_no_overlapping_unstaged(&current_index, &ours_items, &[], &[], Some("ours"))?;
    }

    let head_name = current_head_name().await?;
    let message_settings = MergeMessageSettings::from_three_way_options(&options);
    let initial_message = build_initial_merge_message(
        current_commit.id,
        resolved_target,
        &head_name,
        message_settings,
    )
    .await?;

    if options.dry_run {
        if !message_settings.edit {
            let _ =
                finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        }
        return Ok(PullMergeSummary {
            strategy: "ours".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: true,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if options.squash {
        record_squash_message_for_targets(
            current_commit.id,
            &[target_commit.id],
            &[],
            merge_comment_char().await?,
            false,
        )?;
        return Ok(PullMergeSummary {
            strategy: "squash".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if options.no_commit {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        MergeState {
            head_name: head_name.clone(),
            orig_head: current_commit.id.to_string(),
            target: target_commit.id.to_string(),
            target_ref: upstream.to_string(),
            targets: Vec::new(),
            target_refs: Vec::new(),
            base: None,
            strategy: Some(MergeStrategy::Ours),
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: Some(options.signing_policy),
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            conflicted_paths: Vec::new(),
            message: Some(resolved_message),
            external_strategy: None,
            auto_merge: None,
        }
        .save()?;
        return Ok(PullMergeSummary {
            strategy: "no-commit".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed: 0,
            up_to_date: false,
            parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if !options.skip_hooks {
        run_pre_merge_commit_hook(options.output).await?;
        ensure_no_staged_changes_before_merge(Some("ours")).await?;
    }
    let message = run_merge_message_lifecycle(
        &initial_message,
        message_settings.cleanup,
        message_settings.edit,
        options.skip_hooks,
        options.output,
    )
    .await?;
    ensure_no_staged_changes_before_merge(Some("ours")).await?;
    let merge_commit = build_merge_commit(
        current_commit.tree_id,
        vec![current_commit.id, target_commit.id],
        &message,
        options.signing_policy,
        options.signoff,
    )
    .await?;
    save_object(&merge_commit, &merge_commit.id)
        .map_err(|error| PullMergeError::CommitSave(error.to_string()))?;
    update_head_with_reflog(&head_name, merge_commit.id, upstream, "ours").await?;
    reset_index_and_workdir_to_tree(&current_commit.tree_id).await?;
    run_advisory_repo_hook(RepoHook::PostCommit, &[], None, options.output).await;

    Ok(PullMergeSummary {
        strategy: "ours".to_string(),
        selected_strategy: None,
        old_commit: Some(current_commit.id.to_string()),
        commit: Some(merge_commit.id.to_string()),
        files_changed: 0,
        up_to_date: false,
        parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash: None,
    })
}

async fn perform_three_way_merge(
    current_commit: Commit,
    target_commit: Commit,
    resolved_target: &MergeTarget,
    base_commits: Vec<Commit>,
    upstream: &str,
    options: ThreeWayMergeOptions<'_>,
) -> Result<PullMergeSummary, PullMergeError> {
    // `--dry-run` never writes, so it may preview on a dirty tree (documented:
    // the preview does not validate worktree cleanliness — a real merge may
    // still refuse). Every other path refuses staged index differences up front
    // and checks unstaged edits against only the paths the merge touches.
    let strategy_name = Some(options.strategy.unwrap_or(MergeStrategy::Ort).name());
    if !options.dry_run {
        ensure_no_staged_changes_before_merge(strategy_name).await?;
    }

    let head_name = current_head_name().await?;
    if options.strategy == Some(MergeStrategy::Octopus) {
        // Git's single-head octopus only tries `read_tree_trivial`, and never
        // with `--no-commit`. A fast-forward was already handled above.
        let trivial = !options.no_commit
            && match base_commits.first() {
                Some(base) => resolve_in_index_is_trivial(base, &current_commit, &target_commit)?,
                None => true,
            };
        if !trivial {
            return Err(PullMergeError::OctopusMergeFailed);
        }
    }
    let in_index_trivial = if options.strategy == Some(MergeStrategy::Resolve)
        && !options.no_commit
        && !options.dry_run
    {
        if !options.output.quiet && !options.output.is_json() {
            println!("Trying really trivial in-index merge...");
        }
        let trivial = match base_commits.first() {
            Some(base) => resolve_in_index_is_trivial(base, &current_commit, &target_commit)?,
            None => true,
        };
        if !options.output.quiet && !options.output.is_json() {
            println!("{}", if trivial { "Wonderful." } else { "Nope." });
        }
        trivial
    } else {
        false
    };
    // MG-03: a merge against ONE real base (or none) walks the three trees
    // incrementally, opening only the directories the sides disagree about.
    // The recursive fold of several bases (MG-02) has already read every input
    // to build its virtual ancestor, so that shape keeps the flattening path.
    if base_commits.len() <= 1
        && options.strategy != Some(MergeStrategy::Resolve)
        && options.strategy_evaluation.is_none()
        && incremental_tree_walk_enabled()
        && let Some(summary) = perform_incremental_three_way_merge(
            current_commit.clone(),
            target_commit.clone(),
            resolved_target,
            base_commits.first(),
            head_name.clone(),
            upstream,
            options.clone(),
        )
        .await?
    {
        return Ok(summary);
    }
    // MG-05: the rename config is STRICT, so it is read before anything is
    // persisted — a multi-base fold materializes its virtual ancestor, and an
    // unparseable `merge.renames` must not leave those objects behind
    // (Codex R5 P1).
    let rename_config = three_way_rename_config(&options).await?;
    let (mut our_items, our_gitlinks) = commit_tree_split_for_merge(&current_commit)?;
    let (mut their_items, their_gitlinks) = commit_tree_split_for_merge(&target_commit)?;
    report_tree_walk_stats("flat", None);
    // ADR-MG-01 fail-closed gate: refuse before the first write (this runs
    // ahead of the `--dry-run` report as well, so the preview is honest) if any
    // submodule pointer diverged — for EVERY merge base, so the recursive fold
    // below can never end up arbitrating one either. Gitlinks all the inputs
    // agree on are carried into the result tree untouched instead of vanishing
    // from it.
    let passthrough_gitlinks =
        ensure_merge_gitlinks_uniform(&base_commits, &our_gitlinks, &their_gitlinks)?;
    // MG-02: a criss-cross history leaves several merge bases, none of them
    // better than the others. Fold them into one virtual ancestor (Git's
    // recursive strategy, `merge-ort.c:5313`) instead of arbitrarily picking
    // one, which reports conflicts the recursion resolves.
    // A valid style must reach the first content merge so refinement and rename
    // replay agree. Preserve the existing single-base failure boundary,
    // though: a bad presentation setting is reported only if a conflict needs
    // rendering. The recursive fold is the documented exception because its
    // synthetic ancestor may itself contain conflict markers.
    let (conflict_style, mut deferred_conflict_style_error) =
        match conflict_style_from_config().await {
            Ok(style) => (style, None),
            Err(error) => (ConflictStyle::Merge, Some(error)),
        };
    if base_commits.len() > 1
        && let Some(error) = deferred_conflict_style_error.take()
    {
        return Err(pull_conflict_style_error(error));
    }
    let (base_items, mut virtual_blobs) = match base_commits.as_slice() {
        [] => (HashMap::new(), VirtualBlobs::new()),
        [base] => (commit_tree_split_for_merge(base)?.0, VirtualBlobs::new()),
        bases => {
            let base_ids: Vec<ObjectHash> = bases.iter().map(|base| base.id).collect();
            let ancestor = virtual_merge_base(
                &base_ids,
                &passthrough_gitlinks,
                VirtualFold {
                    persist: !options.dry_run,
                    conflict_style,
                    rename_config: &rename_config,
                    default_driver: options.merge_default_driver.as_deref(),
                    external_merge_runtime: options.external_merge_runtime.clone(),
                    input_normalization: options.input_normalization,
                },
            )?;
            (ancestor.items, ancestor.blobs)
        }
    };
    // MG-05: detect renames once per side and rewrite the base and the other
    // side onto the new path, so the ordinary three-way match below sees one
    // triple there (Git's `detect_regular_renames` + `process_renames`).
    let mut base_items = base_items;
    let resolve_rename_notices = if options.strategy == Some(MergeStrategy::Resolve) {
        detect_resolve_rename_notices(&base_items, &our_items, &their_items, &virtual_blobs)
    } else {
        Vec::new()
    };
    let mut auto_merged_paths = BTreeSet::new();
    let rename_report = {
        let mut rename_context = TreeMergeContext::top_level_with_options(
            &options,
            conflict_style,
            upstream,
            &mut virtual_blobs,
        );
        let report = detect_and_apply_renames(
            &mut base_items,
            &mut our_items,
            &mut their_items,
            &rename_config,
            conflict_style,
            (
                df_branch_label(MergeSide::Ours, upstream).as_str(),
                upstream,
            ),
            &mut rename_context,
        )?;
        auto_merged_paths.extend(rename_context.auto_merged_paths);
        report
    };

    // Under `--dry-run`, auto-merged blobs are computed in memory only
    // (persist=false) so the preview writes nothing to the object store —
    // under tiered storage a `save_object` would even upload to the remote.
    // The virtual ancestor obeys the same rule: its blobs stay in
    // `virtual_blobs` and its one-shot tree/commit are not materialized.
    let mut merge_result = {
        let mut merge_context = TreeMergeContext::top_level_with_options(
            &options,
            conflict_style,
            upstream,
            &mut virtual_blobs,
        );
        let result = merge_tree_items(&base_items, &our_items, &their_items, &mut merge_context)?;
        auto_merged_paths.extend(merge_context.auto_merged_paths);
        result
    };
    // MG-06: conflicts the ordinary match must not decide for itself. A
    // rename/rename(1to2)'s destinations look like one-sided adds to it, its
    // source like a clean delete, and a rename/delete whose content never
    // changed like a clean delete too — all three are PATH-level conflicts for
    // Git. Applied after the match so the paths carry the rename pass's
    // verdict, exactly as the pruned walk's `settle` does.
    apply_forced_rename_conflicts(
        &rename_report.forced,
        options.dry_run,
        &base_items,
        &our_items,
        &their_items,
        &mut merge_result.merged_items,
        &mut merge_result.conflicts,
    );
    apply_blocked_rename_content_conflicts(
        &rename_report.blocked_merges,
        &mut merge_result.merged_items,
        &mut merge_result.conflicts,
    );
    let merge_result = merge_result;
    // A rename THEIRS made moves a file ours still had at the old path: the
    // remapped comparison sees the same entry on both sides, so the move
    // itself has to be counted here (Git's diffstat shows it as one changed
    // file, `old => new`). A rename OURS made is already where ours has it.
    let files_changed = count_item_map_changes(&our_items, &merge_result.merged_items)
        + unseen_renames_by(
            &rename_report.decisions,
            MergeSide::Theirs,
            &our_items,
            &merge_result.merged_items,
            &rename_config,
            &virtual_blobs,
        );

    // Carry the agreed-on gitlinks into the merge result. Injected AFTER
    // `files_changed` so an untouched submodule is never reported as a changed
    // file, and never routed through `resolve_three_way` — the merge only
    // copies the object id all three sides already had.
    let mut merge_result = merge_result;
    for (path, gitlink) in &passthrough_gitlinks {
        merge_result.merged_items.insert(
            path.clone(),
            MergeTreeEntry {
                hash: *gitlink,
                mode: TreeItemMode::Commit,
            },
        );
    }

    // `--dry-run`: the outcome is fully known here — report it and stop before
    // the FIRST write (no merge state, index, worktree, HEAD, or reflog
    // mutation; no conflict markers). The conflict-style config is consulted
    // only for the multi-base fold above, whose ancestor content depends on it.
    // Git reports conflicts in path order (`process_entries` walks sorted
    // paths), and the unique-name suffixes follow that order too.
    merge_result
        .conflicts
        .sort_by(|(left, _), (right, _)| left.cmp(right));
    let placements = conflict_placements(
        &merge_result.conflicts,
        &df_occupied_names_if_needed(
            &[&base_items, &our_items, &their_items],
            &merge_result.merged_items,
            &merge_result.conflicts,
        ),
        upstream,
    );
    if options.dry_run {
        // A preview writes nothing, so there is no write preflight to wait for
        // — and it must still report the rename decisions the real merge would
        // make, or a declined rename would be invisible until the merge itself
        // (Codex R13 P2). `--json`/`--machine` stay silent, as always.
        announce_resolve_rename_notices(&resolve_rename_notices, upstream, options.output);
        announce_rename_notices(
            &rename_report.notes,
            &rename_report.limited,
            upstream,
            options.output,
        );
        if !placements.is_empty()
            && let Some(sink) = &options.strategy_evaluation
        {
            sink.record(strategy_evaluation_score(
                &placements,
                &base_items,
                &our_items,
                &their_items,
            ))?;
        }
        let conflicted_paths: Vec<String> = placements
            .iter()
            .map(|(path, _, _)| display_repo_path(path))
            .collect();
        let conflict_kinds = conflict_reports(&placements);
        let would_conflict = !conflicted_paths.is_empty();
        return Ok(PullMergeSummary {
            strategy: "three-way".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths,
            aborted: false,
            continued: false,
            dry_run: true,
            would_conflict,
            conflict_kinds,
            autostash: None,
        });
    }

    // Build the initial merge message up front (`-m` override or default +
    // `merge.log` shortlog) and validate `--cleanup`; hooks and optional
    // `--edit` execute only on the committing path in Git order
    // (`pre-merge-commit` -> `prepare-commit-msg` -> editor -> cleanup -> `commit-msg`).
    let message_settings = MergeMessageSettings::from_three_way_options(&options);
    let initial_message = build_initial_merge_message(
        current_commit.id,
        resolved_target,
        &head_name,
        message_settings,
    )
    .await?;

    if !merge_result.conflicts.is_empty() {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        if let Some(error) = deferred_conflict_style_error.take() {
            return Err(pull_conflict_style_error(error));
        }
        let marker_labels =
            GitConflictLabels::for_merge(upstream, recorded_merge_base(&base_commits).as_ref());
        let rename_labels = rename_marker_labels(
            &rename_report.decisions,
            &rename_report.relocated_rename_paths,
            &marker_labels,
            &placements,
        );
        write_conflicted_merge_state(MergeConflictInput {
            head_name,
            message: resolved_message,
            squash: options.squash,
            upstream: upstream.to_string(),
            marker_labels,
            rename_labels,
            comment_char: merge_comment_char().await?,
            use_scissors: merge_uses_scissors_for_conflicts(message_settings.cleanup).await?,
            base: recorded_merge_base(&base_commits),
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: options.signing_policy,
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            strategy: options.strategy,
            ours: current_commit.id,
            theirs: target_commit.id,
            merged_items: merge_result.merged_items,
            placements: placements.clone(),
            base_items,
            our_items,
            their_items,
            conflict_style,
        })
        .await?;
        // Announced only now: the writer's preflight (untracked collisions,
        // symlink traversal, directory takeover) may still refuse the merge,
        // and Git prints nothing when it does. The rename notices wait for the
        // same moment and print first, so the decision that shaped the conflict
        // is read before the conflict itself.
        let rename_delete_dests = rename_delete_destinations(&rename_report.notes);
        let auto_merged_df_paths: HashSet<&Path> = rename_report
            .blocked_merges
            .iter()
            .filter_map(|(path, outcome)| match outcome {
                BlockedRenameMerge::Clean {
                    auto_merged: true, ..
                } => Some(path.as_path()),
                _ => None,
            })
            .collect();
        announce_resolve_rename_notices(&resolve_rename_notices, upstream, options.output);
        announce_rename_notices(
            &rename_report.notes,
            &rename_report.limited,
            upstream,
            options.output,
        );
        announce_merge_conflicts(
            &placements,
            upstream,
            &rename_delete_dests,
            &auto_merged_df_paths,
            &auto_merged_paths,
            options.squash,
            options.output,
        );
        // rerere: record the preimage of each merge conflict just written and
        // replay a recorded resolution if one matches. A no-op unless
        // `rerere.enabled`; an explicit per-invocation choice overrides config.
        if let Err(error) = crate::command::rerere::auto_update(options.rerere_autoupdate).await {
            tracing::warn!("rerere auto-update after merge conflict failed: {error}");
        }
        let paths = placements
            .iter()
            .map(|(path, _, _)| display_repo_path(path))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(PullMergeError::Conflicts {
            paths,
            squash: options.squash,
        });
    }

    let current_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let paths_to_write = worktree_paths_to_write(&merge_result.merged_items);
    let gitlink_paths: Vec<PathBuf> = passthrough_gitlinks.keys().cloned().collect();
    ensure_no_untracked_conflicts(&current_index, &paths_to_write, &gitlink_paths)?;
    // The flattening path commits and moves HEAD before it checks out, so a
    // write (or removal) it would refuse — through an ignored symlinked
    // directory — must be refused HERE, before its first write, as the
    // incremental path's checkout-first order does inherently. A tracked
    // symlink the result removes is allowed on the way to the paths written
    // after its removal (a symlink `foo` replaced by the directory `foo/`).
    let flat_removals: Vec<PathBuf> = current_index
        .tracked_files()
        .into_iter()
        .filter(|path| !merge_result.merged_items.contains_key(path))
        .filter(|path| !is_gitlink_index_path(&current_index, path).unwrap_or(false))
        .collect();
    refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &flat_removals)?;
    ensure_no_overlapping_unstaged(
        &current_index,
        &merge_result.merged_items,
        &flat_removals,
        &[],
        strategy_name,
    )?;
    // The preflight passed, so the merge will happen: the rename notices can be
    // printed now (Codex R12 P2 — a refused merge prints no rename decision).
    announce_resolve_rename_notices(&resolve_rename_notices, upstream, options.output);
    announce_rename_notices(
        &rename_report.notes,
        &rename_report.limited,
        upstream,
        options.output,
    );
    announce_clean_auto_merges(&auto_merged_paths, options.output);

    remove_prefix_files(&mut merge_result.merged_items);
    let tree_id = create_tree_from_items_map(&merge_result.merged_items)
        .map_err(PullMergeError::TreeCreate)?;

    if options.squash {
        // `--squash`: update the index/worktree to the merged tree but do not
        // create a commit or move HEAD, leaving the result staged for a normal
        // `commit`. No MERGE_HEAD/merge info is recorded (matches Git).
        reset_index_and_workdir_to_tree(&tree_id).await?;
        record_squash_message_for_targets(
            current_commit.id,
            &[target_commit.id],
            &[],
            merge_comment_char().await?,
            false,
        )?;
        return Ok(PullMergeSummary {
            strategy: "squash".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if options.no_commit {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        // `--no-commit`: stage the (conflict-free) merged tree but stop before
        // committing, recording a MergeState with no conflicted paths so
        // `libra merge --continue` finalizes the two-parent commit. (Unlike Git,
        // a plain `commit` would record only one parent, so the result must be
        // finalized via `merge --continue`.)
        reset_index_and_workdir_to_tree(&tree_id).await?;
        MergeState {
            head_name: head_name.clone(),
            orig_head: current_commit.id.to_string(),
            target: target_commit.id.to_string(),
            target_ref: upstream.to_string(),
            targets: Vec::new(),
            target_refs: Vec::new(),
            base: recorded_merge_base(&base_commits).map(|base| base.to_string()),
            strategy: options.strategy,
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: Some(options.signing_policy),
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            conflicted_paths: Vec::new(),
            message: Some(resolved_message),
            external_strategy: None,
            auto_merge: None,
        }
        .save()?;
        return Ok(PullMergeSummary {
            strategy: "no-commit".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        });
    }

    if !options.skip_hooks {
        run_pre_merge_commit_hook(options.output).await?;
        ensure_no_staged_changes_before_merge(strategy_name).await?;
        let hooked_index = Index::load(path::index())
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        // A hook may also plant an IGNORED symlink (invisible to the untracked
        // scan) where the merge writes: recheck the traversal too, before HEAD.
        refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &flat_removals)?;
        ensure_no_overlapping_unstaged(
            &hooked_index,
            &merge_result.merged_items,
            &flat_removals,
            &[],
            strategy_name,
        )?;
        // The hook may create an untracked path after the merge result was
        // computed. Recheck before saving the commit or moving HEAD; relying
        // on the reset-time guard would detect the collision too late and
        // leave a partially completed merge.
        ensure_no_untracked_conflicts(&hooked_index, &paths_to_write, &gitlink_paths)?;
    }
    let message = match run_merge_message_lifecycle(
        &initial_message,
        message_settings.cleanup,
        message_settings.edit,
        options.skip_hooks,
        options.output,
    )
    .await
    {
        Ok(message) => message,
        Err(error @ PullMergeError::Editor(_)) => {
            // Git applies the merge to the index/worktree before it opens the
            // editor. If the editor fails on a clean, non-squash merge, leave
            // that result plus merge state behind so `commit`, `--continue`,
            // or `--abort` can finish it.
            let prepared_fallback = merge_message_path()
                .ok()
                .and_then(|p| read_merge_message(&p).ok())
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| initial_message.clone());
            let fallback =
                finalize_merge_message(&prepared_fallback, message_settings.cleanup, false).await?;
            reset_index_and_workdir_to_tree(&tree_id).await?;
            MergeState {
                head_name: head_name.clone(),
                orig_head: current_commit.id.to_string(),
                target: target_commit.id.to_string(),
                target_ref: upstream.to_string(),
                targets: Vec::new(),
                target_refs: Vec::new(),
                base: recorded_merge_base(&base_commits).map(|base| base.to_string()),
                strategy: options.strategy,
                allow_unrelated_histories: options.allow_unrelated_histories,
                skip_hooks: options.skip_hooks,
                signing_policy: Some(options.signing_policy),
                signoff: options.signoff,
                show_stat: options.show_stat,
                rerere_autoupdate: options.rerere_autoupdate,
                conflicted_paths: Vec::new(),
                message: Some(fallback),
                external_strategy: None,
                auto_merge: None,
            }
            .save()?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    ensure_no_staged_changes_before_merge(strategy_name).await?;
    let hooked_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &flat_removals)?;
    ensure_no_overlapping_unstaged(
        &hooked_index,
        &merge_result.merged_items,
        &flat_removals,
        &[],
        strategy_name,
    )?;
    ensure_no_untracked_conflicts(&hooked_index, &paths_to_write, &gitlink_paths)?;
    let merge_commit = build_merge_commit(
        tree_id,
        vec![current_commit.id, target_commit.id],
        &message,
        options.signing_policy,
        options.signoff,
    )
    .await?;
    save_object(&merge_commit, &merge_commit.id)
        .map_err(|error| PullMergeError::CommitSave(error.to_string()))?;
    update_head_with_reflog(
        &head_name,
        merge_commit.id,
        upstream,
        options.strategy.map_or("three-way", MergeStrategy::name),
    )
    .await?;
    reset_index_and_workdir_to_tree(&tree_id).await?;
    run_advisory_repo_hook(RepoHook::PostCommit, &[], None, options.output).await;

    Ok(PullMergeSummary {
        strategy: "three-way".to_string(),
        selected_strategy: in_index_trivial.then(|| "in-index".to_string()),
        old_commit: Some(current_commit.id.to_string()),
        commit: Some(merge_commit.id.to_string()),
        files_changed,
        up_to_date: false,
        parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash: None,
    })
}

/// Resolve the conflict-marker style from the Git-compatible
/// `merge.conflictStyle` config key (lore.md §1.3): unset/`merge` → the default
/// two-marker style, `diff3` → additionally emit the `||||||| base` block, and
/// `zdiff3` → retain that base block while moving common postimage edges out
/// of the conflict region.
/// Matching Git, this is config-only — `git merge` has no CLI style flag. An
/// unrecognized value is a hard error so
/// a typo never silently changes the marker format. Consulted only when a
/// conflict actually needs rendering; shared by `merge`/`pull`,
/// `cherry-pick`, and `revert`, which use the same content renderer.
/// Why [`conflict_style_from_config`] could not produce a style: the configured
/// value is unsupported, or the config store itself could not be read. The two
/// are distinct on purpose — a read failure must surface as an I/O problem, not
/// silently fall back to the default style (which could ignore a configured
/// `diff3`).
pub(crate) enum ConflictStyleError {
    Invalid(String),
    Read(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConflictStyle {
    Merge,
    Diff3,
    ZDiff3,
}

impl ConflictStyle {
    fn diffy_style(self) -> diffy::ConflictStyle {
        match self {
            Self::Merge => diffy::ConflictStyle::Merge,
            Self::Diff3 | Self::ZDiff3 => diffy::ConflictStyle::Diff3,
        }
    }
}

impl From<diffy::ConflictStyle> for ConflictStyle {
    fn from(style: diffy::ConflictStyle) -> Self {
        match style {
            diffy::ConflictStyle::Merge => Self::Merge,
            diffy::ConflictStyle::Diff3 => Self::Diff3,
        }
    }
}

pub(crate) async fn conflict_style_from_config() -> Result<ConflictStyle, ConflictStyleError> {
    // Case-insensitive variable lookup: Git config variable names are
    // case-insensitive, and Libra stores keys verbatim, so both
    // `merge.conflictStyle` and `merge.conflictstyle` spellings must match.
    let entry = ConfigKv::get_var_case_insensitive("merge.", "conflictStyle")
        .await
        .map_err(|error| ConflictStyleError::Read(error.to_string()))?;
    match entry
        .map(|entry| entry.value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("merge") => Ok(ConflictStyle::Merge),
        Some("diff3") => Ok(ConflictStyle::Diff3),
        Some("zdiff3") => Ok(ConflictStyle::ZDiff3),
        Some(other) => Err(ConflictStyleError::Invalid(other.to_string())),
    }
}

/// Three-way content merge helper shared with `checkout -m` (`CSR-12`, GC-02).
///
/// Reuses `merge`'s refined text merge implementation and honors
/// `merge.conflictStyle`, returning `(merged_bytes, is_clean)`.
pub(crate) async fn merge_checkout_bytes(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &str,
    theirs_label: &str,
) -> Result<(Vec<u8>, bool), CliError> {
    let style = match conflict_style_from_config().await {
        Ok(style) => style,
        Err(ConflictStyleError::Invalid(value)) => {
            return Err(CliError::fatal(format!(
                "invalid value '{value}' for 'merge.conflictStyle'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        Err(ConflictStyleError::Read(detail)) => {
            return Err(
                CliError::fatal(format!("failed to read merge.conflictStyle: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    };
    let outcome = merge_bytes_with_refined_driver_labeled(
        BuiltinMergeDriver::Text,
        base,
        ours,
        theirs,
        None,
        style,
        0,
        ConflictMarkerLabels {
            ours: ours_label,
            base: "base",
            theirs: theirs_label,
        },
    )
    .map_err(|detail| {
        CliError::fatal(format!("failed to merge file contents: {detail}"))
            .with_stable_code(StableErrorCode::InternalInvariant)
    })?;
    Ok(match outcome {
        BuiltinMergeOutcome::Clean(bytes) => (bytes, true),
        BuiltinMergeOutcome::Conflict(bytes) => (bytes, false),
    })
}

fn pull_conflict_style_error(error: ConflictStyleError) -> PullMergeError {
    match error {
        ConflictStyleError::Invalid(value) => PullMergeError::InvalidConflictStyle(value),
        ConflictStyleError::Read(detail) => PullMergeError::ConflictStyleRead(detail),
    }
}

struct MergeConflictInput {
    head_name: String,
    /// Git skips MERGE_HEAD even when a squash has unresolved conflicts.
    squash: bool,
    /// Resolved merge message (see [`MergeState::message`]).
    message: String,
    upstream: String,
    /// Worktree / AUTO_MERGE conflict-marker labels (HF-04 / ADR-HF-05).
    marker_labels: GitConflictLabels,
    /// Per-path extended labels for rename destinations whose input paths differ.
    rename_labels: HashMap<PathBuf, GitConflictLabels>,
    /// `core.commentChar` used for conflict comment blocks.
    comment_char: char,
    /// Whether `commit.cleanup=scissors` (or `--cleanup=scissors`) is active so
    /// conflicted `MERGE_MSG`/`SQUASH_MSG` includes the Git scissors header.
    use_scissors: bool,
    /// Real common ancestor, or `None` for the virtual empty base used by an
    /// unrelated-history merge.
    base: Option<ObjectHash>,
    allow_unrelated_histories: bool,
    skip_hooks: bool,
    signing_policy: crate::command::history_config::CommitSigningPolicy,
    signoff: bool,
    show_stat: Option<bool>,
    rerere_autoupdate: Option<bool>,
    /// Explicit backend selected for this conflict. `None` retains the
    /// historical implicit-ort state schema.
    strategy: Option<MergeStrategy>,
    ours: ObjectHash,
    theirs: ObjectHash,
    merged_items: HashMap<PathBuf, MergeTreeEntry>,
    /// Where each conflict is unmerged (MG-04: a D/F file at its unique name)
    /// — computed ONCE by the engine, while it still saw every directory
    /// entry and every input path, and used for the announcement, the
    /// unmerged-path list, the stages and the working-tree writes alike.
    placements: Vec<(PathBuf, ConflictKind, Option<PathBuf>)>,
    base_items: HashMap<PathBuf, MergeTreeEntry>,
    our_items: HashMap<PathBuf, MergeTreeEntry>,
    their_items: HashMap<PathBuf, MergeTreeEntry>,
    /// Marker style for conflicted paths, resolved from `merge.conflictStyle`.
    conflict_style: ConflictStyle,
}

fn strategy_evaluation_score(
    placements: &[(PathBuf, ConflictKind, Option<PathBuf>)],
    base_items: &HashMap<PathBuf, MergeTreeEntry>,
    our_items: &HashMap<PathBuf, MergeTreeEntry>,
    their_items: &HashMap<PathBuf, MergeTreeEntry>,
) -> StrategyEvaluationScore {
    // Every unmerged placement is one `diff-files` path. A directory-split
    // notice is the exception: the writer records the resolved content at
    // stage 0 and writes those same bytes to the worktree, so Git's
    // `run_diff_files()` contributes zero for it.
    let differing_files = placements
        .iter()
        .filter(|(_, kind, _)| !matches!(kind, ConflictKind::DirectorySplit { .. }))
        .count();
    let unmerged_entries = placements
        .iter()
        .map(|(path, kind, original)| {
            let source = original.as_ref().unwrap_or(path);
            match kind {
                // This path-level conflict is represented by a resolved
                // stage-0 entry rather than by unmerged stages.
                ConflictKind::DirectorySplit { .. } => 0,
                ConflictKind::FileDirectory {
                    base_file,
                    content_conflict,
                    ..
                } => {
                    if content_conflict.is_some() {
                        3
                    } else {
                        usize::from(base_file.is_some()) + 1
                    }
                }
                _ => [base_items, our_items, their_items]
                    .into_iter()
                    .filter(|items| {
                        items
                            .get(source)
                            .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
                    })
                    .count(),
            }
        })
        .sum();
    StrategyEvaluationScore {
        differing_files,
        unmerged_entries,
    }
}

fn rename_marker_labels(
    decisions: &[RenameDecision],
    relocated_rename_paths: &HashMap<(PathBuf, MergeSide), PathBuf>,
    marker_labels: &GitConflictLabels,
    placements: &[(PathBuf, ConflictKind, Option<PathBuf>)],
) -> HashMap<PathBuf, GitConflictLabels> {
    let mut labels = HashMap::new();
    for decision in decisions {
        let (ours_path, theirs_path) = match &decision.declined {
            None | Some(RenameDeclined::DestinationBlocked) => match decision.side {
                MergeSide::Ours => (
                    relocated_rename_paths
                        .get(&(decision.new.clone(), MergeSide::Ours))
                        .unwrap_or(&decision.new),
                    &decision.old,
                ),
                MergeSide::Theirs => (
                    &decision.old,
                    relocated_rename_paths
                        .get(&(decision.new.clone(), MergeSide::Theirs))
                        .unwrap_or(&decision.new),
                ),
            },
            Some(RenameDeclined::SameDestination) => (
                relocated_rename_paths
                    .get(&(decision.new.clone(), MergeSide::Ours))
                    .unwrap_or(&decision.new),
                relocated_rename_paths
                    .get(&(decision.new.clone(), MergeSide::Theirs))
                    .unwrap_or(&decision.new),
            ),
            _ => continue,
        };
        let entry = GitConflictLabels {
            ours: format!("{}:{}", marker_labels.ours, display_repo_path(ours_path)),
            base: format!(
                "{}:{}",
                marker_labels.base,
                display_repo_path(&decision.old)
            ),
            theirs: format!(
                "{}:{}",
                marker_labels.theirs,
                display_repo_path(theirs_path)
            ),
        };
        labels.insert(decision.new.clone(), entry.clone());
        for (target, _, original) in placements {
            if original.as_deref() == Some(decision.new.as_path()) {
                labels.insert(target.clone(), entry.clone());
            }
        }
    }
    labels
}

fn add_blob_index_entry_normalized(
    index: &mut Index,
    path: &Path,
    item: MergeTreeEntry,
    stage: u8,
) -> Result<(), PullMergeError> {
    let key = normalized_path_to_index_key(path)?;
    add_blob_index_entry(index, Path::new(key.as_ref()), item, stage)
}

fn add_sparse_blob_index_entry(
    index: &mut Index,
    path: &Path,
    item: MergeTreeEntry,
    stage: u8,
    skip_worktree: bool,
) -> Result<(), PullMergeError> {
    if !skip_worktree {
        return add_blob_index_entry_normalized(index, path, item, stage);
    }
    let size = if item.mode == TreeItemMode::Commit {
        0
    } else {
        crate::utils::util::try_objects_storage()
            .ok()
            .and_then(|storage| storage.decoded_object_sizes(&[item.hash]).ok())
            .and_then(|sizes| sizes.first().copied().flatten())
            .map(|sz| u32::try_from(sz).unwrap_or(u32::MAX))
            .unwrap_or(0)
    };
    let mut entry = git_internal::internal::index::IndexEntry::new_from_blob(
        normalized_path_to_index_key(path)?.into_owned(),
        item.hash,
        size,
    );
    entry.mode = tree_item_mode_to_index_mode(item.mode)?;
    entry.flags.stage = stage;
    entry.flags.skip_worktree = true;
    entry.flags.extended = true;
    index.add(entry);
    Ok(())
}

async fn write_conflicted_merge_state(input: MergeConflictInput) -> Result<(), PullMergeError> {
    let current_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
        .await
        .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let is_in_cone = |path: &Path| -> bool {
        sparse_rules.as_ref().is_none_or(|rules| {
            let key = path.to_string_lossy().replace('\\', "/");
            rules.matches_path(&key)
        })
    };

    // MG-04: a D/F conflict's file is placed at its `unique_path`; every other
    // conflict stays at its own path. `placements` is the single source for
    // the unmerged path list, the untracked-collision check, the index stages
    // and the working-tree writes below.
    // Conflicted entries ALWAYS materialize to the worktree even outside the
    // sparse cone (`CSR2-01` AC5) so the user can resolve conflict markers.
    let placements = input.placements;
    let squash_pair = input.squash.then_some((input.ours, input.theirs));
    let conflict_paths: Vec<PathBuf> = placements.iter().map(|(path, _, _)| path.clone()).collect();
    let conflict_display_paths: Vec<PathBuf> = conflict_paths
        .iter()
        .map(|path| PathBuf::from(display_repo_path(path)))
        .collect();
    let paths_to_write: Vec<PathBuf> = worktree_paths_to_write(&input.merged_items)
        .into_iter()
        .filter(|path| is_in_cone(path))
        .chain(conflict_paths.iter().cloned())
        .collect();
    let gitlink_paths: Vec<PathBuf> = input
        .merged_items
        .iter()
        .filter(|(_, entry)| entry.mode == TreeItemMode::Commit)
        .map(|(path, _)| path.clone())
        .collect();
    ensure_no_untracked_conflicts(&current_index, &paths_to_write, &gitlink_paths)?;
    let conflict_set: HashSet<PathBuf> = conflict_paths.iter().cloned().collect();
    // What this merge REMOVES: tracked now (and materialized, i.e., not
    // `skip-worktree`), absent from the result or moved out of the sparse cone.
    // Nothing else is ever unlinked — a path only the history knew (untracked
    // or recreated since) is not the merge's to delete.
    let removals: Vec<PathBuf> = current_index
        .tracked_files()
        .into_iter()
        .filter(|path| {
            let currently_skip = normalized_path_to_index_key(path)
                .ok()
                .and_then(|key| current_index.get(key.as_ref(), 0))
                .is_some_and(|entry| entry.flags.skip_worktree);
            !currently_skip
                && !conflict_set.contains(path)
                && (!input.merged_items.contains_key(path) || !is_in_cone(path))
        })
        .filter(|path| !is_gitlink_index_path(&current_index, path).unwrap_or(false))
        .collect();
    let conflict_check_paths: Vec<PathBuf> = placements
        .iter()
        .flat_map(|(path, _, original)| std::iter::once(path.clone()).chain(original.clone()))
        .collect();
    let strategy_name = Some(input.strategy.unwrap_or(MergeStrategy::Ort).name());
    refuse_symlink_traversal(&util::working_dir(), &paths_to_write, &removals)?;
    ensure_no_overlapping_unstaged(
        &current_index,
        &input.merged_items,
        &removals,
        &conflict_check_paths,
        strategy_name,
    )?;

    let workdir = util::working_dir();
    // Create the automatic conflict-result tree before publishing the state
    // that roots it. This tree deliberately contains the same marker content
    // written below, rather than reading the worktree after a write.
    let auto_merge = if input.squash {
        None
    } else {
        Some(automatic_merge_tree(
            &input.merged_items,
            &placements,
            &input.marker_labels,
            &input.rename_labels,
            input.conflict_style,
        )?)
    };

    let mut index = Index::new();
    for (path, entry) in &input.merged_items {
        let skip_wt = !is_in_cone(path);
        if let Some(existing) = current_index.get(normalized_path_to_index_key(path)?.as_ref(), 0)
            && existing.hash == entry.hash
            && existing.mode == tree_item_mode_to_index_mode(entry.mode)?
        {
            let extended = existing.flags.extended || skip_wt || existing.flags.intent_to_add;
            index.add(git_internal::internal::index::IndexEntry {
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
                    extended,
                    stage: existing.flags.stage,
                    name_length: existing.flags.name_length,
                    skip_worktree: skip_wt,
                    intent_to_add: existing.flags.intent_to_add,
                },
                name: existing.name.clone(),
            });
        } else {
            add_sparse_blob_index_entry(&mut index, path, *entry, 0, skip_wt)?;
        }
    }
    for (path, kind, original) in &placements {
        // A moved modify/delete conflict is still looked up where the sides
        // HAD the file; its stages are written at the moved path.
        let source = original.as_ref().unwrap_or(path);
        if let ConflictKind::DirectorySplit { content } = kind {
            // Git records the addition as fully resolved (stage 0) while the
            // directory-level decision keeps the merge itself unclean.
            add_blob_index_entry_normalized(&mut index, path, *content, 0)?;
            continue;
        }
        if let ConflictKind::RenameSourceOnly { entry } = kind {
            add_blob_index_entry_normalized(&mut index, path, *entry, 1)?;
            continue;
        }
        if let ConflictKind::FileDirectory {
            file,
            file_side,
            base_file,
            content_conflict,
            ..
        } = kind
        {
            if let Some(cc) = content_conflict {
                add_blob_index_entry_normalized(&mut index, path, cc.base, 1)?;
                add_blob_index_entry_normalized(&mut index, path, cc.ours, 2)?;
                add_blob_index_entry_normalized(&mut index, path, cc.theirs, 3)?;
            } else {
                // Git's stage layout for the moved file (`merge-ort.c:4100-4198`):
                // the file's own side carries it, the base's FILE (if any) is
                // stage 1, and every directory-side stage is zeroed — absent here.
                if let Some(base_file) = base_file {
                    add_blob_index_entry_normalized(&mut index, path, *base_file, 1)?;
                }
                let stage = match file_side {
                    MergeSide::Ours => 2,
                    MergeSide::Theirs => 3,
                };
                add_blob_index_entry_normalized(&mut index, path, *file, stage)?;
            }
            continue;
        }
        // An empty-directory marker (the flat view's `Tree` entry) is not a
        // stage: a base that held an empty `foo/` next to two added files
        // `foo` is an add/add conflict with no stage 1.
        let stage_entry = |items: &HashMap<PathBuf, MergeTreeEntry>| {
            items
                .get(source)
                .copied()
                .filter(|entry| entry.mode != TreeItemMode::Tree)
        };
        if let Some(entry) = stage_entry(&input.base_items) {
            add_blob_index_entry_normalized(&mut index, path, entry, 1)?;
        }
        if let Some(entry) = stage_entry(&input.our_items) {
            add_blob_index_entry_normalized(&mut index, path, entry, 2)?;
        }
        if let Some(entry) = stage_entry(&input.their_items) {
            add_blob_index_entry_normalized(&mut index, path, entry, 3)?;
        }
    }

    let state = MergeState {
        head_name: input.head_name,
        orig_head: input.ours.to_string(),
        target: input.theirs.to_string(),
        target_ref: input.upstream,
        targets: Vec::new(),
        target_refs: Vec::new(),
        base: input.base.map(|base| base.to_string()),
        strategy: input.strategy,
        allow_unrelated_histories: input.allow_unrelated_histories,
        skip_hooks: input.skip_hooks,
        signing_policy: Some(input.signing_policy),
        signoff: input.signoff,
        show_stat: input.show_stat,
        rerere_autoupdate: input.rerere_autoupdate,
        conflicted_paths: conflict_paths
            .iter()
            .map(|path| display_repo_path(path))
            .collect(),
        message: Some(append_conflict_comments_with_options(
            &input.message,
            &conflict_display_paths,
            input.comment_char,
            input.use_scissors,
        )),
        external_strategy: None,
        auto_merge: auto_merge.map(|tree| tree.to_string()),
    };
    // Git builtin/merge.c writes merge state only for a non-squash result.
    // A squash's staged resolution must be committed with one parent.
    if !input.squash {
        state.save()?;
        if let Some(msg) = state.message.as_deref()
            && let Ok(msg_path) = merge_message_path()
        {
            write_merge_message(&msg_path, msg)?;
        }
    }

    if let Err(error) = crate::utils::index_tx::publish(&index, &path::index()) {
        if !input.squash {
            let _ = MergeState::cleanup();
            remove_merge_message_file();
        }
        return Err(PullMergeError::IndexSave(error.to_string()));
    }

    // Remove what the result no longer has BEFORE writing what it has: a D/F
    // collision turns our file `foo` into the directory `foo/` (MG-04), and
    // `foo/bar.txt` cannot be created while the file is still there. (The
    // same order `reset_workdir_tracked_only` uses.)
    for path in &removals {
        let full_path = workdir.join(path);
        // `symlink_metadata` so a DANGLING tracked link is removed too.
        if fs::symlink_metadata(&full_path).is_ok_and(|meta| !meta.is_dir()) {
            crate::utils::atomic_write::remove_file_allow_readonly(&full_path).map_err(
                |error| {
                    PullMergeError::WorkdirReset(format!(
                        "failed to remove {}: {error}",
                        path.display()
                    ))
                },
            )?;
            prune_empty_parents(&workdir, path);
        }
    }

    for (path, entry) in &input.merged_items {
        // Submodule working trees are not materialized by Libra: a pass-through
        // gitlink is an index/tree fact only (ADR-MG-01).
        if entry.mode == TreeItemMode::Commit {
            continue;
        }
        // Out-of-cone clean entries keep `skip-worktree` and are not written to
        // the working tree.
        if !is_in_cone(path) {
            continue;
        }
        // Unchanged relative to HEAD/index stage 0 (and already materialized):
        // skip rewriting so unrelated local worktree edits and file mtimes
        // survive conflicted merges.
        if let Some(current) = current_index.get(normalized_path_to_index_key(path)?.as_ref(), 0)
            && !current.flags.skip_worktree
            && current.hash == entry.hash
            && current.mode == tree_item_mode_to_index_mode(entry.mode)?
        {
            continue;
        }
        let blob: Blob = load_object(&entry.hash).map_err(|error| {
            PullMergeError::WorkdirReset(format!(
                "failed to load merged blob {} for '{}': {error}",
                entry.hash,
                path.display()
            ))
        })?;
        write_workdir_entry(&workdir, path, entry.mode, &blob.data)
            .await
            .map_err(PullMergeError::WorkdirReset)?;
    }

    for (path, kind, original) in &placements {
        if matches!(kind, ConflictKind::RenameSourceOnly { .. }) {
            continue;
        }
        // A moved file is left in the tree verbatim — Git's "Version HEAD of
        // foo~HEAD left in tree" — whether it is a one-sided add or the
        // surviving side of a modify/delete conflict.
        if original.is_some()
            && let Some(entry) = moved_file_content(kind)
        {
            let blob: Blob = load_object(&entry.hash).map_err(|error| {
                PullMergeError::WorkdirReset(format!(
                    "failed to load moved blob {} for '{}': {error}",
                    entry.hash,
                    path.display()
                ))
            })?;
            write_workdir_entry(&workdir, path, entry.mode, &blob.data)
                .await
                .map_err(PullMergeError::WorkdirReset)?;
            continue;
        }
        let labels = input
            .rename_labels
            .get(path)
            .unwrap_or(&input.marker_labels);
        write_conflict_markers(&workdir, path, labels, *kind, input.conflict_style)
            .await
            .map_err(PullMergeError::WorkdirReset)?;
    }
    if let Some((ours, theirs)) = squash_pair {
        record_squash_message_for_targets(
            ours,
            &[theirs],
            &conflict_display_paths,
            input.comment_char,
            input.use_scissors,
        )?;
    }

    Ok(())
}

/// The entry a D/F-moved conflict leaves at its unique path: the file itself,
/// with its mode (a moved symbolic link stays a symbolic link, as Git's
/// checkout of `foo~HEAD` does).
fn moved_file_content(kind: &ConflictKind) -> Option<MergeTreeEntry> {
    match kind {
        ConflictKind::FileDirectory {
            content_conflict: Some(_),
            ..
        } => None,
        ConflictKind::FileDirectory { file, .. } => Some(*file),
        ConflictKind::OursModifiedTheirsDeleted { ours } => Some(MergeTreeEntry {
            hash: *ours,
            mode: TreeItemMode::Blob,
        }),
        ConflictKind::TheirsModifiedOursDeleted { theirs } => Some(MergeTreeEntry {
            hash: *theirs,
            mode: TreeItemMode::Blob,
        }),
        ConflictKind::BothChanged { .. } => None,
        // MG-06: not a D/F relocation, so never consulted here (`original` is
        // `None` for every rename-driven conflict) — the 1to2 destinations get
        // their already-merged content from `write_conflict_markers`.
        ConflictKind::RenameMerged { .. } => None,
        // A split-directory conflict is not relocated either; its optional
        // resolved stage-0 entry is handled directly by the writer.
        ConflictKind::DirectorySplit { .. } => None,
        ConflictKind::RenameSourceOnly { .. } => None,
    }
}

/// Construct Git's `AUTO_MERGE` tree from the already-decided result plus the
/// exact conflict presentation. This avoids re-reading mutable worktree files
/// after they have been written.
/// Write a tracked entry into the working tree with its TYPE and MODE: a
/// symbolic link as a link (Unix), an executable as `0755`, anything else as
/// `0644`. Every merge write goes through here — the conflict path's merged
/// files, the D/F-moved entries and the checkout in
/// [`reset_workdir_tracked_only`] — because the write REPLACES the directory
/// entry (a hard-linked alias keeps the old content, as Git leaves it), which
/// also means the new file's mode has to be set explicitly rather than
/// inherited from whatever was there before.
/// A symbolic link, target bytes verbatim (never UTF-8 validated). Windows has
/// no symlinks here: the target text is left in a file, as `checkout` does.
/// `files_changed` for a finalized merge, counting a renamed file ONCE.
///
/// `--continue` compares the pre-merge tree with the index, where a rename
/// looks like a delete plus an add — so it reported 2 for the same merge the
/// preview and `--no-commit` reported as 1 (Codex R18). Git's diffstat renders
/// that pair as one `old => new` line, and detection here uses the same engine
/// and the same `merge.renames` / `merge.renameLimit` configuration the merge
/// itself used, so the two numbers agree by construction. Detection off, or a
/// merge with no renames, leaves the count exactly as it was.
async fn count_changes_following_renames(
    before: &HashMap<PathBuf, MergeTreeEntry>,
    after: &HashMap<PathBuf, MergeTreeEntry>,
) -> Result<usize, MergeError> {
    let raw = count_item_map_changes(before, after);
    // A rename can only collapse a pair, so unless the comparison shows BOTH a
    // removal and an addition there is nothing to detect.
    let removed = before.keys().any(|path| !after.contains_key(path));
    let added = after.keys().any(|path| !before.contains_key(path));
    if !removed || !added {
        return Ok(raw);
    }
    // This number is a REPORT. A merge that already started must never fail to
    // finalize because of it, so an unusable rename configuration falls back to
    // the plain count instead of failing the command — Git finalizes with
    // `git commit`, which never parses `merge.renames` at all. The earlier
    // guard covered `-s ours` only while the staged result equalled HEAD; a
    // user who moves a tracked file before `--continue` reintroduced the
    // failure (Codex R19 then R20).
    let Ok(config) = merge_rename_config().await else {
        return Ok(raw);
    };
    if !config.enabled {
        return Ok(raw);
    }
    let no_virtual_blobs = VirtualBlobs::new();
    let mut reader = MergeRenameReader::new();
    let detected =
        detect_side_renames_for_report(before, after, &config, &no_virtual_blobs, &mut reader);
    // Each pair was counted as a delete AND an add; Git counts it once.
    Ok(raw.saturating_sub(detected.matches.len()))
}

#[allow(clippy::too_many_arguments)]
async fn run_merge_continue(
    output: &OutputConfig,
    skip_hooks_for_continue: bool,
    message_override: Option<String>,
    cleanup: Option<String>,
    edit: bool,
    signing_policy_override: Option<crate::command::history_config::CommitSigningPolicy>,
    signoff_override: Option<bool>,
    show_stat_override: Option<bool>,
) -> Result<(MergeOutput, bool), MergeError> {
    refuse_ambiguous_common_merge_state()?;
    let held_autostash = preflight_held_autostash()?;
    let state = MergeState::load_required()?;
    let signing_policy = match signing_policy_override.or(state.signing_policy) {
        Some(policy) => policy,
        None => signing::resolve_signing_policy(false, false).await?,
    };
    let signoff = signoff_override.unwrap_or(state.signoff);
    let show_stat = match show_stat_override.or(state.show_stat) {
        Some(show) => show,
        None => {
            let mut fallback = MergeArgs::try_parse_from(["merge"])
                .map_err(|err| MergeError::InvalidOptions(err.to_string()))?;
            if !state.head_name.is_empty() && state.head_name != "HEAD" {
                apply_branch_merge_options(&mut fallback, &state.head_name).await?;
            }
            resolve_merge_show_stat(&fallback).await?
        }
    };
    ensure_no_unstaged_changes_for_continue()?;
    let skip_hooks = state.skip_hooks || skip_hooks_for_continue;
    let index =
        Index::load(path::index()).map_err(|error| MergeError::IndexLoad(error.to_string()))?;
    if has_unmerged_entries(&index) {
        return Err(MergeError::UnresolvedConflicts);
    }

    // rerere: the merge conflict is resolved — record its postimage so an
    // identical conflict is auto-resolved next time. A no-op unless
    // `rerere.enabled`. (`libra merge --continue` finalizes the merge here
    // without going through `commit`, so it needs its own hook.)
    if let Err(error) = crate::command::rerere::auto_update(state.rerere_autoupdate).await {
        tracing::warn!("rerere auto-update on merge --continue failed: {error}");
    }

    let orig_head = object_hash_from_state("orig_head", &state.orig_head)?;
    let target_values: Vec<&str> = if state.targets.is_empty() {
        vec![state.target.as_str()]
    } else {
        state.targets.iter().map(String::as_str).collect()
    };
    let targets: Vec<ObjectHash> = target_values
        .into_iter()
        .map(|target| object_hash_from_state("target", target))
        .collect::<Result<_, _>>()?;
    let original_commit: Commit =
        load_object(&orig_head).map_err(|error| MergeError::CurrentLoad {
            commit_id: orig_head.to_string(),
            detail: error.to_string(),
        })?;
    // Pass-through gitlinks were staged at stage 0 when the conflict was
    // written (ADR-MG-01), so the index already carries them into the result
    // tree; the pre-merge snapshot has to include them too, or an untouched
    // submodule would be counted as a changed file.
    let (mut original_items, original_gitlinks) = commit_tree_split(&original_commit)?;
    for (path, gitlink) in original_gitlinks {
        original_items.insert(
            path,
            MergeTreeEntry {
                hash: gitlink,
                mode: TreeItemMode::Commit,
            },
        );
    }
    let index_items = index_tree_items(&index)?;
    let files_changed = count_changes_following_renames(&original_items, &index_items).await?;
    let tree_id = create_tree_from_items_map(&index_items).map_err(MergeError::TreeCreate)?;
    // An explicit `-m`/`-F` given to `--continue` wins. Otherwise replay the
    // message resolved at merge start (including its source/cleanup result);
    // states written by older binaries carry no message and keep the plain
    // form. `--edit` may then replace either starting point.
    let initial_message = match message_override.or_else(|| state.message.clone()) {
        Some(existing) => existing,
        None => {
            let fallback_target = match resolve_merge_target(&state.target_ref).await {
                Ok(resolved) => resolved,
                Err(_) => MergeTarget {
                    kind: MergeTargetKind::Commit,
                    name: state.target.clone(),
                    literal: state.target_ref.clone(),
                    oid: targets.first().copied().unwrap_or(orig_head),
                    tag_message: None,
                },
            };
            let suppress = merge_should_suppress_destination(&state.head_name, None).await?;
            format_default_subject(
                &fallback_target.kind,
                &fallback_target.name,
                (!suppress).then_some(state.head_name.as_str()),
            )
        }
    };
    if let Some(raw) = cleanup.as_deref()
        && parse_cleanup_mode(raw).is_none()
    {
        return Err(MergeError::InvalidCleanup(raw.to_string()));
    }
    if !skip_hooks {
        run_pre_merge_commit_hook(output).await?;
        ensure_no_unstaged_changes_for_continue()?;
    }
    let message = run_merge_message_lifecycle(
        &initial_message,
        cleanup.as_deref(),
        edit,
        skip_hooks,
        output,
    )
    .await?;
    ensure_no_unstaged_changes_for_continue()?;
    let mut parent_ids = Vec::with_capacity(targets.len() + 1);
    parent_ids.push(orig_head);
    parent_ids.extend(targets.iter().copied());
    let merge_commit = build_merge_commit(
        tree_id,
        parent_ids.clone(),
        &message,
        signing_policy,
        signoff,
    )
    .await?;
    save_object(&merge_commit, &merge_commit.id)
        .map_err(|error| MergeError::CommitSave(error.to_string()))?;
    let (strategy, reflog_strategy, selected_strategy) = match state.strategy {
        Some(MergeStrategy::Ours) => ("ours", "ours", Some("ours")),
        Some(strategy) => ("three-way", strategy.name(), Some(strategy.name())),
        // Single-head states leave `targets` empty. An octopus invocation
        // records the reduced target set here even when every head but one was
        // redundant, so non-empty is the durable strategy discriminator.
        None if !state.targets.is_empty() => ("octopus", "octopus", Some("octopus")),
        None => ("three-way", "three-way", Some("ort")),
    };
    update_head_with_reflog(
        &state.head_name,
        merge_commit.id,
        &state.target_ref,
        reflog_strategy,
    )
    .await?;
    reset_index_and_workdir_to_tree(&tree_id).await?;
    MergeState::cleanup()?;
    remove_merge_message_file();
    // Merge concluded: re-apply the held autostash onto the finalized tree
    // (clean → dropped; conflict → promoted to the stash list with a notice).
    // The control's pre-mutation snapshot is what is consumed (W2 r6 #4).
    let autostash = match held_autostash {
        Some(snapshot) => resolve_pending_autostash_with(output, snapshot, false).await,
        None => None,
    };
    run_advisory_repo_hook(RepoHook::PostCommit, &[], None, output).await;

    let summary = PullMergeSummary {
        strategy: strategy.to_string(),
        selected_strategy: selected_strategy.map(str::to_string),
        old_commit: Some(orig_head.to_string()),
        commit: Some(merge_commit.id.to_string()),
        files_changed,
        up_to_date: false,
        parents: parent_ids.iter().map(ToString::to_string).collect(),
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: true,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash,
    };
    run_advisory_repo_hook(RepoHook::PostMerge, &["0".to_string()], None, output).await;
    Ok((summary, show_stat))
}

fn ensure_no_unstaged_changes_for_continue() -> Result<(), PullMergeError> {
    let unstaged = status::changes_to_be_staged()
        .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    if !unstaged.modified.is_empty() || !unstaged.deleted.is_empty() {
        return Err(PullMergeError::ContinueDirty);
    }
    Ok(())
}

/// Restore the pre-merge state recorded in `state`: HEAD back to `orig_head`
/// (reflog entry labelled with `policy`), index/worktree reset to the original
/// tree, and the merge state cleaned LAST — the crash-safe ordering shared by
/// `--abort` and `--restart` (a crash mid-way leaves a resumable/abortable
/// state, never a clean-looking tree with stale merge state).
async fn restore_pre_merge_state(
    state: &MergeState,
    policy: &str,
) -> Result<ObjectHash, MergeError> {
    let orig_head = object_hash_from_state("orig_head", &state.orig_head)?;
    update_head_with_reflog(&state.head_name, orig_head, &state.target_ref, policy).await?;
    let original_commit: Commit =
        load_object(&orig_head).map_err(|error| MergeError::CurrentLoad {
            commit_id: orig_head.to_string(),
            detail: error.to_string(),
        })?;
    reset_index_and_workdir_to_tree(&original_commit.tree_id).await?;
    // MG-04: a D/F conflict placed a file at `<path>~<branch>` — a path the
    // pre-merge tree never tracked, so the reset above leaves it behind. Every
    // recorded conflict path the restored index does not track is such a
    // moved file (a content conflict's path is tracked and was just restored).
    let restored =
        Index::load(path::index()).map_err(|error| MergeError::IndexLoad(error.to_string()))?;
    let workdir = util::working_dir();
    for conflicted in &state.conflicted_paths {
        let relative = PathBuf::from(conflicted);
        if restored
            .get(normalized_path_to_index_key(&relative)?.as_ref(), 0)
            .is_some()
        {
            continue;
        }
        let full = workdir.join(&relative);
        // `is_file()` FOLLOWS symlinks: a moved DANGLING link (or one pointing
        // at a directory) would be left behind, and the restored index does
        // not track it, so nothing else would ever remove it.
        if fs::symlink_metadata(&full).is_ok_and(|meta| !meta.is_dir()) {
            crate::utils::atomic_write::remove_file_allow_readonly(&full).map_err(|error| {
                MergeError::WorkdirReset(format!(
                    "failed to remove the moved conflict file {}: {error}",
                    relative.display()
                ))
            })?;
            prune_empty_parents(&workdir, &relative);
        }
    }
    MergeState::cleanup()?;
    remove_merge_message_file();
    Ok(orig_head)
}

/// `merge --restart` (Libra extension, porting Lore's `branch merge restart`):
/// abort the in-progress conflicted merge — restoring the pre-merge HEAD,
/// index, and working tree exactly like `--abort`, DISCARDING any conflict
/// resolution done so far — then immediately re-run the same merge against the
/// RECORDED target commit (`state.target`, not the ref name, which may have
/// moved since the original merge), regenerating fresh conflict markers and
/// merge state. The selected strategy and recovery-critical unrelated-history
/// permission are persisted and replayed. Other original options such as
/// `-m`/`--no-ff`/`--squash`/`--no-commit` are not persisted in [`MergeState`]
/// and are not replayed (documented limitation).
async fn run_merge_restart(output: &OutputConfig) -> Result<(MergeOutput, bool), MergeError> {
    refuse_ambiguous_common_merge_state()?;
    let _held_autostash = preflight_held_autostash()?;
    let state = MergeState::load_required()?;
    // A `--no-commit` merge also persists MergeState — with no conflicts.
    // Restarting it would silently discard the staged result and re-run with
    // default options (possibly fast-forwarding); refuse instead.
    if state.conflicted_paths.is_empty() {
        return Err(MergeError::RestartWithoutConflicts);
    }
    let show_stat = match state.show_stat {
        Some(persisted) => persisted,
        None => {
            let mut fallback = MergeArgs::try_parse_from(["merge"])
                .map_err(|err| MergeError::InvalidOptions(err.to_string()))?;
            if !state.head_name.is_empty() && state.head_name != "HEAD" {
                apply_branch_merge_options(&mut fallback, &state.head_name).await?;
            }
            resolve_merge_show_stat(&fallback).await?
        }
    };
    let target = state.target.clone();
    let target_ref = state.target_ref.clone();
    let persisted_strategy = state.strategy;
    let selected_strategy = persisted_strategy.unwrap_or(MergeStrategy::Ort);
    restore_pre_merge_state(&state, "restart").await?;
    // Deterministic replay: merge the recorded commit; keep the original ref
    // name as the upstream label so the merge message/state read naturally.
    // A held autostash survives the restart cycle: no NEW stash is taken
    // (autostash off) and the stale-sidecar recovery is skipped, so the
    // uniform finalize applies it on eventual clean completion or keeps
    // holding across a re-conflict.
    let options = PullMergeOptions {
        strategy: persisted_strategy,
        autostash: Some(false),
        preserve_held_autostash: true,
        allow_unrelated_histories: state.allow_unrelated_histories,
        skip_hooks: state.skip_hooks,
        signing_policy: state.signing_policy,
        signoff: state.signoff,
        show_stat: Some(show_stat),
        rerere_autoupdate: state.rerere_autoupdate,
        ..PullMergeOptions::default()
    };
    let summary = run_merge_for_pull_with_options(&target, &target_ref, output, options)
        .await
        .map(|summary| attach_selected_strategy(summary, selected_strategy.name()))?;
    Ok((summary, show_stat))
}

/// Refuse a control action on a COMMON-storage merge sidecar whose owner cannot
/// be established (§C.4.3) — same rule and same reasoning as revert's.
fn refuse_ambiguous_common_merge_state() -> Result<(), MergeError> {
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    if scope.is_linked() {
        return Ok(());
    }
    if !crate::command::maintenance::repository_had_linked_worktrees() {
        return Ok(());
    }
    let gitdir = util::request_worktree_gitdir().map_err(|error| {
        MergeError::StateLoad(format!(
            "cannot resolve this worktree's gitdir to check for ambiguous shared state: {error}"
        ))
    })?;
    let sidecar = gitdir.join("merge-state.json");
    if !sidecar.exists() {
        return Ok(());
    }
    // W2: a sidecar whose writer recorded main's scope is PROVEN main's and
    // stays operable; only an unmarked (old-binary) file keeps W1's guess.
    match crate::internal::sequencer::sidecar_recorded_owner(&sidecar) {
        Ok(Some(owner)) if owner.is_empty() => return Ok(()),
        Ok(_) => {}
        Err(error) => return Err(MergeError::StateLoad(error)),
    }
    Err(MergeError::StateLoad(format!(
        "a merge state file exists at '{}' in COMMON storage, and this repository has \
         linked-worktree history, so it cannot be proven to be the main worktree's — \
         continuing or aborting it would reset this worktree from another worktree's state. \
         Inspect it with `libra worktree doctor`; remove it manually once you have confirmed \
         it is stale.",
        sidecar.display()
    )))
}

async fn run_merge_abort(output: &OutputConfig) -> Result<MergeOutput, MergeError> {
    refuse_ambiguous_common_merge_state()?;
    let held_autostash = preflight_held_autostash()?;
    let state = MergeState::load_required()?;
    let orig_head = restore_pre_merge_state(&state, "abort").await?;
    // The held autostash re-applies onto the restored pre-merge tree (clean
    // by construction — it was taken on that very tree; the conflict fallback
    // still guards the path). The SNAPSHOT taken before the restore is what
    // is consumed (W2 r6 #4): a sidecar replaced in between is preserved by
    // the identity-checked cleanup, never adopted by this control.
    let autostash = match held_autostash {
        Some(snapshot) => resolve_pending_autostash_with(output, snapshot, false).await,
        None => None,
    };

    Ok(PullMergeSummary {
        strategy: "abort".to_string(),
        selected_strategy: None,
        old_commit: Some(orig_head.to_string()),
        commit: Some(orig_head.to_string()),
        files_changed: 0,
        up_to_date: false,
        parents: Vec::new(),
        conflicted_paths: Vec::new(),
        aborted: true,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash,
    })
}

/// Clear the in-progress merge state without touching the conflict checkout.
///
/// Git's `remove_merge_branch_state()` also makes a held `MERGE_AUTOSTASH`
/// visible in the ordinary stash list. Do the same before returning success:
/// the sidecar is the only reachability root for the held commit, and leaving
/// it invisible after `--quit` would make the next merge recover surprising
/// state. The promotion never re-applies the stash, so index stages and the
/// working tree remain byte-for-byte intact.
async fn run_merge_quit(output: &OutputConfig) -> Result<MergeOutput, MergeError> {
    refuse_ambiguous_common_merge_state()?;
    let held_autostash = preflight_held_autostash()?;
    MergeState::load_required()?;

    // Validate the held sidecar before removing merge state. A foreign or
    // malformed sidecar must remain recoverable in place rather than being
    // promoted into this worktree's stash list.
    let held_autostash = held_autostash
        .map(|snapshot| {
            verify_autostash_ownership(snapshot.recorded_owner.as_deref())
                .map_err(PullMergeError::Autostash)?;
            let oid =
                crate::internal::object_format::parse_repo_oid(&snapshot.sidecar.stash_commit)
                    .map_err(|error| {
                        PullMergeError::Autostash(format!(
                            "merge-autostash.json holds an invalid OID: {error}"
                        ))
                    })?;
            Ok::<_, PullMergeError>((snapshot, oid))
        })
        .transpose()?;

    MergeState::cleanup()?;
    remove_merge_message_file();
    let autostash = match held_autostash {
        Some((snapshot, oid)) => {
            store_pending_autostash(output, &snapshot, &oid, StoreAutostashReason::Quit).await
        }
        None => None,
    };

    Ok(PullMergeSummary {
        strategy: "quit".to_string(),
        selected_strategy: None,
        old_commit: None,
        commit: None,
        files_changed: 0,
        up_to_date: false,
        parents: Vec::new(),
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash,
    })
}

async fn resolve_remote_tracking_target(
    short_name: &str,
) -> Result<Option<MergeTarget>, PullMergeError> {
    let mut slash_idx = 0usize;
    while let Some(rel) = short_name[slash_idx..].find('/') {
        let split = slash_idx + rel;
        let remote = &short_name[..split];
        let branch_part = &short_name[split + 1..];
        if !remote.is_empty() && !branch_part.is_empty() {
            let full_ref = format!("refs/remotes/{short_name}");
            let found = match Branch::find_branch_result(&full_ref, Some(remote)).await {
                Ok(Some(branch)) => Some(branch),
                Ok(None) => Branch::find_branch_result(branch_part, Some(remote))
                    .await
                    .map_err(|error: BranchStoreError| {
                        PullMergeError::History(error.to_string())
                    })?,
                Err(error) => return Err(PullMergeError::History(error.to_string())),
            };
            if let Some(branch) = found {
                return Ok(Some(MergeTarget {
                    kind: MergeTargetKind::RemoteTracking {
                        remote: remote.to_string(),
                    },
                    name: short_name.to_string(),
                    literal: short_name.to_string(),
                    oid: branch.commit,
                    tag_message: None,
                }));
            }
        }
        slash_idx = split + 1;
    }
    Ok(None)
}

async fn resolve_tag_target(tag_name: &str) -> Result<Option<MergeTarget>, PullMergeError> {
    let tag_ref = crate::internal::tag::find_tag_ref(tag_name)
        .await
        .map_err(|error| PullMergeError::ObjectLoad {
            object_id: format!("tag '{tag_name}'"),
            detail: error.to_string(),
        })?;
    let Some(tag_ref) = tag_ref else {
        return Ok(None);
    };
    let raw_oid_str = tag_ref.target.ok_or_else(|| PullMergeError::ObjectLoad {
        object_id: format!("tag '{tag_name}'"),
        detail: "tag reference is missing target object id".to_string(),
    })?;
    let raw_oid =
        crate::internal::object_format::parse_repo_oid(&raw_oid_str).map_err(|error| {
            PullMergeError::ObjectLoad {
                object_id: format!("tag '{tag_name}' ({raw_oid_str})"),
                detail: error.to_string(),
            }
        })?;
    let peeled = crate::command::merge_message::peel_to_commit_with_tag_message(raw_oid).map_err(
        |error| match error {
            crate::command::merge_message::PeelTagError::Storage(detail) => {
                PullMergeError::ObjectLoad {
                    object_id: format!("tag '{tag_name}' ({raw_oid})"),
                    detail,
                }
            }
            crate::command::merge_message::PeelTagError::ObjectLoad { oid, detail } => {
                PullMergeError::ObjectLoad {
                    object_id: format!("tag '{tag_name}' ({oid})"),
                    detail,
                }
            }
            crate::command::merge_message::PeelTagError::NonCommitTarget { .. } => {
                PullMergeError::InvalidTarget(tag_name.to_string())
            }
            crate::command::merge_message::PeelTagError::DepthLimitExceeded { .. } => {
                PullMergeError::ObjectLoad {
                    object_id: format!("tag '{tag_name}' ({raw_oid})"),
                    detail: "annotated tag nesting exceeded depth limit".to_string(),
                }
            }
        },
    )?;
    Ok(Some(MergeTarget {
        kind: MergeTargetKind::Tag,
        name: tag_name.to_string(),
        literal: tag_name.to_string(),
        oid: peeled.commit_oid,
        tag_message: peeled.tag_message,
    }))
}

async fn resolve_merge_target(target_ref: &str) -> Result<MergeTarget, PullMergeError> {
    if target_ref == crate::internal::pseudo_ref::PseudoRef::FetchHead.name() {
        let resolved = crate::internal::pseudo_ref::WorktreePseudoRefs::for_request()
            .resolve_fetch_head_all_mergeable()
            .map_err(PullMergeError::History)?;
        let Some(entry) = resolved.into_iter().next() else {
            return Err(PullMergeError::InvalidTarget(target_ref.to_string()));
        };
        let commit_id = get_target_commit(&entry.oid)
            .await
            .map_err(|_| PullMergeError::InvalidTarget(target_ref.to_string()))?;
        return Ok(MergeTarget {
            kind: MergeTargetKind::Commit,
            name: commit_id.to_string(),
            literal: target_ref.to_string(),
            oid: commit_id,
            tag_message: None,
        });
    }

    if let Some(branch_name) = target_ref.strip_prefix("refs/heads/")
        && let Some(branch) = Branch::find_branch_result(branch_name, None)
            .await
            .map_err(|error: BranchStoreError| PullMergeError::History(error.to_string()))?
    {
        return Ok(MergeTarget {
            kind: MergeTargetKind::Branch,
            name: branch_name.to_string(),
            literal: branch_name.to_string(),
            oid: branch.commit,
            tag_message: None,
        });
    }

    if let Some(tag_name) = target_ref.strip_prefix("refs/tags/")
        && let Some(target) = resolve_tag_target(tag_name).await?
    {
        return Ok(target);
    }

    if let Some(remote_rest) = target_ref.strip_prefix("refs/remotes/")
        && let Some(target) = resolve_remote_tracking_target(remote_rest).await?
    {
        return Ok(target);
    }

    // DWIM short-name classification (ADR-I974-01 / AC24):
    // branch-first (`refs/heads/<name>`) -> `refs/tags/<name>` -> `refs/remotes/<name>` -> raw ref/OID.
    if !target_ref.starts_with("refs/") {
        if let Some(branch) = Branch::find_branch_result(target_ref, None)
            .await
            .map_err(|error: BranchStoreError| PullMergeError::History(error.to_string()))?
        {
            return Ok(MergeTarget {
                kind: MergeTargetKind::Branch,
                name: target_ref.to_string(),
                literal: target_ref.to_string(),
                oid: branch.commit,
                tag_message: None,
            });
        }

        if let Some(target) = resolve_tag_target(target_ref).await? {
            return Ok(target);
        }

        if target_ref.contains('/')
            && let Some(target) = resolve_remote_tracking_target(target_ref).await?
        {
            return Ok(target);
        }
    }

    let commit_id = get_target_commit(target_ref)
        .await
        .map_err(|_| PullMergeError::InvalidTarget(target_ref.to_string()))?;
    Ok(MergeTarget {
        kind: MergeTargetKind::Commit,
        name: commit_id.to_string(),
        literal: target_ref.to_string(),
        oid: commit_id,
        tag_message: None,
    })
}

/// EVERY merge base of `lhs` and `rhs`, in the ascending-hex order
/// `merge_base::merge_bases` guarantees — which is also the order the recursive
/// virtual ancestor folds them in ([`virtual_base_fold_order`]).
///
/// Empty when the two share no history. More than one means a criss-cross
/// history, which MG-02 resolves by folding them rather than by picking one.
///
/// `will_fold` is whether several bases would actually be FOLDED; when it is
/// set the width ceiling is enforced here, on the bare ids, before a single base
/// commit or tree is loaded — the ceiling exists to bound work, so it has to
/// fire before the work starts. Callers pass [`merge_options_will_fold`]:
/// `-s ours` never folds, and a diverged `--ff-only` merge is refused as
/// non-fast-forward before any fold could start — neither may be refused for
/// width instead.
fn merge_base_commits(
    lhs: &Commit,
    rhs: &Commit,
    will_fold: bool,
) -> Result<Vec<Commit>, PullMergeError> {
    let base_ids = merge_base::merge_bases(&lhs.id, &rhs.id).map_err(|error| {
        PullMergeError::History(format!("failed to compute merge base: {error}"))
    })?;
    if will_fold {
        ensure_virtual_ancestor_width(base_ids.len())?;
    }
    base_ids
        .into_iter()
        .map(|base_id| {
            load_object::<Commit>(&base_id).map_err(|error| PullMergeError::ObjectLoad {
                object_id: base_id.to_string(),
                detail: format!("failed to load merge base: {error}"),
            })
        })
        .collect()
}

/// Resolve the base set exactly once for the selected backend. `resolve`
/// deliberately takes the first deterministic base from the object-id-sorted
/// set and never builds a recursive virtual ancestor; ort/recursive retain the
/// complete set. The same helper feeds preflight and execution so their graph
/// shape cannot diverge.
fn merge_base_commits_for_strategy(
    lhs: &Commit,
    rhs: &Commit,
    options: &PullMergeOptions,
) -> Result<Vec<Commit>, PullMergeError> {
    let bases = merge_base_commits(lhs, rhs, merge_options_will_fold(options))?;
    Ok(select_strategy_bases(bases, options.strategy))
}

fn select_strategy_bases<T>(mut bases: Vec<T>, strategy: Option<MergeStrategy>) -> Vec<T> {
    if strategy == Some(MergeStrategy::Resolve) {
        bases.truncate(1);
    }
    bases
}

async fn apply_fast_forward_merge(
    target_commit: Commit,
    target_branch_name: &str,
    from_pull: bool,
    output: &OutputConfig,
) -> Result<(), PullMergeError> {
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
    let (old_oid_opt, current_head_state) = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
            let old_oid_opt = Head::current_commit_result_with_store(&*store)
                .await
                .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
            let current_head_state = Head::current_result_with_store(&*store)
                .await
                .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
            (old_oid_opt, current_head_state)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let old_oid_opt = Head::current_commit_result_with_conn(&db)
                .await
                .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
            let current_head_state = Head::current_result_with_conn(&db)
                .await
                .map_err(|e| PullMergeError::HeadResolve(e.to_string()))?;
            (old_oid_opt, current_head_state)
        }
    };

    if old_oid_opt.is_some() {
        ensure_no_staged_changes_before_merge(None)
            .await
            .map_err(|error| match error {
                PullMergeError::DirtyStaged { .. } => {
                    PullMergeError::FastForwardRefusal(error.to_string())
                }
                other => other,
            })?;
    }
    let (target_items, target_gitlinks) = commit_tree_split(&target_commit)?;
    let current_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let mut target_all = target_items.clone();
    for (path, hash) in &target_gitlinks {
        target_all.insert(
            path.clone(),
            MergeTreeEntry {
                hash: *hash,
                mode: TreeItemMode::Commit,
            },
        );
    }

    // `DEFER-PL-09`: on an unborn branch (`old_oid_opt.is_none()`), Git allows
    // a fast-forward merge / pull when staged entries do not collide with the
    // incoming tree, preserving those staged entries in the resulting index.
    let unborn_staged_entries = if old_oid_opt.is_none() {
        let mut staged = Vec::new();
        for entry in current_index.tracked_entries(0) {
            let entry_path = PathBuf::from(&entry.name);
            let mut collides = false;
            if let Some(target_entry) = target_all.get(&entry_path) {
                let target_mode = tree_item_mode_to_index_mode(target_entry.mode)?;
                if entry.hash != target_entry.hash || entry.mode != target_mode {
                    collides = true;
                }
            } else {
                for target_path in target_all.keys() {
                    if target_path.starts_with(&entry_path) || entry_path.starts_with(target_path) {
                        collides = true;
                        break;
                    }
                }
            }
            if collides {
                return Err(PullMergeError::FastForwardRefusal(format!(
                    "Your local changes to the following files would be overwritten by merge:\n\t{}\nPlease commit your changes or stash them before you merge.",
                    entry.name
                )));
            }
            staged.push(clone_index_entry(entry));
        }
        staged
    } else {
        Vec::new()
    };

    let removals: Vec<PathBuf> = if old_oid_opt.is_none() {
        Vec::new()
    } else {
        current_index
            .tracked_files()
            .into_iter()
            .filter(|path| !target_all.contains_key(path))
            .collect()
    };
    ensure_no_overlapping_unstaged(&current_index, &target_all, &removals, &[], None).map_err(
        |error| match error {
            PullMergeError::DirtyOverlap { .. } => {
                PullMergeError::FastForwardRefusal(error.to_string())
            }
            other => other,
        },
    )?;
    let current_gitlinks: GitlinkEntries = current_index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.mode & 0o170000 == 0o160000)
        .map(|entry| (PathBuf::from(&entry.name), entry.hash))
        .collect();
    let gitlinks_changed = current_gitlinks != target_gitlinks;
    let has_unrelated_dirty = {
        let unstaged = status::changes_to_be_staged()
            .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
        !unstaged.modified.is_empty() || !unstaged.deleted.is_empty()
    };
    let paths_to_write: Vec<PathBuf> = target_items.keys().cloned().collect();
    // A fast-forward materializes the target tree, gitlinks included: a plain
    // file sitting exactly at a submodule path would be replaced by `restore`'s
    // directory placeholder, so it has to be refused here, before HEAD moves.
    let gitlink_paths: Vec<PathBuf> = target_gitlinks.keys().cloned().collect();
    ensure_no_untracked_conflicts(&current_index, &paths_to_write, &gitlink_paths).map_err(
        |error| match error {
            PullMergeError::UntrackedOverwrite { .. }
            | PullMergeError::UntrackedDirectoryOverwrite { .. } => {
                PullMergeError::FastForwardRefusal(error.to_string())
            }
            other => other,
        },
    )?;

    let action = if old_oid_opt.is_none() {
        ReflogAction::InitialPull
    } else if from_pull {
        ReflogAction::Pull
    } else {
        ReflogAction::Merge {
            branch: target_branch_name.to_string(),
            policy: "fast-forward".to_string(),
        }
    };
    let context = ReflogContext {
        // If there was no previous commit, this is an initial commit merge (e.g., on an empty branch).
        // Use the zero-hash in that case.
        old_oid: old_oid_opt.map_or(
            ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
            |id| id.to_string(),
        ),
        new_oid: target_commit.id.to_string(),
        action,
    };

    // The restore below deliberately runs AFTER the pointers move, so anything
    // it would refuse has to be caught here — otherwise the branch ends up
    // ahead of the index and working tree. Most visibly: a materialized
    // submodule directory the target tree no longer declares (ADR-MG-01).
    restore::preflight_worktree_restore_to_commit(&target_commit.id)
        .await
        .map_err(|error| PullMergeError::Restore(error.to_string()))?;

    match backend {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?;
            let wt_id = crate::utils::util::current_worktree_id();
            let head_log = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*cfg_store,
                &context,
                "HEAD",
            )
            .await
            .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?;
            let (key, reflogs) = match &current_head_state {
                Head::Branch(branch_name) => {
                    let branch_log =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*cfg_store,
                            &context,
                            &format!("refs/heads/{branch_name}"),
                        )
                        .await
                        .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?;
                    (
                        RefKey::LocalBranch {
                            name: branch_name.clone(),
                        },
                        vec![head_log, branch_log],
                    )
                }
                Head::Detached(_) => (RefKey::LocalHead { worktree_id: wt_id }, vec![head_log]),
            };
            let existing = git_store
                .get_ref(&key)
                .await
                .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?;
            let new_target = RefTarget::Direct(target_commit.id.to_string());
            match git_store
                .update_ref_cas(&key, existing.as_ref(), Some(&new_target), &reflogs)
                .await
                .map_err(|e| PullMergeError::HeadUpdate(e.to_string()))?
            {
                RefCasOutcome::Applied { .. } => {}
                RefCasOutcome::CasConflict { .. } => {
                    return Err(PullMergeError::HeadUpdate(
                        "concurrent modification while updating HEAD during fast-forward merge"
                            .to_string(),
                    ));
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            // Use `with_reflog`. A merge operation should log for the branch.
            if let Err(e) = with_reflog(
                context,
                move |txn: &sea_orm::DatabaseTransaction| {
                    Box::pin(async move {
                        match &current_head_state {
                            Head::Branch(branch_name) => {
                                Branch::update_branch_with_conn(
                                    txn,
                                    branch_name,
                                    &target_commit.id.to_string(),
                                    None,
                                )
                                .await?;
                            }
                            Head::Detached(_) => {
                                // Merging into a detached HEAD is unusual but possible. We just move HEAD.
                                Head::update_result_with_conn(
                                    txn,
                                    Head::Detached(target_commit.id),
                                    None,
                                )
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
            {
                return Err(PullMergeError::HeadUpdate(e.to_string()));
            }
        }
    }

    // Only restore the working directory *after* the pointers have been updated.
    // When HEAD was unborn and carried non-overlapping staged entries
    // (`DEFER-PL-09`), materialize the incoming tree without removing staged
    // files and merge the preserved staged entries into the resulting index.
    if old_oid_opt.is_none() && !unborn_staged_entries.is_empty() {
        let target_tree: Tree =
            load_object(&target_commit.tree_id).map_err(|error| PullMergeError::TreeLoad {
                tree_id: target_commit.tree_id.to_string(),
                detail: error.to_string(),
            })?;
        let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
            .await
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        let mut rebuilt_index = Index::new();
        reset::rebuild_index_from_tree_with_sparse(
            &target_tree,
            &mut rebuilt_index,
            "",
            sparse_rules.as_ref(),
        )
        .map_err(PullMergeError::TreeCreate)?;
        if sparse_rules.is_none() {
            crate::utils::index_ext::preserve_skip_worktree_from(
                &current_index,
                &mut rebuilt_index,
            );
        }
        prefetch_missing_materialized_blobs_for_merge(&rebuilt_index).await?;
        let empty_index = Index::new();
        if sparse_rules.is_some() {
            let mut materialized_new = Index::new();
            for entry in rebuilt_index.tracked_entries(0) {
                if !entry.flags.skip_worktree {
                    materialized_new.add(clone_index_entry(entry));
                }
            }
            reset_workdir_tracked_only(&empty_index, &materialized_new).await?;
        } else {
            reset_workdir_tracked_only(&empty_index, &rebuilt_index).await?;
        }
        let mut merged_index = Index::new();
        for entry in rebuilt_index.tracked_entries(0) {
            if let Some(existing) = current_index.get(&entry.name, 0)
                && existing.hash == entry.hash
                && existing.mode == entry.mode
                && existing.flags.skip_worktree == entry.flags.skip_worktree
            {
                merged_index.add(clone_index_entry(existing));
            } else {
                merged_index.add(clone_index_entry(entry));
            }
        }
        for staged_entry in unborn_staged_entries {
            if merged_index.get(&staged_entry.name, 0).is_none() {
                merged_index.add(staged_entry);
            }
        }
        crate::utils::index_tx::publish(&merged_index, &path::index())
            .map_err(|error| PullMergeError::IndexSave(error.to_string()))?;
        return Ok(());
    }
    // When HEAD was already born and no submodule pointer changed (or when the
    // worktree carries unrelated dirty edits that must survive the fast-forward),
    // update only changed/removed paths so unrelated local edits and unchanged
    // mtimes are preserved. Otherwise use `restore` (which also manages empty
    // submodule directory placeholders and unborn-branch checkouts).
    if old_oid_opt.is_some() && (!gitlinks_changed || has_unrelated_dirty) {
        reset_index_and_workdir_to_tree(&target_commit.tree_id).await?;
        return Ok(());
    }
    // Suppress restore's own `Updated <n> path(s) from HEAD` stdout report so
    // fast-forward `merge` and `pull` match Git's clean stdout contract (PL-12).
    let mut restore_output = output.child_output_config();
    restore_output.quiet = true;
    restore::execute_safe(
        RestoreArgs {
            overlay: false,
            no_overlay: false,
            ours: false,
            theirs: false,
            ignore_unmerged: false,
            merge: false,
            conflict: None,
            worktree: true,
            staged: true,
            source: None, // `restore` without source defaults to HEAD, which is now correct.
            pathspec: vec![util::working_dir_string()],
            pathspec_from_file: None,
            pathspec_file_nul: false,
            no_progress: false,
        },
        &restore_output,
    )
    .await
    .map_err(|error| PullMergeError::Restore(error.to_string()))?;
    Ok(())
}

fn count_changed_files(
    current_commit: Option<&Commit>,
    target_commit: &Commit,
) -> Result<usize, PullMergeError> {
    let target_items = commit_tree_items(target_commit)?;
    let current_items = match current_commit {
        Some(commit) => commit_tree_items(commit)?,
        None => HashMap::new(),
    };

    let mut paths: HashSet<PathBuf> = current_items.keys().cloned().collect();
    paths.extend(target_items.keys().cloned());

    Ok(paths
        .into_iter()
        .filter(|path| current_items.get(path) != target_items.get(path))
        .count())
}

/// The gitlink (`160000`) entries of one three-way merge input, keyed by
/// worktree-relative path.
///
/// Submodule content is never merged (ADR-MG-01), so gitlinks are held here
/// instead of in the mergeable entry maps. Keeping them addressable — rather
/// than dropping them during tree flattening, as `merge` and `rebase` used to —
/// is what lets [`ensure_gitlinks_not_arbitrated`] tell "the merge has to make
/// a decision about this submodule" (refused) from "all three sides already
/// agree" (carried through untouched).
pub(crate) type GitlinkEntries = BTreeMap<PathBuf, ObjectHash>;

/// A three-way merge was refused because it would have had to arbitrate a
/// gitlink. Produced by [`ensure_gitlinks_not_arbitrated`] and rendered into
/// each consumer's own error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitlinkNotSupported {
    /// The operation the user asked for: `merge`, `rebase`, `cherry-pick`.
    pub(crate) operation: &'static str,
    /// The gitlink path that would need a merge decision.
    pub(crate) path: PathBuf,
}

impl std::fmt::Display for GitlinkNotSupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} would have to merge the submodule (gitlink) entry '{}': Libra does not support submodules",
            self.operation,
            display_repo_path(&self.path)
        )
    }
}

/// Split a flattened tree listing into its mergeable entries and its gitlinks.
///
/// The mergeable half keeps exactly the entries the three-way engine used to
/// see (blobs, executables, symlinks); the gitlink half replaces the silent
/// `filter_map` drop that made a submodule vanish from the merge result.
pub(crate) fn split_gitlink_entries(
    items: Vec<(PathBuf, ObjectHash, TreeItemMode)>,
) -> (HashMap<PathBuf, MergeTreeEntry>, GitlinkEntries) {
    let mut mergeable = HashMap::new();
    let mut gitlinks = GitlinkEntries::new();
    for (path, hash, mode) in items {
        if mode == TreeItemMode::Commit {
            gitlinks.insert(path, hash);
        } else {
            mergeable.insert(path, MergeTreeEntry { hash, mode });
        }
    }
    (mergeable, gitlinks)
}

/// Fail-closed gitlink guard shared by every three-way consumer — `merge`,
/// `rebase` and `cherry-pick` (ADR-MG-01, single source of truth per GC-02).
///
/// Libra is a monorepo client and never merges submodule content. The two
/// tiers are:
///
/// 1. a gitlink the merge would have to *arbitrate* — any side whose object id
///    differs from the base, including a side that added or removed it — is
///    refused, and the caller must surface the refusal before touching the
///    index or the working tree; and
/// 2. a gitlink all three sides already agree on is returned as pass-through,
///    so the caller can carry the entry into the merge result byte-for-byte
///    without ever making a decision about it.
///
/// Returns the pass-through set on success, or the first arbitrated path
/// (scanned in sorted order, so the reported path is deterministic).
pub(crate) fn ensure_gitlinks_not_arbitrated(
    operation: &'static str,
    base: &GitlinkEntries,
    ours: &GitlinkEntries,
    theirs: &GitlinkEntries,
) -> Result<GitlinkEntries, GitlinkNotSupported> {
    let mut paths: BTreeSet<&PathBuf> = base.keys().collect();
    paths.extend(ours.keys());
    paths.extend(theirs.keys());

    let mut passthrough = GitlinkEntries::new();
    for path in paths {
        match (base.get(path), ours.get(path), theirs.get(path)) {
            (Some(base_oid), Some(our_oid), Some(their_oid))
                if base_oid == our_oid && base_oid == their_oid =>
            {
                passthrough.insert(path.clone(), *base_oid);
            }
            _ => {
                return Err(GitlinkNotSupported {
                    operation,
                    path: path.clone(),
                });
            }
        }
    }
    Ok(passthrough)
}

/// Conservative pre-mutation gitlink gate for MULTI-STEP replays (`rebase`,
/// `cherry-pick`).
///
/// A per-step [`ensure_gitlinks_not_arbitrated`] cannot run before the sequence
/// starts: each step's "ours" side only exists once the previous step has been
/// applied, so by the time step N would be refused the sequence has already
/// moved HEAD, written its state sidecar, and possibly created commits. This
/// gate asks a stronger question up front instead — every input tree of the
/// WHOLE sequence must record the same object id for a given gitlink path —
/// which is the only shape in which no individual step can end up arbitrating
/// one (ADR-MG-01).
///
/// Deliberately conservative: a sequence whose inputs disagree is refused
/// before the first write even in the rare shape where every individual step
/// would have turned out fine. Refusing up front beats stopping half-applied.
pub(crate) fn ensure_gitlinks_uniform_across_inputs(
    operation: &'static str,
    inputs: &[GitlinkEntries],
) -> Result<(), GitlinkNotSupported> {
    let mut paths: BTreeSet<&PathBuf> = BTreeSet::new();
    for input in inputs {
        paths.extend(input.keys());
    }
    for path in paths {
        let mut pointers = inputs.iter().map(|input| input.get(path));
        let first = pointers.next().unwrap_or(None);
        if first.is_none() || !pointers.all(|pointer| pointer == first) {
            return Err(GitlinkNotSupported {
                operation,
                path: path.clone(),
            });
        }
    }
    Ok(())
}

/// The gitlink entries of `commit`'s tree.
pub(crate) fn commit_gitlink_entries(commit: &Commit) -> Result<GitlinkEntries, PullMergeError> {
    // Through the FALLIBLE flattener: a missing or corrupt nested tree must
    // come back as an error, not as `TreeExt::load`'s panic (MG-04 R6).
    let tree: Tree = load_object(&commit.tree_id).map_err(|error| PullMergeError::TreeLoad {
        tree_id: commit.tree_id.to_string(),
        detail: error.to_string(),
    })?;
    Ok(split_gitlink_entries(flat_items_with_empty_dirs(&tree)?).1)
}

/// Collect the gitlink entries of a commit's tree without flattening the
/// mergeable half — used by consumers that take one side from the index rather
/// than from a tree (`cherry-pick`).
pub(crate) fn tree_gitlink_entries(tree: &Tree) -> std::io::Result<GitlinkEntries> {
    Ok(tree
        .get_plain_items_with_mode()?
        .into_iter()
        .filter(|(_, _, mode)| *mode == TreeItemMode::Commit)
        .map(|(path, hash, _)| (path, hash))
        .collect())
}

/// Gitlink entries recorded at stage 0 of an index — the "ours" side for
/// consumers that apply onto the index (`cherry-pick`).
pub(crate) fn index_gitlink_entries(index: &Index) -> GitlinkEntries {
    let mut gitlinks = GitlinkEntries::new();
    for path in index.tracked_files() {
        let Ok(key) = normalized_path_to_index_key(&path) else {
            continue;
        };
        if let Some(entry) = index.get(key.as_ref(), 0)
            && entry.mode & 0o170000 == 0o160000
        {
            gitlinks.insert(path.clone(), entry.hash);
        }
    }
    gitlinks
}

/// Flatten a commit tree into the mergeable entries plus the gitlinks it
/// carries (see [`split_gitlink_entries`]).
fn commit_tree_split(
    commit: &Commit,
) -> Result<(HashMap<PathBuf, MergeTreeEntry>, GitlinkEntries), PullMergeError> {
    let tree: Tree = load_object(&commit.tree_id).map_err(|error| PullMergeError::TreeLoad {
        tree_id: commit.tree_id.to_string(),
        detail: error.to_string(),
    })?;
    Ok(split_gitlink_entries(
        tree.get_plain_items_with_mode()
            .map_err(|error| PullMergeError::TreeLoad {
                tree_id: commit.tree_id.to_string(),
                detail: error.to_string(),
            })?,
    ))
}

fn commit_tree_items(commit: &Commit) -> Result<HashMap<PathBuf, MergeTreeEntry>, PullMergeError> {
    commit_tree_split(commit).map(|(items, _)| items)
}

/// The flat merge engine's view of a commit's tree: every leaf, plus every
/// EMPTY subtree as a `TreeItemMode::Tree` entry (MG-04). Git's traversal sees
/// such a directory (`dirmask`), and it counts as "in the way" of a file at the
/// same path — verified against `git merge` with a crafted empty `foo/bar`
/// tree: `foo` still moves to `foo~HEAD`. The shared flattener drops empty
/// subtrees, which is why the two engines disagreed. The entries exist for the
/// D/F decision only: [`merge_tree_items`] strips them from its result (the
/// flat path never rebuilds empty trees — registered in MG-03). Reads mirror
/// the shared flattener (`Tree::load` for nested trees).
/// Flatten a commit's tree to `path -> blob id` (trees only; no blob reads).
fn flat_merge_blob_map(
    commit: &git_internal::internal::object::commit::Commit,
) -> Result<std::collections::BTreeMap<String, git_internal::hash::ObjectHash>, PullMergeError> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    fn walk(
        tree_id: git_internal::hash::ObjectHash,
        prefix: &str,
        out: &mut std::collections::BTreeMap<String, git_internal::hash::ObjectHash>,
    ) -> Result<(), PullMergeError> {
        let tree: Tree = load_object(&tree_id).map_err(|error| PullMergeError::TreeLoad {
            tree_id: tree_id.to_string(),
            detail: error.to_string(),
        })?;
        for item in &tree.tree_items {
            let path = format!("{prefix}{}", item.name);
            if matches!(item.mode, TreeItemMode::Tree) {
                walk(item.id, &format!("{path}/"), out)?;
            } else if matches!(
                item.mode,
                TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link
            ) {
                out.insert(path, item.id);
            }
        }
        Ok(())
    }

    let mut out = std::collections::BTreeMap::new();
    walk(commit.tree_id, "", &mut out)?;
    Ok(out)
}

/// Compare two flattened maps.
fn merge_map_changes<'a>(
    base: &'a std::collections::BTreeMap<String, git_internal::hash::ObjectHash>,
    side: &'a std::collections::BTreeMap<String, git_internal::hash::ObjectHash>,
) -> Vec<(
    &'a str,
    Option<&'a git_internal::hash::ObjectHash>,
    Option<&'a git_internal::hash::ObjectHash>,
)> {
    let mut paths: Vec<&str> = base.keys().map(String::as_str).collect();
    paths.extend(side.keys().map(String::as_str));
    paths.sort_unstable();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let before = base.get(path);
            let after = side.get(path);
            if before == after {
                None
            } else {
                Some((path, before, after))
            }
        })
        .collect()
}

/// Collect the minimal set of missing blobs a non-sparse partial-clone merge
/// actually requires (`GAW-08` / `TC-0733`), avoiding fetches of blobs whose
/// paths were untouched by the incoming branch (`base == theirs`) or unrelated
/// to the merge.
fn collect_minimal_partial_merge_missing(
    base_commits: &[git_internal::internal::object::commit::Commit],
    base_map: &std::collections::BTreeMap<String, ObjectHash>,
    our_map: &std::collections::BTreeMap<String, ObjectHash>,
    their_map: &std::collections::BTreeMap<String, ObjectHash>,
    storage: &crate::utils::client_storage::ClientStorage,
) -> Result<Vec<ObjectHash>, PullMergeError> {
    let mut needed = std::collections::BTreeSet::new();

    if base_commits.len() > 1 {
        // Multi-base recursive fold: collect blobs from all bases plus any path
        // that differs across ours/theirs/first base.
        for base_commit in base_commits {
            let map = flat_merge_blob_map(base_commit)?;
            for (path, oid) in &map {
                if our_map.get(path) != Some(oid) || their_map.get(path) != Some(oid) {
                    needed.insert(*oid);
                }
            }
        }
        for (path, oid) in their_map {
            if our_map.get(path) != Some(oid) {
                needed.insert(*oid);
                if let Some(our_oid) = our_map.get(path) {
                    needed.insert(*our_oid);
                }
            }
        }
    } else if base_commits.is_empty() {
        // Unrelated histories: need every blob from theirs (and conflicting ours)
        // that differs from ours.
        for (path, their_oid) in their_map {
            if our_map.get(path) != Some(their_oid) {
                needed.insert(*their_oid);
                if let Some(our_oid) = our_map.get(path) {
                    needed.insert(*our_oid);
                }
            }
        }
    } else {
        let mut ours_deleted_theirs_modified = false;
        let mut theirs_deleted_ours_modified = false;

        for (path, their_oid) in their_map {
            let base_oid = base_map.get(path);
            let our_oid = our_map.get(path);
            if base_oid == Some(their_oid) || our_oid == Some(their_oid) {
                continue;
            }
            needed.insert(*their_oid);
            if let Some(base_oid) = base_oid {
                needed.insert(*base_oid);
                if our_oid.is_none() {
                    ours_deleted_theirs_modified = true;
                }
            }
            if let Some(our_oid) = our_oid {
                needed.insert(*our_oid);
            }
        }

        for (path, base_oid) in base_map {
            if !their_map.contains_key(path)
                && let Some(our_oid) = our_map.get(path)
                && our_oid != base_oid
            {
                needed.insert(*base_oid);
                needed.insert(*our_oid);
                theirs_deleted_ours_modified = true;
            }
        }

        if ours_deleted_theirs_modified {
            for (path, our_oid) in our_map {
                if !base_map.contains_key(path) {
                    needed.insert(*our_oid);
                }
            }
        }
        if theirs_deleted_ours_modified {
            for (path, their_oid) in their_map {
                if !base_map.contains_key(path) {
                    needed.insert(*their_oid);
                }
            }
        }
    }

    Ok(needed
        .into_iter()
        .filter(|oid| storage.get_object_type(oid).is_err())
        .collect())
}

async fn resolve_sparse_merge_preflight_config_with<FPartial, FutPartial, FSparse, FutSparse>(
    read_partial: FPartial,
    read_sparse: FSparse,
) -> Result<(Option<String>, bool), PullMergeError>
where
    FPartial: FnOnce() -> FutPartial,
    FutPartial: std::future::Future<Output = anyhow::Result<Option<crate::internal::config::ConfigKvEntry>>>,
    FSparse: FnOnce() -> FutSparse,
    FutSparse: std::future::Future<Output = anyhow::Result<Option<String>>>,
{
    let partial_remote = match read_partial().await.map_err(|error| {
        PullMergeError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
            key: "extensions.partialClone".to_string(),
            detail: format!("{error:#}"),
        })
    })? {
        Some(entry) if entry.is_valueless() => {
            return Err(PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Invalid {
                    key: "extensions.partialClone".to_string(),
                    value: String::new(),
                    expected: "a remote name",
                },
            ));
        }
        Some(entry) => Some(entry.value),
        None => None,
    };
    let sparse = match read_sparse().await.map_err(|error| {
        PullMergeError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
            key: "core.sparseCheckout".to_string(),
            detail: format!("{error:#}"),
        })
    })? {
        Some(value) => crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
            PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Invalid {
                    key: "core.sparseCheckout".to_string(),
                    value,
                    expected: "a boolean",
                },
            )
        })?,
        None => false,
    };
    Ok((partial_remote, sparse))
}

/// Collect the minimal set of missing blobs a sparse partial-clone merge
/// actually requires (`CFP-17` / `TC-0734` / `TC-0735`), avoiding fetches of
/// untouched out-of-cone blobs (`base == ours == theirs`) while fetching every
/// blob required for rename / directory-rename detection, 3-way content merges,
/// and in-cone working-tree updates in one batch.
fn collect_minimal_sparse_merge_missing(
    base_commits: &[git_internal::internal::object::commit::Commit],
    base_map: &std::collections::BTreeMap<String, ObjectHash>,
    our_map: &std::collections::BTreeMap<String, ObjectHash>,
    their_map: &std::collections::BTreeMap<String, ObjectHash>,
    sparse_rules: Option<&crate::internal::sparse_checkout::SparseCheckoutRules>,
    storage: &crate::utils::client_storage::ClientStorage,
) -> Result<Vec<ObjectHash>, PullMergeError> {
    if base_commits.len() != 1 {
        return collect_minimal_partial_merge_missing(
            base_commits,
            base_map,
            our_map,
            their_map,
            storage,
        );
    }

    let our_changes = merge_map_changes(base_map, our_map);
    let their_changes = merge_map_changes(base_map, their_map);

    let ours_has_deletes = our_changes
        .iter()
        .any(|(_, before, after)| before.is_some() && after.is_none());
    let ours_has_adds = our_changes
        .iter()
        .any(|(_, before, after)| before.is_none() && after.is_some());
    let theirs_has_deletes = their_changes
        .iter()
        .any(|(_, before, after)| before.is_some() && after.is_none());
    let theirs_has_adds = their_changes
        .iter()
        .any(|(_, before, after)| before.is_none() && after.is_some());

    let theirs_modifies_our_deleted = their_changes.iter().any(|(path, before, after)| {
        before.is_some() && after.is_some() && !our_map.contains_key(*path)
    });
    let ours_modifies_their_deleted = our_changes.iter().any(|(path, before, after)| {
        before.is_some() && after.is_some() && !their_map.contains_key(*path)
    });

    let ours_renames_matter =
        ours_has_deletes && ours_has_adds && (theirs_has_adds || theirs_modifies_our_deleted);
    let theirs_renames_matter =
        theirs_has_deletes && theirs_has_adds && (ours_has_adds || ours_modifies_their_deleted);

    let mut needed = std::collections::BTreeSet::new();

    for (path, base_oid, their_oid) in &their_changes {
        let our_oid = our_map.get(*path);
        let in_cone = sparse_rules.is_none_or(|rules| rules.matches_path(path));
        if our_oid == *their_oid && !in_cone {
            continue;
        }
        let both_sides_changed = our_oid != *base_oid;
        if both_sides_changed || ours_renames_matter || theirs_renames_matter {
            if let Some(oid) = base_oid {
                needed.insert(**oid);
            }
            if let Some(oid) = our_oid {
                needed.insert(*oid);
            }
            if let Some(oid) = their_oid {
                needed.insert(**oid);
            }
        } else if in_cone && let Some(oid) = their_oid {
            needed.insert(**oid);
        }
    }

    for (_, base_oid, our_oid) in &our_changes {
        if ours_renames_matter || (theirs_renames_matter && base_oid.is_some() && our_oid.is_some())
        {
            if let Some(oid) = base_oid {
                needed.insert(**oid);
            }
            if let Some(oid) = our_oid {
                needed.insert(**oid);
            }
        }
    }

    Ok(needed
        .into_iter()
        .filter(|oid| storage.get_object_type(oid).is_err())
        .collect())
}

/// Prefetch the blobs a partial-clone merge (sparse or full) actually needs.
///
/// In both sparse and non-sparse partial clones the blobs required for rename
/// detection, 3-way merges, and in-cone working-tree materialization are
/// fetched in ONE batch and reported via `GIT_TRACE2_PERF` (`fetch_count`).
async fn ensure_sparse_merge_supported(
    ours: &git_internal::internal::object::commit::Commit,
    theirs: &git_internal::internal::object::commit::Commit,
    base_commits: &[git_internal::internal::object::commit::Commit],
) -> Result<(), PullMergeError> {
    let (partial_remote, sparse) = resolve_sparse_merge_preflight_config_with(
        || crate::internal::config::ConfigKv::get("extensions.partialClone"),
        || async {
            if let Some(entry) =
                crate::internal::config::current_cli_config_override_last("core.sparseCheckout")
            {
                return Ok(Some(entry.to_config_kv_entry().value));
            }
            crate::internal::config::read_cascaded_config_value_strict(
                crate::internal::config::LocalIdentityTarget::CurrentRepo,
                "core.sparseCheckout",
            )
            .await
        },
    )
    .await?;
    let partial = partial_remote.is_some();
    if !partial {
        return Ok(());
    }
    let sparse_rules = if sparse {
        crate::internal::sparse_checkout::load_active_rules()
            .await
            .map_err(|error| PullMergeError::MergePrefetchFailed(error.to_string()))?
    } else {
        None
    };
    let base_map = match base_commits.first() {
        Some(base) => flat_merge_blob_map(base)?,
        None => std::collections::BTreeMap::new(),
    };
    let our_map = flat_merge_blob_map(ours)?;
    let their_map = flat_merge_blob_map(theirs)?;

    // One batch for every blob this merge needs.
    let storage = crate::utils::util::try_objects_storage()
        .map_err(|error| PullMergeError::MergePrefetchFailed(error.to_string()))?;
    let missing = if sparse {
        collect_minimal_sparse_merge_missing(
            base_commits,
            &base_map,
            &our_map,
            &their_map,
            sparse_rules.as_ref(),
            &storage,
        )?
    } else {
        collect_minimal_partial_merge_missing(
            base_commits,
            &base_map,
            &our_map,
            &their_map,
            &storage,
        )?
    };
    if missing.is_empty() {
        return Ok(());
    }
    let trace_guard = partial_remote
        .as_deref()
        .map(|remote| crate::utils::trace2::start_promisor_fetch(remote, missing.len() as u64));
    let fetch_result = crate::command::fetch::lazy_fetch_objects(&missing).await;
    match fetch_result {
        Ok(_) => {
            if let Some(guard) = trace_guard {
                guard.finish(0);
            }
            Ok(())
        }
        Err(error) => {
            if let Some(guard) = trace_guard {
                guard.finish(128);
            }
            Err(PullMergeError::MergePrefetchFailed(error.to_string()))
        }
    }
}

fn commit_tree_split_for_merge(
    commit: &Commit,
) -> Result<(HashMap<PathBuf, MergeTreeEntry>, GitlinkEntries), PullMergeError> {
    let tree: Tree = load_object(&commit.tree_id).map_err(|error| PullMergeError::TreeLoad {
        tree_id: commit.tree_id.to_string(),
        detail: error.to_string(),
    })?;
    Ok(split_gitlink_entries(flat_items_with_empty_dirs(&tree)?))
}

/// Fallible on purpose: `TreeExt::load` PANICS on a missing or corrupt object,
/// and this runs on the production merge path, so a damaged repository must
/// come back as [`PullMergeError::TreeLoad`] instead of aborting the process.
fn flat_items_with_empty_dirs(
    tree: &Tree,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, PullMergeError> {
    let mut items = Vec::new();
    for item in &tree.tree_items {
        if item.mode != TreeItemMode::Tree {
            items.push((PathBuf::from(&item.name), item.id, item.mode));
            continue;
        }
        let sub_tree = Tree::try_load(&item.id).ok_or_else(|| PullMergeError::TreeLoad {
            tree_id: item.id.to_string(),
            detail: format!("failed to read the tree for '{}'", item.name),
        })?;
        if sub_tree.tree_items.is_empty() {
            items.push((PathBuf::from(&item.name), item.id, TreeItemMode::Tree));
            continue;
        }
        items.extend(
            flat_items_with_empty_dirs(&sub_tree)?
                .into_iter()
                .map(|(path, hash, mode)| (PathBuf::from(&item.name).join(path), hash, mode)),
        );
    }
    Ok(items)
}

/// An EMPTY directory entry at the very path another side holds a file is not
/// "beneath" that file: it contributes no leaf, so — like Git's "directory
/// merges to nothing" — the file sides alone decide. Only entries strictly
/// beneath a file make a directory "in the way" ([`directory_is_in_the_way`]).
fn sides_without_empty_dir_beside_file<'a>(
    base: Option<&'a MergeTreeEntry>,
    ours: Option<&'a MergeTreeEntry>,
    theirs: Option<&'a MergeTreeEntry>,
) -> [Option<&'a MergeTreeEntry>; 3] {
    let sides = [base, ours, theirs];
    let has_file = sides
        .iter()
        .any(|entry| entry.is_some_and(|entry| entry.mode != TreeItemMode::Tree));
    if !has_file {
        return sides;
    }
    sides.map(|entry| entry.filter(|entry| entry.mode != TreeItemMode::Tree))
}

async fn current_head_name() -> Result<String, PullMergeError> {
    Head::current_result()
        .await
        .map_err(|error| PullMergeError::HeadResolve(error.to_string()))
        .map(|head| match head {
            Head::Branch(name) => name,
            Head::Detached(_) => "HEAD".to_string(),
        })
}

async fn update_head_with_reflog(
    head_name: &str,
    new_oid: ObjectHash,
    target_branch_name: &str,
    policy: &str,
) -> Result<(), PullMergeError> {
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?;
    let old_oid_opt = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?;
            Head::current_commit_result_with_store(&*store)
                .await
                .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            Head::current_commit_result_with_conn(&db)
                .await
                .map_err(|error| PullMergeError::HeadResolve(error.to_string()))?
        }
    };
    let action = if old_oid_opt.is_none() {
        ReflogAction::InitialPull
    } else {
        ReflogAction::Merge {
            branch: target_branch_name.to_string(),
            policy: policy.to_string(),
        }
    };
    let context = ReflogContext {
        old_oid: old_oid_opt.map_or(
            ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
            |id| id.to_string(),
        ),
        new_oid: new_oid.to_string(),
        action,
    };

    match backend {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?;
            let wt_id = crate::utils::util::current_worktree_id();
            let head_log = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*cfg_store,
                &context,
                "HEAD",
            )
            .await
            .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?;
            let (key, reflogs) = if head_name == "HEAD" {
                (RefKey::LocalHead { worktree_id: wt_id }, vec![head_log])
            } else {
                let branch_log = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                    &*cfg_store,
                    &context,
                    &format!("refs/heads/{head_name}"),
                )
                .await
                .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?;
                (
                    RefKey::LocalBranch {
                        name: head_name.to_string(),
                    },
                    vec![head_log, branch_log],
                )
            };
            let existing = git_store
                .get_ref(&key)
                .await
                .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?;
            let new_target = RefTarget::Direct(new_oid.to_string());
            match git_store
                .update_ref_cas(&key, existing.as_ref(), Some(&new_target), &reflogs)
                .await
                .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))?
            {
                RefCasOutcome::Applied { .. } => Ok(()),
                RefCasOutcome::CasConflict { .. } => Err(PullMergeError::HeadUpdate(
                    "concurrent modification while updating HEAD during merge".to_string(),
                )),
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let head_name = head_name.to_string();
            with_reflog(
                context,
                move |txn: &sea_orm::DatabaseTransaction| {
                    let head_name = head_name.clone();
                    Box::pin(async move {
                        if head_name == "HEAD" {
                            Head::update_result_with_conn(txn, Head::Detached(new_oid), None)
                                .await
                                .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
                        } else {
                            Branch::update_branch_with_conn(
                                txn,
                                &head_name,
                                &new_oid.to_string(),
                                None,
                            )
                            .await?;
                        }
                        Ok(())
                    })
                },
                true,
            )
            .await
            .map_err(|error| PullMergeError::HeadUpdate(error.to_string()))
        }
    }
}

fn object_hash_from_state(field: &str, value: &str) -> Result<ObjectHash, PullMergeError> {
    crate::internal::object_format::parse_repo_oid(value)
        .map_err(|error| PullMergeError::StateLoad(format!("invalid {field} '{value}': {error}")))
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum MergeResolution {
    Use(MergeTreeEntry),
    Delete,
    Conflict(ConflictKind),
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum ConflictKind {
    BothChanged {
        /// Common-ancestor blob (`None` for an add/add conflict with no base),
        /// used to compute line-level conflict hunks like Git rather than
        /// wrapping the whole file in one conflict region.
        base: Option<ObjectHash>,
        ours: ObjectHash,
        theirs: ObjectHash,
        driver: BuiltinMergeDriver,
        /// External drivers own their conflict presentation and write it to
        /// `%A`; built-in drivers render later with the final branch labels.
        rendered: Option<MergeTreeEntry>,
    },
    OursModifiedTheirsDeleted {
        ours: ObjectHash,
    },
    TheirsModifiedOursDeleted {
        theirs: ObjectHash,
    },
    /// A directory/file (D/F) collision (MG-04, Git `merge-ort.c:4100-4198`):
    /// one side has a FILE at this path, the other a DIRECTORY whose contents
    /// survive the merge. The directory keeps the path; the file is written
    /// to `<path>~<branch>` (`unique_path`) and recorded there with its own
    /// stages, exactly as Git does.
    FileDirectory {
        /// The file the merge moves (the file side's entry).
        file: MergeTreeEntry,
        /// Which side holds the file (the other side holds the directory).
        file_side: MergeSide,
        /// The merge base's FILE at this path, if it had one — stage 1 at the
        /// moved name. Never a directory.
        base_file: Option<MergeTreeEntry>,
        /// Git's modify/delete shape: the base had the file, the file side
        /// changed it and the directory side deleted it — reported as
        /// `modify-delete` and announced with Git's second line. Kept a
        /// conflict even under `-X ours/theirs`, as Git does (verified).
        modify_delete: bool,
        /// MP2-15 (#1016): when a `DestinationBlocked` rename/directory
        /// three-way content merge conflicted, carry all three stages plus the
        /// merge driver state so `<dest>~<side>` gets stages 1/2/3 and extended
        /// conflict markers (`HEAD:<new>` / `<base>:<old>` / `<other>:<old>`).
        content_conflict: Option<FileDirectoryContentConflict>,
    },
    /// MG-06: a rename path conflict with its final worktree content already
    /// rendered. Stage entries remain in the remapped input maps: a colliding
    /// add must stay independently addressable even when -X settles the text.
    RenameMerged {
        content: MergeTreeEntry,
        kind: RenameConflictKind,
    },
    /// Git marks a split directory rename unclean even though affected paths
    /// stay resolved at stage 0. A split with no affected addition is clean.
    DirectorySplit {
        content: MergeTreeEntry,
    },
    /// The old source of a rename/rename(1to2): stage 1 only, no worktree file.
    RenameSourceOnly {
        entry: MergeTreeEntry,
    },
}

/// Three-way content conflict payload attached to a relocated `FileDirectory`
/// entry when a `DestinationBlocked` rename/directory merge had conflicting hunks.
#[derive(Debug, Copy, Clone)]
pub(crate) struct FileDirectoryContentConflict {
    pub(crate) base: MergeTreeEntry,
    pub(crate) ours: MergeTreeEntry,
    pub(crate) theirs: MergeTreeEntry,
    pub(crate) driver: BuiltinMergeDriver,
    pub(crate) rendered: Option<MergeTreeEntry>,
}

/// Outcome of merging a `DestinationBlocked` rename/directory file before D/F
/// relocation places it at `<dest>~<side>`.
#[derive(Debug, Copy, Clone)]
pub(crate) enum BlockedRenameMerge {
    Clean {
        entry: MergeTreeEntry,
        auto_merged: bool,
    },
    Conflict(FileDirectoryContentConflict),
}

/// A path conflict retains its stages even when its content is already settled.
#[derive(Debug, Copy, Clone)]
pub(crate) enum RenameConflictKind {
    RenameRename,
    AddAdd,
    DirectoryRename,
}

/// Which merge input a D/F file came from.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub(crate) enum MergeSide {
    Ours,
    Theirs,
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum RelativeState {
    Same(MergeTreeEntry),
    Modified(MergeTreeEntry),
    Deleted,
    Added(MergeTreeEntry),
    Missing,
}

enum BlobMergeAttempt {
    NotApplicable,
    Clean(MergeTreeEntry),
    Conflict {
        driver: BuiltinMergeDriver,
        rendered: Option<MergeTreeEntry>,
    },
}

fn favored_resolution(
    favor: MergeFavor,
    ours: Option<MergeTreeEntry>,
    theirs: Option<MergeTreeEntry>,
) -> MergeResolution {
    match match favor {
        MergeFavor::Ours => ours,
        MergeFavor::Theirs => theirs,
    } {
        Some(entry) => MergeResolution::Use(entry),
        None => MergeResolution::Delete,
    }
}

fn try_merge_blob_contents(
    path: &Path,
    base: Option<&MergeTreeEntry>,
    ours: MergeTreeEntry,
    theirs: MergeTreeEntry,
    driver: SelectedMergeDriver,
    context: &mut TreeMergeContext<'_>,
) -> Result<BlobMergeAttempt, PullMergeError> {
    // Git merges the CONTENT and the MODE independently
    // (`merge-ort.c` `handle_content_merge`): a side that only chmod'ed does
    // not stop the line-level merge, and the mode that differs from the base
    // wins. Two sides changing the mode differently is the one case with no
    // answer — that stays a conflict. Verified against `git merge`:
    // rename + `chmod +x` on one side and an edit on the other merges cleanly
    // and keeps `100755`.
    if base.is_some_and(|base| !is_regular_file_mode(base.mode))
        || !is_regular_file_mode(ours.mode)
        || !is_regular_file_mode(theirs.mode)
    {
        return Ok(BlobMergeAttempt::NotApplicable);
    }
    if context.depth == 0 {
        context.auto_merged_paths.insert(path.to_path_buf());
    }
    let (merged_mode, mode_clean) = if ours.mode == theirs.mode {
        (ours.mode, true)
    } else if base.is_some_and(|base| ours.mode == base.mode) {
        (theirs.mode, true)
    } else if base.is_some_and(|base| theirs.mode == base.mode) {
        (ours.mode, true)
    } else {
        // There is no common mode answer, but Git still runs the low-level
        // driver for the content and leaves the path unmerged. Keeping ours'
        // mode here lets an external driver's `%A` result survive that
        // independent mode conflict.
        (ours.mode, false)
    };

    let base_blob = match base {
        Some(base) => Some(load_merge_blob(base.hash, context.virtual_blobs)?),
        None => None,
    };
    let ours_blob = load_merge_blob(ours.hash, context.virtual_blobs)?;
    let theirs_blob = load_merge_blob(theirs.hash, context.virtual_blobs)?;
    let base_data = base_blob
        .as_ref()
        .map_or(&[][..], |blob| blob.data.as_slice());
    let marker_length = conflict_marker_length_at_depth(
        &[base_data, &ours_blob.data, &theirs_blob.data],
        context.depth,
    );
    let outcome = match &driver {
        SelectedMergeDriver::Builtin(driver) => merge_bytes_with_input_normalization(
            *driver,
            path,
            base_data,
            &ours_blob.data,
            &theirs_blob.data,
            MergeContentOptions {
                favor: context.favor,
                conflict_style: context.conflict_style,
                extra_marker_size: 2 * context.depth,
                normalization: context.input_normalization,
            },
        )
        .map_err(PullMergeError::TreeCreate)?,
        SelectedMergeDriver::External(driver) => {
            run_external_merge_driver_with_input_normalization(
                &context.external_merge_runtime,
                driver,
                ExternalMergeInput {
                    path,
                    base_id: base.map_or_else(
                        || Blob::from_content_bytes(Vec::new()).id,
                        |entry| entry.hash,
                    ),
                    ours_id: ours.hash,
                    theirs_id: theirs.hash,
                    base: base_data,
                    ours: &ours_blob.data,
                    theirs: &theirs_blob.data,
                    marker_length,
                    labels: context.external_labels(),
                },
                context.input_normalization,
            )
            .map_err(PullMergeError::TreeCreate)?
        }
    };

    let (merged_bytes, content_clean) = match outcome {
        BuiltinMergeOutcome::Clean(bytes) => (bytes, true),
        BuiltinMergeOutcome::Conflict(bytes)
            if matches!(driver, SelectedMergeDriver::External(_)) =>
        {
            (bytes, false)
        }
        BuiltinMergeOutcome::Conflict(bytes) => (
            relabel_conflict_markers(
                bytes,
                marker_length,
                &context.ours_label,
                &context.theirs_label,
                &context.ancestor_label,
            ),
            false,
        ),
    };
    let clean = content_clean && mode_clean;
    let rendered = matches!(driver, SelectedMergeDriver::External(_))
        || context.input_normalization.whitespace.is_some()
        || (context.input_normalization.renormalize
            && text_renormalization_for_path(path) != TextRenormalization::Never);
    if !clean && !rendered {
        return Ok(BlobMergeAttempt::Conflict {
            driver: driver.fallback_builtin(),
            rendered: None,
        });
    }
    let merged_blob = Blob::from_content_bytes(merged_bytes);
    // `--dry-run` (persist=false): the merged OID is computed in memory only —
    // persisting here would write the object store (and, under tiered storage,
    // upload to the durable tier) from a preview. It still has to stay
    // ADDRESSABLE, because inside the recursive fold this blob becomes the
    // virtual ancestor's content and the outer merge loads it by id.
    context.record_merged_blob(&merged_blob)?;

    let entry = MergeTreeEntry {
        hash: merged_blob.id,
        mode: merged_mode,
    };
    if clean {
        Ok(BlobMergeAttempt::Clean(entry))
    } else {
        Ok(BlobMergeAttempt::Conflict {
            driver: driver.fallback_builtin(),
            rendered: Some(entry),
        })
    }
}

/// Choose the requested side only inside `diffy` conflict regions while
/// preserving every cleanly merged range around them. The marker length is
/// chosen so none of the four marker runs can occur anywhere in an input,
/// making byte-level parsing safe even when a conflicted final line has no
/// trailing newline.
#[derive(Debug, Copy, Clone)]
pub(crate) enum ConflictResolution {
    Favor(MergeFavor),
    Union,
}

/// Git's built-in low-level merge drivers. A named driver without an external
/// configuration resolves to `Text`, the same fallback used by
/// `find_ll_merge_driver`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum BuiltinMergeDriver {
    Text,
    Binary,
    Union,
}

/// The bytes a low-level driver produced, and whether the path remains
/// unmerged. A binary conflict intentionally carries ours verbatim rather than
/// manufacturing text markers in arbitrary bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuiltinMergeOutcome {
    Clean(Vec<u8>),
    Conflict(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalMergeDriver {
    name: String,
    command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectedMergeDriver {
    Builtin(BuiltinMergeDriver),
    External(ExternalMergeDriver),
}

impl SelectedMergeDriver {
    fn fallback_builtin(&self) -> BuiltinMergeDriver {
        match self {
            Self::Builtin(driver) => *driver,
            Self::External(_) => BuiltinMergeDriver::Text,
        }
    }

    fn is_builtin(&self, expected: BuiltinMergeDriver) -> bool {
        matches!(self, Self::Builtin(driver) if *driver == expected)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ExternalMergeCacheKey {
    driver: String,
    path: PathBuf,
    base: ObjectHash,
    ours: ObjectHash,
    theirs: ObjectHash,
    marker_length: usize,
    ancestor_label: String,
    ours_label: String,
    theirs_label: String,
}

#[derive(Default)]
struct ExternalMergeRuntime {
    drivers: HashMap<String, ExternalMergeDriver>,
    cache: Mutex<HashMap<ExternalMergeCacheKey, BuiltinMergeOutcome>>,
}

type SharedExternalMergeRuntime = Arc<ExternalMergeRuntime>;

struct ExternalMergeLabels<'a> {
    ancestor: &'a str,
    ours: &'a str,
    theirs: &'a str,
}

struct ExternalMergeInput<'a> {
    path: &'a Path,
    base_id: ObjectHash,
    ours_id: ObjectHash,
    theirs_id: ObjectHash,
    base: &'a [u8],
    ours: &'a [u8],
    theirs: &'a [u8],
    marker_length: usize,
    labels: ExternalMergeLabels<'a>,
}

struct ExternalMergeTempFiles {
    _directory: tempfile::TempDir,
    base: tempfile::TempPath,
    ours: tempfile::TempPath,
    theirs: tempfile::TempPath,
}

impl ExternalMergeTempFiles {
    fn create(input: &ExternalMergeInput<'_>) -> Result<Self, String> {
        let worktree = util::try_working_dir()
            .map_err(|error| format!("failed to resolve the worktree: {error}"))?;
        Self::create_in(&worktree, input)
    }

    fn create_in(worktree: &Path, input: &ExternalMergeInput<'_>) -> Result<Self, String> {
        let directory = tempfile::Builder::new()
            .prefix(".libra-merge-driver-")
            .tempdir_in(worktree)
            .map_err(|error| {
                format!("failed to create a worktree-local merge-driver directory: {error}")
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).map_err(
                |error| format!("failed to protect the merge-driver directory: {error}"),
            )?;
        }

        let create_file = |prefix: &str, content: &[u8]| {
            let mut file = tempfile::Builder::new()
                .prefix(prefix)
                .tempfile_in(directory.path())
                .map_err(|error| format!("failed to create merge-driver input: {error}"))?;
            file.write_all(content)
                .map_err(|error| format!("failed to write merge-driver input: {error}"))?;
            file.flush()
                .map_err(|error| format!("failed to flush merge-driver input: {error}"))?;
            // Close the write handle before the external driver runs. On
            // Windows a live NamedTempFile handle blocks tools that replace
            // %A atomically while keeping TempPath ownership for cleanup.
            Ok::<_, String>(file.into_temp_path())
        };
        let base = create_file("base-", input.base)?;
        let ours = create_file("ours-", input.ours)?;
        let theirs = create_file("theirs-", input.theirs)?;
        Ok(Self {
            _directory: directory,
            base,
            ours,
            theirs,
        })
    }
}

fn quote_external_merge_value(value: &OsStr) -> Result<OsString, String> {
    libra_core::utils::shell_cmd::quote_git_posix_shell_argument(value)
        .map_err(|error| error.to_string())
}

fn expand_external_merge_path(path: &Path) -> Result<OsString, String> {
    let value = path.as_os_str();
    if value.to_str().is_some_and(|value| {
        value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
    }) {
        Ok(value.to_os_string())
    } else {
        // Git can insert `%O/%A/%B` verbatim because its temporary basename is
        // shell-safe. Libra's files are worktree-local absolute paths, so an
        // unsafe worktree directory would otherwise turn trusted global driver
        // config into code injection merely by checking out a repository under
        // a hostile name. Safe paths retain Git's unquoted expansion; unsafe
        // paths use the active platform's shell quoting.
        quote_external_merge_value(value)
    }
}

fn expand_external_merge_command(
    command: &str,
    files: &ExternalMergeTempFiles,
    input: &ExternalMergeInput<'_>,
) -> Result<OsString, String> {
    let replacements = |token| -> Result<Option<OsString>, String> {
        match token {
            'O' => expand_external_merge_path(&files.base).map(Some),
            'A' => expand_external_merge_path(&files.ours).map(Some),
            'B' => expand_external_merge_path(&files.theirs).map(Some),
            'L' => Ok(Some(OsString::from(input.marker_length.to_string()))),
            'P' => quote_external_merge_value(input.path.as_os_str()).map(Some),
            'S' => quote_external_merge_value(OsStr::new(input.labels.ancestor)).map(Some),
            'X' => quote_external_merge_value(OsStr::new(input.labels.ours)).map(Some),
            'Y' => quote_external_merge_value(OsStr::new(input.labels.theirs)).map(Some),
            '%' => Ok(Some(OsString::from("%"))),
            _ => Ok(None),
        }
    };
    let mut expanded = OsString::new();
    let mut literal = String::with_capacity(command.len());
    let mut chars = command.chars();
    while let Some(current) = chars.next() {
        if current != '%' {
            literal.push(current);
            continue;
        }
        expanded.push(&literal);
        literal.clear();
        let Some(token) = chars.next() else {
            literal.push('%');
            break;
        };
        match replacements(token)? {
            Some(value) => expanded.push(value),
            None => {
                literal.push('%');
                literal.push(token);
            }
        }
    }
    expanded.push(&literal);
    Ok(expanded)
}

fn run_external_merge_driver(
    runtime: &ExternalMergeRuntime,
    driver: &ExternalMergeDriver,
    input: ExternalMergeInput<'_>,
) -> Result<BuiltinMergeOutcome, String> {
    let key = ExternalMergeCacheKey {
        driver: driver.name.clone(),
        path: input.path.to_path_buf(),
        base: input.base_id,
        ours: input.ours_id,
        theirs: input.theirs_id,
        marker_length: input.marker_length,
        ancestor_label: input.labels.ancestor.to_string(),
        ours_label: input.labels.ours.to_string(),
        theirs_label: input.labels.theirs.to_string(),
    };
    if let Some(cached) = runtime
        .cache
        .lock()
        .map_err(|_| "external merge-driver result cache is unavailable".to_string())?
        .get(&key)
        .cloned()
    {
        return Ok(cached);
    }

    let files = ExternalMergeTempFiles::create(&input)?;
    let expanded = expand_external_merge_command(&driver.command, &files, &input)?;
    // The driver protocol communicates only through `%A`. Discarding the
    // child's streams prevents an untrusted amount of output from being held
    // in memory and keeps command/output details out of Libra diagnostics.
    let status = libra_core::utils::shell_cmd::build_git_posix_shell_script(&expanded)
        .and_then(|mut command| {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;

                command.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
            }
            command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        })
        .map_err(|error| {
            format!(
                "external merge driver '{}' could not start for '{}': {error}; check merge.{}.driver and its executable",
                driver.name,
                input.path.display(),
                driver.name
            )
        })?;
    let code = status.code().ok_or_else(|| {
        format!(
            "external merge driver '{}' was interrupted for '{}'; its temporary files were protected and cleaned",
            driver.name,
            input.path.display()
        )
    })?;
    if !(0..=128).contains(&code) {
        return Err(format!(
            "external merge driver '{}' exited with status {code} for '{}'; inspect merge.{}.driver without exposing it in logs",
            driver.name,
            input.path.display(),
            driver.name
        ));
    }
    let merged = fs::read(&files.ours).map_err(|error| {
        format!(
            "external merge driver '{}' did not leave a readable %A result for '{}': {error}",
            driver.name,
            input.path.display()
        )
    })?;
    let outcome = if code == 0 {
        BuiltinMergeOutcome::Clean(merged)
    } else {
        BuiltinMergeOutcome::Conflict(merged)
    };
    runtime
        .cache
        .lock()
        .map_err(|_| "external merge-driver result cache is unavailable".to_string())?
        .insert(key, outcome.clone());
    Ok(outcome)
}

fn build_external_merge_strategy_command(
    resolved: &Path,
    args: &[String],
) -> Result<Command, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        let plan = libra_core::utils::windows_hooks::windows_hook_command(resolved, args)?;
        let mut command = Command::new(&plan.program);
        plan.configure_std_command(&mut command);
        command.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
        Ok(command)
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(resolved);
        command.args(args);
        Ok(command)
    }
}

/// Git renormalizes `%O`, `%A`, and `%B` before dispatching either a built-in
/// or external low-level merge driver (`merge-ll.c` `ll_merge()`). Whitespace
/// strategy flags are xdiff-only, so they intentionally do not alter external
/// driver inputs. The result still goes through Libra's original-text backfill
/// contract so normalized paths retain ours-side line endings on disk.
fn run_external_merge_driver_with_input_normalization(
    runtime: &ExternalMergeRuntime,
    driver: &ExternalMergeDriver,
    input: ExternalMergeInput<'_>,
    normalization: MergeInputNormalization,
) -> Result<BuiltinMergeOutcome, String> {
    let text_mode = if normalization.renormalize {
        text_renormalization_for_path(input.path)
    } else {
        TextRenormalization::Never
    };
    let renormalize_base = renormalize_text_input(text_mode, input.base);
    let renormalize_ours = renormalize_text_input(text_mode, input.ours);
    let renormalize_theirs = renormalize_text_input(text_mode, input.theirs);
    if !renormalize_base && !renormalize_ours && !renormalize_theirs {
        return run_external_merge_driver(runtime, driver, input);
    }

    let normalized_base = normalize_merge_input(input.base, None, renormalize_base);
    let normalized_ours = normalize_merge_input(input.ours, None, renormalize_ours);
    let normalized_theirs = normalize_merge_input(input.theirs, None, renormalize_theirs);
    let normalized_input = ExternalMergeInput {
        path: input.path,
        // The cache must distinguish raw and normalized driver inputs even
        // when their source object IDs are identical.
        base_id: Blob::from_content_bytes(normalized_base.canonical.clone()).id,
        ours_id: Blob::from_content_bytes(normalized_ours.canonical.clone()).id,
        theirs_id: Blob::from_content_bytes(normalized_theirs.canonical.clone()).id,
        base: &normalized_base.canonical,
        ours: &normalized_ours.canonical,
        theirs: &normalized_theirs.canonical,
        marker_length: input.marker_length,
        labels: input.labels,
    };
    let outcome = run_external_merge_driver(runtime, driver, normalized_input)?;
    let backfill = |bytes: Vec<u8>| {
        backfill_normalized_merge(
            &bytes,
            input.marker_length,
            &normalized_base,
            &normalized_ours,
            &normalized_theirs,
            input.ours,
        )
    };
    Ok(match outcome {
        BuiltinMergeOutcome::Clean(bytes) => BuiltinMergeOutcome::Clean(backfill(bytes)),
        BuiltinMergeOutcome::Conflict(bytes) => BuiltinMergeOutcome::Conflict(backfill(bytes)),
    })
}

fn builtin_driver_named(name: &str) -> BuiltinMergeDriver {
    match name {
        "binary" => BuiltinMergeDriver::Binary,
        "union" => BuiltinMergeDriver::Union,
        "text" => BuiltinMergeDriver::Text,
        _ => BuiltinMergeDriver::Text,
    }
}

fn selected_driver_named(name: &str, runtime: &ExternalMergeRuntime) -> SelectedMergeDriver {
    if let Some(driver) = runtime.drivers.get(name) {
        SelectedMergeDriver::External(driver.clone())
    } else {
        SelectedMergeDriver::Builtin(builtin_driver_named(name))
    }
}

fn select_merge_driver(
    attribute: Option<AttributeState>,
    default_driver: Option<&str>,
    runtime: &ExternalMergeRuntime,
) -> SelectedMergeDriver {
    match attribute {
        Some(AttributeState::Set) => SelectedMergeDriver::Builtin(BuiltinMergeDriver::Text),
        Some(AttributeState::Unset) => SelectedMergeDriver::Builtin(BuiltinMergeDriver::Binary),
        Some(AttributeState::Value(name)) => selected_driver_named(&name, runtime),
        Some(AttributeState::Unspecified) | None => default_driver.map_or(
            SelectedMergeDriver::Builtin(BuiltinMergeDriver::Text),
            |name| selected_driver_named(name, runtime),
        ),
    }
}

fn select_builtin_merge_driver(
    attribute: Option<AttributeState>,
    default_driver: Option<&str>,
) -> BuiltinMergeDriver {
    match attribute {
        Some(AttributeState::Set) => BuiltinMergeDriver::Text,
        Some(AttributeState::Unset) => BuiltinMergeDriver::Binary,
        Some(AttributeState::Value(name)) => builtin_driver_named(&name),
        Some(AttributeState::Unspecified) | None => {
            default_driver.map_or(BuiltinMergeDriver::Text, builtin_driver_named)
        }
    }
}

/// Resolve the effective built-in driver for a worktree-relative path through
/// the existing gitattributes engine. A named-but-unknown attribute never
/// consults `merge.default`; it falls straight back to text, matching Git.
pub(crate) fn builtin_merge_driver_for_path(
    path: &Path,
    default_driver: Option<&str>,
) -> BuiltinMergeDriver {
    select_builtin_merge_driver(
        attributes::attribute_state_for_path("merge", path),
        default_driver,
    )
}

/// Resolve the effective built-in driver for a repository-relative path using an
/// explicit attributes source (such as `<branch1>`'s tree during in-memory
/// `merge-tree`), honoring `--attr-source` and repo/global attributes rules.
pub(crate) fn builtin_merge_driver_for_path_from(
    path: &Path,
    default_driver: Option<&str>,
    attr_source: attributes::AttributeSourceKind<'_>,
) -> BuiltinMergeDriver {
    let merge_attr = attributes::all_attribute_states_for_path_from(path, attr_source)
        .into_iter()
        .find(|(name, _)| name == "merge")
        .map(|(_, state)| state);
    select_builtin_merge_driver(merge_attr, default_driver)
}

/// Read `merge.default` through the same strict local-to-system cascade used
/// by the other merge configuration. The caller decides whether it is inside
/// a repository; merge-file outside a repository must not consult config.
pub(crate) async fn read_merge_default_driver() -> Result<Option<String>, String> {
    use crate::internal::config::{LocalIdentityTarget, read_cascaded_config_value_strict};

    read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "merge.default")
        .await
        .map_err(|error| format!("{error:#}"))
}

/// Resolve the per-invocation renormalize toggle. The caller invokes this only
/// after proving the operation reaches the three-way engine, preserving Git's
/// behavior that an irrelevant bad value cannot break fast-forward or
/// already-up-to-date merges. An explicit `-X renormalize|no-renormalize`
/// bypasses configuration and the last toggle wins during CLI parsing.
async fn resolve_merge_renormalize(explicit: Option<bool>) -> Result<bool, PullMergeError> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    if let Some(enabled) = explicit {
        return Ok(enabled);
    }
    let Some(value) =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "merge.renormalize")
            .await
            .map_err(|error| PullMergeError::RenormalizeConfigRead(format!("{error:#}")))?
    else {
        return Ok(false);
    };
    parse_git_config_bool(&value).ok_or(PullMergeError::InvalidRenormalizeConfig(value))
}

async fn read_external_merge_runtime() -> Result<SharedExternalMergeRuntime, String> {
    use crate::internal::config::{LocalIdentityTarget, read_cascaded_subsection_values_strict};

    let configured =
        read_cascaded_subsection_values_strict(LocalIdentityTarget::CurrentRepo, "merge", "driver")
            .await
            .map_err(|error| format!("{error:#}"))?;
    let mut drivers = HashMap::with_capacity(configured.len());
    for (name, command) in configured {
        if command.is_empty() {
            return Err(format!(
                "merge.{name}.driver is empty; set a shell command or remove the configuration"
            ));
        }
        if command.contains('\0') {
            return Err(format!(
                "merge.{name}.driver contains a NUL byte; replace it with a valid shell command"
            ));
        }
        drivers.insert(name.clone(), ExternalMergeDriver { name, command });
    }
    Ok(Arc::new(ExternalMergeRuntime {
        drivers,
        cache: Mutex::new(HashMap::new()),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextRenormalization {
    Never,
    Always,
    Auto,
}

/// Git's `ll_merge()` renormalizes all three low-level inputs before driver
/// selection (`merge-ll.c:423-425`). Libra intentionally does not implement
/// arbitrary smudge/clean filter programs (D5); this scoped bridge handles the
/// built-in text/eol conversion that makes repository text canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedMergeLine {
    key: Vec<u8>,
    original_body: Vec<u8>,
    original_eol: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedMergeInput {
    canonical: Vec<u8>,
    lines: Vec<NormalizedMergeLine>,
}

/// Match Git's `convert.c::convert_is_binary` decision for `text=auto`.
/// Merge's xdiff binary probe is intentionally different (NUL in the first
/// 8000 bytes plus a size ceiling), while conversion scans the whole input and
/// also rejects lone CR and control-heavy data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NormalizedOutputSection {
    Merged,
    Ours,
    Base,
    Theirs,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MergeContentOptions {
    pub(crate) favor: Option<MergeFavor>,
    pub(crate) conflict_style: ConflictStyle,
    pub(crate) extra_marker_size: usize,
    pub(crate) normalization: MergeInputNormalization,
}

/// Apply one built-in low-level driver without MG-10 presentation refinement.
/// `merge-file` retains this compatibility wrapper because its independent CLI
/// surface is outside the card; merge/cherry-pick/revert use the refined entry.
/// Apply the shared merge/cherry-pick/revert built-in content driver. Text and
/// union use a diff3 rendering internally where needed for unambiguous hunk
/// selection; an unresolved text result is rendered in the configured style.
/// Match xdiff's conservative marker-EOL rule for uniformly styled inputs:
/// emit CRLF only when every input with a detectable line ending uses CRLF.
/// An empty or one-line unterminated side is neutral; an LF side wins.
/// Merge three blob payloads and resolve only overlapping regions in favor of
/// the requested side. Cleanly merged ranges are preserved. Cherry-pick and
/// revert share this with merge so `-X ours`/`-X theirs` have identical hunk
/// semantics across all non-interactive history controls.
/// Load a blob a three-way merge needs, preferring the content the recursive
/// virtual ancestor synthesized over the object store.
///
/// The fold keeps every blob it creates in [`VirtualBlobs`] as well as (when
/// the merge is real) writing it, which is what lets a `--dry-run` preview of a
/// criss-cross history compute the same result without writing anything.
/// How deep the recursive virtual-ancestor fold may nest before `merge` gives
/// up (MG-02).
///
/// Git recurses without a ceiling (`merge-ort.c:5313`); Libra folds the bases
/// with real recursion, so a ceiling is what turns a pathological history into
/// a message instead of a stack overflow. Twenty levels is far past anything
/// real history produces — each level needs the merge bases of the previous
/// level's bases to themselves be multiple — while still bounding the stack.
pub(crate) const MAX_VIRTUAL_ANCESTOR_DEPTH: usize = 20;

/// How many merge bases one level of the fold may combine.
///
/// The fold's cost is quadratic in this width: folding the `k`-th base asks
/// for the merge bases of `next` against each of the `k − 1` already folded
/// ([`merge_bases_of_folded`]), and each of those is a full paint-down walk
/// through the object store — `internal::merge_base` deliberately exposes only
/// per-call APIs (MG-01), so the fold cannot share one graph read across them.
/// The depth ceiling bounds nesting, not width; this bounds width. Thirty-two
/// mutually independent common ancestors is far past any real history (a
/// criss-cross has two).
pub(crate) const MAX_VIRTUAL_ANCESTOR_BASES: usize = 32;

/// The two side labels Git renders inside a virtual-ancestor merge
/// (`merge-ort.c` `merge_ort_internal`, lines 5371-5372 at git@`3cb9185f6`,
/// swaps `opt->branch1`/`branch2` for these inside the fold loop).
const VIRTUAL_OURS_LABEL: &str = "Temporary merge branch 1";
const VIRTUAL_THEIRS_LABEL: &str = "Temporary merge branch 2";

/// Commit message of the synthetic commit standing in for a folded ancestor.
const VIRTUAL_ANCESTOR_MESSAGE: &str = "merged common ancestors\n";

/// Blobs synthesized while folding several merge bases into one virtual
/// ancestor, addressable by object id without going through the object store.
///
/// Always empty for a merge with zero or one merge base.
type VirtualBlobs = HashMap<ObjectHash, Vec<u8>>;

/// The recursive virtual ancestor of a multi-base merge: the flattened tree the
/// outer three-way merge uses as its base, plus the blobs the fold created for
/// it.
pub(crate) struct VirtualAncestor {
    items: HashMap<PathBuf, MergeTreeEntry>,
    blobs: VirtualBlobs,
}

/// Everything a three-way tree merge needs beyond the three item maps.
pub(crate) struct TreeMergeContext<'a> {
    /// Write auto-merged blobs to the object store. `false` under `--dry-run`,
    /// where the merged object ids are computed in memory only.
    persist_merged_blobs: bool,
    /// Resolve otherwise-conflicting hunks in favor of one side. Always `None`
    /// inside the virtual-ancestor fold: Git disables `-X ours`/`-X theirs`
    /// there (`merge-ort.c` sets `ll_opts.variant = 0` whenever
    /// `call_depth` is non-zero), because a virtual ancestor is an input the
    /// user never asked to bias.
    favor: Option<MergeFavor>,
    /// User-selected presentation for built-in text conflicts. Keeping it in
    /// the context makes the first content merge and every rename replay use
    /// the same refinement decision as the eventual worktree renderer.
    conflict_style: ConflictStyle,
    /// Recursion depth: 0 for the merge the user asked for, 1 for the merges
    /// that fold its merge bases, 2 for the merges that fold *those* bases, and
    /// so on — Git's `call_depth`.
    depth: usize,
    /// Configured fallback used only when the path has no `merge` attribute.
    default_driver: Option<String>,
    /// One config snapshot and result cache shared by the incremental walk,
    /// flat fallback, rename replay, and recursive virtual-ancestor fold.
    external_merge_runtime: SharedExternalMergeRuntime,
    /// Comparison-only whitespace rules plus path-attribute renormalization.
    /// Every content path, including rename replay and virtual ancestors, sees
    /// the same immutable invocation snapshot.
    input_normalization: MergeInputNormalization,
    ancestor_label: String,
    ours_label: String,
    theirs_label: String,
    /// Depth-0 paths on which a non-trivial content merge ran, emitted as
    /// `Auto-merging <path>` progress lines on stdout when the merge proceeds.
    pub(crate) auto_merged_paths: BTreeSet<PathBuf>,
    /// Blobs this merge (and, inside the recursive fold, every level below it)
    /// synthesized WITHOUT writing them, consulted by [`load_merge_blob`] ahead
    /// of the object store.
    ///
    /// Mutable because a merged blob has to land somewhere the next reader can
    /// find it: when `persist_merged_blobs` is set that place is the object
    /// store, and when it is not — a `--dry-run` preview — it is this map. A
    /// virtual ancestor's content is exactly the case where the difference
    /// matters: the outer merge reads it back by object id.
    virtual_blobs: &'a mut VirtualBlobs,
}

impl TreeMergeContext<'_> {
    /// The context for a real (depth 0) merge.
    #[cfg(test)]
    fn top_level<'a>(
        persist_merged_blobs: bool,
        favor: Option<MergeFavor>,
        default_driver: Option<&str>,
        virtual_blobs: &'a mut VirtualBlobs,
    ) -> TreeMergeContext<'a> {
        TreeMergeContext {
            persist_merged_blobs,
            favor,
            conflict_style: ConflictStyle::Merge,
            depth: 0,
            default_driver: default_driver.map(str::to_owned),
            external_merge_runtime: Arc::new(ExternalMergeRuntime::default()),
            input_normalization: MergeInputNormalization::default(),
            ancestor_label: "base".to_string(),
            ours_label: "HEAD".to_string(),
            theirs_label: "theirs".to_string(),
            auto_merged_paths: BTreeSet::new(),
            virtual_blobs,
        }
    }

    fn top_level_with_options<'a>(
        options: &ThreeWayMergeOptions<'_>,
        conflict_style: ConflictStyle,
        theirs_label: &str,
        virtual_blobs: &'a mut VirtualBlobs,
    ) -> TreeMergeContext<'a> {
        TreeMergeContext {
            persist_merged_blobs: !options.dry_run,
            favor: options.favor,
            conflict_style,
            depth: 0,
            default_driver: options.merge_default_driver.clone(),
            external_merge_runtime: options.external_merge_runtime.clone(),
            input_normalization: options.input_normalization,
            ancestor_label: "base".to_string(),
            ours_label: "HEAD".to_string(),
            theirs_label: theirs_label.to_string(),
            auto_merged_paths: BTreeSet::new(),
            virtual_blobs,
        }
    }

    /// The context for a merge INSIDE the virtual-ancestor fold. `favor` is
    /// always `None` there: Git disables `-X ours`/`-X theirs` whenever
    /// `call_depth` is non-zero, because a virtual ancestor is an input the
    /// user never asked to bias.
    #[cfg(test)]
    fn nested<'a>(
        persist_merged_blobs: bool,
        depth: usize,
        default_driver: Option<&str>,
        virtual_blobs: &'a mut VirtualBlobs,
    ) -> TreeMergeContext<'a> {
        Self::nested_with_external(
            persist_merged_blobs,
            depth,
            ConflictStyle::Merge,
            default_driver,
            Arc::new(ExternalMergeRuntime::default()),
            MergeInputNormalization::default(),
            virtual_blobs,
        )
    }

    fn nested_with_external<'a>(
        persist_merged_blobs: bool,
        depth: usize,
        conflict_style: ConflictStyle,
        default_driver: Option<&str>,
        external_merge_runtime: SharedExternalMergeRuntime,
        input_normalization: MergeInputNormalization,
        virtual_blobs: &'a mut VirtualBlobs,
    ) -> TreeMergeContext<'a> {
        TreeMergeContext {
            persist_merged_blobs,
            favor: None,
            conflict_style,
            depth,
            default_driver: default_driver.map(str::to_owned),
            external_merge_runtime,
            input_normalization,
            ancestor_label: "merged common ancestors".to_string(),
            ours_label: VIRTUAL_OURS_LABEL.to_string(),
            theirs_label: VIRTUAL_THEIRS_LABEL.to_string(),
            auto_merged_paths: BTreeSet::new(),
            virtual_blobs,
        }
    }

    /// Record a blob this merge produced: written to the object store, or —
    /// when nothing may be written — kept addressable in memory instead.
    fn record_merged_blob(&mut self, blob: &Blob) -> Result<(), PullMergeError> {
        if self.persist_merged_blobs {
            save_object(blob, &blob.id).map_err(|error| {
                PullMergeError::TreeCreate(format!(
                    "failed to save auto-merged blob {}: {error}",
                    blob.id
                ))
            })?;
        } else {
            self.virtual_blobs.insert(blob.id, blob.data.clone());
        }
        Ok(())
    }

    fn driver_for_path(&self, path: &Path) -> SelectedMergeDriver {
        select_merge_driver(
            attributes::attribute_state_for_path("merge", path),
            self.default_driver.as_deref(),
            &self.external_merge_runtime,
        )
    }

    fn external_labels(&self) -> ExternalMergeLabels<'_> {
        ExternalMergeLabels {
            ancestor: &self.ancestor_label,
            ours: &self.ours_label,
            theirs: &self.theirs_label,
        }
    }
}

/// The conflict-marker length to use at recursion depth `depth`.
///
/// Git widens the markers by two per level — `merge-ort.c` passes
/// `opt->priv->call_depth * 2` as `extra_marker_size` and `ll_xdl_merge` adds
/// it to `DEFAULT_CONFLICT_MARKER_SIZE` — so a conflict recorded inside a
/// virtual ancestor cannot be mistaken for one the outer merge produced when
/// the ancestor's content is merged again one level up. Composed with Libra's
/// existing content-driven bump ([`unambiguous_conflict_marker_length`]), which
/// is what keeps a marker run distinguishable from the *inputs*.
fn conflict_marker_length_at_depth(sides: &[&[u8]], depth: usize) -> usize {
    unambiguous_conflict_marker_length(sides).saturating_add(2 * depth)
}

/// Refuse to fold merge bases nested deeper than [`MAX_VIRTUAL_ANCESTOR_DEPTH`].
/// Refuse to fold more than [`MAX_VIRTUAL_ANCESTOR_BASES`] bases at one level.
/// The order the merge bases are folded in: ascending hex id.
///
/// Git folds them in whatever order `get_merge_bases()` returned, which makes
/// the virtual ancestor's content depend on traversal order. Sorting makes the
/// fold — and therefore the merge result and every object it writes —
/// reproducible, which is what lets `--restart` recompute the same ancestor
/// after `maintenance gc` has reclaimed it (ADR-MG-04).
/// Load one of the merge bases being folded. Reported as a plain object load:
/// it is neither the current nor the target commit, and naming it as one would
/// misdirect anyone reading the error.
fn load_merge_commit(id: &ObjectHash) -> Result<Commit, PullMergeError> {
    load_object(id).map_err(|error| PullMergeError::ObjectLoad {
        object_id: id.to_string(),
        detail: error.to_string(),
    })
}

/// The merge bases of the ancestor folded from `folded` with `next`.
///
/// Git asks this of the synthetic commit it just built (`merge-ort.c`
/// `merge_ort_internal`, lines 5353-5385 at git@`3cb9185f6`, chains
/// `make_virtual_commit` at line 5380 so the next round can call
/// `get_merge_bases()` on it). The same set falls out of the REAL bases folded
/// so far: the virtual commit's ancestry is exactly the union of theirs, so the
/// common ancestors of it and `next` are
/// `⋃ᵢ (anc(folded[i]) ∩ anc(next))`, and the maximal elements
/// of a union are always among the maximal elements of its parts — i.e. among
/// `⋃ᵢ merge_bases(folded[i], next)`, filtered for domination across the parts.
///
/// Deriving it this way keeps the fold from having to read back an object it
/// wrote, which is what lets a `--dry-run` preview of a criss-cross history
/// write nothing at all.
///
/// Work: one merge-base walk per base already folded, plus — only when MORE
/// than one part contributed candidates — one ancestry walk per candidate pair
/// drawn from DIFFERENT parts (a single part's candidates are already mutually
/// maximal, so they never need checking against each other). The first fold
/// step, which is the whole fold for the common two-base criss-cross, is
/// therefore exactly one walk with no filtering.
///
/// Bounded: the parts are at most [`MAX_VIRTUAL_ANCESTOR_BASES`] (checked
/// here as well as by the caller), and candidate collection stops — with the
/// same refusal — the moment MORE than that many distinct candidates have been
/// seen, BEFORE any pairwise ancestry walk. The maximal set is a subset of the
/// candidates, so this is conservative: a nested history whose candidates
/// exceed the ceiling is refused even if domination would have thinned them.
/// Candidate collection and cross-part domination for
/// [`merge_bases_of_folded`], parameterized by graph reads so the otherwise
/// rare dominated-candidate branch can be exercised on a small in-memory DAG.
/// The knobs every level of the virtual-ancestor fold shares.
#[derive(Clone)]
pub(crate) struct VirtualFold<'a> {
    /// `false` under `--dry-run`: the fold keeps its blobs in memory.
    persist: bool,
    conflict_style: ConflictStyle,
    /// The fold is a merge, so it detects renames like any other (FIX-MG05-02).
    rename_config: &'a MergeRenameConfig,
    default_driver: Option<&'a str>,
    external_merge_runtime: SharedExternalMergeRuntime,
    input_normalization: MergeInputNormalization,
}

/// Fold every merge base of a criss-cross history into ONE virtual ancestor
/// (ADR-MG-04, Git's `merge-ort.c:5313`).
///
/// `persist` is `false` under `--dry-run`: the fold then keeps its blobs in
/// memory and materializes nothing.
/// One level of the fold: merge `bases` pairwise, left to right in hex order,
/// into a single ancestor tree. `depth` is the `call_depth` of the merges this
/// level performs (1 for the bases of the user's merge, 2 for the bases of
/// those, …).
/// Merge one pair of ancestors inside the fold.
///
/// The difference from the user's merge is that this one can never fail: a
/// virtual ancestor is a synthetic input, so every path has to end up with
/// SOME content. Git resolves the same way — a content conflict is recorded
/// with its markers, and a modify/delete selects the original entry while
/// `call_depth` is non-zero (`merge-ort.c` `process_entry`, lines 4374-4381 at
/// git@`3cb9185f6`).
/// Git's D/F rule inside a recursive merge (`merge-ort.c:4120-4198` under
/// `call_depth`): the directory keeps the path and the file moves to
/// `unique_path`, labelled after the temporary branch that held it —
/// `Temporary merge branch 1` for the fold's ours, `2` for its theirs. The
/// "in the way" test is the outer merge's ([`directory_is_in_the_way`]).
/// Turn a conflict inside the fold into an ancestor entry (see
/// [`merge_virtual_items`]).
///
/// Every branch here mirrors Git at `call_depth > 0`, where the answer is never
/// "ask the user":
///
/// * only one side survives (modify/delete) — keep the original, because there
///   is no midpoint between "changed" and "gone" (`merge-ort.c`
///   `process_entry`, lines 4374-4381 at git@`3cb9185f6`);
/// * the two sides are different KINDS of entry, or are not regular files
///   (symlinks) — keep the original, which is *nothing* when there is none
///   (`merge-ort.c` `handle_content_merge`: `result->mode = o->mode;
///   oidcpy(&result->oid, &o->oid)` under `call_depth`);
/// * any side is binary — keep the original's CONTENT, the empty blob when
///   there is no original (`merge-ll.c` `ll_binary_merge` steals `orig` for a
///   virtual ancestor, and `read_mmblob` of a null oid is empty);
/// * otherwise merge the text and record it with its markers.
pub(crate) struct VirtualConflictContext<'a> {
    driver: BuiltinMergeDriver,
    depth: usize,
    fold: VirtualFold<'a>,
}

/// Git's largest input the line-level merge accepts (`xdiff/xdiff.h`
/// `MAX_XDIFF_SIZE`, 1023 MiB). `merge-ll.c` `ll_xdl_merge` hands anything
/// larger to `ll_binary_merge` exactly as it hands NUL-carrying content.
const MAX_XDIFF_SIZE: usize = 1024 * 1024 * 1023;

//
// The flattening path (`commit_tree_split` → `merge_tree_items`) reads every
// tree and lists every leaf of all three inputs before deciding anything —
// O(whole tree) object reads for a merge that may touch one file. The walk
// below is Git's `collect_merge_info_callback` (merge-ort.c:1259) reduced to
// what Libra's engine decides: it descends a directory ONLY when the three
// sides disagree about it, adopts a subtree verbatim when one side equals the
// base (the other side's subtree IS the result there), and skips a directory
// all three agree on without opening it. Leaves still go through
// `resolve_three_way`, so the resolution set is the flattening path's.
// ---------------------------------------------------------------------------

/// Where the incremental walk reads tree objects from. The object store is the
/// real source; unit tests supply an in-memory graph that COUNTS reads, which
/// is how the pruning guarantees (G1/G2) are asserted rather than assumed.
pub(crate) trait TreeSource {
    fn tree(&mut self, id: &ObjectHash) -> Result<Tree, PullMergeError>;
}

/// Tree objects read from the object store by every [`ObjectStoreTrees`] in
/// this process — the preflight gate's and the engine's alike — so the
/// `LIBRA_TEST_MERGE_TREE_STATS` seam reports the whole production read set
/// of a merge, not one pass of it.
static MERGE_TREE_STORE_READS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Object-store [`TreeSource`], one read per tree id per walk.
struct ObjectStoreTrees {
    cache: HashMap<ObjectHash, Tree>,
    /// Object-store read ATTEMPTS so far (cache hits excluded; a failed load
    /// counts, it was still a read) — what the `LIBRA_TEST_MERGE_TREE_STATS`
    /// seam reports for the production walk.
    reads: usize,
    /// Whether `refs/replace` substitutions apply to the trees read. The merge
    /// walk and its gate read RAW — matching the flattening path's `Tree::load`
    /// for nested trees — while the `--dry-run` availability probe reads
    /// replacement-aware, matching the checkout it stands in for
    /// (`reset::rebuild_index_from_tree` uses `load_object`). A source is one
    /// or the other for its whole life; the two views are never mixed in one
    /// cache.
    replacement_aware: bool,
}

impl ObjectStoreTrees {
    fn new() -> Self {
        Self {
            cache: HashMap::new(),
            reads: 0,
            replacement_aware: false,
        }
    }

    /// The checkout's view of trees, for the preview probe.
    fn as_checkout_sees_them() -> Self {
        Self {
            replacement_aware: true,
            ..Self::new()
        }
    }
}

impl TreeSource for ObjectStoreTrees {
    fn tree(&mut self, id: &ObjectHash) -> Result<Tree, PullMergeError> {
        if let Some(tree) = self.cache.get(id) {
            return Ok(tree.clone());
        }
        // Counted as an attempt before the load: a failed read was a read.
        self.reads += 1;
        MERGE_TREE_STORE_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let loaded = if self.replacement_aware {
            load_object(id)
        } else {
            // RAW, exactly like the flattening path's `Tree::load`:
            // `refs/replace` substitutions are not applied to merge inputs on
            // either path, so the two paths see — and record — the same ids.
            load_object_raw(id)
        };
        let tree: Tree = loaded.map_err(|error| PullMergeError::TreeLoad {
            tree_id: id.to_string(),
            detail: error.to_string(),
        })?;
        self.cache.insert(*id, tree.clone());
        Ok(tree)
    }
}

/// One side's view of a directory entry during the walk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct WalkEntry {
    id: ObjectHash,
    mode: TreeItemMode,
}

impl WalkEntry {
    fn is_tree(self) -> bool {
        self.mode == TreeItemMode::Tree
    }

    fn leaf(self) -> MergeTreeEntry {
        MergeTreeEntry {
            hash: self.id,
            mode: self.mode,
        }
    }
}

/// What the incremental walk produced for one merge.
///
/// `merged` holds leaves AND adopted subtrees: an entry whose mode is
/// [`TreeItemMode::Tree`] names a whole subtree taken verbatim from one side,
/// which `create_tree_from_items_map` writes as-is. Consumers that need leaves
/// (the conflict-path index, the untracked-collision check) expand adopted
/// subtrees with [`expand_adopted_subtrees`] — reading the ADOPTED side only,
/// never the side that equalled the base.
#[derive(Debug)]
struct IncrementalMergeResult {
    merged: HashMap<PathBuf, MergeTreeEntry>,
    conflicts: Vec<(PathBuf, ConflictKind)>,
    /// Paths whose resolution differs from `ours`, for `files_changed`. Adopted
    /// subtrees contribute through [`pruned_subtree_diff`] against ours' subtree.
    changed_paths: usize,
    /// Subtrees adopted from theirs (or added by theirs) in place of what ours
    /// had there — `(path, ours' entry if any, adopted entry)` — recorded at
    /// adoption time so the ADR-MG-01 scan never looks anything up again.
    adopted_from_theirs: Vec<(PathBuf, Option<WalkEntry>, WalkEntry)>,
    /// Paths that are a FILE on one side and a DIRECTORY on another —
    /// `(path, side holding the file, base's file if any)` — resolved into
    /// D/F conflicts by [`resolve_df_conflicts`] once the whole result is known
    /// (only a directory whose contents SURVIVE is "in the way").
    df_candidates: Vec<DfCandidate>,
    /// MG-05 rename candidates, `[ours, theirs]`: paths the side DELETED
    /// relative to the base (with the base entry and whatever the other side
    /// still has there) and paths it ADDED. Collected while the walk and its
    /// pruned subtree diffs already visit the differing paths, so COLLECTION
    /// itself costs no reads beyond what MG-03 already performs. The deferred
    /// enumeration is the part that can read more; see `unexplored`.
    rename_sources: [Vec<(PathBuf, MergeTreeEntry, Option<MergeTreeEntry>)>; 2],
    rename_dests: [Vec<(PathBuf, MergeTreeEntry)>; 2],
    /// Subtrees the pruned walk deliberately did NOT open, which may hold
    /// rename candidates.
    ///
    /// This is where detection can read more than MG-03 did, so the contract is
    /// exact (Codex R10): they are enumerated only if that side turns out to
    /// have both a possible source AND a possible destination — with neither,
    /// the merge reads exactly what MG-03 read — and enumerating opens only the
    /// subtrees that DIFFER on that side, which is that side's own diff against
    /// the base and precisely what per-side rename detection has to read (Git's
    /// detection reads each side's full diff too). Subtrees identical on both
    /// sides are never opened, so MG-03's pruning survives everywhere a rename
    /// cannot reach. Pinned by
    /// `tree::rename_collection_reads_only_the_subtrees_that_differ`.
    unexplored: [Vec<Unexplored>; 2],
    /// Whether the walk should collect the two lists above at all.
    collect_renames: bool,
}

/// Read one directory of each side (where present) into name-keyed maps.
fn read_walk_level(
    source: &mut dyn TreeSource,
    sides: [Option<WalkEntry>; 3],
) -> Result<[BTreeMap<String, WalkEntry>; 3], PullMergeError> {
    let mut levels: [BTreeMap<String, WalkEntry>; 3] = Default::default();
    // Identical tree ids are read once and shared: the object is the same.
    let mut loaded: HashMap<ObjectHash, BTreeMap<String, WalkEntry>> = HashMap::new();
    for (index, side) in sides.iter().enumerate() {
        let Some(entry) = side.filter(|entry| entry.is_tree()) else {
            continue;
        };
        if let Some(level) = loaded.get(&entry.id) {
            levels[index] = level.clone();
            continue;
        }
        let tree = source.tree(&entry.id)?;
        let level: BTreeMap<String, WalkEntry> = tree
            .tree_items
            .iter()
            .map(|item| {
                (
                    item.name.clone(),
                    WalkEntry {
                        id: item.id,
                        mode: item.mode,
                    },
                )
            })
            .collect();
        loaded.insert(entry.id, level.clone());
        levels[index] = level;
    }
    Ok(levels)
}

/// Git's `collect_merge_info_callback` shape: walk the three trees together,
/// deciding each directory from its three ids before (and instead of) opening
/// it wherever possible.
fn incremental_merge_walk(
    source: &mut dyn TreeSource,
    dir: &Path,
    sides: [Option<WalkEntry>; 3],
    context: &mut TreeMergeContext<'_>,
    out: &mut IncrementalMergeResult,
) -> Result<(), PullMergeError> {
    let levels = read_walk_level(source, sides)?;
    let mut names: BTreeSet<&String> = BTreeSet::new();
    for level in &levels {
        names.extend(level.keys());
    }
    for name in names {
        let path = dir.join(name);
        let entry = |index: usize| levels[index].get(name).copied();
        let (base, ours, theirs) = (entry(0), entry(1), entry(2));
        let all_trees = |entries: &[Option<WalkEntry>]| {
            entries
                .iter()
                .all(|entry| entry.is_none_or(|entry| entry.is_tree()))
        };

        // Gitlinks are never merged (ADR-MG-01). `incremental_gitlink_gate` has
        // already refused every pointer the three sides disagree about, so a
        // gitlink reached here is the same on all three sides: carry it through
        // verbatim, exactly as the flattening path does.
        let is_gitlink = |entry: Option<WalkEntry>| {
            entry.is_some_and(|entry| entry.mode == TreeItemMode::Commit)
        };
        if is_gitlink(base) || is_gitlink(ours) || is_gitlink(theirs) {
            if let (Some(b), Some(o), Some(t)) = (base, ours, theirs)
                && b == o
                && o == t
            {
                out.merged.insert(path, o.leaf());
            }
            continue;
        }

        if all_trees(&[base, ours, theirs])
            && (base.is_some() || ours.is_some() || theirs.is_some())
        {
            // Directory on every present side. Decide from the three ids.
            match (base, ours, theirs) {
                // All three agree: nothing under here can differ. Not opened.
                (Some(b), Some(o), Some(t)) if b == o && o == t => {
                    out.merged.insert(path, o.leaf());
                }
                // Ours equals base: theirs' subtree is the result, verbatim.
                (Some(b), Some(o), Some(t)) if b == o => {
                    out.merged.insert(path.clone(), t.leaf());
                    out.adopted_from_theirs.push((path, Some(o), t));
                }
                // Theirs equals base: ours' subtree is the result, verbatim.
                (Some(b), Some(o), Some(t)) if b == t => {
                    out.note_unexplored(
                        MergeSide::Ours,
                        &path,
                        Some(t),
                        Some(o),
                        UnexploredKind::Both,
                        // `theirs` equals the base here, so `left` IS the
                        // other side.
                        true,
                    );
                    out.merged.insert(path, o.leaf());
                }
                // Both sides made the SAME change: take it, verbatim. Both
                // sides could have made the same rename in there; recording
                // both candidates lets the rename pass move their base to the
                // shared destination and run a normal three-way merge there.
                (base_entry, Some(o), Some(t)) if o == t => {
                    for side in [MergeSide::Ours, MergeSide::Theirs] {
                        // `left` is the BASE: the other side equals this one,
                        // so it does not hold what the base held.
                        out.note_unexplored(
                            side,
                            &path,
                            base_entry,
                            Some(o),
                            UnexploredKind::Both,
                            false,
                        );
                    }
                    out.merged.insert(path, o.leaf());
                }
                // Added on one side only (no base): take it, verbatim.
                (None, Some(o), None) => {
                    out.note_unexplored(
                        MergeSide::Ours,
                        &path,
                        None,
                        Some(o),
                        UnexploredKind::DestsOnly,
                        true,
                    );
                    out.merged.insert(path, o.leaf());
                }
                (None, None, Some(t)) => {
                    out.merged.insert(path.clone(), t.leaf());
                    out.adopted_from_theirs.push((path, None, t));
                }
                // Deleted on one side, untouched on the other: gone.
                (Some(b), Some(o), None) if b == o => {
                    let mut gone = SubtreeDiff::default();
                    pruned_subtree_diff(source, &path, Some(o), None, &mut gone)?;
                    out.changed_paths += gone.changed_leaves;
                    out.note_subtree_candidates(MergeSide::Theirs, gone, true);
                }
                (Some(b), None, Some(t)) if b == t => {
                    out.note_unexplored(
                        MergeSide::Ours,
                        &path,
                        Some(t),
                        None,
                        UnexploredKind::SourcesOnly,
                        // `theirs` equals the base, so `left` IS the other side.
                        true,
                    );
                }
                // Anything else needs the entries: recurse.
                _ => incremental_merge_walk(source, &path, [base, ours, theirs], context, out)?,
            }
            continue;
        }

        if base.is_some_and(|entry| entry.is_tree())
            || ours.is_some_and(|entry| entry.is_tree())
            || theirs.is_some_and(|entry| entry.is_tree())
        {
            // A directory on some side and a file on another. The flattening
            // path saw the directory's leaves and the file as unrelated paths;
            // reproduce that exactly: recurse into the tree sides with the
            // file sides absent, and resolve the file with the tree sides
            // absent.
            let tree_sides =
                [base, ours, theirs].map(|entry| entry.filter(|entry| entry.is_tree()));
            incremental_merge_walk(source, &path, tree_sides, context, out)?;
            let file_sides =
                [base, ours, theirs].map(|entry| entry.filter(|entry| !entry.is_tree()));
            resolve_walk_leaf(&path, file_sides, context, out)?;
            // MG-04: remember which SIDE holds the file; whether the directory
            // is actually in the way is decided once the result is complete.
            let file = match (file_sides[1], file_sides[2]) {
                (Some(ours), None) => Some((MergeSide::Ours, ours.leaf())),
                (None, Some(theirs)) => Some((MergeSide::Theirs, theirs.leaf())),
                _ => None,
            };
            if let Some((file_side, file)) = file {
                out.df_candidates.push(DfCandidate {
                    path,
                    file_side,
                    file,
                    base_file: file_sides[0].map(WalkEntry::leaf),
                    // Anything at all on the base side — file or directory.
                    base_present: base.is_some(),
                });
            }
            continue;
        }

        resolve_walk_leaf(&path, [base, ours, theirs], context, out)?;
    }
    Ok(())
}

/// What a subtree the walk skipped could contribute to rename detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnexploredKind {
    /// Only the base has it: every leaf inside is a rename SOURCE.
    SourcesOnly,
    /// Only this side has it: every leaf inside is a rename DESTINATION.
    DestsOnly,
    /// The side changed it: leaves may be either.
    Both,
}

/// A subtree the pruned walk resolved without opening (MG-03), remembered so
/// rename detection can look inside — but only when it must.
#[derive(Debug, Clone)]
struct Unexplored {
    path: PathBuf,
    /// The diff the enumeration would run: base-ish side, then this side.
    left: Option<WalkEntry>,
    right: Option<WalkEntry>,
    kind: UnexploredKind,
    /// Does the OTHER side of the merge still hold what `left` holds?
    ///
    /// Almost everywhere `left` IS the other side (it equals the base there,
    /// which is why the walk could skip the subtree). The exception is the
    /// branch where both sides made the SAME change: `left` is the base and
    /// the other side is byte-identical to THIS side, so a path this side
    /// deleted is gone on the other side too. Recording the base entry as the
    /// other side's there let a rename whose source both sides deleted escape
    /// the rename/delete check, which the flattening engine reports.
    other_holds_left: bool,
}

impl IncrementalMergeResult {
    fn note_unexplored(
        &mut self,
        side: MergeSide,
        path: &Path,
        left: Option<WalkEntry>,
        right: Option<WalkEntry>,
        kind: UnexploredKind,
        other_holds_left: bool,
    ) {
        if !self.collect_renames {
            return;
        }
        let index = match side {
            MergeSide::Ours => 0,
            MergeSide::Theirs => 1,
        };
        self.unexplored[index].push(Unexplored {
            path: path.to_path_buf(),
            left,
            right,
            kind,
            other_holds_left,
        });
    }

    /// MG-05: note a leaf that one side deleted (a rename source) or added (a
    /// rename destination), with the entries the fix-up will need.
    fn note_rename_candidates(&mut self, path: &Path, sides: [Option<MergeTreeEntry>; 3]) {
        if !self.collect_renames {
            return;
        }
        let [base, ours, theirs] = sides;
        for (index, (side, other)) in [(ours, theirs), (theirs, ours)].into_iter().enumerate() {
            match (base, side) {
                (Some(base_entry), None) => self.rename_sources[index].push((
                    path.to_path_buf(),
                    base_entry,
                    // Only a FILE on the other side can take part in the
                    // three-way match at the new path.
                    other.filter(|entry| entry.mode != TreeItemMode::Tree),
                )),
                (None, Some(entry)) => self.rename_dests[index].push((path.to_path_buf(), entry)),
                _ => {}
            }
        }
    }

    /// The same, for every leaf of a subtree only one side has or changed:
    /// inside such a subtree the OTHER side equals the base, so the entries
    /// the fix-up needs are exactly the diff's.
    fn note_subtree_candidates(
        &mut self,
        side: MergeSide,
        diff: SubtreeDiff,
        other_holds_left: bool,
    ) {
        if !self.collect_renames {
            return;
        }
        let index = match side {
            MergeSide::Ours => 0,
            MergeSide::Theirs => 1,
        };
        for (path, entry) in diff.left_only {
            let other = if other_holds_left { Some(entry) } else { None };
            self.rename_sources[index].push((path, entry, other));
        }
        for (path, entry) in diff.right_only {
            self.rename_dests[index].push((path, entry));
        }
    }
}

/// Leaves go through the same [`resolve_three_way`] the flattening path uses,
/// so the two paths cannot disagree about a file.
fn resolve_walk_leaf(
    path: &Path,
    sides: [Option<WalkEntry>; 3],
    context: &mut TreeMergeContext<'_>,
    out: &mut IncrementalMergeResult,
) -> Result<(), PullMergeError> {
    let [base, ours, theirs] = sides.map(|entry| entry.map(WalkEntry::leaf));
    if base.is_none() && ours.is_none() && theirs.is_none() {
        return Ok(());
    }
    out.note_rename_candidates(path, [base, ours, theirs]);
    let resolution =
        resolve_three_way(path, base.as_ref(), ours.as_ref(), theirs.as_ref(), context)?;
    match resolution {
        MergeResolution::Use(entry) => {
            if ours != Some(entry) {
                out.changed_paths += 1;
            }
            out.merged.insert(path.to_path_buf(), entry);
        }
        MergeResolution::Delete => {
            if ours.is_some() {
                out.changed_paths += 1;
            }
        }
        MergeResolution::Conflict(kind) => {
            // A conflicted path is absent from the merged map, so the flattening
            // path's count (`count_item_map_changes` of ours vs merged) sees it
            // as changed whenever ours had an entry there. Same rule here.
            if ours.is_some() {
                out.changed_paths += 1;
            }
            out.conflicts.push((path.to_path_buf(), kind));
        }
    }
    Ok(())
}

/// What one pruned pass over two differing subtrees reports.
#[derive(Default)]
struct SubtreeDiff {
    /// Leaf paths that differ (a path present on one side only counts once, a
    /// path differing on both sides counts once) — `files_changed`'s share for
    /// an adopted subtree.
    changed_leaves: usize,
    /// MG-05: leaves only the LEFT side has (rename sources) and leaves only
    /// the RIGHT side has (rename destinations), recorded while the diff is
    /// already walking the differing paths — so rename candidates inside an
    /// adopted subtree cost nothing beyond this diff.
    left_only: Vec<(PathBuf, MergeTreeEntry)>,
    right_only: Vec<(PathBuf, MergeTreeEntry)>,
}

/// Count differing leaves between two subtrees opening ONLY the directories
/// whose ids differ — never a subtree the two sides share — so an adopted
/// subtree costs each differing directory one read per side and nothing more.
/// (Gitlink arbitration is NOT this function's job: `incremental_gitlink_gate`
/// runs before the walk and has already refused every disagreeing pointer.)
fn pruned_subtree_diff(
    source: &mut dyn TreeSource,
    path: &Path,
    left: Option<WalkEntry>,
    right: Option<WalkEntry>,
    out: &mut SubtreeDiff,
) -> Result<(), PullMergeError> {
    match (left, right) {
        (Some(l), Some(r)) if l == r => return Ok(()),
        (None, None) => return Ok(()),
        _ => {}
    }
    let tree = |entry: Option<WalkEntry>| entry.is_none_or(|entry| entry.is_tree());
    if !(tree(left) && tree(right)) {
        // A file on at least one side: the file is one changed path; a tree on
        // the other side contributes every leaf beneath it.
        let mut leaves = 0;
        for (index, side) in [left, right].into_iter().enumerate() {
            match side {
                Some(entry) if entry.is_tree() => {
                    let mut sub = SubtreeDiff::default();
                    pruned_subtree_diff(source, path, None, Some(entry), &mut sub)?;
                    leaves += sub.changed_leaves;
                    // Everything under a one-sided tree belongs to that side.
                    if index == 0 {
                        out.left_only.append(&mut sub.right_only);
                    } else {
                        out.right_only.append(&mut sub.right_only);
                    }
                }
                Some(entry) => {
                    leaves += 1;
                    // A FILE the other side does not have AS A FILE — the other
                    // side may hold nothing there, or a directory (an empty
                    // marker included). Git pairs such a path too: verified
                    // with `git merge-tree`, where `old.txt` moves onto a path
                    // that was an empty tree and the merge stays clean.
                    let opposite_is_file =
                        [left, right][1 - index].is_some_and(|other| !other.is_tree());
                    if !opposite_is_file {
                        if index == 0 {
                            out.left_only.push((path.to_path_buf(), entry.leaf()));
                        } else {
                            out.right_only.push((path.to_path_buf(), entry.leaf()));
                        }
                    }
                }
                None => {}
            }
        }
        if left.is_some_and(|e| !e.is_tree()) && right.is_some_and(|e| !e.is_tree()) {
            leaves -= 1; // the same path differing on both sides is ONE change
        }
        out.changed_leaves += leaves;
        return Ok(());
    }
    let levels = read_walk_level(source, [left, right, None])?;
    let mut names: BTreeSet<&String> = BTreeSet::new();
    names.extend(levels[0].keys());
    names.extend(levels[1].keys());
    for name in names {
        pruned_subtree_diff(
            source,
            &path.join(name),
            levels[0].get(name).copied(),
            levels[1].get(name).copied(),
            out,
        )?;
    }
    Ok(())
}

/// Replace EVERY subtree entry in `items` — adopted from theirs, kept from ours,
/// or agreed by all three — with its leaves. Used by consumers that need
/// per-file entries: the conflict path's index lists every file, so this reads
/// every carried subtree there (the conflict path is O(tree) in reads, like the
/// checkout on the clean path). The untracked-collision check passes only the
/// colliding subtrees, so it reads just those.
fn expand_adopted_subtrees(
    source: &mut dyn TreeSource,
    items: &mut HashMap<PathBuf, MergeTreeEntry>,
) -> Result<(), PullMergeError> {
    let subtrees: Vec<(PathBuf, ObjectHash)> = items
        .iter()
        .filter(|(_, entry)| entry.mode == TreeItemMode::Tree)
        .map(|(path, entry)| (path.clone(), entry.hash))
        .collect();
    for (dir, id) in subtrees {
        items.remove(&dir);
        let mut stack = vec![(dir, id)];
        while let Some((prefix, tree_id)) = stack.pop() {
            let tree = source.tree(&tree_id)?;
            for item in &tree.tree_items {
                let path = prefix.join(&item.name);
                if item.mode == TreeItemMode::Tree {
                    stack.push((path, item.id));
                } else {
                    items.insert(
                        path,
                        MergeTreeEntry {
                            hash: item.id,
                            mode: item.mode,
                        },
                    );
                }
            }
        }
    }
    Ok(())
}

/// Whether the incremental walk is in effect. Production: always. Tests may
/// force the flattening path with `LIBRA_TEST=1` plus
/// `LIBRA_TEST_MERGE_TREE_WALK=flat` — the same sentinel-gated failpoint shape
/// `am` and `stash` use — which is how the two paths are compared (G3/G4).
fn incremental_tree_walk_enabled() -> bool {
    incremental_tree_walk_enabled_for(
        std::env::var_os("LIBRA_TEST").as_deref(),
        std::env::var_os("LIBRA_TEST_MERGE_TREE_WALK").as_deref(),
    )
}

/// The pure half of [`incremental_tree_walk_enabled`]: only the exact pair
/// `LIBRA_TEST=<set>` + `LIBRA_TEST_MERGE_TREE_WALK=flat` selects the flattening
/// path; anything else — including `flat` WITHOUT the test sentinel — keeps the
/// incremental walk, so a stray variable can never change a production merge.
fn incremental_tree_walk_enabled_for(
    test_sentinel: Option<&std::ffi::OsStr>,
    walk_mode: Option<&std::ffi::OsStr>,
) -> bool {
    !(test_sentinel.is_some() && walk_mode.is_some_and(|mode| mode == "flat"))
}

/// Test seam (`LIBRA_TEST=1` + `LIBRA_TEST_MERGE_TREE_STATS=<file>`, the same
/// sentinel shape as the failpoints): record which tree walk the PRODUCTION
/// merge took and how many tree objects the whole merge read from the object
/// store — the preflight gate's pass AND the engine's pass (each has its own
/// per-pass cache, so the changed-path set is read once per pass) — so the
/// pruning guarantees can be asserted through the CLI rather than only on an
/// in-memory graph. Written at each EXIT of the incremental engine, after its
/// last source-backed consumer (the untracked-collision rechecks, the
/// conflict-path expansion, the preview's availability probe). Inert without
/// both variables; a failure to write the file is ignored (it is evidence,
/// never behaviour).
fn report_incremental_walk_stats() {
    report_tree_walk_stats(
        "incremental",
        Some(MERGE_TREE_STORE_READS.load(std::sync::atomic::Ordering::Relaxed)),
    );
}

fn report_tree_walk_stats(walk: &str, tree_reads: Option<usize>) {
    if std::env::var_os("LIBRA_TEST").is_none() {
        return;
    }
    let Some(path) = std::env::var_os("LIBRA_TEST_MERGE_TREE_STATS") else {
        return;
    };
    let stats = serde_json::json!({ "walk": walk, "tree_reads": tree_reads });
    let _ = fs::write(path, stats.to_string());
}

/// Run the incremental walk over three root trees, gate first.
///
/// **Unopened-tree invariant.** Every tree object the result references but
/// this function never opened is already referenced by `ours` (HEAD). Proof:
/// the gate recurses into every directory the three sides do not all agree
/// on, so a directory it leaves unopened has the same id on all present sides
/// — in particular on ours; inside an adopted-from-theirs subtree the same
/// holds one level down (the gate stopped only where theirs' nested tree equals
/// base's, and base's equals ours' there). Newly added directories have no
/// counterpart and are enumerated in full. Consequently the merge can never
/// introduce an unreadable tree the flattening path would have caught: a
/// missing tree the walk did not open is pre-existing corruption of the
/// checked-out commit, failing identically on both paths at checkout. This is
/// what lets the result carry subtrees by id without a validation pass whose
/// cost would be the size of the repository (`unopened_trees_are_heads_own`
/// pins it). Availability — as opposed to ownership — is settled by the
/// clean path's write ORDER: the checkout, which reads every carried tree,
/// runs before the commit and HEAD are written. `None` for `base` is the virtual empty tree of
/// an unrelated-history merge.
fn incremental_merge_trees(
    source: &mut dyn TreeSource,
    base: Option<ObjectHash>,
    ours: ObjectHash,
    theirs: ObjectHash,
    context: &mut TreeMergeContext<'_>,
    collect_renames: bool,
) -> Result<(IncrementalMergeResult, GitlinkEntries), PullMergeError> {
    let root = |id: ObjectHash| WalkEntry {
        id,
        mode: TreeItemMode::Tree,
    };
    let sides = [base.map(root), Some(root(ours)), Some(root(theirs))];
    // ADR-MG-01 FIRST, read-only: refuse before the merge walk can persist a
    // single auto-merged blob. The gate opens exactly the directories the walk
    // would (those the sides disagree about), so with a caching source the walk
    // re-reads none of them from the object store.
    let passthrough = incremental_gitlink_gate(source, &sides)?;
    let mut out = IncrementalMergeResult {
        merged: HashMap::new(),
        conflicts: Vec::new(),
        changed_paths: 0,
        adopted_from_theirs: Vec::new(),
        df_candidates: Vec::new(),
        rename_sources: [Vec::new(), Vec::new()],
        rename_dests: [Vec::new(), Vec::new()],
        unexplored: [Vec::new(), Vec::new()],
        collect_renames,
    };
    incremental_merge_walk(source, Path::new(""), sides, context, &mut out)?;
    // `files_changed` for adopted subtrees: one pruned diff each, against what
    // ours had there.
    let adopted = std::mem::take(&mut out.adopted_from_theirs);
    for (dir, replaced, adopted_entry) in &adopted {
        let mut scan = SubtreeDiff::default();
        pruned_subtree_diff(source, dir, *replaced, Some(*adopted_entry), &mut scan)?;
        out.changed_paths += scan.changed_leaves;
        out.note_subtree_candidates(MergeSide::Theirs, scan, true);
    }
    out.adopted_from_theirs = adopted;
    // MG-05 (Codex R2): open the subtrees the walk skipped ONLY for a side
    // that has both a possible rename source and a possible destination — a
    // merge without renames reads exactly what MG-03 read. When both are
    // present, `pruned_subtree_diff` opens only the subtrees that DIFFER on
    // that side (see `unexplored` for the measured contract).
    for index in 0..2 {
        let side = if index == 0 {
            MergeSide::Ours
        } else {
            MergeSide::Theirs
        };
        let deferred = std::mem::take(&mut out.unexplored[index]);
        let may_hold = |kind: UnexploredKind, wanted: UnexploredKind| {
            kind == wanted || kind == UnexploredKind::Both
        };
        let has_source = !out.rename_sources[index].is_empty()
            || deferred
                .iter()
                .any(|entry| may_hold(entry.kind, UnexploredKind::SourcesOnly));
        let has_dest = !out.rename_dests[index].is_empty()
            || deferred
                .iter()
                .any(|entry| may_hold(entry.kind, UnexploredKind::DestsOnly));
        if !(has_source && has_dest) {
            continue;
        }
        for entry in deferred {
            let mut diff = SubtreeDiff::default();
            pruned_subtree_diff(source, &entry.path, entry.left, entry.right, &mut diff)?;
            out.note_subtree_candidates(side, diff, entry.other_holds_left);
        }
    }
    // The D/F collisions the walk recorded are NOT settled here: on this
    // engine the result is not complete until the rename fix-up has run.
    // `settle_incremental_df_conflicts` is the caller's job.
    Ok((out, passthrough))
}

/// Settle the D/F collisions the pruned walk recorded, once the result really
/// is complete — which on this engine means AFTER the rename fix-up, not at
/// the end of the walk.
///
/// An accepted rename can move the last file out of a directory the other side
/// replaced with a file, and the collision then does not exist. Measured on
/// git 2.50.1 with base `dir/y` + `new/child`, ours editing `new/child`, and
/// theirs renaming `dir/y` to `new` and `new/child` to `a`: accepting
/// `new/child` -> `a` empties `new/`, and `git merge` (like
/// `git merge-tree --write-tree --messages`) merges cleanly, holding `a` and a
/// plain file `new`. Settling before the fix-up instead reported
/// `CONFLICT (file/directory) ... moving it to new~theirs`, which the
/// flattening engine — whose order has always been renames, resolve, D/F —
/// never did.
fn settle_incremental_df_conflicts(
    source: &mut dyn TreeSource,
    merged: &mut HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &mut Vec<(PathBuf, ConflictKind)>,
    candidates: Vec<DfCandidate>,
    files_changed: &mut usize,
) -> Result<(), PullMergeError> {
    // A carried subtree beneath a collision has to be read to know whether it
    // holds a file at all (only collisions pay this).
    let mut has_file = |id: &ObjectHash| subtree_holds_a_file(source, id);
    let delta = resolve_df_conflicts(merged, conflicts, candidates, &mut has_file)?;
    *files_changed = files_changed.saturating_add_signed(delta);
    Ok(())
}

/// MG-05: how merge asks [`rename_detect`] for per-side renames.
///
/// Git runs detection once per side of the merge (`merge-ort.c:3429`
/// `detect_regular_renames`) over the paths that side ADDED against the paths
/// it DELETED relative to the merge base, then rewrites the third side's
/// entries onto the new path (`:2913` `process_renames`).
#[derive(Debug, Clone)]
pub(crate) struct MergeRenameConfig {
    enabled: bool,
    threshold: u32,
    rename_limit: usize,
    directory_renames: DirectoryRenameMode,
}

/// Git's three directory-rename modes (`merge.directoryRenames`). `conflict`
/// is the default: infer the destination, but leave every relocated path
/// unmerged so the user explicitly confirms it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectoryRenameMode {
    False,
    Conflict,
    True,
}

/// Git's effective `merge.renameLimit` when the value is unset or <= 0
/// (`merge-ort.c:3452-3453`, git@3cb9185f6). Git starts the option at -1
/// (`:5504`), so "unset", `0` and any negative all land here.
const GIT_MERGE_RENAME_LIMIT_DEFAULT: usize = 7000;

impl Default for MergeRenameConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Git's default similarity index: 50% on the 0..=60000 scale.
            threshold: 30_000,
            // Git's `merge.renameLimit` default, read straight from its own
            // source: merge-ort.c:3452-3453 maps any value <= 0 (including
            // "unset", which starts at -1 on :5504) to 7000. Measured too —
            // `git -c merge.renameLimit=0` detects renames a 30-path merge
            // needs, so `0` is the default and not "no cap".
            rename_limit: GIT_MERGE_RENAME_LIMIT_DEFAULT,
            directory_renames: DirectoryRenameMode::Conflict,
        }
    }
}

/// `merge.renames` falling back to `diff.renames`, and `merge.renameLimit`
/// falling back to `diff.renameLimit` — the same cascade Git uses, read
/// through the STRICT cascaded reader (`--local` through `--system`, the same
/// one `status` and `diff` use for their rename keys) and parsed with Git's
/// own boolean and integer rules: an unparseable value is an error, never a
/// silent "detection on".
async fn merge_rename_config() -> Result<MergeRenameConfig, PullMergeError> {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, parse_git_config_int,
        read_cascaded_config_value_strict,
    };

    async fn read(key: &str) -> Result<Option<String>, PullMergeError> {
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
            .await
            .map_err(|error| PullMergeError::RenameConfigRead {
                key: key.to_string(),
                detail: format!("{error:#}"),
            })
    }
    async fn first(keys: [&str; 2]) -> Result<Option<(String, String)>, PullMergeError> {
        for key in keys {
            if let Some(value) = read(key).await? {
                return Ok(Some((key.to_string(), value)));
            }
        }
        Ok(None)
    }

    let mut config = MergeRenameConfig::default();
    if let Some((key, value)) = first(["merge.renames", "diff.renames"]).await? {
        let trimmed = value.trim();
        config.enabled = match trimmed.to_ascii_lowercase().as_str() {
            // Git accepts these and treats them as "renames on, plus copies";
            // Libra detects no copies, so renames stay on.
            "copy" | "copies" => true,
            _ => parse_git_config_bool(trimmed).ok_or_else(|| {
                PullMergeError::InvalidRenameConfig {
                    key,
                    value: value.clone(),
                    expected: "true, false, copy or copies",
                }
            })?,
        };
    }
    if let Some((key, value)) = first(["merge.renameLimit", "diff.renameLimit"]).await? {
        // Git's integer suffixes are case-insensitive (`1K` == `1k`), and the
        // shared parser wants them lowercase — as `status` and `diff` do.
        // Git accepts any integer here and maps everything <= 0 onto its
        // default — `0` is NOT "no cap", and a negative value is Git's own
        // "unset" sentinel rather than an error (`merge-ort.c:3452-3453`,
        // `:5504`). Only a value that is not an integer at all is fatal, which
        // is what Git reports as `bad numeric config value`.
        let parsed = parse_git_config_int(&value.trim().to_ascii_lowercase()).ok_or_else(|| {
            PullMergeError::InvalidRenameConfig {
                key,
                value: value.clone(),
                expected: "an integer",
            }
        })?;
        config.rename_limit = usize::try_from(parsed)
            .ok()
            .filter(|limit| *limit > 0)
            .unwrap_or(GIT_MERGE_RENAME_LIMIT_DEFAULT);
    }
    if let Some(value) = read("merge.directoryRenames").await? {
        let trimmed = value.trim();
        config.directory_renames = match trimmed.to_ascii_lowercase().as_str() {
            "conflict" => DirectoryRenameMode::Conflict,
            _ => match parse_git_config_bool(trimmed) {
                Some(true) => DirectoryRenameMode::True,
                Some(false) => DirectoryRenameMode::False,
                None => {
                    return Err(PullMergeError::InvalidRenameConfig {
                        key: "merge.directoryRenames".to_string(),
                        value,
                        expected: "true, false or conflict",
                    });
                }
            },
        };
    }
    Ok(config)
}

/// Blob content for the rename engine. A merge compares two committed trees,
/// so there is no working-tree side — but there IS a virtual ancestor whose
/// blobs a `--dry-run` keeps in memory only (MG-02), and those must score
/// exactly like the real merge's. Reads go through the same bounded,
/// deadline-carrying reader `diff` uses, shared across both sides of the merge
/// and cached by object id so a blob is read at most once per merge.
pub(crate) struct MergeRenameReader {
    objects: rename_detect::ObjectReadBudget,
    cache: HashMap<ObjectHash, std::rc::Rc<Vec<u8>>>,
}

impl MergeRenameReader {
    fn new() -> Self {
        Self {
            objects: rename_detect::ObjectReadBudget::new(
                u64::MAX,
                u64::MAX,
                u32::MAX,
                rename_detect::OBJECT_READ_DEADLINE,
            ),
            cache: HashMap::new(),
        }
    }

    fn content(
        &mut self,
        entry: &MergeTreeEntry,
        virtual_blobs: &VirtualBlobs,
    ) -> rename_detect::ContentOutcome {
        if let Some(bytes) = self.cache.get(&entry.hash) {
            return rename_detect::ContentOutcome::Content(bytes.clone());
        }
        // A blob the recursive fold synthesized lives only in memory under
        // `--dry-run`; scoring must see it, or a preview would pair renames
        // differently from the merge it previews.
        if let Some(data) = virtual_blobs.get(&entry.hash) {
            let bytes = std::rc::Rc::new(data.clone());
            self.cache.insert(entry.hash, bytes.clone());
            return rename_detect::ContentOutcome::Content(bytes);
        }
        match self.objects.read_blob_tracked(&entry.hash) {
            (rename_detect::ContentOutcome::Content(bytes), _) => {
                self.cache.insert(entry.hash, bytes.clone());
                rename_detect::ContentOutcome::Content(bytes)
            }
            // A COMPLETED skip means the worker structurally cannot serve the
            // object (local-only, frame-capped); fall back in-process exactly
            // as `diff` does. A TRANSPORT skip keeps the killable bound final.
            (
                rename_detect::ContentOutcome::Skipped(reason),
                rename_detect::ObjectReadProvenance::Completed,
            ) => match load_object::<Blob>(&entry.hash) {
                Ok(blob) => {
                    let bytes = std::rc::Rc::new(blob.data);
                    self.cache.insert(entry.hash, bytes.clone());
                    rename_detect::ContentOutcome::Content(bytes)
                }
                Err(_) => rename_detect::ContentOutcome::Skipped(reason),
            },
            (skip, rename_detect::ObjectReadProvenance::Transport) => skip,
        }
    }
}

#[derive(Clone, Copy)]
enum RenameSide {
    Old,
    New,
}

struct MergeRenameSource<'a> {
    old: &'a HashMap<PathBuf, MergeTreeEntry>,
    new: &'a HashMap<PathBuf, MergeTreeEntry>,
    virtual_blobs: &'a VirtualBlobs,
    reader: &'a mut MergeRenameReader,
}

impl MergeRenameSource<'_> {
    fn read(&mut self, side: RenameSide, path: &Path) -> rename_detect::ContentOutcome {
        let map = match side {
            RenameSide::Old => self.old,
            RenameSide::New => self.new,
        };
        let Some(entry) = map.get(path).copied() else {
            return rename_detect::ContentOutcome::Skipped(
                rename_detect::SkipReason::ObjectMissing,
            );
        };
        self.reader.content(&entry, self.virtual_blobs)
    }
}

impl rename_detect::RenameContentSource for MergeRenameSource<'_> {
    fn old_content(
        &mut self,
        path: &Path,
        _blob: &rename_detect::BlobRef,
    ) -> rename_detect::ContentOutcome {
        self.read(RenameSide::Old, path)
    }

    fn new_content(
        &mut self,
        path: &Path,
        _blob: &rename_detect::BlobRef,
    ) -> rename_detect::ContentOutcome {
        self.read(RenameSide::New, path)
    }
}

/// The rename candidates of ONE side: what it deleted relative to the base
/// (sources) and what it added (destinations). Gitlinks never take part —
/// arbitrating a submodule pointer is refused long before this (ADR-MG-01).
fn rename_snapshot(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    side: &HashMap<PathBuf, MergeTreeEntry>,
    // Git turns empty-blob pairing off for the MERGE (`rename_empty = 0`), but
    // its diffstat is an ordinary diff and pairs them as usual — so a merge
    // that emptied the source still reports `1 file changed` for a pure rename.
    // The exclusion therefore belongs to detection, not to reporting
    // (Codex R21).
    allow_empty: bool,
) -> rename_detect::RenameSnapshot {
    let blob_ref = |entry: &MergeTreeEntry| -> Option<rename_detect::BlobRef> {
        let mode = tree_item_mode_to_index_mode(entry.mode).ok()?;
        if entry.mode == TreeItemMode::Commit || entry.mode == TreeItemMode::Tree {
            return None;
        }
        Some(rename_detect::BlobRef {
            kind: rename_detect::BlobKind::from_mode(mode),
            mode,
            size: None,
            evidence: rename_detect::BlobEvidence::KnownObjectId { oid: entry.hash },
        })
    };
    // "Present on the other side" means present AS A FILE: an empty-directory
    // marker (MG-04) is not a file, so a path that turns from an empty tree
    // into a file is a rename destination, and one that turns from a file into
    // an empty tree is a rename source. Verified with `git merge-tree`: moving
    // `old.txt` onto a path that was an empty tree merges cleanly as a rename.
    let file_at = |items: &HashMap<PathBuf, MergeTreeEntry>, path: &PathBuf| {
        items
            .get(path)
            .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
    };
    // Git turns rename detection OFF for EMPTY blobs when it merges
    // (`merge-ort.c:3449` sets `diff_opts.flags.rename_empty = 0`), and it has
    // to: every empty file is a 100% match for every other, so an emptied or
    // newly-created placeholder would pair with anything. Measured on
    // git 2.50.1 — base holds an empty `old`, ours moves it to an empty `new`,
    // theirs fills `old` — Git stops at `CONFLICT (modify/delete)` and keeps
    // theirs' content on `old`'s stage 3; pairing them instead carries that
    // content to `new`, deletes `old` and exits 0, losing the conflict. `diff`
    // and `status` keep Git's own default (`rename_empty = 1`), so the filter
    // lives here in merge's adapter rather than in the shared engine.
    let empty_blob = Blob::from_content_bytes(Vec::new()).id;
    let is_empty = |entry: &MergeTreeEntry| !allow_empty && entry.hash == empty_blob;
    let mut snapshot = rename_detect::RenameSnapshot::default();
    for (path, entry) in base {
        if file_at(side, path) || is_empty(entry) {
            continue;
        }
        if let Some(reference) = blob_ref(entry) {
            snapshot.old_map.insert(path.clone(), reference);
        }
    }
    for (path, entry) in side {
        if file_at(base, path) || is_empty(entry) {
            continue;
        }
        if let Some(reference) = blob_ref(entry) {
            snapshot.new_map.insert(path.clone(), reference);
        }
    }
    snapshot
}

/// One side's detected renames, plus whether the engine had to give up on the
/// inexact stage (Git still keeps exact and unique-basename pairs then).
pub(crate) struct SideRenames {
    matches: Vec<rename_detect::RenameMatch>,
    skipped_by_limit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolveRenameNotice {
    old: PathBuf,
    new: PathBuf,
    side: MergeSide,
}

/// One provisional directory rename selected by Git's plurality rule: the
/// unique destination with the largest number of file renames wins. A tie is
/// kept separately because it is a split-directory conflict, not a rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectoryRename {
    pub(crate) old: PathBuf,
    pub(crate) new: PathBuf,
    pub(crate) side: MergeSide,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectoryRenameSplit {
    pub(crate) old: PathBuf,
    pub(crate) destinations: Vec<PathBuf>,
    pub(crate) side: MergeSide,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DirectoryRenamePlan {
    pub(crate) renames: Vec<DirectoryRename>,
    pub(crate) splits: Vec<DirectoryRenameSplit>,
}

/// Aggregate per-file rename pairs into provisional directory renames.
///
/// Each pair votes for its immediate parent and every non-root ancestor whose
/// relative suffix can be removed from the destination. The unique highest
/// count wins; a tied highest count is a split. This is Git's
/// `get_provisional_directory_renames` rule — it is deliberately a plurality,
/// not a strict-majority test.
pub(crate) fn infer_provisional_directory_renames(
    matches: &[rename_detect::RenameMatch],
    side: MergeSide,
) -> DirectoryRenamePlan {
    let mut votes: BTreeMap<PathBuf, BTreeMap<PathBuf, usize>> = BTreeMap::new();
    for pair in matches {
        for old_dir in pair
            .old
            .ancestors()
            .skip(1)
            .take_while(|path| !path.as_os_str().is_empty())
        {
            let Ok(relative) = pair.old.strip_prefix(old_dir) else {
                continue;
            };
            let mut new_dir = pair.new.as_path();
            let mut valid = true;
            for _ in relative.components() {
                let Some(parent) = new_dir.parent() else {
                    valid = false;
                    break;
                };
                new_dir = parent;
            }
            if !valid || new_dir.as_os_str().is_empty() || new_dir == old_dir {
                continue;
            }
            *votes
                .entry(old_dir.to_path_buf())
                .or_default()
                .entry(new_dir.to_path_buf())
                .or_default() += 1;
        }
    }

    let mut plan = DirectoryRenamePlan::default();
    for (old, destinations) in votes {
        let Some(highest) = destinations.values().copied().max() else {
            continue;
        };
        let winners: Vec<PathBuf> = destinations
            .into_iter()
            .filter_map(|(path, count)| (count == highest).then_some(path))
            .collect();
        match winners.as_slice() {
            [new] => plan.renames.push(DirectoryRename {
                old,
                new: new.clone(),
                side,
            }),
            [] => {}
            _ => plan.splits.push(DirectoryRenameSplit {
                old,
                destinations: winners,
                side,
            }),
        }
    }
    // Apply the most specific mapping first. This keeps a nested rename from
    // being consumed by an ancestor mapping and is deterministic across map
    // iteration order.
    plan.renames.sort_by(|left, right| {
        right
            .old
            .components()
            .count()
            .cmp(&left.old.components().count())
            .then_with(|| left.old.cmp(&right.old))
    });
    plan
}

/// [`detect_side_renames`] for the REPORTING paths, which pair empty blobs the
/// way Git's diffstat does.
fn detect_side_renames_for_report(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    side: &HashMap<PathBuf, MergeTreeEntry>,
    config: &MergeRenameConfig,
    virtual_blobs: &VirtualBlobs,
    reader: &mut MergeRenameReader,
) -> SideRenames {
    detect_side_renames_inner(base, side, config, virtual_blobs, reader, true)
}

fn detect_side_renames_inner(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    side: &HashMap<PathBuf, MergeTreeEntry>,
    config: &MergeRenameConfig,
    virtual_blobs: &VirtualBlobs,
    reader: &mut MergeRenameReader,
    allow_empty: bool,
) -> SideRenames {
    let snapshot = rename_snapshot(base, side, allow_empty);
    if snapshot.old_map.is_empty() || snapshot.new_map.is_empty() {
        return SideRenames {
            matches: Vec::new(),
            skipped_by_limit: false,
        };
    }
    let mut source = MergeRenameSource {
        old: base,
        new: side,
        virtual_blobs,
        reader,
    };
    let outcome = rename_detect::match_pairs(
        &snapshot,
        &rename_detect::RenameDetectConfig {
            threshold: config.threshold,
            rename_limit: config.rename_limit,
            comparison_budget: None,
        },
        &mut source,
    );
    SideRenames {
        matches: outcome.matches,
        skipped_by_limit: outcome.stats.skipped_by_limit,
    }
}

/// How a detected rename must be handled when it cannot use the ordinary
/// one-sided remap. These are path-level classifications, not all failures:
/// some are resolved by specialized rename handling and only real conflicts
/// produce a user-visible line.
#[derive(Debug, PartialEq, Eq)]
enum RenameDeclined {
    /// Both sides renamed the same file to different paths: handled as a
    /// rename/rename conflict.
    DivergentRenames { theirs: PathBuf },
    /// Both sides renamed it to the SAME path: move the base there and merge.
    SameDestination,
    /// The other side DELETED the source — Git's rename/delete
    /// (`merge-ort.c:3213-3221`).
    SourceDeleted,
    /// The other side replaced the source with something of a different kind —
    /// a symbolic link, a directory, a gitlink. Git takes its own
    /// `type_changed` branch (`merge-ort.c:3205-3212`): the base still follows
    /// the rename to the new path, but the source is NOT reported as deleted
    /// and the type-changed entry SURVIVES under the old name. Measured on
    /// git 2.50.1 (`/Volumes/Data/tmp/mg06-git/ktype`): the result holds
    /// `120000 old` beside a `new` conflicted at stages 1 and 2, and the only
    /// message is `CONFLICT (modify/delete): new deleted in <them> and
    /// modified in <us>.` — never `rename/delete`.
    SourceTypeChanged,
    /// The other side has a file at the exact destination (rename/add,
    /// MG-06). The collision consumes the source even though the rename does
    /// not take the ordinary accepted path through the fix-up.
    DestinationCollision,
    /// A file ancestor, descendant, or directory marker structurally blocks
    /// the destination. Unlike an exact collision, the rename does not happen
    /// and its source continues to occupy its old path.
    DestinationBlocked,
}

/// A rename accepted into the three-way match, or the reason it was not.
pub(crate) struct RenameDecision {
    old: PathBuf,
    new: PathBuf,
    side: MergeSide,
    declined: Option<RenameDeclined>,
}

/// Rename candidates whose destinations can be blocked by one path becoming
/// occupied. A file at `a/b` blocks a destination at `a`, while a file at `a`
/// blocks a destination at `a/b`; both directions matter when a declined
/// rename puts its source back into the occupancy index.
struct DestinationDependents<'a> {
    exact: HashMap<&'a Path, Vec<usize>>,
    strict_descendants: HashMap<&'a Path, Vec<usize>>,
}

impl<'a> DestinationDependents<'a> {
    fn from_pairs(
        pairs: &[(usize, &'a rename_detect::RenameMatch)],
        declined: &[Option<RenameDeclined>],
    ) -> Self {
        let mut exact: HashMap<&Path, Vec<usize>> = HashMap::new();
        let mut strict_descendants: HashMap<&Path, Vec<usize>> = HashMap::new();
        for (slot, (_, pair)) in pairs.iter().enumerate() {
            if declined[slot].is_some() {
                continue;
            }
            exact.entry(pair.new.as_path()).or_default().push(slot);
            for ancestor in pair
                .new
                .ancestors()
                .skip(1)
                .take_while(|path| !path.as_os_str().is_empty())
            {
                strict_descendants.entry(ancestor).or_default().push(slot);
            }
        }
        Self {
            exact,
            strict_descendants,
        }
    }

    fn requeue_blocked_by(&self, occupied: &Path, queue: &mut Vec<usize>) {
        // Destinations equal to or above the occupied path are blocked by an
        // entry beneath them.
        for path in occupied
            .ancestors()
            .take_while(|path| !path.as_os_str().is_empty())
        {
            if let Some(affected) = self.exact.get(path) {
                queue.extend(affected.iter().copied());
            }
        }
        // Destinations below the occupied path are blocked when that occupant
        // is a file. Requeueing directory destinations is harmless; the
        // occupancy check below remains the source of truth for entry kind.
        if let Some(affected) = self.strict_descendants.get(occupied) {
            queue.extend(affected.iter().copied());
        }
    }
}

/// Decide which detected renames the three-way match can use. One place, so
/// the two engines and the tests see the same rules.
/// Do two tree entries hold the same KIND of thing — a regular file (either
/// mode), a symbolic link, a directory, a gitlink?
///
/// A rename pairs like with like: the source the other side turned into a
/// symlink cannot be carried onto the new path. Git takes its own
/// `type_changed` branch for this (`merge-ort.c:3205-3212`) — NOT rename/delete
/// — and Libra classifies it as [`RenameDeclined::SourceTypeChanged`]. Measured
/// on git 2.50.1 with base `old` (a regular file), ours renaming it to `new`
/// and theirs replacing `old` with a symlink: the only message is
/// `CONFLICT (modify/delete): new deleted in <them> and modified in <us>.`,
/// `new` carries stages 1 and 2, and the SYMLINK SURVIVES at `old` in the
/// result tree (`/Volumes/Data/tmp/mg06-git/ktype`).
///
/// Accepting the pair instead would let the type-changed entry be remapped onto
/// the new path, where the ordinary three-way match takes it as the only change
/// — and the renamed file's content disappears from a merge that exits 0.
///
/// (An earlier revision of this note said Git "reports rename/delete" here,
/// which contradicted the measurement quoted in the same paragraph — Codex R1
/// P2-6.)
fn same_entry_kind(left: TreeItemMode, right: TreeItemMode) -> bool {
    fn kind(mode: TreeItemMode) -> u8 {
        match mode {
            TreeItemMode::Blob | TreeItemMode::BlobExecutable => 0,
            TreeItemMode::Link => 1,
            TreeItemMode::Tree => 2,
            TreeItemMode::Commit => 3,
        }
    }
    kind(left) == kind(right)
}

/// Did the merge base have ANY entry at or under `path`? MG-04's base-presence
/// rule turns on exactly this, and the pruned walk does not carry the base's
/// full map — so the base tree is walked down the path's components, which
/// costs its depth in (cached) reads and only for a destination whose sole
/// occupant is an empty-directory marker.
/// One directory listing per tree id, and one answer per path, for the whole
/// fix-up (Codex R16). Without the listings each probe cloned the base root and
/// scanned it linearly, so N destinations under a root of N entries cost Θ(N²)
/// even though the object-store reads themselves were bounded.
#[derive(Default)]
struct BasePresence {
    listings: HashMap<ObjectHash, HashMap<String, (ObjectHash, TreeItemMode)>>,
    answers: HashMap<PathBuf, bool>,
}

fn base_holds_anything_at(
    source: &mut dyn TreeSource,
    base_tree: Option<ObjectHash>,
    path: &Path,
    cache: &mut BasePresence,
) -> Result<bool, PullMergeError> {
    let Some(root) = base_tree else {
        return Ok(false);
    };
    if let Some(answer) = cache.answers.get(path) {
        return Ok(*answer);
    }
    let mut current = root;
    let mut answer = true;
    for component in path.components() {
        let name = component.as_os_str().to_string_lossy().to_string();
        if let std::collections::hash_map::Entry::Vacant(slot) = cache.listings.entry(current) {
            slot.insert(
                source
                    .tree(&current)?
                    .tree_items
                    .into_iter()
                    .map(|item| (item.name, (item.id, item.mode)))
                    .collect(),
            );
        }
        let Some((id, mode)) = cache
            .listings
            .get(&current)
            .and_then(|listing| listing.get(&name))
            .copied()
        else {
            answer = false;
            break;
        };
        if mode != TreeItemMode::Tree {
            // A file at a prefix of the path: the base had something here.
            answer = true;
            break;
        }
        current = id;
    }
    cache.answers.insert(path.to_path_buf(), answer);
    Ok(answer)
}

/// How many surviving entries live at or under each path, so a rename that
/// takes its source away releases exactly what that source held — and puts it
/// back if the rename turns out to be blocked after all.
///
/// Counting rather than keeping a flat set is what makes several departing
/// siblings work: with `new/child` AND `new/second` both renamed away, neither
/// one alone empties `new`, and a "does any other entry remain" scan answers
/// "yes" for both, so neither release fires (Codex R16). Counts also make a
/// release cost the path's depth instead of a scan of the whole side, which is
/// what turned N renames into Θ(N²) work.
#[derive(Default)]
pub(crate) struct DestinationOccupancy {
    /// Files — anything that is not a directory marker — at or under a path.
    files: HashMap<PathBuf, usize>,
    /// Non-directory entries at their exact paths. `files` answers whether
    /// anything is at or below a destination; this companion index answers
    /// whether a FILE sits on the way to a descendant destination.
    files_at_path: HashMap<PathBuf, usize>,
    /// Empty-directory markers under a path. A marker never counts at its OWN
    /// path, only the directories above it, and blocks a destination only where
    /// the merge base had nothing there (MG-04's base-presence rule).
    markers: HashMap<PathBuf, usize>,
}

impl DestinationOccupancy {
    /// Count one entry in or out. `delta` is +1 to take, -1 to release.
    ///
    /// `at_own_path` is false for an entry that IS what a rename would produce
    /// there — the pruned walk's own result at the destination must not block
    /// the rename that creates it — and for an empty-directory marker, which
    /// only ever occupies the directories above it.
    fn apply(&mut self, path: &Path, marker: bool, at_own_path: bool, delta: i64) {
        if !marker && at_own_path {
            let slot = self.files_at_path.entry(path.to_path_buf()).or_insert(0);
            *slot = slot.saturating_add_signed(delta as isize);
        }
        let counts = if marker {
            &mut self.markers
        } else {
            &mut self.files
        };
        let mut current = if marker || !at_own_path {
            path.parent()
        } else {
            Some(path)
        };
        while let Some(prefix) = current {
            if prefix.as_os_str().is_empty() {
                break;
            }
            let slot = counts.entry(prefix.to_path_buf()).or_insert(0);
            *slot = slot.saturating_add_signed(delta as isize);
            current = prefix.parent();
        }
    }

    fn file_at_path(&self, path: &Path) -> bool {
        self.files_at_path.get(path).is_some_and(|count| *count > 0)
    }

    fn file_occupied(&self, path: &Path) -> bool {
        self.files.get(path).is_some_and(|count| *count > 0)
            || path
                .ancestors()
                .skip(1)
                .take_while(|ancestor| !ancestor.as_os_str().is_empty())
                .any(|ancestor| {
                    self.files_at_path
                        .get(ancestor)
                        .is_some_and(|count| *count > 0)
                })
    }

    /// Is anything left at or under `path` once the accepted renames have taken
    /// their sources away?
    fn occupied(
        &self,
        path: &Path,
        base: &HashMap<PathBuf, MergeTreeEntry>,
        base_names: &HashSet<PathBuf>,
    ) -> bool {
        if self.file_occupied(path) {
            return true;
        }
        self.markers.get(path).is_some_and(|count| *count > 0)
            && !base_holds_anything(base, base_names, path)
    }
}

/// Did the merge base have ANY entry at, under, or on the way to `path`?
///
/// MG-04's base-presence rule turns on exactly this, and the two engines have
/// to answer it the same way (Codex R18 caught them disagreeing). Three cases
/// count, and the third is the one a set of "base paths plus their ancestors"
/// misses: the base may hold a FILE at a PREFIX of the path — base `d` is a
/// file while the destination is `d/new` — and Git treats that as the base
/// having had something there, so the directory is traversed rather than
/// adopted whole. The pruned walk's `base_holds_anything_at` reaches the same
/// answer by walking the base tree down the path's components.
fn base_holds_anything(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    // `occupied_names(base.keys())`, computed once: every base path and every
    // directory above one. Scanning the base per call would put the quadratic
    // cost R16 removed straight back.
    base_names: &HashSet<PathBuf>,
    path: &Path,
) -> bool {
    // At the path itself, or anything beneath it.
    if base_names.contains(path) {
        return true;
    }
    // Or a FILE strictly on the way to it — the case a name set alone cannot
    // express. It must be a FILE: an empty-directory marker at a prefix means
    // the base had a directory there and nothing in it, which does not make the
    // destination base-present (Codex R19 — accepting markers here let the
    // flattening walk commit a rename git and the pruned walk both refuse).
    path.ancestors()
        .skip(1)
        .take_while(|ancestor| !ancestor.as_os_str().is_empty())
        .any(|ancestor| {
            base.get(ancestor)
                .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
        })
}

/// The other side's surviving entries, counted. "Surviving" is the same fact
/// `rename_destination_occupancy` measured: an entry the other side merely
/// carries UNCHANGED from the base is deleted by the merge once the renaming
/// side has cleared the destination, so it is not in the way.
fn side_occupancy(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    other: &HashMap<PathBuf, MergeTreeEntry>,
) -> DestinationOccupancy {
    let mut occupancy = DestinationOccupancy::default();
    for (path, entry) in other {
        if base.get(path) == Some(entry) {
            continue;
        }
        occupancy.apply(path, entry.mode == TreeItemMode::Tree, true, 1);
    }
    occupancy
}

/// How many accepted renames the given side made — the moves the merge
/// performs on the OTHER side's behalf, which `files_changed` must count.
/// Would Git's diffstat still render this pair as ONE `old => new` line?
///
/// A merge may pair two blobs that the FINAL diff no longer considers similar
/// enough — ours deleting most of the file while theirs renames and edits it
/// drops HEAD-to-result similarity under the threshold, and `git merge` then
/// reports two changed files, not one (Codex R20). The question is asked with
/// the same engine and the same configuration detection used, over just this
/// one pair, so it costs two (cached) blob reads per accepted rename.
fn pair_reads_as_a_rename(
    old: &MergeTreeEntry,
    new: &MergeTreeEntry,
    config: &MergeRenameConfig,
    virtual_blobs: &VirtualBlobs,
    reader: &mut MergeRenameReader,
) -> bool {
    if old.hash == new.hash {
        return true;
    }
    let old_path = PathBuf::from("old");
    let new_path = PathBuf::from("new");
    let before: HashMap<PathBuf, MergeTreeEntry> = [(old_path.clone(), *old)].into_iter().collect();
    let after: HashMap<PathBuf, MergeTreeEntry> = [(new_path.clone(), *new)].into_iter().collect();
    let detected = detect_side_renames_for_report(&before, &after, config, virtual_blobs, reader);
    detected
        .matches
        .iter()
        .any(|pair| pair.old == old_path && pair.new == new_path)
}

/// How many accepted renames by `side` the remapped comparison CANNOT see.
///
/// A rename the other side made moves a file ours still had at the old path,
/// and after the remap both maps hold the same path — so a PURE rename is
/// invisible in the comparison and has to be counted here. A rename that also
/// changed the content is NOT invisible: the comparison already reports that
/// path as changed, and adding one again double-counts it. Git renders either
/// as a single `old => new` line — measured with theirs renaming `old` to `new`
/// AND editing a line while ours touched an unrelated file: `1 file changed`
/// (Codex R19).
fn unseen_renames_by(
    decisions: &[RenameDecision],
    side: MergeSide,
    ours: &HashMap<PathBuf, MergeTreeEntry>,
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    config: &MergeRenameConfig,
    virtual_blobs: &VirtualBlobs,
) -> usize {
    let mut reader = MergeRenameReader::new();
    decisions
        .iter()
        .filter(|decision| decision.declined.is_none() && decision.side == side)
        .filter(|decision| {
            let (Some(before), Some(after)) = (ours.get(&decision.new), merged.get(&decision.new))
            else {
                return true;
            };
            // Unchanged content: the comparison sees nothing, Git sees one.
            // Changed content that still reads as a rename: both see one.
            // Changed content that no longer does: the comparison sees one,
            // Git sees two — so it needs the extra count as well.
            before == after
                || !pair_reads_as_a_rename(before, after, config, virtual_blobs, &mut reader)
        })
        .count()
}

/// MG-06: a path-level rename conflict, in the words Git reports it with.
///
/// The paths live here rather than inside [`ConflictKind`], which stays `Copy`
/// because it travels through the whole conflict pipeline by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RenameConflictNote {
    /// `CONFLICT (rename/rename): <old> renamed to <a> in <ours> and to <b> in
    /// <theirs>.` — `merge-ort.c:3069-3076`. One note per PAIR: Git handles
    /// both sides' entries in a single step (`merge-ort.c:3078`, `i++`).
    RenameRename {
        old: PathBuf,
        ours_path: PathBuf,
        theirs_path: PathBuf,
    },
    /// `CONFLICT (rename/delete): <old> renamed to <new> in <X>, but deleted in
    /// <Y>.` — `merge-ort.c:3215-3221`.
    RenameDelete {
        old: PathBuf,
        new: PathBuf,
        rename_side: MergeSide,
    },
    /// `CONFLICT (rename involved in collision): rename of <old> -> <new> has
    /// content conflicts AND collides with another path; this may result in
    /// nested conflict markers.` — `merge-ort.c:3169-3178`, printed ONLY when
    /// the rename's OWN content merge came out unclean.
    Collision { old: PathBuf, new: PathBuf },
    /// `CONFLICT (file/directory): directory in the way of <path> from <side>;
    /// moving it to <moved> instead.`
    DirectoryInWay {
        path: PathBuf,
        branch: MergeSide,
        moved: PathBuf,
    },
    /// A path added by the non-renaming side follows an inferred directory
    /// rename. `renamed_from` is `Some(orig)` when the relocated path was itself
    /// a per-file rename from `orig -> old` (transitive directory rename,
    /// MP2-17 / #1024). `conflict` distinguishes `merge.directoryRenames=conflict`
    /// from the automatic `true` mode.
    DirectoryMove {
        old: PathBuf,
        new: PathBuf,
        renamed_from: Option<PathBuf>,
        added_side: MergeSide,
        rename_side: MergeSide,
        conflict: bool,
    },
    /// No unique directory destination won. Kept deterministic and visible;
    /// the affected paths remain at their original names.
    DirectorySplit { old: PathBuf },
}

/// Relocate additions (including ordinary rename destinations) made by the
/// opposite side through the inferred directory rename. Base paths themselves
/// are left alone: the regular rename pass below already carries those to
/// their per-file destinations.
/// MG-06: the content merge Git runs for a rename before it settles the
/// path-level conflict.
///
/// `handle_content_merge` is called with `extra_marker_size = 1 + 2 *
/// call_depth` (`merge-ort.c:3027` for rename/rename(1to2), `:3161` for a
/// collision), so a rename-involved conflict's markers are ONE character
/// longer than an ordinary content conflict's, and the labels are
/// `<branch>:<path>` rather than the bare branch name. Measured on git 2.50.1
/// (`/Volumes/Data/tmp/mg06-git/r1to2c`): `<<<<<<<< HEAD:a` / `========` /
/// `>>>>>>>> theirs:b`.
///
/// Unlike [`try_merge_blob_contents`] this returns a blob even on a conflict —
/// Git passes `record_object = true` and stores a new result when needed, which
/// lets both destinations of a 1to2 point at the same object. Trivial merges
/// reuse an input object. Returns the entry and whether the merge was clean.
/// Merge a colliding destination's content without clearing its path conflict.
/// Rewrite the base and the non-renaming side onto the new path so the
/// ordinary three-way match sees one triple there (Git's `process_renames`).
/// The source path disappears from all three maps: it is the same file.
/// What the rename pass decided, held until the merge is known to proceed.
///
/// The notices are NOT printed where the decision is made: the writer's
/// preflight (untracked collisions, symlink traversal) can still refuse the
/// whole merge, and Git prints no rename decision when it refuses. This mirrors
/// what MG-04 already does with its file/directory lines (Codex R12 P2).
pub(crate) struct RenameOutcome {
    decisions: Vec<RenameDecision>,
    limited: Vec<MergeSide>,
    /// MG-06: the path-level conflicts the renames produced, in Git's words.
    notes: Vec<RenameConflictNote>,
    /// MG-06: conflicts the ordinary three-way match must NOT decide for
    /// itself — a rename/rename(1to2)'s two destinations and a rename/delete
    /// whose content never changed (which the plain match would call a clean
    /// delete).
    forced: Vec<(PathBuf, ConflictKind)>,
    /// MP2-13 / MP2-15: destination-blocked rename/directory merges
    /// (`new_path -> clean merged entry or 3-way content conflict`).
    blocked_merges: HashMap<PathBuf, BlockedRenameMerge>,
    /// MP2-13: source paths consumed by handled `DestinationBlocked` merges so
    /// stale incremental D/F candidates at the source path are dropped.
    consumed_blocked_sources: HashSet<PathBuf>,
    /// MP2-17 (#1024): pre-directory-rename destination paths for transitive
    /// renames (`(relocated_path, renaming_side) -> original_dest`), so extended
    /// conflict markers display `<side>:<original_dest>` (e.g. `B^0:z/d`)
    /// rather than the post-relocation path `y/d`.
    relocated_rename_paths: HashMap<(PathBuf, MergeSide), PathBuf>,
}

/// Detect renames on both sides and rewrite the maps in place. Returns the
/// decisions and deferred notices so the caller can announce them only after
/// the merge's write preflight succeeds (or while producing a dry-run).
/// The incremental walk keeps its pruning contract for ordinary merges. When
/// its already-collected rename candidates can imply a directory rename, the
/// caller reuses the flattening engine: directory relocation changes paths
/// before the ordinary three-way resolution, and one implementation remains
/// the source of truth for the resulting index stages and conflicts.
fn incremental_may_need_flat_directory_renames(
    sources: &[Vec<(PathBuf, MergeTreeEntry, Option<MergeTreeEntry>)>; 2],
    dests: &[Vec<(PathBuf, MergeTreeEntry)>; 2],
    config: &MergeRenameConfig,
    virtual_blobs: &VirtualBlobs,
) -> bool {
    if !config.enabled || config.directory_renames == DirectoryRenameMode::False {
        return false;
    }
    let mut reader = MergeRenameReader::new();
    for (index, side) in [MergeSide::Ours, MergeSide::Theirs].into_iter().enumerate() {
        if sources[index].is_empty() || dests[index].is_empty() {
            continue;
        }
        let base_map: HashMap<PathBuf, MergeTreeEntry> = sources[index]
            .iter()
            .map(|(path, base, _)| (path.clone(), *base))
            .collect();
        let side_map: HashMap<PathBuf, MergeTreeEntry> = dests[index].iter().cloned().collect();
        let detected =
            detect_side_renames(&base_map, &side_map, config, virtual_blobs, &mut reader);
        let plan = infer_provisional_directory_renames(&detected.matches, side);
        if !plan.renames.is_empty() || !plan.splits.is_empty() {
            return true;
        }
    }
    false
}

/// MG-05 for the pruned walk: the walk resolved the rename's source and
/// destination as unrelated paths, so once detection pairs them the two
/// outcomes are replaced by ONE three-way resolution at the new path — the
/// same triple the flattening engine forms before it resolves anything.
/// A path that is a FILE on one side and a DIRECTORY on the other — recorded
/// by both engines while they still see the directory's entries, and settled
/// by [`resolve_df_conflicts`] once the result is complete.
#[derive(Debug, Clone)]
struct DfCandidate {
    path: PathBuf,
    /// The side holding the file (the other side holds the directory).
    file_side: MergeSide,
    /// That side's file entry.
    file: MergeTreeEntry,
    /// The merge base's FILE at this path, if it had one (never a directory).
    base_file: Option<MergeTreeEntry>,
    /// Whether the merge base had ANY entry at or under this path — a file, a
    /// directory, anything. Git's traversal defers a directory that is new
    /// relative to the base and adopts its tree verbatim, which makes even an
    /// empty-only subtree "in the way"; a directory the base already had is
    /// traversed, and one that merges to nothing is not in the way. See
    /// [`resolve_df_conflicts`].
    base_present: bool,
}

/// Whether a directory is still "in the way" of the file at the same path
/// (`merge-ort.c:4100-4198`: `ci->merged.result.mode != 0`), measured against
/// real `git merge` (git@3cb9185f6) on crafted trees:
///
/// * a surviving FILE beneath the path — the ordinary case — is in the way;
/// * a subtree that contributes no file is in the way only when the merge base
///   had NOTHING at that path: Git defers such a new directory and adopts its
///   tree verbatim (`collect_merge_info_callback`'s
///   `possible_trivial_merges`), so the directory survives even holding only
///   empty trees (verified: base ∅ + ours adds file `foo` + theirs adds
///   `foo/bar` = empty tree → `foo~HEAD`; with `foo` a file in the base and
///   edited by ours → plain `CONFLICT (modify/delete): foo`, no relocation);
/// * a directory-side entry that is itself an empty tree at the file's own
///   path is not "beneath" it and never in the way (verified: clean merge).
///
/// `subtree_has_file` reads a carried subtree (the incremental engine keeps
/// whole subtrees as `TreeItemMode::Tree` entries); the flattening engine's
/// only tree entries are empty-directory markers, so it answers `false`.
fn directory_is_in_the_way(
    path: &Path,
    entries: &[(PathBuf, MergeTreeEntry)],
    base_present: bool,
    subtree_has_file: &mut dyn FnMut(&ObjectHash) -> Result<bool, PullMergeError>,
) -> Result<bool, PullMergeError> {
    let start = entries.partition_point(|(candidate, _)| candidate.as_path() < path);
    let mut trees = Vec::new();
    for (entry_path, entry) in &entries[start..] {
        if entry_path == path {
            continue;
        }
        if !entry_path.starts_with(path) {
            break;
        }
        if entry.mode != TreeItemMode::Tree {
            return Ok(true);
        }
        trees.push(entry.hash);
    }
    if trees.is_empty() {
        return Ok(false);
    }
    if !base_present {
        // Git adopts a new directory's tree verbatim, empty subtrees included.
        return Ok(true);
    }
    for id in trees {
        if subtree_has_file(&id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// MG-04 post-pass shared by both engines, run while the result still lists
/// every directory entry (empty-directory markers, carried subtrees): a
/// candidate whose directory is still in the way ([`directory_is_in_the_way`])
/// becomes a [`ConflictKind::FileDirectory`]. The three shapes Git
/// distinguishes:
///
/// * the path's own resolution is a modify/delete conflict — Git relocates
///   FIRST and runs the modify/delete branch on the moved entry
///   (`:4120-4198`, then `:4374`), so the kind becomes `modify_delete`;
/// * the file survived on its own (a one-sided add, or `-X` favoured it) —
///   Git's "added on one side" under `df_conflict` is not clean;
/// * the file side changed it and `-X` favoured the deletion — Git keeps
///   modify/delete a conflict regardless of `-X` (verified), so the
///   path-level conflict is re-raised at the moved name.
///
/// Returns the change-count delta for the incremental engine (which counts as
/// it walks): a kept file moved out of the result is one more change when
/// ours held it, one less when theirs added it — exactly what the flat
/// engine's `count_item_map_changes(ours, merged)` sees over its final map.
fn resolve_df_conflicts(
    merged: &mut HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &mut Vec<(PathBuf, ConflictKind)>,
    candidates: Vec<DfCandidate>,
    subtree_has_file: &mut dyn FnMut(&ObjectHash) -> Result<bool, PullMergeError>,
) -> Result<isize, PullMergeError> {
    if candidates.is_empty() {
        return Ok(0);
    }
    // One sorted view of the result and one lookup for the modify/delete slots
    // — the candidate list can grow with the tree, so neither may be rescanned
    // per candidate.
    let mut entries: Vec<(PathBuf, MergeTreeEntry)> = merged
        .iter()
        .map(|(path, entry)| (path.clone(), *entry))
        .collect();
    for (path, kind) in conflicts.iter() {
        entries.push((
            path.clone(),
            match kind {
                ConflictKind::FileDirectory { file, .. } => *file,
                // Only the KIND matters for the "is a file beneath" test.
                _ => MergeTreeEntry {
                    hash: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[0u8; 20]),
                    mode: TreeItemMode::Blob,
                },
            },
        ));
    }
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let modify_delete_slots: HashMap<PathBuf, usize> = conflicts
        .iter()
        .enumerate()
        .filter(|(_, (_, kind))| {
            matches!(
                kind,
                ConflictKind::OursModifiedTheirsDeleted { .. }
                    | ConflictKind::TheirsModifiedOursDeleted { .. }
            )
        })
        .map(|(slot, (path, _))| (path.clone(), slot))
        .collect();
    let mut delta: isize = 0;
    for candidate in candidates {
        let DfCandidate {
            path,
            file_side,
            file,
            base_file,
            base_present,
        } = candidate;
        if !directory_is_in_the_way(&path, &entries, base_present, subtree_has_file)? {
            // The file stays. Anything still recorded BENEATH it contributes no
            // file (that is what "not in the way" means), so it is an
            // empty-only subtree: dropping it keeps a blob and a subtree from
            // sharing one name in the result tree. The flattening engine drops
            // every marker for the same reason; neither path ever rebuilds an
            // empty directory (registered in MG-03).
            if merged
                .get(&path)
                .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
            {
                let start =
                    entries.partition_point(|(candidate, _)| candidate.as_path() < path.as_path());
                for (entry_path, _) in &entries[start..] {
                    if entry_path == &path {
                        continue;
                    }
                    if !entry_path.starts_with(&path) {
                        break;
                    }
                    merged.remove(entry_path);
                }
            }
            continue;
        }
        let modified_vs_base = base_file.is_some_and(|base| base != file);
        let kind = |modify_delete: bool| ConflictKind::FileDirectory {
            file,
            file_side,
            base_file,
            modify_delete,
            content_conflict: None,
        };
        if let Some(&slot) = modify_delete_slots.get(&path) {
            conflicts[slot].1 = kind(true);
        } else if merged
            .get(&path)
            .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
        {
            merged.remove(&path);
            delta += match file_side {
                MergeSide::Ours => 1,
                MergeSide::Theirs => -1,
            };
            conflicts.push((path, kind(modified_vs_base)));
        } else if modified_vs_base {
            conflicts.push((path, kind(true)));
        }
    }
    Ok(delta)
}

/// Remove any entry from `merged_items` whose path is a strict directory
/// ancestor of another entry in `merged_items`, in O(total path components)
/// time rather than O(N²).
fn remove_prefix_files(merged_items: &mut HashMap<PathBuf, MergeTreeEntry>) {
    if merged_items.len() < 2 {
        return;
    }
    let mut strict_ancestors: HashSet<&Path> = HashSet::new();
    for path in merged_items.keys() {
        for ancestor in path.ancestors().skip(1) {
            if !strict_ancestors.insert(ancestor) {
                // Every ancestor of `ancestor` is already present.
                break;
            }
        }
    }
    let prefix_files: Vec<PathBuf> = merged_items
        .keys()
        .filter(|path| strict_ancestors.contains(path.as_path()))
        .cloned()
        .collect();
    for path in prefix_files {
        merged_items.remove(&path);
    }
}

/// Apply forced rename conflicts (`rename_report.forced`) onto `merged_items`
/// and `conflicts` in O(N + F) time instead of rescanning all merged and
/// conflicted paths per forced conflict.
fn apply_forced_rename_conflicts(
    forced: &[(PathBuf, ConflictKind)],
    dry_run: bool,
    base_items: &HashMap<PathBuf, MergeTreeEntry>,
    our_items: &HashMap<PathBuf, MergeTreeEntry>,
    their_items: &HashMap<PathBuf, MergeTreeEntry>,
    merged_items: &mut HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &mut Vec<(PathBuf, ConflictKind)>,
) {
    if forced.is_empty() {
        return;
    }

    // Track every strict directory ancestor of all paths present in
    // `merged_items` or `conflicts`. Each non-skipped forced conflict moves
    // `path` into `conflicts` (even if removed from `merged_items`), so the
    // set of occupied paths only grows during the pass.
    let mut strict_ancestors: HashSet<PathBuf> = HashSet::new();
    let record_ancestors = |strict_ancestors: &mut HashSet<PathBuf>, path: &Path| {
        for ancestor in path.ancestors().skip(1) {
            if !strict_ancestors.insert(ancestor.to_path_buf()) {
                break;
            }
        }
    };
    for path in merged_items.keys() {
        record_ancestors(&mut strict_ancestors, path);
    }
    for (path, _) in conflicts.iter() {
        record_ancestors(&mut strict_ancestors, path);
    }

    let mut slots: Vec<Option<(PathBuf, ConflictKind)>> = conflicts.drain(..).map(Some).collect();
    let mut by_path: HashMap<PathBuf, Vec<usize>> = HashMap::with_capacity(slots.len());
    for (idx, slot) in slots.iter().enumerate() {
        if let Some((path, _)) = slot {
            by_path.entry(path.clone()).or_default().push(idx);
        }
    }

    let replace_conflict = |path: &PathBuf,
                            kind: ConflictKind,
                            merged_items: &mut HashMap<PathBuf, MergeTreeEntry>,
                            slots: &mut Vec<Option<(PathBuf, ConflictKind)>>,
                            by_path: &mut HashMap<PathBuf, Vec<usize>>,
                            strict_ancestors: &mut HashSet<PathBuf>| {
        merged_items.remove(path);
        if let Some(existing_indices) = by_path.remove(path) {
            for idx in existing_indices {
                slots[idx] = None;
            }
        }
        let new_idx = slots.len();
        slots.push(Some((path.clone(), kind)));
        by_path.insert(path.clone(), vec![new_idx]);
        record_ancestors(strict_ancestors, path);
    };

    for (path, kind) in forced {
        if dry_run && matches!(kind, ConflictKind::RenameSourceOnly { .. }) {
            continue;
        }
        // CSR-21 (#1008): a forced rename/delete (or type-changed) conflict
        // whose destination path is blocked by a surviving directory in the
        // merge result must relocate to `<path>~<side>` (`FileDirectory`) with
        // both stage 1 (`base_file`) and stage 2/3 (`file`), matching the
        // incremental walk and Git's `merge-ort`.
        if matches!(
            kind,
            ConflictKind::OursModifiedTheirsDeleted { .. }
                | ConflictKind::TheirsModifiedOursDeleted { .. }
        ) {
            let already_df = by_path.get(path).is_some_and(|indices| {
                indices
                    .iter()
                    .any(|&idx| matches!(slots[idx], Some((_, ConflictKind::FileDirectory { .. }))))
            });
            if already_df {
                continue;
            }
            let dir_in_way = strict_ancestors.contains(path.as_path());
            if dir_in_way {
                let (file_side, side_items) = match kind {
                    ConflictKind::OursModifiedTheirsDeleted { .. } => (MergeSide::Ours, our_items),
                    ConflictKind::TheirsModifiedOursDeleted { .. } => {
                        (MergeSide::Theirs, their_items)
                    }
                    _ => unreachable!(),
                };
                if let Some(&file) = side_items
                    .get(path)
                    .filter(|entry| entry.mode != TreeItemMode::Tree)
                {
                    let base_file = base_items
                        .get(path)
                        .copied()
                        .filter(|entry| entry.mode != TreeItemMode::Tree);
                    replace_conflict(
                        path,
                        ConflictKind::FileDirectory {
                            file,
                            file_side,
                            base_file,
                            modify_delete: true,
                            content_conflict: None,
                        },
                        merged_items,
                        &mut slots,
                        &mut by_path,
                        &mut strict_ancestors,
                    );
                    continue;
                }
            }
        }
        if matches!(
            kind,
            ConflictKind::RenameMerged {
                kind: RenameConflictKind::DirectoryRename,
                ..
            }
        ) {
            // MP2-17 (#1024): a forced `DirectoryRename` conflict must never
            // clobber a real 3-way content (or add/add) conflict already
            // produced by `merge_tree_items` on the relocated path; and if
            // `merge_tree_items` merged the relocated path cleanly, retain the
            // merged blob instead of the stale pre-merge side blob.
            if by_path.contains_key(path) {
                continue;
            }
            if let Some(&merged_entry) = merged_items.get(path) {
                replace_conflict(
                    path,
                    ConflictKind::RenameMerged {
                        content: merged_entry,
                        kind: RenameConflictKind::DirectoryRename,
                    },
                    merged_items,
                    &mut slots,
                    &mut by_path,
                    &mut strict_ancestors,
                );
                continue;
            }
        }
        replace_conflict(
            path,
            *kind,
            merged_items,
            &mut slots,
            &mut by_path,
            &mut strict_ancestors,
        );
    }

    conflicts.extend(slots.into_iter().flatten());
}

/// MP2-15 (#1016): upgrade relocated `FileDirectory` entries whose
/// `DestinationBlocked` rename/directory three-way merge had conflicting hunks
/// so `<dest>~<side>` receives stages 1/2/3 and extended conflict markers.
fn apply_blocked_rename_content_conflicts(
    blocked_merges: &HashMap<PathBuf, BlockedRenameMerge>,
    merged_items: &mut HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &mut Vec<(PathBuf, ConflictKind)>,
) {
    for (path, outcome) in blocked_merges {
        let BlockedRenameMerge::Conflict(cc) = *outcome else {
            continue;
        };
        let mut upgraded = false;
        for (conflict_path, kind) in conflicts.iter_mut() {
            if conflict_path == path
                && let ConflictKind::FileDirectory {
                    base_file,
                    content_conflict,
                    ..
                } = kind
            {
                *base_file = Some(cc.base);
                *content_conflict = Some(cc);
                upgraded = true;
                break;
            }
        }
        if !upgraded {
            merged_items.remove(path);
            conflicts.retain(|(conflict_path, _)| conflict_path != path);
            conflicts.push((
                path.clone(),
                ConflictKind::BothChanged {
                    base: Some(cc.base.hash),
                    ours: cc.ours.hash,
                    theirs: cc.theirs.hash,
                    driver: cc.driver,
                    rendered: cc.rendered,
                },
            ));
        }
    }
}

/// Open just enough of a carried subtree that CONTAINS one of `paths` for a
/// later insertion at that path not to leave a tree entry and a leaf sharing
/// one name in the result.
///
/// "Just enough" is the load-bearing part (Codex R14). The walk deliberately
/// carries whole subtrees it never opened, and expanding one of them into ALL
/// its leaves reads every tree inside it — with 100 unchanged siblings beside
/// the rename destination that turned 10 reads into 110, for a merge whose
/// result is identical either way. So the descent follows only the route to
/// the paths that need a leaf: at each level the siblings OFF that route are
/// re-recorded exactly as the walk had them (a subtree stays one carried tree
/// entry, a leaf stays a leaf) and only the child on the route is opened. The
/// reads are then the depth of the route, not the size of the subtree.
fn expand_subtrees_covering(
    source: &mut dyn TreeSource,
    items: &mut HashMap<PathBuf, MergeTreeEntry>,
    paths: &[PathBuf],
) -> Result<(), PullMergeError> {
    let mut covering: Vec<PathBuf> = Vec::new();
    for path in paths {
        for ancestor in path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if items
                .get(ancestor)
                .is_some_and(|entry| entry.mode == TreeItemMode::Tree)
            {
                covering.push(ancestor.to_path_buf());
            }
        }
    }
    covering.sort();
    covering.dedup();
    // Every directory on the way to one of `paths`, indexed ONCE (Codex R15):
    // asking "is this entry on the route" by scanning `paths` per entry made
    // the descent quadratic in the number of renames, which `merge.renameLimit`
    // does not bound because exact pairs are never capped.
    let mut on_route: HashSet<&Path> = HashSet::new();
    for path in paths {
        for ancestor in path.ancestors() {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if !on_route.insert(ancestor) {
                break;
            }
        }
    }
    for directory in covering {
        let Some(entry) = items.remove(&directory) else {
            continue;
        };
        let mut stack = vec![(directory, entry.hash)];
        while let Some((prefix, id)) = stack.pop() {
            for item in &source.tree(&id)?.tree_items {
                let path = prefix.join(&item.name);
                // On the route means "an ancestor of, or equal to, a path we
                // must place". Everything else is recorded as it stands.
                if item.mode == TreeItemMode::Tree && on_route.contains(path.as_path()) {
                    stack.push((path, item.id));
                } else {
                    items.insert(
                        path,
                        MergeTreeEntry {
                            hash: item.id,
                            mode: item.mode,
                        },
                    );
                }
            }
        }
    }
    Ok(())
}

/// Whether the result carries a subtree AT `path` that holds a file. An
/// unreadable tree is an error, never a silent "occupied" (Codex R5 P2).
fn carried_subtree_holds_a_file(
    source: &mut dyn TreeSource,
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    path: &Path,
) -> Result<bool, PullMergeError> {
    let Some(entry) = merged.get(path) else {
        return Ok(false);
    };
    if entry.mode != TreeItemMode::Tree {
        return Ok(false);
    }
    subtree_holds_a_file(source, &entry.hash)
}

/// Whether a tree holds any non-tree entry, at any depth.
fn subtree_holds_a_file(
    source: &mut dyn TreeSource,
    root: &ObjectHash,
) -> Result<bool, PullMergeError> {
    let mut stack = vec![*root];
    while let Some(id) = stack.pop() {
        for item in &source.tree(&id)?.tree_items {
            if item.mode == TreeItemMode::Tree {
                stack.push(item.id);
            } else {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Every name the merge result occupies: each path AND each of its ancestor
/// directories — Git's `opt->priv->paths` holds directory entries too, so an
/// existing `foo~HEAD/bar` makes `foo~HEAD` taken and the moved file becomes
/// `foo~HEAD_0` (verified against `git merge`).
fn occupied_names<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> HashSet<PathBuf> {
    let mut taken = HashSet::new();
    for path in paths {
        let mut current: Option<&Path> = Some(path.as_path());
        while let Some(prefix) = current {
            if prefix.as_os_str().is_empty() || !taken.insert(prefix.to_path_buf()) {
                break;
            }
            current = prefix.parent();
        }
    }
    taken
}

/// Git's `unique_path`: `<path>~<branch>` with `/` in the branch name flattened
/// to `_`, plus `_<n>` while the name is taken by another path (or directory)
/// of the merge.
fn unique_df_path(path: &Path, branch: &str, taken: &HashSet<PathBuf>) -> PathBuf {
    let flattened: String = branch
        .chars()
        .map(|c| if c == '/' { '_' } else { c })
        .collect();
    let base = format!("{}~{flattened}", path.display());
    let mut candidate = PathBuf::from(&base);
    let mut suffix = 0;
    while taken.contains(&candidate) {
        candidate = PathBuf::from(format!("{base}_{suffix}"));
        suffix += 1;
    }
    candidate
}

/// The branch label a D/F file is renamed after: `HEAD` for ours, the merged
/// ref's name for theirs — the labels the conflict markers already use.
fn df_branch_label(file_side: MergeSide, upstream: &str) -> String {
    match file_side {
        MergeSide::Ours => "HEAD".to_string(),
        MergeSide::Theirs => upstream.to_string(),
    }
}

/// Where each conflict will be unmerged: a D/F file at its `unique_path`,
/// every other conflict at its own path. Also the `(path, kind, original)`
/// triples the `--dry-run` summary reports. `occupied` is what Git's
/// `unique_path` treats as taken — see [`df_occupied_names`].
/// Every name Git's `unique_path` treats as taken (`opt->priv->paths` holds
/// every INPUT path — a path deleted on both sides included: a `foo~HEAD` only
/// the base had still yields `foo~HEAD_0`, verified — every result path, and
/// all their ancestor directories).
fn df_occupied_names(
    inputs: &[&HashMap<PathBuf, MergeTreeEntry>],
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &[(PathBuf, ConflictKind)],
) -> HashSet<PathBuf> {
    occupied_names(
        inputs
            .iter()
            .flat_map(|items| items.keys())
            .chain(merged.keys())
            .chain(conflicts.iter().map(|(path, _)| path)),
    )
}

/// [`df_occupied_names`], but only when a relocation will actually consult it
/// — every other conflict keeps its own path, so a merge without a D/F
/// collision pays nothing.
fn df_occupied_names_if_needed(
    inputs: &[&HashMap<PathBuf, MergeTreeEntry>],
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &[(PathBuf, ConflictKind)],
) -> HashSet<PathBuf> {
    if !conflicts
        .iter()
        .any(|(_, kind)| matches!(kind, ConflictKind::FileDirectory { .. }))
    {
        return HashSet::new();
    }
    df_occupied_names(inputs, merged, conflicts)
}

/// The incremental engine's occupancy: only a merge with a D/F relocation
/// needs the inputs' paths, and then it enumerates them — leaves and
/// directories, empty ones included — through the walk's source, which
/// already caches every tree the walk and the gate opened.
fn incremental_df_occupancy(
    source: &mut dyn TreeSource,
    roots: [Option<ObjectHash>; 3],
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &[(PathBuf, ConflictKind)],
) -> Result<HashSet<PathBuf>, PullMergeError> {
    let mut names = occupied_names(merged.keys().chain(conflicts.iter().map(|(path, _)| path)));
    if !conflicts
        .iter()
        .any(|(_, kind)| matches!(kind, ConflictKind::FileDirectory { .. }))
    {
        return Ok(names);
    }
    for root in roots.into_iter().flatten() {
        let mut stack = vec![(PathBuf::new(), root)];
        while let Some((prefix, id)) = stack.pop() {
            let tree = source.tree(&id)?;
            for item in &tree.tree_items {
                let path = prefix.join(&item.name);
                if item.mode == TreeItemMode::Tree {
                    stack.push((path.clone(), item.id));
                }
                names.insert(path);
            }
        }
    }
    Ok(names)
}

/// Which side's file a conflict moves for: only a [`ConflictKind::FileDirectory`]
/// moves (every relocation, modify/delete included, is settled into that kind
/// by [`resolve_df_conflicts`]).
fn df_file_side(kind: &ConflictKind) -> Option<MergeSide> {
    match kind {
        ConflictKind::FileDirectory { file_side, .. } => Some(*file_side),
        _ => None,
    }
}

/// The `--dry-run` summary's view of the conflicts.
fn conflict_reports(
    placements: &[(PathBuf, ConflictKind, Option<PathBuf>)],
) -> Vec<ConflictReport> {
    placements
        .iter()
        .map(|(path, kind, original)| ConflictReport {
            path: display_repo_path(path),
            kind: conflict_kind_name(kind).to_string(),
            original_path: original.as_ref().map(|p| display_repo_path(p)),
        })
        .collect()
}

fn rename_delete_destinations(notes: &[RenameConflictNote]) -> HashSet<&Path> {
    notes
        .iter()
        .filter_map(|note| match note {
            RenameConflictNote::RenameDelete { new, .. } => Some(new.as_path()),
            _ => None,
        })
        .collect()
}

fn announce_clean_auto_merges(auto_merged_paths: &BTreeSet<PathBuf>, output: &OutputConfig) {
    if output.is_json() || output.quiet {
        return;
    }
    for path in auto_merged_paths {
        info_println!(output, "Auto-merging {}", display_repo_path(path));
    }
}

/// Git's human progress lines for all conflict placements in sorted target-path
/// order: cleanly auto-merged paths, file/directory relocations (with
/// `Auto-merging <target>` when a three-way content merge ran on a relocated
/// rename, and any relocated modify/delete line), plain modify/delete lines,
/// content and add/add conflicts, optional squash notice, and the trailing
/// `Automatic merge failed;` / autostash pop hint.
fn announce_merge_conflicts(
    placements: &[(PathBuf, ConflictKind, Option<PathBuf>)],
    upstream: &str,
    rename_delete_dests: &HashSet<&Path>,
    auto_merged_df_paths: &HashSet<&Path>,
    auto_merged_paths: &BTreeSet<PathBuf>,
    squash: bool,
    output: &OutputConfig,
) {
    if output.is_json() || output.quiet {
        return;
    }
    let mut ordered: Vec<&(PathBuf, ConflictKind, Option<PathBuf>)> = placements.iter().collect();
    ordered.sort_by(|left, right| left.0.cmp(&right.0));
    let df_original_paths: HashSet<&Path> = ordered
        .iter()
        .filter_map(|(_, kind, original)| df_file_side(kind).and(original.as_deref()))
        .collect();
    let content_conflict_targets: HashSet<&Path> = ordered
        .iter()
        .filter_map(|(target, kind, original)| {
            (original.is_none() && human_content_conflict_label(kind).is_some())
                .then_some(target.as_path())
        })
        .collect();
    let clean_auto_merged: Vec<&Path> = auto_merged_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| {
            !df_original_paths.contains(path) && !content_conflict_targets.contains(path)
        })
        .collect();
    let mut clean_iter = clean_auto_merged.into_iter().peekable();

    for (target, kind, original) in ordered {
        while let Some(&clean_path) = clean_iter.peek() {
            if clean_path <= target.as_path() {
                info_println!(output, "Auto-merging {}", display_repo_path(clean_path));
                clean_iter.next();
            } else {
                break;
            }
        }
        if let Some(original) = original
            && let Some(file_side) = df_file_side(kind)
        {
            info_println!(
                output,
                "CONFLICT (file/directory): directory in the way of {} from {}; moving it to {} instead.",
                display_repo_path(original),
                df_branch_label(file_side, upstream),
                display_repo_path(target)
            );
            if matches!(
                kind,
                ConflictKind::FileDirectory {
                    content_conflict: Some(_),
                    ..
                }
            ) {
                info_println!(output, "Auto-merging {}", display_repo_path(target));
                info_println!(
                    output,
                    "CONFLICT (content): Merge conflict in {}",
                    display_repo_path(target)
                );
                continue;
            }
            if auto_merged_df_paths.contains(original.as_path()) {
                info_println!(output, "Auto-merging {}", display_repo_path(target));
            }
            if rename_delete_dests.contains(original.as_path()) {
                // `announce_rename_notices` already emitted `CONFLICT (rename/delete)`
                // for this path; Git does not emit an additional `modify/delete` line
                // for the relocated name (`CSR-21`, #1008).
                continue;
            }
            let (deleted_in, modified_in) = match (kind, file_side) {
                (
                    ConflictKind::FileDirectory {
                        modify_delete: true,
                        ..
                    },
                    MergeSide::Ours,
                ) => (upstream, "HEAD"),
                (
                    ConflictKind::FileDirectory {
                        modify_delete: true,
                        ..
                    },
                    MergeSide::Theirs,
                ) => ("HEAD", upstream),
                _ => continue,
            };
            info_println!(
                output,
                "CONFLICT (modify/delete): {target} deleted in {deleted_in} and modified in {modified_in}.  Version {modified_in} of {target} left in tree.",
                target = display_repo_path(target)
            );
            continue;
        }
        match kind {
            ConflictKind::OursModifiedTheirsDeleted { .. }
                if !rename_delete_dests.contains(target.as_path()) =>
            {
                info_println!(
                    output,
                    "CONFLICT (modify/delete): {path} deleted in {upstream} and modified in HEAD.  Version HEAD of {path} left in tree.",
                    path = display_repo_path(target)
                );
                continue;
            }
            ConflictKind::TheirsModifiedOursDeleted { .. }
                if !rename_delete_dests.contains(target.as_path()) =>
            {
                info_println!(
                    output,
                    "CONFLICT (modify/delete): {path} deleted in HEAD and modified in {upstream}.  Version {upstream} of {path} left in tree.",
                    path = display_repo_path(target)
                );
                continue;
            }
            _ => {}
        }
        let Some(label) = human_content_conflict_label(kind) else {
            continue;
        };
        info_println!(output, "Auto-merging {}", display_repo_path(target));
        info_println!(
            output,
            "CONFLICT ({label}): Merge conflict in {}",
            display_repo_path(target)
        );
    }
    for clean_path in clean_iter {
        info_println!(output, "Auto-merging {}", display_repo_path(clean_path));
    }
    if squash {
        info_println!(output, "Squash commit -- not updating HEAD");
    }
    info_println!(
        output,
        "Automatic merge failed; fix conflicts and then commit the result."
    );
    let held = MergeAutostash::load_optional_sync_in_gitdir(&util::request_storage_path())
        .ok()
        .flatten()
        .is_some();
    if held {
        info_println!(
            output,
            "When finished, apply stashed changes with `libra stash pop`"
        );
    }
}

/// `resolve`'s "really trivial" test: no path is changed on both sides unless
/// both sides made the same change. Such a merge needs no file-level merge.
fn resolve_in_index_is_trivial(
    base: &Commit,
    ours: &Commit,
    theirs: &Commit,
) -> Result<bool, PullMergeError> {
    let (base_items, _) = commit_tree_split(base)?;
    let (our_items, _) = commit_tree_split(ours)?;
    let (their_items, _) = commit_tree_split(theirs)?;
    let paths: HashSet<&PathBuf> = base_items
        .keys()
        .chain(our_items.keys())
        .chain(their_items.keys())
        .collect();
    for path in paths {
        let base_entry = base_items.get(path);
        let our_entry = our_items.get(path);
        let their_entry = their_items.get(path);
        let ours_changed = our_entry != base_entry;
        let theirs_changed = their_entry != base_entry;
        if ours_changed && theirs_changed && our_entry != their_entry {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Refuse staged index differences up front without dumping `status` to stdout,
/// and refuse only unstaged dirty paths that the merge would actually rewrite,
/// remove, or mark conflicted so unrelated local edits survive.
async fn ensure_no_staged_changes_before_merge(
    strategy: Option<&str>,
) -> Result<(), PullMergeError> {
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    if staged.is_empty() {
        return Ok(());
    }
    let mut paths: Vec<String> = staged
        .new
        .into_iter()
        .chain(staged.modified)
        .chain(staged.deleted)
        .map(|path| display_repo_path(&path))
        .collect();
    paths.sort();
    paths.dedup();
    Err(PullMergeError::DirtyStaged {
        paths: paths.join("\n  "),
        strategy: strategy.map(ToString::to_string),
    })
}

fn ensure_no_overlapping_unstaged(
    index: &Index,
    merged_items: &HashMap<PathBuf, MergeTreeEntry>,
    removals: &[PathBuf],
    conflict_paths: &[PathBuf],
    strategy: Option<&str>,
) -> Result<(), PullMergeError> {
    let unstaged = status::changes_to_be_staged()
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    let dirty: HashSet<PathBuf> = unstaged
        .modified
        .into_iter()
        .chain(unstaged.deleted)
        .collect();
    if dirty.is_empty() {
        return Ok(());
    }
    let removal_set: HashSet<&Path> = removals.iter().map(PathBuf::as_path).collect();
    let conflict_set: HashSet<&Path> = conflict_paths.iter().map(PathBuf::as_path).collect();
    let mut overlap: Vec<PathBuf> = dirty
        .into_iter()
        .filter(|path| {
            is_gitlink_index_path(index, path).unwrap_or(false)
                || removal_set.contains(path.as_path())
                || conflict_set.contains(path.as_path())
                || merged_items.get(path).is_some_and(|entry| {
                    index
                        .get(
                            normalized_path_to_index_key(path).as_deref().unwrap_or(""),
                            0,
                        )
                        .is_none_or(|current| {
                            current.hash != entry.hash
                                || current.mode
                                    != tree_item_mode_to_index_mode(entry.mode).unwrap_or(0)
                        })
                })
        })
        .collect();
    if overlap.is_empty() {
        return Ok(());
    }
    overlap.sort();
    Err(PullMergeError::DirtyOverlap {
        paths: overlap
            .iter()
            .map(|path| display_repo_path(path))
            .collect::<Vec<_>>()
            .join("\n  "),
        strategy: strategy.map(ToString::to_string),
    })
}

fn merged_entry_at_incremental(
    source: &mut dyn TreeSource,
    merged_items: &HashMap<PathBuf, MergeTreeEntry>,
    path: &Path,
) -> Result<Option<MergeTreeEntry>, PullMergeError> {
    if let Some(entry) = merged_items.get(path) {
        return Ok((entry.mode != TreeItemMode::Tree).then_some(*entry));
    }
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        let Some(entry) = merged_items.get(ancestor) else {
            continue;
        };
        if entry.mode != TreeItemMode::Tree {
            return Ok(None);
        }
        let Ok(rel) = path.strip_prefix(ancestor) else {
            return Ok(None);
        };
        let mut current_tree_id = entry.hash;
        let mut comps = rel.components().peekable();
        while let Some(comp) = comps.next() {
            let Some(name) = comp.as_os_str().to_str() else {
                return Ok(None);
            };
            let tree = source.tree(&current_tree_id)?;
            let Some(item) = tree.tree_items.iter().find(|item| item.name == name) else {
                return Ok(None);
            };
            if comps.peek().is_none() {
                return Ok((item.mode != TreeItemMode::Tree).then_some(MergeTreeEntry {
                    hash: item.id,
                    mode: item.mode,
                }));
            }
            if item.mode != TreeItemMode::Tree {
                return Ok(None);
            }
            current_tree_id = item.id;
        }
        return Ok(None);
    }
    Ok(None)
}

fn ensure_no_overlapping_unstaged_incremental(
    source: &mut dyn TreeSource,
    index: &Index,
    merged_items: &HashMap<PathBuf, MergeTreeEntry>,
    conflict_paths: &[PathBuf],
    strategy: Option<&str>,
) -> Result<(), PullMergeError> {
    let unstaged = status::changes_to_be_staged()
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    let dirty: HashSet<PathBuf> = unstaged
        .modified
        .into_iter()
        .chain(unstaged.deleted)
        .collect();
    if dirty.is_empty() {
        return Ok(());
    }
    let conflict_set: HashSet<&Path> = conflict_paths.iter().map(PathBuf::as_path).collect();
    let mut overlap = Vec::new();
    for path in dirty {
        if is_gitlink_index_path(index, &path)? || conflict_set.contains(path.as_path()) {
            overlap.push(path);
            continue;
        }
        let merged_entry = merged_entry_at_incremental(source, merged_items, &path)?;
        let current = index.get(
            normalized_path_to_index_key(&path).as_deref().unwrap_or(""),
            0,
        );
        let touches = match (current, merged_entry) {
            (_, None) => true,
            (None, Some(_)) => true,
            (Some(current), Some(entry)) => {
                current.hash != entry.hash
                    || current.mode != tree_item_mode_to_index_mode(entry.mode).unwrap_or(0)
            }
        };
        if touches {
            overlap.push(path);
        }
    }
    if overlap.is_empty() {
        return Ok(());
    }
    overlap.sort();
    // Refuse symlinked leading directories before reporting DirtyOverlap so
    // replacing a tracked directory with an ignored symlink cannot be masked
    // as a plain unstaged deletion (`has_symlink_leading_path`).
    let workdir = util::working_dir();
    for path in &overlap {
        let mut current = path.parent();
        while let Some(dir) = current {
            if dir.as_os_str().is_empty() {
                break;
            }
            let dir_removed_as_symlink = normalized_path_to_index_key(dir)
                .ok()
                .and_then(|key| index.get(key.as_ref(), 0))
                .is_some_and(|entry| (entry.mode & 0o170000) == 0o120000)
                && merged_entry_at_incremental(source, merged_items, dir)?.is_none();
            if !dir_removed_as_symlink
                && std::fs::symlink_metadata(workdir.join(dir))
                    .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(PullMergeError::WorkdirReset(format!(
                    "refusing to touch '{}' through the symbolic link '{}'",
                    display_repo_path(path),
                    display_repo_path(dir)
                )));
            }
            current = dir.parent();
        }
    }
    Err(PullMergeError::DirtyOverlap {
        paths: overlap
            .iter()
            .map(|path| display_repo_path(path))
            .collect::<Vec<_>>()
            .join("\n  "),
        strategy: strategy.map(ToString::to_string),
    })
}

/// ADR-MG-01 over three trees WITHOUT flattening them: the read-only gate the
/// preflight and the engine both run.
///
/// Rule (identical to `ensure_gitlinks_not_arbitrated` over the flattened
/// maps): a gitlink path is arbitrated unless all THREE sides carry the same
/// pointer there. Reads: a directory the three sides agree on is never opened
/// (nothing inside can differ); any other directory is opened on every side
/// that has it — an added or deleted subtree is therefore enumerated in full,
/// which is exactly the change being merged. Every arbitrated path is
/// collected and the smallest is reported, as the flattening path does.
/// Returns the pass-through pointers the gate SAW (a pointer inside an unopened
/// subtree travels with that subtree and needs no entry).
fn incremental_gitlink_gate(
    source: &mut dyn TreeSource,
    sides: &[Option<WalkEntry>; 3],
) -> Result<GitlinkEntries, PullMergeError> {
    let mut arbitrated: Vec<PathBuf> = Vec::new();
    let mut passthrough = GitlinkEntries::new();
    gitlink_gate_walk(
        source,
        Path::new(""),
        *sides,
        &mut arbitrated,
        &mut passthrough,
    )?;
    arbitrated.sort();
    if let Some(path) = arbitrated.into_iter().next() {
        return Err(PullMergeError::GitlinkUnsupported(GitlinkNotSupported {
            operation: "merge",
            path,
        }));
    }
    Ok(passthrough)
}

fn gitlink_gate_walk(
    source: &mut dyn TreeSource,
    dir: &Path,
    sides: [Option<WalkEntry>; 3],
    arbitrated: &mut Vec<PathBuf>,
    passthrough: &mut GitlinkEntries,
) -> Result<(), PullMergeError> {
    if let [Some(b), Some(o), Some(t)] = sides
        && b == o
        && o == t
    {
        return Ok(());
    }
    let levels = read_walk_level(source, sides)?;
    let mut names: BTreeSet<&String> = BTreeSet::new();
    for level in &levels {
        names.extend(level.keys());
    }
    for name in names {
        let path = dir.join(name);
        let entries = [
            levels[0].get(name).copied(),
            levels[1].get(name).copied(),
            levels[2].get(name).copied(),
        ];
        let gitlink = |entry: Option<WalkEntry>| {
            entry.is_some_and(|entry| entry.mode == TreeItemMode::Commit)
        };
        if entries.iter().any(|entry| gitlink(*entry)) {
            match entries {
                [Some(b), Some(o), Some(t)] if b == o && o == t => {
                    passthrough.insert(path, b.id);
                }
                _ => arbitrated.push(path),
            }
            continue;
        }
        let trees = entries.map(|entry| entry.filter(|entry| entry.is_tree()));
        if trees.iter().any(Option::is_some) {
            gitlink_gate_walk(source, &path, trees, arbitrated, passthrough)?;
        }
    }
    Ok(())
}

/// The incremental counterpart of the flattening half of
/// `perform_three_way_merge`: same gates, same outputs, same writes — only the
/// tree reads differ.
async fn perform_incremental_three_way_merge(
    current_commit: Commit,
    target_commit: Commit,
    resolved_target: &MergeTarget,
    base_commit: Option<&Commit>,
    head_name: String,
    upstream: &str,
    options: ThreeWayMergeOptions<'_>,
) -> Result<Option<PullMergeSummary>, PullMergeError> {
    // ROOT trees go through `refs/replace` exactly as the flattening path's
    // `load_object(&commit.tree_id)` does; nested trees are read raw on both
    // paths (`Tree::load` there, `load_object_raw` here). Same view, same ids.
    let base_tree = base_commit.map(|base| super::replace::resolve(base.tree_id));
    // The single real base is recorded in the merge state exactly as the
    // flattening path records it (`recorded_merge_base`); `None` is the
    // unrelated-history virtual empty base.
    let recorded_base = base_commit.map(|base| base.id);
    let ours_tree = super::replace::resolve(current_commit.tree_id);
    let theirs_tree = super::replace::resolve(target_commit.tree_id);
    let mut source = ObjectStoreTrees::new();
    let mut virtual_blobs = VirtualBlobs::new();
    // MG-05: rename candidates are collected DURING the walk (and inside the
    // pruned diffs it already runs), so collection needs no extra reads; only
    // the deferred enumeration can read more, and only the subtrees that
    // differ on a side offering both a source and a destination.
    let rename_config = three_way_rename_config(&options).await?;
    // The walk itself performs content merges, so a valid style must reach it
    // and the later rename replay. A bad presentation setting is deferred until
    // the result actually needs conflict rendering; clean single-base merges
    // retain the established behavior of ignoring an irrelevant bad value.
    let (conflict_style, mut deferred_conflict_style_error) =
        match conflict_style_from_config().await {
            Ok(style) => (style, None),
            Err(error) => (ConflictStyle::Merge, Some(error)),
        };
    let mut auto_merged_paths = BTreeSet::new();
    let (walk, passthrough_gitlinks) = {
        let mut walk_context = TreeMergeContext::top_level_with_options(
            &options,
            conflict_style,
            upstream,
            &mut virtual_blobs,
        );
        let walked = incremental_merge_trees(
            &mut source,
            base_tree,
            ours_tree,
            theirs_tree,
            &mut walk_context,
            rename_config.enabled,
        )?;
        auto_merged_paths.extend(walk_context.auto_merged_paths);
        walked
    };
    if incremental_may_need_flat_directory_renames(
        &walk.rename_sources,
        &walk.rename_dests,
        &rename_config,
        &virtual_blobs,
    ) {
        return Ok(None);
    }
    let mut files_changed = walk.changed_paths;
    let df_candidates = walk.df_candidates;
    let introduced: HashSet<PathBuf> = walk
        .adopted_from_theirs
        .iter()
        .map(|(dir, _, _)| dir.clone())
        .collect();
    let mut merged_items = walk.merged;
    let mut conflicts = walk.conflicts;
    // The walk resolved each path on its own; a detected rename joins two of
    // them, so the pair is re-resolved at the new path (Git's
    // `process_renames` does the same to its already-collected entries).
    //
    let mut rename_context = TreeMergeContext::top_level_with_options(
        &options,
        conflict_style,
        upstream,
        &mut virtual_blobs,
    );
    let rename_decisions = apply_incremental_renames(
        &mut source,
        &walk.rename_sources,
        &walk.rename_dests,
        &rename_config,
        &mut merged_items,
        &mut conflicts,
        &mut files_changed,
        &mut auto_merged_paths,
        &mut rename_context,
        conflict_style,
        upstream,
        base_tree,
    )?;
    auto_merged_paths.extend(rename_context.auto_merged_paths);
    // Now the result is complete, so the collisions are settled last: an
    // accepted rename may have emptied a directory that was in the way, and it
    // may equally have CONSUMED the file that made a collision in the first
    // place. A candidate at the source of an accepted rename is exactly the
    // second case — the other side's file at `old` is the same file the rename
    // moved to its new path — so it is dropped rather than settled. The
    // flattening engine never sees these because it remaps before it resolves.
    // Both ends of an accepted rename are stale as collision candidates: the
    // SOURCE because the rename consumed the other side's file there, and the
    // DESTINATION because the fix-up has just resolved that path — settling a
    // candidate recorded during the walk would put the pre-rename blob back and
    // drop the resolved content from every stage (Codex R16/R17).
    let renamed_paths: HashSet<&Path> = rename_decisions
        .decisions
        .iter()
        .flat_map(|decision| match &decision.declined {
            None => [Some(decision.old.as_path()), Some(decision.new.as_path())],
            Some(RenameDeclined::DestinationCollision) => [Some(decision.old.as_path()), None],
            _ => [None, None],
        })
        .flatten()
        .collect();
    // CSR-21 (#1008): when a declined rename/delete (or source type-change)
    // collides with a directory at the destination path, carry the renamed
    // source's base entry onto the D/F candidate so `<dest>~<side>` records
    // both stage 1 (base) and stage 2/3 (file) just like Git.
    let mut rename_source_bases: HashMap<&Path, MergeTreeEntry> = HashMap::new();
    let has_declined_source_conflict = rename_decisions.decisions.iter().any(|decision| {
        matches!(
            decision.declined,
            Some(RenameDeclined::SourceDeleted | RenameDeclined::SourceTypeChanged)
        )
    });
    if has_declined_source_conflict {
        let source_maps: [HashMap<&Path, MergeTreeEntry>; 2] = [
            walk.rename_sources[0]
                .iter()
                .map(|(path, base_entry, _)| (path.as_path(), *base_entry))
                .collect(),
            walk.rename_sources[1]
                .iter()
                .map(|(path, base_entry, _)| (path.as_path(), *base_entry))
                .collect(),
        ];
        for decision in &rename_decisions.decisions {
            if !matches!(
                decision.declined,
                Some(RenameDeclined::SourceDeleted | RenameDeclined::SourceTypeChanged)
            ) {
                continue;
            }
            let side_idx = match decision.side {
                MergeSide::Ours => 0,
                MergeSide::Theirs => 1,
            };
            if let Some(&base_entry) = source_maps[side_idx].get(decision.old.as_path()) {
                rename_source_bases.insert(decision.new.as_path(), base_entry);
            }
        }
    }
    let df_candidates: Vec<DfCandidate> = df_candidates
        .into_iter()
        .filter(|candidate| {
            !renamed_paths.contains(candidate.path.as_path())
                && !rename_decisions
                    .consumed_blocked_sources
                    .contains(&candidate.path)
        })
        .map(|mut candidate| {
            if let Some(BlockedRenameMerge::Clean {
                entry: merged_entry,
                ..
            }) = rename_decisions.blocked_merges.get(&candidate.path)
            {
                candidate.file = *merged_entry;
            }
            if candidate.base_file.is_none()
                && let Some(&base_entry) = rename_source_bases.get(candidate.path.as_path())
            {
                candidate.base_file = Some(base_entry);
            }
            candidate
        })
        .collect();
    settle_incremental_df_conflicts(
        &mut source,
        &mut merged_items,
        &mut conflicts,
        df_candidates,
        &mut files_changed,
    )?;
    apply_blocked_rename_content_conflicts(
        &rename_decisions.blocked_merges,
        &mut merged_items,
        &mut conflicts,
    );

    if !conflicts.is_empty()
        && let Some(error) = deferred_conflict_style_error.take()
    {
        return Err(pull_conflict_style_error(error));
    }

    if options.dry_run {
        // A preview writes nothing, so there is no write preflight to wait for
        // — and it must still report the rename decisions the real merge would
        // make (Codex R13 P2). `--json`/`--machine` stay silent, as always.
        announce_rename_notices(
            &rename_decisions.notes,
            &rename_decisions.limited,
            upstream,
            options.output,
        );
        // A real merge's checkout reads every tree the result carries and
        // fails on a missing one before it writes anything; a preview has no
        // checkout, so it probes those trees itself (read-only, through the
        // caching source — the trees the walk opened cost nothing more). This
        // is what keeps the preview's verdict equal to the real merge's, at the
        // read cost the flattening preview always paid.
        // Seen the way the REAL merge would see them. A clean merge checks out
        // the result, and the checkout resolves `refs/replace` on nested trees
        // (`reset::rebuild_index_from_tree` uses `load_object`) — so a clean
        // preview probes through a fresh replacement-aware source. A
        // CONFLICTED merge never checks out: it expands the carried subtrees
        // through the walk's own raw source to write the conflict state — so a
        // conflicted preview probes through that same raw source. Either way
        // the preview fails exactly where the real merge would, and passes
        // where it would.
        if conflicts.is_empty() {
            let mut checkout_view = ObjectStoreTrees::as_checkout_sees_them();
            probe_carried_trees_readable(&mut checkout_view, &merged_items)?;
        } else {
            probe_carried_trees_readable(&mut source, &merged_items)?;
        }
        conflicts.sort_by(|(left, _), (right, _)| left.cmp(right));
        let placements = conflict_placements(
            &conflicts,
            &incremental_df_occupancy(
                &mut source,
                [base_tree, Some(ours_tree), Some(theirs_tree)],
                &merged_items,
                &conflicts,
            )?,
            upstream,
        );
        report_incremental_walk_stats();
        let conflicted_paths: Vec<String> = placements
            .iter()
            .map(|(path, _, _)| display_repo_path(path))
            .collect();
        let conflict_kinds = conflict_reports(&placements);
        let would_conflict = !conflicted_paths.is_empty();
        return Ok(Some(PullMergeSummary {
            strategy: "three-way".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths,
            aborted: false,
            continued: false,
            dry_run: true,
            would_conflict,
            conflict_kinds,
            autostash: None,
        }));
    }

    let strategy_name = Some(options.strategy.unwrap_or(MergeStrategy::Ort).name());
    let message_settings = MergeMessageSettings::from_three_way_options(&options);
    let initial_message = build_initial_merge_message(
        current_commit.id,
        resolved_target,
        &head_name,
        message_settings,
    )
    .await?;

    if !conflicts.is_empty() {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        // The conflict path writes per-file index entries and worktree files,
        // so EVERY carried subtree is expanded here — the conflicted index
        // lists every file. Reads here are O(tree), as the flattening path's
        // were; the pruning pays off on the decision and on the clean path.
        expand_adopted_subtrees(&mut source, &mut merged_items)?;
        let (mut base_items, _) = match base_tree {
            Some(id) => split_gitlink_entries(tree_leaves(&mut source, id)?),
            None => (HashMap::new(), GitlinkEntries::new()),
        };
        // The SAME resolved roots the walk merged, so the stage-2/stage-3
        // entries name what was actually merged (a replaced root included).
        let (mut our_items, _) = split_gitlink_entries(tree_leaves(&mut source, ours_tree)?);
        let (mut their_items, _) = split_gitlink_entries(tree_leaves(&mut source, theirs_tree)?);
        // MG-05: a conflict the rename moved is unmerged at the NEW path, so
        // its stages must be looked up there — the same remap the flattening
        // engine applies to its maps before it resolves anything.
        // MG-06: replaying the SAME surgery the walk's rename pass performed
        // is what makes the stages agree with it — a rename/rename(1to2) puts
        // the one merged blob on both destinations and keeps the base under
        // the old name, a collision drops the source entirely. The content
        // merges are deterministic, so replaying them re-derives the identical
        // object ids; the forced conflicts are already in `conflicts` and the
        // replay's copy is discarded.
        let mut replayed_forced = Vec::new();
        apply_renames(
            &mut base_items,
            &mut our_items,
            &mut their_items,
            &rename_decisions.decisions,
            &mut replayed_forced,
            conflict_style,
            (
                df_branch_label(MergeSide::Ours, upstream).as_str(),
                upstream,
            ),
            &mut TreeMergeContext::top_level_with_options(
                &options,
                conflict_style,
                upstream,
                &mut virtual_blobs,
            ),
        )?;
        let mut conflict_paths_seen: HashSet<PathBuf> =
            conflicts.iter().map(|(path, _)| path.clone()).collect();
        for (path, kind) in &replayed_forced {
            if options.dry_run && matches!(kind, ConflictKind::RenameSourceOnly { .. }) {
                continue;
            }
            if conflict_paths_seen.insert(path.clone()) {
                merged_items.remove(path);
                conflicts.push((path.clone(), *kind));
            }
        }
        remove_prefix_files(&mut merged_items);
        conflicts.sort_by(|(left, _), (right, _)| left.cmp(right));
        let placements = conflict_placements(
            &conflicts,
            &incremental_df_occupancy(
                &mut source,
                [base_tree, Some(ours_tree), Some(theirs_tree)],
                &merged_items,
                &conflicts,
            )?,
            upstream,
        );
        report_incremental_walk_stats();
        let marker_labels = GitConflictLabels::for_merge(upstream, recorded_base.as_ref());
        let rename_labels = rename_marker_labels(
            &rename_decisions.decisions,
            &rename_decisions.relocated_rename_paths,
            &marker_labels,
            &placements,
        );
        write_conflicted_merge_state(MergeConflictInput {
            head_name,
            message: resolved_message,
            squash: options.squash,
            upstream: upstream.to_string(),
            marker_labels,
            rename_labels,
            comment_char: merge_comment_char().await?,
            use_scissors: merge_uses_scissors_for_conflicts(message_settings.cleanup).await?,
            base: recorded_base,
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: options.signing_policy,
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            strategy: options.strategy,
            ours: current_commit.id,
            theirs: target_commit.id,
            merged_items,
            placements: placements.clone(),
            base_items,
            our_items,
            their_items,
            conflict_style,
        })
        .await?;
        // Announced only now: the writer's preflight (untracked collisions,
        // symlink traversal, directory takeover) may still refuse the merge,
        // and Git prints nothing when it does. Same for the rename notices.
        let rename_delete_dests = rename_delete_destinations(&rename_decisions.notes);
        let auto_merged_df_paths: HashSet<&Path> = rename_decisions
            .blocked_merges
            .iter()
            .filter_map(|(path, outcome)| match outcome {
                BlockedRenameMerge::Clean {
                    auto_merged: true, ..
                } => Some(path.as_path()),
                _ => None,
            })
            .collect();
        announce_rename_notices(
            &rename_decisions.notes,
            &rename_decisions.limited,
            upstream,
            options.output,
        );
        announce_merge_conflicts(
            &placements,
            upstream,
            &rename_delete_dests,
            &auto_merged_df_paths,
            &auto_merged_paths,
            options.squash,
            options.output,
        );
        if let Err(error) = crate::command::rerere::auto_update(options.rerere_autoupdate).await {
            tracing::warn!("rerere auto-update after merge conflict failed: {error}");
        }
        let paths = placements
            .iter()
            .map(|(path, _, _)| display_repo_path(path))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(PullMergeError::Conflicts {
            paths,
            squash: options.squash,
        });
    }

    let current_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let gitlink_paths: Vec<PathBuf> = passthrough_gitlinks.keys().cloned().collect();
    // Untracked-collision check. The flattening path hands
    // `ensure_no_untracked_conflicts` every leaf; here an adopted subtree is
    // expanded only when an untracked path collides with it (Git's
    // `paths_conflict`, both directions), so the common case reads nothing
    // more. Recomputed from the CURRENT untracked set at every check point — a
    // hook below may create files after this first pass.
    ensure_no_untracked_conflicts(
        &current_index,
        &adopted_aware_write_paths(&mut source, &merged_items, &introduced, &current_index)?,
        &gitlink_paths,
    )?;
    ensure_no_overlapping_unstaged_incremental(
        &mut source,
        &current_index,
        &merged_items,
        &[],
        strategy_name,
    )?;
    // The preflight passed, so the merge will happen: the rename notices can be
    // printed now (Codex R12 P2 — a refused merge prints no rename decision).
    announce_rename_notices(
        &rename_decisions.notes,
        &rename_decisions.limited,
        upstream,
        options.output,
    );
    announce_clean_auto_merges(&auto_merged_paths, options.output);

    // No readability pass over adopted subtrees here — see the invariant on
    // `incremental_merge_trees`: every tree the walk left unopened is one HEAD
    // already references, so the result cannot introduce an unreadable tree
    // the flattening path would have caught; the gate has already opened (and
    // therefore validated) every tree the merge newly brings in.
    let tree_id = create_tree_from_items_map(&merged_items).map_err(PullMergeError::TreeCreate)?;

    if options.squash {
        report_incremental_walk_stats();
        reset_index_and_workdir_to_tree(&tree_id).await?;
        record_squash_message_for_targets(
            current_commit.id,
            &[target_commit.id],
            &[],
            merge_comment_char().await?,
            false,
        )?;
        return Ok(Some(PullMergeSummary {
            strategy: "squash".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: Vec::new(),
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        }));
    }

    if options.no_commit {
        let resolved_message =
            finalize_merge_message(&initial_message, message_settings.cleanup, false).await?;
        report_incremental_walk_stats();
        reset_index_and_workdir_to_tree(&tree_id).await?;
        MergeState {
            head_name: head_name.clone(),
            orig_head: current_commit.id.to_string(),
            target: target_commit.id.to_string(),
            target_ref: upstream.to_string(),
            targets: Vec::new(),
            target_refs: Vec::new(),
            base: recorded_base.map(|base| base.to_string()),
            strategy: options.strategy,
            allow_unrelated_histories: options.allow_unrelated_histories,
            skip_hooks: options.skip_hooks,
            signing_policy: Some(options.signing_policy),
            signoff: options.signoff,
            show_stat: options.show_stat,
            rerere_autoupdate: options.rerere_autoupdate,
            conflicted_paths: Vec::new(),
            message: Some(resolved_message),
            external_strategy: None,
            auto_merge: None,
        }
        .save()?;
        return Ok(Some(PullMergeSummary {
            strategy: "no-commit".to_string(),
            selected_strategy: None,
            old_commit: Some(current_commit.id.to_string()),
            commit: None,
            files_changed,
            up_to_date: false,
            parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
            conflicted_paths: Vec::new(),
            aborted: false,
            continued: false,
            dry_run: false,
            would_conflict: false,
            conflict_kinds: Vec::new(),
            autostash: None,
        }));
    }

    if !options.skip_hooks {
        run_pre_merge_commit_hook(options.output).await?;
        ensure_no_staged_changes_before_merge(strategy_name).await?;
        let hooked_index = Index::load(path::index())
            .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
        ensure_no_overlapping_unstaged_incremental(
            &mut source,
            &hooked_index,
            &merged_items,
            &[],
            strategy_name,
        )?;
        // The hook may have created an untracked path — under an adopted
        // subtree included — after the first check: recompute, do not reuse.
        ensure_no_untracked_conflicts(
            &hooked_index,
            &adopted_aware_write_paths(&mut source, &merged_items, &introduced, &hooked_index)?,
            &gitlink_paths,
        )?;
    }
    let message = match run_merge_message_lifecycle(
        &initial_message,
        message_settings.cleanup,
        message_settings.edit,
        options.skip_hooks,
        options.output,
    )
    .await
    {
        Ok(message) => message,
        Err(error @ PullMergeError::Editor(_)) => {
            let prepared_fallback = merge_message_path()
                .ok()
                .and_then(|p| read_merge_message(&p).ok())
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| initial_message.clone());
            let fallback =
                finalize_merge_message(&prepared_fallback, message_settings.cleanup, false).await?;
            reset_index_and_workdir_to_tree(&tree_id).await?;
            MergeState {
                head_name: head_name.clone(),
                orig_head: current_commit.id.to_string(),
                target: target_commit.id.to_string(),
                target_ref: upstream.to_string(),
                targets: Vec::new(),
                target_refs: Vec::new(),
                base: recorded_base.map(|base| base.to_string()),
                strategy: options.strategy,
                allow_unrelated_histories: options.allow_unrelated_histories,
                skip_hooks: options.skip_hooks,
                signing_policy: Some(options.signing_policy),
                signoff: options.signoff,
                show_stat: options.show_stat,
                rerere_autoupdate: options.rerere_autoupdate,
                conflicted_paths: Vec::new(),
                message: Some(fallback),
                external_strategy: None,
                auto_merge: None,
            }
            .save()?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    ensure_no_staged_changes_before_merge(strategy_name).await?;
    let hooked_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    ensure_no_overlapping_unstaged_incremental(
        &mut source,
        &hooked_index,
        &merged_items,
        &[],
        strategy_name,
    )?;
    ensure_no_untracked_conflicts(
        &hooked_index,
        &adopted_aware_write_paths(&mut source, &merged_items, &introduced, &hooked_index)?,
        &gitlink_paths,
    )?;
    let merge_commit = build_merge_commit(
        tree_id,
        vec![current_commit.id, target_commit.id],
        &message,
        options.signing_policy,
        options.signoff,
    )
    .await?;
    report_incremental_walk_stats();
    // Check out the result BEFORE the commit and HEAD are written. The
    // checkout rebuilds the index from the result tree and so reads every tree
    // and blob it carries — it is the one full read the merge cannot avoid, and
    // doing it first makes it the validation the flattening path got for free
    // from flattening: a tree or blob the result names but the store lacks
    // fails here, with HEAD, the index and the working tree untouched
    // (`rebuild_index_from_tree` loads everything before the index is saved).
    // The flattening path writes the commit and HEAD first; its crash window
    // leaves HEAD moved and the tree not checked out. This order's window
    // leaves the merge result checked out and staged under the OLD HEAD, with
    // no merge state — visible as staged changes, recoverable by committing or
    // resetting. Git writes index/worktree first as well.
    reset_index_and_workdir_to_tree(&tree_id).await?;
    save_object(&merge_commit, &merge_commit.id)
        .map_err(|error| PullMergeError::CommitSave(error.to_string()))?;
    update_head_with_reflog(
        &head_name,
        merge_commit.id,
        upstream,
        options.strategy.map_or("three-way", MergeStrategy::name),
    )
    .await?;
    run_advisory_repo_hook(RepoHook::PostCommit, &[], None, options.output).await;

    Ok(Some(PullMergeSummary {
        strategy: "three-way".to_string(),
        selected_strategy: None,
        old_commit: Some(current_commit.id.to_string()),
        commit: Some(merge_commit.id.to_string()),
        files_changed,
        up_to_date: false,
        parents: vec![current_commit.id.to_string(), target_commit.id.to_string()],
        conflicted_paths: Vec::new(),
        aborted: false,
        continued: false,
        dry_run: false,
        would_conflict: false,
        conflict_kinds: Vec::new(),
        autostash: None,
    }))
}

/// Read-only availability probe for `--dry-run`: load every tree the result
/// carries by id, the way the checkout will (replacement-aware source), failing
/// with [`PullMergeError::TreeLoad`] where the checkout would fail. Trees only
/// — the checkout is what reads blobs. Costs the carried trees once, which is
/// what the flattening preview read anyway.
fn probe_carried_trees_readable(
    source: &mut dyn TreeSource,
    merged: &HashMap<PathBuf, MergeTreeEntry>,
) -> Result<(), PullMergeError> {
    let mut stack: Vec<ObjectHash> = merged
        .values()
        .filter(|entry| entry.mode == TreeItemMode::Tree)
        .map(|entry| entry.hash)
        .collect();
    while let Some(id) = stack.pop() {
        let tree = source.tree(&id)?;
        stack.extend(
            tree.tree_items
                .iter()
                .filter(|item| item.mode == TreeItemMode::Tree)
                .map(|item| item.id),
        );
    }
    Ok(())
}

/// The leaf paths the merge result will write, for the untracked-collision
/// check: every leaf in `merged`, plus the leaves of any result-INTRODUCING
/// subtree (`introduced`: adopted from theirs or added by theirs) that an
/// untracked path currently collides with (`paths_conflict`, both directions).
/// A subtree nothing collides with — or one ours already had — is not
/// expanded: nothing under it can be overwritten, and expanding it would read
/// for no reason. Recomputed at every check point, so a file a hook created in
/// between is seen.
fn adopted_aware_write_paths(
    source: &mut dyn TreeSource,
    merged: &HashMap<PathBuf, MergeTreeEntry>,
    introduced: &HashSet<PathBuf>,
    current_index: &Index,
) -> Result<Vec<PathBuf>, PullMergeError> {
    let untracked =
        worktree::untracked_workdir_paths(current_index).map_err(PullMergeError::IndexLoad)?;
    let mut check_items = merged.clone();
    // Only subtrees the RESULT introduces (adopted from theirs, or added by
    // theirs) can write anything the working tree does not already track; a
    // subtree ours already had (agreed by all three, or ours' own) changes no
    // file, so an untracked path beneath it is not overwritten and there is
    // nothing to expand — which keeps a huge unchanged subtree unopened even
    // when the working tree has untracked files under it.
    let colliding: Vec<PathBuf> = check_items
        .iter()
        .filter(|(dir, entry)| {
            entry.mode == TreeItemMode::Tree
                && introduced.contains(*dir)
                && untracked
                    .iter()
                    .any(|path| worktree::paths_conflict(path, dir))
        })
        .map(|(dir, _)| dir.clone())
        .collect();
    if !colliding.is_empty() {
        let mut only: HashMap<PathBuf, MergeTreeEntry> = colliding
            .iter()
            .filter_map(|dir| check_items.remove(dir).map(|entry| (dir.clone(), entry)))
            .collect();
        expand_adopted_subtrees(source, &mut only)?;
        check_items.extend(only);
    }
    check_items.retain(|_, entry| entry.mode != TreeItemMode::Tree);
    Ok(worktree_paths_to_write(&check_items))
}

/// Every leaf of `root` as `(path, id, mode)`, through the walk's source.
fn tree_leaves(
    source: &mut dyn TreeSource,
    root: ObjectHash,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, PullMergeError> {
    let mut leaves = Vec::new();
    let mut stack = vec![(PathBuf::new(), root)];
    while let Some((prefix, id)) = stack.pop() {
        let tree = source.tree(&id)?;
        for item in &tree.tree_items {
            let path = prefix.join(&item.name);
            if item.mode == TreeItemMode::Tree {
                stack.push((path, item.id));
            } else {
                leaves.push((path, item.id, item.mode));
            }
        }
    }
    Ok(leaves)
}

/// The merged paths that will actually be materialized in the working tree.
///
/// Pass-through gitlinks are excluded: Libra never writes a submodule working
/// tree, so an already-present submodule directory must not be mistaken for an
/// untracked path the merge is about to overwrite.
/// Non-Unix platforms have no symlinks: the fallback writes the link target
/// text as a regular file (matching `checkout`).
/// Mode-aware writer: the file is created with the entry-mode permissions
/// under the process umask and replaced atomically through the shared
/// worktree-blob primitive (ADR-FM-02/03). The path safety checks stay here:
/// never write THROUGH a symbolic link (an ignored `foo -> /elsewhere` would
/// redirect the write outside the working tree), and take over an ignored file
/// or emptied directory standing where the blob must go.
/// Remove a plain FILE standing where a directory of `relative` must go — the
/// only shape that reaches here is an IGNORED file (an untracked, non-ignored
/// one refuses the merge in `ensure_no_untracked_conflicts`, a tracked one is
/// in this merge's removals, and a symlinked component was refused by
/// `refuse_symlink_components`). Git replaces such a file with the directory;
/// without this `create_dir_all` fails mid-write, and on the flattening path
/// that happens after HEAD has already moved.
/// Make `full` writable as a file or a link: a symbolic link there is
/// unlinked (never followed), and a directory is taken over when it holds
/// nothing but (nested) empty directories — MG-04's `foo/` giving way back to
/// the file `foo`, whose tracked files were removed just before, and whose
/// non-empty case the write preflight already refused.
/// Refuse to write `relative` if any directory on its way is a symbolic link
/// (Git: "beyond a symbolic link"). Checked with `symlink_metadata`, never
/// following the link.
/// The same check over every path a merge is about to write OR remove, run
/// BEFORE the first mutation so a refused merge leaves nothing behind. A
/// symlink on the way is tolerated only when it is itself one of the tracked
/// paths this merge removes (a symlink `foo` giving way to the directory
/// `foo/`): removals run first, so by the time `foo/bar` is written the link
/// is gone. Any other symlink — an ignored `gone -> /elsewhere` above a
/// historical `gone/file`, say — would make a removal unlink an external file
/// or a write land outside the working tree, and refuses the merge.
/// The first entry under `dir` that this merge is not going to remove, as a
/// path relative to `workdir` (`None` when the directory holds nothing else).
/// Never follows a symbolic link.
/// Remove a directory that holds nothing but (nested) empty directories —
/// what `foo/a/` looks like once its tracked files are gone. Any file inside
/// is an error: nothing untracked is ever deleted here.
/// After a tracked file is removed, drop the directories it leaves empty (up
/// to, not including, the working tree root) — as Git's checkout does. A
/// directory that still holds anything stays.
/// Conflict-marker files keep the executable bit of the unmerged index entry
/// (stage 2, else stage 3/0): mode-aware materialization per ADR-FM-02/03.
fn worktree_conflict_executable(path: &Path) -> bool {
    let Ok(name) = normalized_path_to_index_key(path) else {
        return false;
    };
    Index::load(crate::utils::path::index())
        .ok()
        .and_then(|index| {
            [2u8, 3, 0]
                .iter()
                .find_map(|stage| index.get(name.as_ref(), *stage))
                .map(|entry| entry.mode & 0o111 != 0)
        })
        .unwrap_or(false)
}

/// Build the worktree content for a both-modified conflict.
///
/// When all three sides are UTF-8 text, this runs a line-level three-way merge
/// (`diffy` with Git's two-marker `merge` conflict style) so the conflict
/// markers enclose only the diverging hunks — matching Git — instead of wrapping
/// each whole file in a single conflict region. A missing base (an add/add
/// conflict) is treated as an empty common ancestor and still merges line-level.
/// Binary content falls back to whole-file markers, where a line-level merge
/// would be meaningless; an unreadable base blob is a hard error (propagated),
/// not a silent fallback.
/// Render a both-modified conflict as a line-level three-way merge, matching
/// Git: the conflict markers enclose only the diverging hunks (lines shared by
/// both sides stay outside the markers) instead of wrapping each whole file in a
/// single conflict region. Shared by `merge`/`pull` (here) and `cherry-pick`.
///
/// Returns `None` when a line-level merge is not applicable — any side is not
/// UTF-8 text (binary), or the content merged with no real text conflict — so
/// the caller can fall back to its whole-file presentation. `base` is the
/// common-ancestor content (`None` for an add/add conflict with no base).
/// `commit_label` is the `>>>>>>>` side label (e.g. the other commit's
/// abbreviation).
/// Same as [`render_line_level_conflict`], but uses the full Git-form label
/// triple (HF-04 / ADR-HF-05) including the diff3 ancestor label.
/// The conflict-marker length to use, mirroring Git: the default of 7, bumped to
/// one longer than the longest run of leading conflict-marker characters
/// (`<` `>` `=` `|`) on any line of the inputs, so a content line that itself
/// looks like a marker is never confused with a generated one.
/// Rewrite `diffy`'s conflict-marker labels (`ours` / `theirs`) to Git's
/// (`HEAD` / the other side's abbreviation).
///
/// Matches WHOLE LINES only: a line is relabelled exactly when it equals the
/// generated marker (`{marker} ours` / `{marker} theirs`). Combined with the
/// [`conflict_marker_length`] bump (which guarantees no input line *starts* with
/// that many markers), this leaves any content that merely *contains* a
/// marker-like substring — e.g. `prefix <<<<<<< ours` — untouched.
fn index_tree_items(index: &Index) -> Result<HashMap<PathBuf, MergeTreeEntry>, PullMergeError> {
    let mut items = HashMap::new();
    for path in index.tracked_files() {
        if let Some(entry) = index.get(normalized_path_to_index_key(&path)?.as_ref(), 0) {
            items.insert(
                path,
                MergeTreeEntry {
                    hash: entry.hash,
                    mode: index_mode_to_tree_item_mode(entry.mode)?,
                },
            );
        }
    }
    Ok(items)
}

pub(crate) fn create_tree_from_items_map(
    items: &HashMap<PathBuf, MergeTreeEntry>,
) -> Result<ObjectHash, String> {
    // Delegate to the shared nested-tree builder so merge, cherry-pick, and
    // `write-tree` share one tree-construction rule (and one bug-fix surface).
    // Merge entries already carry a `TreeItemMode`, so they map straight onto
    // the builder's leaf tuples.
    let leaves = items
        .iter()
        .map(|(path, entry)| (path.clone(), entry.mode, entry.hash));
    tree_plumbing::write_tree_from_leaves(leaves).map_err(|error| error.to_string())
}

fn clone_index_entry(
    entry: &git_internal::internal::index::IndexEntry,
) -> git_internal::internal::index::IndexEntry {
    git_internal::internal::index::IndexEntry {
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

async fn prefetch_missing_materialized_blobs_for_merge(
    rebuilt_index: &Index,
) -> Result<(), PullMergeError> {
    let partial_remote = match crate::internal::config::ConfigKv::get_var_case_insensitive(
        "extensions.",
        "partialclone",
    )
    .await
    .map_err(|error| {
        PullMergeError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
            key: "extensions.partialClone".to_string(),
            detail: format!("{error:#}"),
        })
    })? {
        Some(entry) if !entry.is_valueless() => Some(entry.value),
        _ => None,
    };
    let Some(remote) = partial_remote else {
        return Ok(());
    };
    let storage = crate::utils::util::try_objects_storage()
        .map_err(|error| PullMergeError::MergePrefetchFailed(error.to_string()))?;
    let mut missing = std::collections::BTreeSet::new();
    for entry in rebuilt_index.tracked_entries(0) {
        if entry.flags.skip_worktree || (entry.mode & 0o170000) == 0o160000 {
            continue;
        }
        if storage.get_object_type(&entry.hash).is_err() {
            missing.insert(entry.hash);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let missing_vec: Vec<ObjectHash> = missing.into_iter().collect();
    let trace_guard = crate::utils::trace2::start_promisor_fetch(&remote, missing_vec.len() as u64);
    match crate::command::fetch::lazy_fetch_objects(&missing_vec).await {
        Ok(_) => {
            trace_guard.finish(0);
            Ok(())
        }
        Err(error) => {
            trace_guard.finish(128);
            Err(PullMergeError::MergePrefetchFailed(error.to_string()))
        }
    }
}

async fn reset_index_and_workdir_to_tree(tree_id: &ObjectHash) -> Result<(), PullMergeError> {
    let tree: Tree = load_object(tree_id).map_err(|error| PullMergeError::TreeLoad {
        tree_id: tree_id.to_string(),
        detail: error.to_string(),
    })?;
    let current_index =
        Index::load(path::index()).map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let sparse_rules = crate::internal::sparse_checkout::load_active_rules()
        .await
        .map_err(|error| PullMergeError::IndexLoad(error.to_string()))?;
    let mut rebuilt_index = Index::new();
    reset::rebuild_index_from_tree_with_sparse(
        &tree,
        &mut rebuilt_index,
        "",
        sparse_rules.as_ref(),
    )
    .map_err(PullMergeError::TreeCreate)?;
    if sparse_rules.is_none() {
        crate::utils::index_ext::preserve_skip_worktree_from(&current_index, &mut rebuilt_index);
    }
    prefetch_missing_materialized_blobs_for_merge(&rebuilt_index).await?;
    if sparse_rules.is_some() {
        let mut materialized_current = Index::new();
        for stage in 0u8..=3 {
            for entry in current_index.tracked_entries(stage) {
                if stage != 0 || !entry.flags.skip_worktree {
                    materialized_current.add(clone_index_entry(entry));
                }
            }
        }
        let mut materialized_new = Index::new();
        for entry in rebuilt_index.tracked_entries(0) {
            if !entry.flags.skip_worktree {
                materialized_new.add(clone_index_entry(entry));
            }
        }
        reset_workdir_tracked_only(&materialized_current, &materialized_new).await?;
    } else {
        reset_workdir_tracked_only(&current_index, &rebuilt_index).await?;
    }
    // MP2-19 (#1026): carry over stage-0 stat cache entries from `current_index`
    // for every unchanged `(hash, mode)` path so skipped-rewrite files keep
    // their clean stat cache (and unrelated dirty files retain their pre-merge
    // stat mismatch so `libra status` continues reporting them accurately).
    let mut new_index = Index::new();
    for entry in rebuilt_index.tracked_entries(0) {
        if let Some(existing) = current_index.get(&entry.name, 0)
            && existing.hash == entry.hash
            && existing.mode == entry.mode
            && existing.flags.skip_worktree == entry.flags.skip_worktree
        {
            new_index.add(clone_index_entry(existing));
        } else {
            new_index.add(clone_index_entry(entry));
        }
    }
    crate::utils::index_tx::publish(&new_index, &path::index())
        .map(|_| ())
        .map_err(|error| PullMergeError::IndexSave(error.to_string()))
}

/// Whether `path` is recorded in `index` as a gitlink (`160000`) at stage 0.
fn is_gitlink_index_path(index: &Index, path: &Path) -> Result<bool, PullMergeError> {
    Ok(index
        .get(normalized_path_to_index_key(path)?.as_ref(), 0)
        .is_some_and(|entry| entry.mode & 0o170000 == 0o160000))
}

pub(crate) fn has_unmerged_index_entries() -> Result<bool, String> {
    let index_path = path::index();
    if !index_path.exists() {
        return Ok(false);
    }
    let index = Index::load(&index_path).map_err(|error| error.to_string())?;
    Ok(has_unmerged_entries(&index))
}

fn has_unmerged_entries(index: &Index) -> bool {
    !unresolved_conflicted_paths(index, &[]).is_empty()
}

pub(crate) fn unresolved_conflicted_paths(
    index: &Index,
    conflicted_paths: &[String],
) -> Vec<String> {
    let resolved: HashSet<String> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();
    let staged_conflicts = staged_conflict_paths(index);
    let mut paths: Vec<String> = if conflicted_paths.is_empty() {
        staged_conflicts.into_iter().collect()
    } else {
        conflicted_paths
            .iter()
            .filter(|path| staged_conflicts.contains(path.as_str()))
            .cloned()
            .collect()
    };
    paths.retain(|path| !resolved.contains(path.as_str()));
    paths.sort();
    paths
}

fn staged_conflict_paths(index: &Index) -> HashSet<String> {
    (1..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| entry.name.clone())
        .collect()
}

fn path_to_index_key(path: &Path) -> Result<&str, PullMergeError> {
    path.to_str().ok_or_else(|| {
        PullMergeError::IndexSave(format!("path is not valid UTF-8: {}", path.display()))
    })
}

fn normalized_path_to_index_key(path: &Path) -> Result<Cow<'_, str>, PullMergeError> {
    path_to_index_key(path).map(crate::utils::index_path::normalize)
}

fn display_repo_path(path: &Path) -> String {
    crate::utils::index_path::normalize(path.to_string_lossy().as_ref()).into_owned()
}

fn tree_item_mode_to_index_mode(mode: TreeItemMode) -> Result<u32, PullMergeError> {
    match mode {
        TreeItemMode::Blob => Ok(0o100644),
        TreeItemMode::BlobExecutable => Ok(0o100755),
        TreeItemMode::Link => Ok(0o120000),
        TreeItemMode::Tree => Err(PullMergeError::IndexSave(
            "tree entry cannot be represented as a file index entry".to_string(),
        )),
        // Reachable only for a pass-through gitlink (ADR-MG-01): an arbitrated
        // one is refused by `ensure_gitlinks_not_arbitrated` long before the
        // index is built, so recording the unchanged pointer keeps the index
        // consistent with the merged tree instead of dropping the submodule.
        TreeItemMode::Commit => Ok(0o160000),
    }
}

fn index_mode_to_tree_item_mode(mode: u32) -> Result<TreeItemMode, PullMergeError> {
    match mode {
        0o100644 => Ok(TreeItemMode::Blob),
        0o100755 => Ok(TreeItemMode::BlobExecutable),
        0o120000 => Ok(TreeItemMode::Link),
        0o160000 => Ok(TreeItemMode::Commit),
        other => Err(PullMergeError::TreeCreate(format!(
            "unsupported index mode {other:o} while creating merge tree"
        ))),
    }
}

fn short_object_id(object_id: &ObjectHash) -> String {
    let object_id = object_id.to_string();
    object_id.chars().take(7).collect()
}

/// Git-form conflict-marker labels (issue #477 HF-04 / ADR-HF-05).
///
/// Ours is always `HEAD`. Theirs and the diff3 ancestor label depend on the
/// command: merge uses the user's original target spelling and the merge-base
/// abbrev7; cherry-pick uses `<abbrev7> (subject)`; revert uses
/// `parent of <abbrev7> (subject)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitConflictLabels {
    pub ours: String,
    pub base: String,
    pub theirs: String,
}

impl GitConflictLabels {
    pub(crate) const OURS: &'static str = "HEAD";

    /// Strip control characters so a subject or user spelling cannot inject
    /// extra marker lines.
    pub(crate) fn sanitize(raw: &str) -> String {
        raw.chars().filter(|c| !c.is_control()).collect()
    }

    pub(crate) fn first_subject_line(message: &str) -> String {
        let (body, _) = parse_commit_msg(message);
        let subject = body.lines().next().unwrap_or("").trim();
        Self::sanitize(subject)
    }

    pub(crate) fn abbrev7(id: &ObjectHash) -> String {
        short_object_id(id)
    }

    pub(crate) fn commit_subject(id: &ObjectHash, message: &str) -> String {
        format!(
            "{} ({})",
            Self::abbrev7(id),
            Self::first_subject_line(message)
        )
    }

    pub(crate) fn parent_of(id: &ObjectHash, message: &str) -> String {
        format!("parent of {}", Self::commit_subject(id, message))
    }

    /// Merge: theirs is the user's original target spelling; diff3 base is the
    /// merge-base abbrev7, or `"base"` when there is no single real ancestor.
    pub(crate) fn for_merge(target_spelling: &str, merge_base: Option<&ObjectHash>) -> Self {
        Self {
            ours: Self::OURS.to_string(),
            base: merge_base
                .map(Self::abbrev7)
                .unwrap_or_else(|| "base".to_string()),
            theirs: Self::sanitize(target_spelling),
        }
    }

    pub(crate) fn for_cherry_pick(id: &ObjectHash, message: &str) -> Self {
        Self {
            ours: Self::OURS.to_string(),
            base: Self::parent_of(id, message),
            theirs: Self::commit_subject(id, message),
        }
    }

    pub(crate) fn for_revert(id: &ObjectHash, message: &str) -> Self {
        Self {
            ours: Self::OURS.to_string(),
            base: Self::commit_subject(id, message),
            theirs: Self::parent_of(id, message),
        }
    }

    /// Rebase replay keeps the historical hash / `base` labels so its existing
    /// marker contract is unchanged (HF-04 only retargets merge/pick/revert).
    fn for_rebase_replay(replay_label: &str) -> Self {
        Self {
            ours: Self::OURS.to_string(),
            base: "base".to_string(),
            theirs: replay_label.to_string(),
        }
    }

    pub(crate) fn as_marker_labels(&self) -> ConflictMarkerLabels<'_> {
        ConflictMarkerLabels {
            ours: &self.ours,
            base: &self.base,
            theirs: &self.theirs,
        }
    }
}

#[cfg(test)]
#[path = "merge_rename_content_test.rs"]
mod merge_rename_content_test;

#[cfg(test)]
mod repository_fixture {
    use std::{env, panic::AssertUnwindSafe, path::PathBuf};

    use git_internal::hash::{HashKind, set_hash_kind};

    use crate::utils::{
        pager::LIBRA_TEST_ENV,
        test::{
            ChangeDirGuard, ConfigDbFixture, CwdLockGuard, ScopedEnvVar, cwd_lock_guard,
            setup_with_new_libra_in,
        },
        util::{self, DATABASE, ROOT_DIR},
    };

    struct HashKindRestore(HashKind);

    impl Drop for HashKindRestore {
        fn drop(&mut self) {
            set_hash_kind(self.0);
        }
    }

    pub(super) struct MergeTestRepository {
        // Restore CWD before removing either sandbox; keep the outer lock until
        // environment and hash-kind restoration have also completed.
        _cwd: ChangeDirGuard,
        _runtime: tokio::runtime::Runtime,
        config: ConfigDbFixture,
        _non_interactive: ScopedEnvVar,
        _hash_kind: HashKindRestore,
        repo: tempfile::TempDir,
        repo_path: PathBuf,
        _cwd_lock: CwdLockGuard,
    }

    impl MergeTestRepository {
        pub(super) fn new() -> Self {
            let cwd_lock = cwd_lock_guard();
            let repo = tempfile::tempdir().expect("isolated merge repository");
            let repo_path = repo
                .path()
                .canonicalize()
                .expect("canonical merge repository");
            let hash_kind = HashKindRestore(git_internal::hash::get_hash_kind());
            let non_interactive = ScopedEnvVar::set(LIBRA_TEST_ENV, "1");
            let config = ConfigDbFixture::new().expect("isolated merge configuration");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("merge fixture setup runtime");
            let cwd = ChangeDirGuard::new(&repo_path);
            // Own cleanup before setup: an initialization panic may already have
            // populated the process-wide repository connection cache.
            let fixture = Self {
                _cwd: cwd,
                _runtime: runtime,
                config,
                _non_interactive: non_interactive,
                _hash_kind: hash_kind,
                repo,
                repo_path,
                _cwd_lock: cwd_lock,
            };
            fixture
                ._runtime
                .block_on(setup_with_new_libra_in(&fixture.repo_path));
            fixture
        }
    }

    impl Drop for MergeTestRepository {
        fn drop(&mut self) {
            // The cache outlives the runtime. Close its pool while the runtime,
            // CWD lock and repository still exist (also required for Windows cleanup).
            self._runtime
                .block_on(crate::internal::db::reset_db_conn_instance_for_path(
                    &self.repo_path.join(ROOT_DIR).join(DATABASE),
                ));
            util::reset_objects_storage_cache_for_path(
                &self.repo_path.join(ROOT_DIR).join("objects"),
            );
        }
    }

    fn assert_merge_fixture_restoration(unwind: bool) {
        let _cwd_lock = cwd_lock_guard();
        let _hash_kind = HashKindRestore(git_internal::hash::get_hash_kind());
        set_hash_kind(HashKind::Sha256);
        let _non_interactive = ScopedEnvVar::set(LIBRA_TEST_ENV, "0");
        let original_cwd = env::current_dir().expect("original CWD");
        let keys = [
            "LIBRA_CONFIG_GLOBAL_DB",
            "LIBRA_CONFIG_SYSTEM_DB",
            "HOME",
            "USERPROFILE",
            "XDG_CONFIG_HOME",
            LIBRA_TEST_ENV,
        ];
        let previous = keys.map(env::var_os);
        let mut paths = None;
        #[cfg(feature = "storage-sqlite")]
        let mut pool = None;
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let fixture = MergeTestRepository::new();
            paths = Some((
                fixture.repo.path().to_path_buf(),
                fixture.config.root().to_path_buf(),
            ));
            #[cfg(feature = "storage-sqlite")]
            {
                let conn = fixture
                    ._runtime
                    .block_on(crate::internal::db::get_db_conn_instance_for_path(
                        &fixture.repo_path.join(ROOT_DIR).join(DATABASE),
                    ))
                    .expect("fixture's cached repository connection");
                pool = Some(conn.get_sqlite_connection_pool().clone());
            }
            assert_eq!(
                env::current_dir()
                    .expect("fixture CWD")
                    .canonicalize()
                    .expect("canonical fixture CWD"),
                fixture.repo_path
            );
            assert!(fixture.repo.path().join(".libra").is_dir());
            assert_eq!(git_internal::hash::get_hash_kind(), HashKind::Sha1);
            assert_eq!(env::var_os(LIBRA_TEST_ENV), Some("1".into()));
            assert_eq!(
                env::var_os("LIBRA_CONFIG_GLOBAL_DB"),
                Some(fixture.config.global_db().as_os_str().to_owned())
            );
            assert_eq!(
                env::var_os("LIBRA_CONFIG_SYSTEM_DB"),
                Some(fixture.config.system_db().as_os_str().to_owned())
            );
            if unwind {
                panic!("intentional merge fixture unwind");
            }
        }));
        assert_eq!(result.is_err(), unwind);
        assert_eq!(env::current_dir().expect("restored CWD"), original_cwd);
        assert_eq!(keys.map(env::var_os), previous);
        assert_eq!(git_internal::hash::get_hash_kind(), HashKind::Sha256);
        #[cfg(feature = "storage-sqlite")]
        assert!(
            pool.expect("fixture pool was acquired").is_closed(),
            "cached pool must close before cleanup"
        );
        let (repo, config) = paths.expect("fixture was constructed before the unwind");
        assert!(
            !repo.exists() && !config.exists(),
            "fixture directories must be cleaned up"
        );
    }

    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn merge_fixture_restores_process_state_on_return() {
        assert_merge_fixture_restoration(false);
        // The shared setup's once-only test flag must not break later fixtures.
        assert_merge_fixture_restoration(false);
    }

    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn merge_fixture_restores_process_state_on_panic() {
        assert_merge_fixture_restoration(true);
    }
}

#[cfg(test)]
mod driver {
    use super::*;
    use crate::utils::test;

    #[test]
    fn builtins_follow_attribute_precedence_and_text_fallbacks() {
        for (attribute, default, expected) in [
            (Some(AttributeState::Set), None, BuiltinMergeDriver::Text),
            (
                Some(AttributeState::Unset),
                Some("union"),
                BuiltinMergeDriver::Binary,
            ),
            (
                Some(AttributeState::Value("union".to_string())),
                None,
                BuiltinMergeDriver::Union,
            ),
            (
                Some(AttributeState::Value("unknown".to_string())),
                Some("union"),
                BuiltinMergeDriver::Text,
            ),
            (None, Some("binary"), BuiltinMergeDriver::Binary),
            (None, Some("unknown"), BuiltinMergeDriver::Text),
            (None, None, BuiltinMergeDriver::Text),
        ] {
            assert_eq!(select_builtin_merge_driver(attribute, default), expected);
        }
    }

    #[test]
    fn union_retains_only_both_conflicting_sides_in_order() {
        let result = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Union,
            b"top\nbase\nbottom\n",
            b"top\nours\nbottom\n",
            b"top\ntheirs\nbottom\n",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("union driver");
        assert_eq!(
            result,
            BuiltinMergeOutcome::Clean(b"top\nours\ntheirs\nbottom\n".to_vec())
        );

        // M554-02: union without trailing LF inserts a separator newline
        // between ours and theirs without adding a trailing LF after theirs.
        let no_eof_lf = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Union,
            b"line1\nline2\nline3",
            b"line1\nline2\nline3x",
            b"line1\nline2\nline3y",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("union driver without trailing LF");
        assert_eq!(
            no_eof_lf,
            BuiltinMergeOutcome::Clean(b"line1\nline2\nline3x\nline3y".to_vec())
        );
    }

    #[test]
    fn binary_driver_keeps_trivial_three_way_resolutions_clean() {
        for (base, ours, theirs, expected) in [
            (
                &b"base\n"[..],
                &b"base\n"[..],
                &b"theirs\n"[..],
                &b"theirs\n"[..],
            ),
            (
                &b"base\n"[..],
                &b"ours\n"[..],
                &b"base\n"[..],
                &b"ours\n"[..],
            ),
            (
                &b"base\n"[..],
                &b"same\n"[..],
                &b"same\n"[..],
                &b"same\n"[..],
            ),
        ] {
            let outcome = merge_bytes_with_refined_driver(
                BuiltinMergeDriver::Binary,
                base,
                ours,
                theirs,
                None,
                ConflictStyle::Merge,
                0,
            )
            .expect("binary driver");
            assert_eq!(outcome, BuiltinMergeOutcome::Clean(expected.to_vec()));
        }
    }

    #[test]
    fn union_driver_falls_back_to_binary_for_nul_content() {
        let ours = b"ours\0bytes";
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Union,
            b"base\0bytes",
            ours,
            b"theirs\0bytes",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("union binary fallback");
        assert_eq!(outcome, BuiltinMergeOutcome::Conflict(ours.to_vec()));
    }

    #[test]
    #[serial_test::serial(cwd, env)]
    fn recursive_binary_driver_uses_the_original_for_the_virtual_ancestor() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        // `merge_virtual_items` obtains the attribute source from the ambient
        // worktree. Hold the process-wide CWD lock while parallel tests may
        // otherwise switch to their own temporary repositories.
        let _cwd_lock = test::cwd_lock_guard();
        let mut blobs = VirtualBlobs::new();
        let mut entry = |data: &[u8]| {
            let blob = Blob::from_content_bytes(data.to_vec());
            blobs.insert(blob.id, blob.data);
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Blob,
            }
        };
        let base = entry(b"base\n");
        let ours = entry(b"ours\n");
        let theirs = entry(b"theirs\n");
        let path = PathBuf::from("driver.txt");
        let base_items = HashMap::from([(path.clone(), base)]);
        let our_items = HashMap::from([(path.clone(), ours)]);
        let their_items = HashMap::from([(path.clone(), theirs)]);
        let rename_config = MergeRenameConfig::default();

        let merged = merge_virtual_items(
            &base_items,
            &our_items,
            &their_items,
            1,
            &mut blobs,
            VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &rename_config,
                default_driver: Some("binary"),
                external_merge_runtime: Arc::new(ExternalMergeRuntime::default()),
                input_normalization: MergeInputNormalization::default(),
            },
        )
        .expect("recursive binary-driver merge");

        assert_eq!(merged.get(&path), Some(&base));
    }
}

#[cfg(test)]
mod ext_driver {
    #[cfg(unix)]
    use std::os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _};

    use super::*;

    #[cfg_attr(windows, allow(dead_code))]
    fn input<'a>(path: &'a Path, labels: ExternalMergeLabels<'a>) -> ExternalMergeInput<'a> {
        ExternalMergeInput {
            path,
            base_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            ours_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]),
            theirs_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]),
            base: b"base\n",
            ours: b"ours\n",
            theirs: b"theirs\n",
            marker_length: 9,
            labels,
        }
    }

    #[cfg(unix)]
    #[test]
    fn placeholders_quote_only_path_and_revision_labels() {
        let worktree = tempfile::tempdir().expect("create worktree");
        let path = Path::new("dir/odd ' $(touch PWNED).txt");
        let merge_input = input(
            path,
            ExternalMergeLabels {
                ancestor: "merged common ancestors",
                ours: "Temporary merge branch 1's side",
                theirs: "Temporary merge branch 2 $(false)",
            },
        );
        let files = ExternalMergeTempFiles::create_in(worktree.path(), &merge_input)
            .expect("create protected inputs");
        let expanded = expand_external_merge_command(
            "driver %O %A %B %L %P %S %X %Y %% %Q",
            &files,
            &merge_input,
        )
        .expect("expand merge command");
        let expanded = expanded.to_string_lossy();

        assert!(expanded.contains(files.base.to_path_buf().to_string_lossy().as_ref()));
        assert!(expanded.contains(files.ours.to_path_buf().to_string_lossy().as_ref()));
        assert!(expanded.contains(files.theirs.to_path_buf().to_string_lossy().as_ref()));
        assert!(expanded.contains(" 9 "));
        assert!(expanded.contains("'dir/odd '\\'' $(touch PWNED).txt'"));
        assert!(expanded.contains("'merged common ancestors'"));
        assert!(expanded.contains("'Temporary merge branch 1'\\''s side'"));
        assert!(expanded.contains("'Temporary merge branch 2 $(false)'"));
        assert!(expanded.ends_with(" % %Q"));
    }

    #[cfg(unix)]
    #[test]
    fn placeholder_expansion_preserves_non_utf8_path_bytes() {
        let worktree = tempfile::tempdir().expect("create worktree");
        let raw_path = b"dir/non-utf8-\xff.txt";
        let path = Path::new(OsStr::from_bytes(raw_path));
        let merge_input = input(
            path,
            ExternalMergeLabels {
                ancestor: "base",
                ours: "HEAD",
                theirs: "feature",
            },
        );
        let files = ExternalMergeTempFiles::create_in(worktree.path(), &merge_input)
            .expect("create protected inputs");
        let expanded = expand_external_merge_command("driver %P", &files, &merge_input)
            .expect("expand merge command");
        let expanded = expanded.as_os_str().as_bytes();

        assert!(
            expanded
                .windows(raw_path.len())
                .any(|window| window == raw_path),
            "%P must preserve platform-native path bytes"
        );

        let raw_temp_path = b"/tmp/worktree-\xff/ours-file";
        let quoted_temp = expand_external_merge_path(Path::new(OsStr::from_bytes(raw_temp_path)))
            .expect("quote temp path");
        assert!(
            quoted_temp
                .as_os_str()
                .as_bytes()
                .windows(raw_temp_path.len())
                .any(|window| window == raw_temp_path),
            "%O/%A/%B path expansion must preserve platform-native bytes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn temporary_inputs_are_private_unpredictable_and_removed_on_drop() {
        let worktree = tempfile::tempdir().expect("create worktree");
        let merge_input = input(
            Path::new("driver.txt"),
            ExternalMergeLabels {
                ancestor: "base",
                ours: "HEAD",
                theirs: "feature",
            },
        );
        let files = ExternalMergeTempFiles::create_in(worktree.path(), &merge_input)
            .expect("create protected inputs");
        let directory = files._directory.path().to_path_buf();
        assert_eq!(
            fs::metadata(&directory)
                .expect("temp metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let names: HashSet<_> = [&files.base, &files.ours, &files.theirs]
            .into_iter()
            .map(|file| {
                file.to_path_buf()
                    .file_name()
                    .expect("random file name")
                    .to_owned()
            })
            .collect();
        assert_eq!(names.len(), 3);
        for file in [&files.base, &files.ours, &files.theirs] {
            let path = file.to_path_buf();
            assert!(path.is_absolute());
            assert_eq!(
                fs::metadata(&path)
                    .expect("input metadata")
                    .permissions()
                    .mode()
                    & 0o077,
                0,
                "merge inputs are not readable by group/other"
            );
        }
        drop(files);
        assert!(!directory.exists(), "RAII removes the temporary directory");
    }

    #[test]
    fn configured_driver_overrides_a_builtin_name_but_boolean_attributes_do_not() {
        let runtime = ExternalMergeRuntime {
            drivers: HashMap::from([(
                "text".to_string(),
                ExternalMergeDriver {
                    name: "text".to_string(),
                    command: "custom".to_string(),
                },
            )]),
            cache: Mutex::new(HashMap::new()),
        };
        assert!(matches!(
            select_merge_driver(
                Some(AttributeState::Value("text".to_string())),
                None,
                &runtime
            ),
            SelectedMergeDriver::External(_)
        ));
        assert_eq!(
            select_merge_driver(Some(AttributeState::Set), Some("text"), &runtime),
            SelectedMergeDriver::Builtin(BuiltinMergeDriver::Text)
        );
    }
}

#[cfg(test)]
mod refine {
    use super::*;

    #[test]
    fn adopts_equal_postimage_suffix() {
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Text,
            b"top\nbase-a\nbase-b\nbottom\n",
            b"top\nOURS\nSAME\nbottom\n",
            b"top\nTHEIRS\nSAME\nbottom\n",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("text merge succeeds");
        assert_eq!(
            outcome,
            BuiltinMergeOutcome::Conflict(
                b"top\n<<<<<<< ours\nOURS\n=======\nTHEIRS\n>>>>>>> theirs\nSAME\nbottom\n"
                    .to_vec()
            )
        );
    }

    #[test]
    fn simplifies_short_equal_gap_into_one_block() {
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Text,
            b"top\nbase-a\nbase-b\nbottom\n",
            b"top\nOURS-A\nc1\nc2\nc3\nOURS-B\nbottom\n",
            b"top\nTHEIRS-A\nc1\nc2\nc3\nTHEIRS-B\nbottom\n",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("text merge succeeds");
        let BuiltinMergeOutcome::Conflict(bytes) = outcome else {
            panic!("genuine differences must remain conflicted");
        };
        assert_eq!(
            bytes
                .windows(b"=======\n".len())
                .filter(|window| *window == b"=======\n")
                .count(),
            1,
            "three common lines stay inside one simpler conflict block"
        );
    }

    #[test]
    fn splits_around_long_equal_gap_without_changing_status() {
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Text,
            b"top\nbase-a\nbase-b\nbottom\n",
            b"top\nOURS-A\nc1\nc2\nc3\nc4\nOURS-B\nbottom\n",
            b"top\nTHEIRS-A\nc1\nc2\nc3\nc4\nTHEIRS-B\nbottom\n",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("text merge succeeds");
        let BuiltinMergeOutcome::Conflict(bytes) = outcome else {
            panic!("genuine differences must remain conflicted");
        };
        assert_eq!(
            bytes
                .windows(b"=======\n".len())
                .filter(|window| *window == b"=======\n")
                .count(),
            2,
            "four common lines separate two refined conflict blocks"
        );
        assert!(
            bytes
                .windows(b"c1\nc2\nc3\nc4\n".len())
                .any(|window| window == b"c1\nc2\nc3\nc4\n"),
            "long shared context is retained byte-for-byte"
        );
    }

    #[test]
    fn zdiff3_keeps_base_but_trims_postimage_edges() {
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Text,
            b"1\n2\n3\n4\n5\n6\n7\n8\n9\n",
            b"1\n2\n3\n4\nA\nB\nC\nD\nE\n7\n8\n9\n",
            b"1\n2\n3\n4\nA\nX\nC\nY\nE\n7\n8\n9\n",
            None,
            ConflictStyle::ZDiff3,
            0,
        )
        .expect("text merge succeeds");
        assert_eq!(
            outcome,
            BuiltinMergeOutcome::Conflict(
                b"1\n2\n3\n4\nA\n<<<<<<< ours\nB\nC\nD\n||||||| original\n5\n6\n=======\nX\nC\nY\n>>>>>>> theirs\nE\n7\n8\n9\n"
                    .to_vec()
            )
        );
    }

    #[test]
    fn refines_unterminated_conflict_sides_without_malformed_markers() {
        let outcome = merge_bytes_with_refined_driver(
            BuiltinMergeDriver::Text,
            b"base",
            b"ours",
            b"theirs",
            None,
            ConflictStyle::Merge,
            0,
        )
        .expect("unterminated text merge succeeds");
        assert_eq!(
            outcome,
            BuiltinMergeOutcome::Conflict(
                b"<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n".to_vec()
            )
        );
    }

    #[test]
    fn whole_file_markers_follow_uniform_crlf_input() {
        assert_eq!(
            render_whole_file_conflict(b"OURS\r\n", b"THEIRS\r\n", "HEAD", "topic"),
            b"<<<<<<< HEAD\r\nOURS\r\n=======\r\nTHEIRS\r\n>>>>>>> topic\r\n"
        );
    }

    #[test]
    fn mixed_input_line_endings_conservatively_use_lf_markers() {
        let rendered = render_whole_file_conflict(b"one\r\ntwo\n", b"other\r\n", "HEAD", "topic");
        assert!(rendered.starts_with(b"<<<<<<< HEAD\n"));
        assert!(rendered.ends_with(b">>>>>>> topic\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn normalized_path_to_index_key_uses_forward_slashes() {
        assert!(
            matches!(
                normalized_path_to_index_key(Path::new(r"sub\keep.txt")),
                Ok(std::borrow::Cow::Owned(ref key)) if key.as_str() == "sub/keep.txt"
            ),
            "Windows path separators must be normalized to '/'"
        );
    }

    #[cfg(windows)]
    #[test]
    fn gitlink_not_supported_formats_repository_path_with_forward_slashes() {
        assert_eq!(
            GitlinkNotSupported {
                operation: "merge",
                path: PathBuf::from(r"deps\vendor\lib"),
            }
            .to_string(),
            "merge would have to merge the submodule (gitlink) entry 'deps/vendor/lib': Libra does not support submodules"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_merge_driver_placeholders_roundtrip_through_git_posix_shell() {
        let worktree = tempfile::tempdir().expect("tempdir worktree");
        let path = Path::new("dir/odd ' $(touch PWNED).txt");
        let merge_input = ExternalMergeInput {
            path,
            base_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            ours_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]),
            theirs_id: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]),
            base: b"base\n",
            ours: b"ours\n",
            theirs: b"theirs\n",
            marker_length: 9,
            labels: ExternalMergeLabels {
                ancestor: "base",
                ours: "HEAD",
                theirs: "feature",
            },
        };
        let files = ExternalMergeTempFiles::create_in(worktree.path(), &merge_input)
            .expect("create protected inputs");
        let expanded = expand_external_merge_command("printf '%s|%s' %P %S", &files, &merge_input)
            .expect("expand merge command");
        let output = libra_core::utils::shell_cmd::build_git_posix_shell_script(&expanded)
            .expect("build Git POSIX shell command")
            .output()
            .expect("run Git POSIX shell command");
        assert!(
            output.status.success(),
            "merge placeholder shell failed: {}",
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stderr)
        );
        assert_eq!(
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stdout),
            format!("{}|base", path.display())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_external_merge_strategy_dispatches_cmd_and_shebang() {
        let dir = tempfile::tempdir().expect("tempdir strategy");
        let cmd = dir.path().join("git-merge-cmd.cmd");
        fs::write(&cmd, b"@echo off\r\necho merge-cmd-ok\r\nexit /b 0\r\n")
            .expect("write cmd strategy");
        let mut command =
            build_external_merge_strategy_command(&cmd, &["--".to_string(), "HEAD".to_string()])
                .expect("build cmd strategy command");
        let output = command.output().expect("run cmd strategy");
        assert!(
            output.status.success(),
            "cmd strategy failed: {}",
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stderr)
        );
        assert!(
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stdout)
                .contains("merge-cmd-ok")
        );

        let script = dir.path().join("git-merge-shebang");
        fs::write(&script, b"#!/bin/sh\necho merge-shebang-ok\nexit 0\n")
            .expect("write shebang strategy");
        let mut command = build_external_merge_strategy_command(&script, &["--".to_string()])
            .expect("build shebang strategy command");
        let output = command.output().expect("run shebang strategy");
        assert!(
            output.status.success(),
            "shebang strategy failed: {}",
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stderr)
        );
        assert!(
            libra_core::utils::shell_cmd::decode_windows_command_output(&output.stdout)
                .contains("merge-shebang-ok")
        );
    }

    #[cfg(windows)]
    #[test]
    #[serial_test::serial(env)]
    fn windows_merge_strategy_pathext_probe_finds_cmd_bat_and_exe() {
        let bin = tempfile::tempdir().expect("tempdir bin");
        for (name, ext) in [("cmdtool", "cmd"), ("battool", "bat"), ("extool", "exe")] {
            fs::write(bin.path().join(format!("git-merge-{name}.{ext}")), b"MZ")
                .expect("write strategy shim");
        }

        let _path = crate::utils::test::ScopedEnvVar::set("PATH", bin.path());
        let _pathext = crate::utils::test::ScopedEnvVar::set("PATHEXT", ".EXE;.BAT;.CMD");

        for (name, ext) in [("cmdtool", "cmd"), ("battool", "bat"), ("extool", "exe")] {
            assert_eq!(
                parse_merge_strategy_cli(name),
                Ok(RequestedMergeStrategy::External(name.to_string()))
            );
            let found = crate::utils::path::find_executable_on_path(Path::new(&format!(
                "git-merge-{name}"
            )))
            .expect("strategy shim must resolve");
            let expected = format!("git-merge-{name}.{ext}");
            let found_name = found
                .file_name()
                .and_then(|value| value.to_str())
                .expect("resolved strategy name must be valid UTF-8");
            assert!(
                found_name.eq_ignore_ascii_case(&expected),
                "expected {expected}, resolved {found_name}"
            );
        }
    }

    #[test]
    fn conflict_cli_hints_preserve_both_resolution_and_abort_choices() {
        let cli = merge_error_to_cli(PullMergeError::Conflicts {
            paths: "renamed.txt".to_string(),
            squash: false,
        });
        let rendered = cli.render();
        assert_eq!(rendered.matches("libra merge --continue").count(), 1);
        assert_eq!(rendered.matches("libra merge --abort").count(), 1);
    }

    fn merge_entry(byte: u8, mode: TreeItemMode) -> MergeTreeEntry {
        MergeTreeEntry {
            hash: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[byte; 20]),
            mode,
        }
    }

    #[test]
    fn render_line_level_conflict_isolates_diverging_hunk() {
        let base = b"top\nl1\nl2\nl3\nbottom\n";
        let ours = b"top\nl1\nMAIN\nl3\nbottom\n";
        let theirs = b"top\nl1\nOTHER\nl3\nbottom\n";
        let out =
            render_line_level_conflict(Some(base), ours, theirs, "abc1234", ConflictStyle::Merge)
                .expect("conflict renderer succeeds")
                .expect("a real text conflict renders line-level markers");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "top\nl1\n<<<<<<< HEAD\nMAIN\n=======\nOTHER\n>>>>>>> abc1234\nl3\nbottom\n",
            "only the diverging line is enclosed; shared context stays outside"
        );
    }

    #[test]
    fn render_line_level_conflict_does_not_corrupt_marker_like_content() {
        // A shared line that itself looks like a conflict marker must survive
        // verbatim: the generated markers are bumped to 8 chars, so the 7-char
        // content line is neither treated as a marker nor relabelled.
        let base = b"<<<<<<< ours\nl2\n";
        let ours = b"<<<<<<< ours\nMAIN\n";
        let theirs = b"<<<<<<< ours\nOTHER\n";
        let out =
            render_line_level_conflict(Some(base), ours, theirs, "abc1234", ConflictStyle::Merge)
                .expect("conflict renderer succeeds")
                .expect("a real text conflict renders line-level markers");
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("<<<<<<< ours\n"),
            "the literal marker-like content line is preserved verbatim: {text:?}"
        );
        assert!(
            text.contains("<<<<<<<< HEAD\n") && text.contains(">>>>>>>> abc1234\n"),
            "generated markers are bumped to 8 chars so they cannot collide: {text:?}"
        );
        // The marker-like content line keeps its original ` ours` label — a naive
        // 7-char relabel would have rewritten it to `<<<<<<< HEAD`.
        assert!(
            text.contains("<<<<<<< ours\n"),
            "the 7-char content line was preserved, not relabelled: {text:?}"
        );
    }

    #[test]
    fn render_line_level_conflict_preserves_non_leading_marker_substring() {
        // A shared line that merely CONTAINS a marker-like substring (not at the
        // start of the line, so it does not bump the marker length) must survive
        // verbatim — only complete generated marker lines are relabelled.
        let base = b"prefix <<<<<<< ours\nl2\n";
        let ours = b"prefix <<<<<<< ours\nMAIN\n";
        let theirs = b"prefix <<<<<<< ours\nOTHER\n";
        let out =
            render_line_level_conflict(Some(base), ours, theirs, "abc1234", ConflictStyle::Merge)
                .expect("conflict renderer succeeds")
                .expect("a real text conflict renders line-level markers");
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("prefix <<<<<<< ours\n"),
            "the mid-line marker-like content is preserved, not relabelled: {text:?}"
        );
        assert!(
            text.contains("<<<<<<< HEAD\n") && text.contains(">>>>>>> abc1234\n"),
            "the generated 7-char markers are relabelled normally: {text:?}"
        );
        assert!(
            !text.contains("prefix <<<<<<< HEAD"),
            "the marker-like substring was NOT rewritten to HEAD: {text:?}"
        );
    }

    #[test]
    fn render_line_level_conflict_skips_binary_and_clean_merges() {
        // Binary side -> None (caller falls back to whole-file markers).
        assert!(
            render_line_level_conflict(None, b"a\n", &[0xff, 0xfe], "x", ConflictStyle::Merge)
                .expect("conflict renderer succeeds")
                .is_none()
        );
        // No real text conflict (only one side changed) -> None.
        assert!(
            render_line_level_conflict(Some(b"a\n"), b"a\n", b"b\n", "x", ConflictStyle::Merge)
                .expect("conflict renderer succeeds")
                .is_none()
        );
    }

    #[test]
    fn render_line_level_conflict_diff3_emits_base_block() {
        // `merge.conflictStyle = diff3`: the common-ancestor content appears
        // between a `||||||| base` marker and the `=======` separator.
        let base = b"top\nl1\nORIG\nl3\nbottom\n";
        let ours = b"top\nl1\nMAIN\nl3\nbottom\n";
        let theirs = b"top\nl1\nOTHER\nl3\nbottom\n";
        let out =
            render_line_level_conflict(Some(base), ours, theirs, "abc1234", ConflictStyle::Diff3)
                .expect("conflict renderer succeeds")
                .expect("a real text conflict renders line-level markers");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "top\nl1\n<<<<<<< HEAD\nMAIN\n||||||| base\nORIG\n=======\nOTHER\n>>>>>>> abc1234\nl3\nbottom\n",
            "diff3 adds the base block, relabelled from diffy's `original` to `base`"
        );
    }

    #[test]
    fn render_line_level_conflict_diff3_does_not_corrupt_base_marker_like_content() {
        // A shared content line that looks like the diff3 base marker must
        // survive verbatim: markers are bumped past it, and only the generated
        // (bumped) `|||||||| original` line is relabelled.
        let base = b"||||||| original\nORIG\n";
        let ours = b"||||||| original\nMAIN\n";
        let theirs = b"||||||| original\nOTHER\n";
        let out =
            render_line_level_conflict(Some(base), ours, theirs, "abc1234", ConflictStyle::Diff3)
                .expect("conflict renderer succeeds")
                .expect("a real text conflict renders line-level markers");
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("||||||| original\n"),
            "the literal base-marker-like content line is preserved verbatim: {text:?}"
        );
        assert!(
            text.contains("|||||||| base\n"),
            "the generated (8-char, bumped) base marker is relabelled to `base`: {text:?}"
        );
    }

    #[test]
    fn strategy_option_favors_only_conflicting_hunks() {
        let base = b"top\nconflict\nmiddle\nbottom\n";
        let ours = b"top\nOURS\nmiddle\nbottom\n";
        let theirs = b"top\nTHEIRS\nmiddle\ntheirs-clean\n";
        let marker_len = unambiguous_conflict_marker_length(&[base, ours, theirs]);
        let mut options = diffy::MergeOptions::new();
        options
            .set_conflict_style(diffy::ConflictStyle::Diff3)
            .set_conflict_marker_length(marker_len);
        let conflicted = options
            .merge_bytes(base, ours, theirs)
            .expect_err("fixture has one conflicting and one clean target hunk");

        assert_eq!(
            resolve_favored_content(conflicted.clone(), marker_len, MergeFavor::Ours)
                .expect("favor ours"),
            b"top\nOURS\nmiddle\ntheirs-clean\n"
        );
        assert_eq!(
            resolve_favored_content(conflicted, marker_len, MergeFavor::Theirs)
                .expect("favor theirs"),
            b"top\nTHEIRS\nmiddle\ntheirs-clean\n"
        );
    }

    #[test]
    fn strategy_option_parser_handles_marker_like_content_and_no_final_newline() {
        let base = b"prefix <<<<<<< ours\nbase";
        let ours = b"prefix <<<<<<< ours\nOURS";
        let theirs = b"prefix <<<<<<< ours\nTHEIRS";
        let marker_len = unambiguous_conflict_marker_length(&[base, ours, theirs]);
        assert_eq!(
            marker_len, 8,
            "mid-line marker runs must bump the parser marker"
        );
        let mut options = diffy::MergeOptions::new();
        options
            .set_conflict_style(diffy::ConflictStyle::Diff3)
            .set_conflict_marker_length(marker_len);
        let conflicted = options
            .merge_bytes(base, ours, theirs)
            .expect_err("fixture conflicts at an unterminated final line");
        assert_eq!(
            resolve_favored_content(conflicted, marker_len, MergeFavor::Ours)
                .expect("favor ours without a final newline"),
            b"prefix <<<<<<< ours\nOURS"
        );
    }

    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn strategy_option_resolves_add_add_but_never_modify_delete() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base = merge_entry(1, TreeItemMode::Blob);
        let ours = merge_entry(2, TreeItemMode::Blob);
        let theirs = merge_entry(3, TreeItemMode::Blob);
        let mut no_virtual_blobs = VirtualBlobs::new();
        let mut favored = |base, ours, theirs, favor| {
            let mut context =
                TreeMergeContext::top_level(false, Some(favor), None, &mut no_virtual_blobs);
            resolve_three_way(Path::new("f"), base, ours, theirs, &mut context)
                .expect("favored resolution")
        };

        assert!(matches!(
            favored(None, Some(&ours), Some(&theirs), MergeFavor::Ours),
            MergeResolution::Use(entry) if entry == ours
        ));
        assert!(matches!(
            favored(None, Some(&ours), Some(&theirs), MergeFavor::Theirs),
            MergeResolution::Use(entry) if entry == theirs
        ));
        // A modify/delete is not a content conflict: neither option settles it,
        // in either direction. Git prints `CONFLICT (modify/delete)` and keeps
        // the modified side; resolving it in favour of the deletion destroyed
        // that content silently (FIX-MG05-01).
        for favor in [MergeFavor::Ours, MergeFavor::Theirs] {
            assert!(
                matches!(
                    favored(Some(&base), Some(&ours), None, favor),
                    MergeResolution::Conflict(ConflictKind::OursModifiedTheirsDeleted { .. })
                ),
                "ours modified / theirs deleted stays a conflict under {favor:?}"
            );
            assert!(
                matches!(
                    favored(Some(&base), None, Some(&theirs), favor),
                    MergeResolution::Conflict(ConflictKind::TheirsModifiedOursDeleted { .. })
                ),
                "theirs modified / ours deleted stays a conflict under {favor:?}"
            );
        }
    }

    #[test]
    fn merge_commit_message_keeps_conflict_comments_for_no_edit() {
        let message =
            append_conflict_comments("Merge feature into main", &[PathBuf::from("shared.txt")]);
        assert!(
            message.contains("# Conflicts:\n#\tshared.txt\n"),
            "{message}"
        );
        let state = MergeState {
            head_name: "main".into(),
            orig_head: "1".repeat(40),
            target: "2".repeat(40),
            target_ref: "feature".into(),
            targets: Vec::new(),
            target_refs: Vec::new(),
            base: None,
            strategy: None,
            allow_unrelated_histories: false,
            skip_hooks: false,
            signing_policy: None,
            signoff: false,
            show_stat: None,
            rerere_autoupdate: None,
            conflicted_paths: vec!["shared.txt".into()],
            message: Some(message.clone()),
            external_strategy: None,
            auto_merge: None,
        };
        assert_eq!(merge_commit_message(&state), message);
    }

    #[test]
    fn git_conflict_labels_helper_pins_git_forms() {
        let id = crate::internal::object_format::parse_repo_oid(&"abcd1234".repeat(5)[..40])
            .expect("valid sha-1 hex");
        let merge = GitConflictLabels::for_merge("refs/heads/side", Some(&id));
        assert_eq!(merge.ours, "HEAD");
        assert_eq!(merge.theirs, "refs/heads/side");
        assert_eq!(merge.base, "abcd123");

        let pick = GitConflictLabels::for_cherry_pick(&id, "subject line\n\nbody\n");
        assert_eq!(pick.theirs, "abcd123 (subject line)");
        assert_eq!(pick.base, "parent of abcd123 (subject line)");

        let revert = GitConflictLabels::for_revert(&id, "subject line\n");
        assert_eq!(revert.theirs, "parent of abcd123 (subject line)");
        assert_eq!(revert.base, "abcd123 (subject line)");

        let sanitized = GitConflictLabels::for_merge("side\u{0007}x", None);
        assert_eq!(sanitized.theirs, "sidex");
        assert_eq!(sanitized.base, "base");
    }

    #[test]
    fn merge_args_parse_ff_flags() {
        let no_ff = MergeArgs::try_parse_from(["merge", "--no-ff", "feature"]).unwrap();
        assert!(no_ff.no_ff);
        assert!(!no_ff.ff_only);
        assert_eq!(no_ff.branch, vec!["feature"]);

        let octopus = MergeArgs::try_parse_from(["merge", "alpha", "beta", "gamma"])
            .expect("parse several merge targets");
        assert_eq!(octopus.branch, vec!["alpha", "beta", "gamma"]);

        let ff_only = MergeArgs::try_parse_from(["merge", "--ff-only", "feature"]).unwrap();
        assert!(ff_only.ff_only);
        assert!(!ff_only.no_ff);

        let with_msg = MergeArgs::try_parse_from(["merge", "-m", "custom", "feature"]).unwrap();
        assert_eq!(with_msg.message.as_deref(), Some("custom"));

        let with_file = MergeArgs::try_parse_from(["merge", "-F", "message.txt", "feature"])
            .expect("-F must parse for a merge commit");
        assert_eq!(with_file.file.as_deref(), Some("message.txt"));
        let edit = MergeArgs::try_parse_from(["merge", "--edit", "feature"])
            .expect("--edit must parse for a merge commit");
        assert!(edit.edit);
        let into_name = MergeArgs::try_parse_from([
            "merge",
            "--into-name",
            "release",
            "--cleanup=strip",
            "feature",
        ])
        .expect("message options must parse for a merge commit");
        assert_eq!(into_name.into_name.as_deref(), Some("release"));
        assert_eq!(into_name.cleanup.as_deref(), Some("strip"));
        for argv in [
            ["merge", "-m", "inline", "-F", "message.txt", "feature"].as_slice(),
            ["merge", "--edit", "--no-edit", "feature"].as_slice(),
            ["merge", "--continue", "--into-name", "release"].as_slice(),
            ["merge", "--edit", "--dry-run", "feature"].as_slice(),
        ] {
            assert!(
                MergeArgs::try_parse_from(argv).is_err(),
                "message options must not be silently ignored for {argv:?}"
            );
        }

        let squash = MergeArgs::try_parse_from(["merge", "--squash", "feature"]).unwrap();
        assert!(squash.squash);
        let no_commit = MergeArgs::try_parse_from(["merge", "--no-commit", "feature"]).unwrap();
        assert!(no_commit.no_commit);
        // --squash and --no-commit are mutually exclusive.
        assert!(
            MergeArgs::try_parse_from(["merge", "--squash", "--no-commit", "feature"]).is_err()
        );

        let force_sign = MergeArgs::try_parse_from(["merge", "-S", "feature"])
            .expect("-S must parse for a merge commit");
        assert!(force_sign.gpg_sign);
        assert!(!force_sign.no_gpg_sign);
        let disable_sign = MergeArgs::try_parse_from(["merge", "--no-gpg-sign", "feature"])
            .expect("--no-gpg-sign must parse for a merge commit");
        assert!(disable_sign.no_gpg_sign);
        assert!(!disable_sign.gpg_sign);
        let last_toggle = MergeArgs::try_parse_from(["merge", "-S", "--no-gpg-sign", "feature"])
            .expect("the last signing toggle must win");
        assert!(last_toggle.no_gpg_sign);
        assert!(!last_toggle.gpg_sign);

        let enable_rerere = MergeArgs::try_parse_from(["merge", "--rerere-autoupdate", "feature"])
            .expect("positive rerere toggle must parse");
        assert_eq!(
            rerere_autoupdate_override(
                enable_rerere.rerere_autoupdate,
                enable_rerere.no_rerere_autoupdate,
            ),
            Some(true)
        );
        let last_rerere_toggle = MergeArgs::try_parse_from([
            "merge",
            "--rerere-autoupdate",
            "--no-rerere-autoupdate",
            "feature",
        ])
        .expect("the last rerere toggle must win");
        assert_eq!(
            rerere_autoupdate_override(
                last_rerere_toggle.rerere_autoupdate,
                last_rerere_toggle.no_rerere_autoupdate,
            ),
            Some(false)
        );
        let signoff = MergeArgs::try_parse_from(["merge", "--signoff", "feature"])
            .expect("--signoff must parse for a merge commit");
        assert!(signoff.signoff);
        let continue_signoff = MergeArgs::try_parse_from(["merge", "--continue", "--signoff"])
            .expect("--signoff must be accepted while finalizing a merge");
        assert!(continue_signoff.continue_merge);
        assert!(continue_signoff.signoff);
        for argv in [
            ["merge", "--restart", "-S"].as_slice(),
            ["merge", "--abort", "--no-gpg-sign"].as_slice(),
            ["merge", "--squash", "-S", "feature"].as_slice(),
            ["merge", "--dry-run", "--no-gpg-sign", "feature"].as_slice(),
        ] {
            assert!(
                MergeArgs::try_parse_from(argv).is_err(),
                "signing controls must not be silently ignored for {argv:?}"
            );
        }
        for argv in [
            ["merge", "--restart", "--signoff"].as_slice(),
            ["merge", "--abort", "--signoff"].as_slice(),
            ["merge", "--squash", "--signoff", "feature"].as_slice(),
            ["merge", "--dry-run", "--signoff", "feature"].as_slice(),
        ] {
            assert!(
                MergeArgs::try_parse_from(argv).is_err(),
                "signoff must not be silently ignored for {argv:?}"
            );
        }
    }

    #[test]
    fn merge_state_without_rerere_override_inherits_configuration() {
        let state = MergeState {
            head_name: "main".to_string(),
            orig_head: "a".repeat(64),
            target: "b".repeat(64),
            target_ref: "feature".to_string(),
            targets: Vec::new(),
            target_refs: Vec::new(),
            base: None,
            strategy: None,
            allow_unrelated_histories: false,
            skip_hooks: false,
            signing_policy: None,
            signoff: false,
            show_stat: None,
            rerere_autoupdate: Some(false),
            conflicted_paths: Vec::new(),
            message: None,
            external_strategy: None,
            auto_merge: None,
        };
        let mut value = serde_json::to_value(state).expect("serialize merge state");
        value
            .as_object_mut()
            .expect("merge state serializes as an object")
            .remove("rerere_autoupdate");
        let old: MergeState = serde_json::from_value(value)
            .expect("state written before rerere override remains readable");
        assert_eq!(old.rerere_autoupdate, None);
    }

    #[test]
    fn merge_args_ff_flags_are_last_one_wins() {
        for (argv, ff_only, ff, no_ff) in [
            (
                ["merge", "--ff-only", "--no-ff", "feature"],
                false,
                false,
                true,
            ),
            (
                ["merge", "--ff-only", "--ff", "feature"],
                false,
                true,
                false,
            ),
            (
                ["merge", "--no-ff", "--ff-only", "feature"],
                true,
                false,
                false,
            ),
            (["merge", "--no-ff", "--ff", "feature"], false, true, false),
            (
                ["merge", "--ff", "--ff-only", "feature"],
                true,
                false,
                false,
            ),
            (["merge", "--ff", "--no-ff", "feature"], false, false, true),
        ] {
            let args = MergeArgs::try_parse_from(argv).expect("last FF flag wins");
            assert_eq!(
                (args.ff_only, args.ff, args.no_ff),
                (ff_only, ff, no_ff),
                "{argv:?}"
            );
        }

        for flag in ["--ff", "--ff-only", "--no-ff"] {
            let args = MergeArgs::try_parse_from(["merge", flag, flag, "feature"])
                .expect("a repeated FF flag is accepted");
            assert_eq!(
                (args.ff_only, args.ff, args.no_ff),
                (flag == "--ff-only", flag == "--ff", flag == "--no-ff"),
                "{flag}"
            );
        }

        for flag in ["--ff", "--ff-only", "--no-ff"] {
            for control in ["--continue", "--abort", "--restart"] {
                let err = MergeArgs::try_parse_from(["merge", flag, control])
                    .expect_err("control actions reject FF flags");
                assert!(err.to_string().contains("cannot be used with"), "{err}");
            }
        }
    }

    #[test]
    fn merge_args_parse_noninteractive_strategy_controls() {
        let args = MergeArgs::try_parse_from([
            "merge",
            "-Xours",
            "-X",
            "theirs",
            "--allow-unrelated-histories",
            "--log=7",
            "feature",
        ])
        .expect("parse strategy options");
        assert_eq!(
            args.strategy_option,
            vec![MergeStrategyOption::Ours, MergeStrategyOption::Theirs]
        );
        assert!(args.allow_unrelated_histories);
        assert_eq!(args.log, Some(7));

        let bare_log =
            MergeArgs::try_parse_from(["merge", "--log", "feature"]).expect("parse bare --log");
        assert_eq!(bare_log.log, Some(20));

        for strategy in ["ort", "recursive", "resolve", "ours"] {
            assert!(
                MergeArgs::try_parse_from(["merge", "-s", strategy, "feature"]).is_ok(),
                "the documented {strategy} strategy must parse"
            );
        }
        assert!(
            MergeArgs::try_parse_from(["merge", "-s", "resolve", "-s", "ort", "feature",]).is_ok(),
            "-s is repeatable"
        );
    }

    #[test]
    fn merge_state_deserializes_pre_strategy_schema() {
        let state: MergeState = serde_json::from_str(
            r#"{
                "head_name":"main",
                "orig_head":"orig",
                "target":"target",
                "target_ref":"feature",
                "base":"base",
                "conflicted_paths":["shared.txt"],
                "message":"Merge feature into main"
            }"#,
        )
        .expect("deserialize merge state written before P1-07b");

        assert_eq!(state.base.as_deref(), Some("base"));
        assert_eq!(state.strategy, None);
        assert!(!state.allow_unrelated_histories);
        assert!(state.targets.is_empty());
        assert!(state.target_refs.is_empty());
        assert_eq!(state.auto_merge, None);
    }

    #[test]
    fn merge_state_gc_roots_include_every_octopus_target() {
        let gitdir = tempfile::tempdir().expect("create test gitdir");
        std::fs::write(
            gitdir.path().join("merge-state.json"),
            r#"{
                "head_name":"main",
                "orig_head":"0000000000000000000000000000000000000001",
                "target":"0000000000000000000000000000000000000002",
                "target_ref":"alpha, beta",
                "targets":[
                    "0000000000000000000000000000000000000002",
                    "0000000000000000000000000000000000000003"
                ],
                "target_refs":["alpha","beta"],
                "base":null,
                "auto_merge":"0000000000000000000000000000000000000004",
                "conflicted_paths":[],
                "message":"Merge branches 'alpha', 'beta' into main"
            }"#,
        )
        .expect("write octopus merge state");

        let roots = merge_state_gc_oids(gitdir.path())
            .expect("read merge GC roots")
            .expect("merge state exists");
        assert_eq!(
            roots,
            vec![
                (
                    "orig_head",
                    "0000000000000000000000000000000000000001".to_string()
                ),
                (
                    "target",
                    "0000000000000000000000000000000000000002".to_string()
                ),
                (
                    "target",
                    "0000000000000000000000000000000000000003".to_string()
                ),
                (
                    "auto_merge",
                    "0000000000000000000000000000000000000004".to_string()
                ),
            ]
        );
    }

    /// Pin the `Display` format for every variant of [`PullMergeError`]
    /// (also exposed as `MergeError`). These strings are used as the
    /// CliError message via `From<PullMergeError> for CliError` and
    /// surface in both human and `--json` envelopes for `merge` and
    /// the merge phase of `pull`.
    #[test]
    fn pull_merge_error_display_pins_each_variant() {
        assert_eq!(
            PullMergeError::WorktreeCheck("unsafe symbolic link".into()).to_string(),
            "cannot inspect worktree before merge: unsafe symbolic link; fix the unreadable or unsafe path and retry"
        );
        assert_eq!(
            PullMergeError::InvalidTarget("a/b".to_string()).to_string(),
            "a/b - not something we can merge",
        );
        assert_eq!(
            PullMergeError::InvalidConflictStyle("bogus".to_string()).to_string(),
            "unsupported merge.conflictStyle 'bogus' (expected 'merge', 'diff3', or 'zdiff3')",
        );
        assert_eq!(
            PullMergeError::ConflictStyleRead("db locked".to_string()).to_string(),
            "failed to read merge.conflictStyle config: db locked",
        );
        assert_eq!(
            PullMergeError::InvalidRenormalizeConfig("sometimes".to_string()).to_string(),
            "unsupported merge.renormalize 'sometimes' (expected a boolean)",
        );
        assert_eq!(
            PullMergeError::RenormalizeConfigRead("db locked".to_string()).to_string(),
            "failed to read merge.renormalize config: db locked",
        );
        assert_eq!(
            PullMergeError::RestartWithoutConflicts.to_string(),
            "no conflicted merge to restart (the in-progress merge has no conflicts)",
        );
        assert_eq!(
            PullMergeError::TargetLoad {
                commit_id: "deadbeef".to_string(),
                detail: "object not found".to_string(),
            }
            .to_string(),
            "failed to load merge target 'deadbeef': object not found",
        );
        assert_eq!(
            PullMergeError::CurrentLoad {
                commit_id: "feedface".to_string(),
                detail: "io error".to_string(),
            }
            .to_string(),
            "failed to load current commit 'feedface': io error",
        );
        assert_eq!(
            PullMergeError::History("walk failed".to_string()).to_string(),
            "failed to inspect merge history: walk failed",
        );
        assert_eq!(
            PullMergeError::UnrelatedHistories.to_string(),
            "refusing to merge unrelated histories",
        );
        assert_eq!(
            PullMergeError::OctopusUnbornHead.to_string(),
            "cannot merge multiple branches into an unborn HEAD; create the first commit first",
        );
        assert_eq!(
            PullMergeError::OctopusConflict {
                target: "beta".to_string(),
                paths: "shared.txt".to_string(),
            }
            .to_string(),
            "Automated merge with 'beta' did not work in shared.txt. Should not be doing an octopus",
        );
        assert_eq!(
            PullMergeError::UnsignedMergeCommit {
                commit: "abc1234".to_string(),
            }
            .to_string(),
            "commit abc1234 does not have a GPG signature",
        );
        assert_eq!(
            PullMergeError::BadMergeSignature {
                commit: "def5678".to_string(),
            }
            .to_string(),
            "commit def5678 has a bad GPG signature",
        );
        assert_eq!(
            PullMergeError::SignatureCheck("vault sealed".to_string()).to_string(),
            "failed to verify the signature of the merged commit: vault sealed",
        );
        assert_eq!(
            PullMergeError::NonFastForward {
                current: "1111111".to_string(),
                target: "2222222".to_string(),
                show_advice: true,
            }
            .to_string(),
            "non-fast-forward merge refused (current 1111111, target 2222222)",
        );
        assert_eq!(
            PullMergeError::TreeLoad {
                tree_id: "abc123".to_string(),
                detail: "decode failed".to_string(),
            }
            .to_string(),
            "failed to load tree 'abc123': decode failed",
        );
        assert_eq!(
            PullMergeError::ObjectLoad {
                object_id: "def456".to_string(),
                detail: "blob missing".to_string(),
            }
            .to_string(),
            "failed to load object 'def456': blob missing",
        );
        assert_eq!(
            PullMergeError::HeadResolve("db locked".to_string()).to_string(),
            "failed to resolve HEAD state: db locked",
        );
        assert_eq!(
            PullMergeError::HeadUpdate("write failed".to_string()).to_string(),
            "failed to update HEAD during merge: write failed",
        );
        assert_eq!(
            PullMergeError::Restore("checkout failed".to_string()).to_string(),
            "failed to restore working tree after merge: checkout failed",
        );
        assert_eq!(
            PullMergeError::VirtualAncestorTooDeep.to_string(),
            "merging these branches needs a virtual common ancestor nested more than 20 levels \
             deep, which Libra does not build",
        );
        assert_eq!(
            PullMergeError::VirtualAncestorTooWide { bases: 33 }.to_string(),
            "merging these branches needs a virtual common ancestor folded from 33 merge bases, \
             more than the 32 Libra folds",
        );
        assert_eq!(
            PullMergeError::GitlinkUnsupported(GitlinkNotSupported {
                operation: "merge",
                path: PathBuf::from("vendor/sub"),
            })
            .to_string(),
            "merge would have to merge the submodule (gitlink) entry 'vendor/sub': Libra does not support submodules",
        );
    }

    #[test]
    fn merge_tree_items_preserves_mode_from_changed_side() {
        let path = PathBuf::from("script.sh");
        let base = merge_entry(1, TreeItemMode::Blob);
        let theirs = merge_entry(2, TreeItemMode::BlobExecutable);
        let mut base_items = HashMap::new();
        base_items.insert(path.clone(), base);
        let mut our_items = HashMap::new();
        our_items.insert(path.clone(), base);
        let mut their_items = HashMap::new();
        their_items.insert(path.clone(), theirs);

        let mut no_virtual_blobs = VirtualBlobs::new();
        let result = merge_tree_items(
            &base_items,
            &our_items,
            &their_items,
            &mut TreeMergeContext::top_level(true, None, None, &mut no_virtual_blobs),
        )
        .expect("merge tree items");

        assert!(result.conflicts.is_empty());
        assert_eq!(result.merged_items.get(&path), Some(&theirs));
    }

    fn gitlink_side(entries: &[(&str, u8)]) -> GitlinkEntries {
        entries
            .iter()
            .map(|(path, byte)| {
                (
                    PathBuf::from(path),
                    ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[*byte; 20]),
                )
            })
            .collect()
    }

    #[test]
    fn split_gitlink_entries_separates_pointers_from_mergeable_entries() {
        let blob = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]);
        let gitlink = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]);
        let (mergeable, gitlinks) = split_gitlink_entries(vec![
            (PathBuf::from("a.txt"), blob, TreeItemMode::Blob),
            (PathBuf::from("vendor"), gitlink, TreeItemMode::Commit),
        ]);

        assert_eq!(
            mergeable.get(Path::new("a.txt")),
            Some(&MergeTreeEntry {
                hash: blob,
                mode: TreeItemMode::Blob,
            })
        );
        assert!(
            !mergeable.contains_key(Path::new("vendor")),
            "a gitlink must never reach the three-way decision"
        );
        assert_eq!(gitlinks.get(Path::new("vendor")), Some(&gitlink));
    }

    #[test]
    fn ensure_gitlinks_not_arbitrated_passes_pointers_all_sides_agree_on() {
        let side = gitlink_side(&[("vendor", 7)]);

        let passthrough = ensure_gitlinks_not_arbitrated("merge", &side, &side, &side)
            .expect("an unchanged submodule pointer needs no merge decision");

        assert_eq!(passthrough, side, "the pointer is carried through verbatim");
    }

    #[test]
    fn ensure_gitlinks_not_arbitrated_refuses_a_diverged_pointer() {
        let base = gitlink_side(&[("vendor", 7)]);
        let theirs = gitlink_side(&[("vendor", 8)]);

        let refusal = ensure_gitlinks_not_arbitrated("merge", &base, &base, &theirs)
            .expect_err("a moved submodule pointer needs a decision Libra cannot make");

        assert_eq!(refusal.path, PathBuf::from("vendor"));
        assert_eq!(refusal.operation, "merge");
        assert_eq!(
            refusal.to_string(),
            "merge would have to merge the submodule (gitlink) entry 'vendor': Libra does not support submodules"
        );
    }

    #[test]
    fn ensure_gitlinks_not_arbitrated_refuses_a_one_sided_pointer() {
        // Added on one side only, or deleted on one side only: both are
        // "any side differs from the base" (ADR-MG-01) and both are refused,
        // because resolving either would mean deciding about submodule content.
        let none = GitlinkEntries::new();
        let side = gitlink_side(&[("vendor", 7)]);

        let added = ensure_gitlinks_not_arbitrated("rebase", &none, &side, &none)
            .expect_err("an added submodule is still a decision");
        assert_eq!(added.operation, "rebase");
        assert_eq!(added.path, PathBuf::from("vendor"));

        let deleted = ensure_gitlinks_not_arbitrated("cherry-pick", &side, &side, &none)
            .expect_err("a removed submodule is still a decision");
        assert_eq!(deleted.operation, "cherry-pick");
        assert_eq!(deleted.path, PathBuf::from("vendor"));
    }

    #[test]
    fn ensure_gitlinks_not_arbitrated_reports_the_first_path_in_sorted_order() {
        // Deterministic reporting: with several diverged submodules the user
        // must see the same path on every run, not a hash-order pick.
        let base = gitlink_side(&[("b/sub", 1), ("a/sub", 1)]);
        let theirs = gitlink_side(&[("b/sub", 2), ("a/sub", 2)]);

        let refusal = ensure_gitlinks_not_arbitrated("merge", &base, &base, &theirs)
            .expect_err("both submodules diverged");

        assert_eq!(refusal.path, PathBuf::from("a/sub"));
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_merge_rebase_cherry_pick_and_bisect_workflows() {
        use std::path::Path;

        use clap::Parser;
        use git_internal::hash::ObjectHash;

        use super::{MergeArgs, execute_safe};
        use crate::{
            command::{add, bisect, branch, cherry_pick, commit, init, merge_base, rebase, switch},
            internal::{config::ConfigKv, head::Head},
            utils::{output::OutputConfig, test::ChangeDirGuard},
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("merge-workflows-redb");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        let output = OutputConfig::default();

        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse init"),
            &output,
        )
        .await
        .expect("init redb repo");

        let _cwd = ChangeDirGuard::new(&repo_dir);
        let dot_libra = repo_dir.join(".libra");
        assert!(!dot_libra.join("libra.db").exists());

        ConfigKv::set("user.name", "Merge Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "merge@example.com", false)
            .await
            .expect("set user.email");

        // Helper to write, stage, and commit a file.
        async fn commit_file(
            repo_dir: &Path,
            name: &str,
            content: &str,
            msg: &str,
            output: &OutputConfig,
        ) -> ObjectHash {
            std::fs::write(repo_dir.join(name), content).expect("write file");
            add::execute_safe(
                add::AddArgs::try_parse_from(["add", name]).expect("parse add"),
                output,
            )
            .await
            .expect("add file");
            commit::execute_safe(
                commit::CommitArgs {
                    message: Some(msg.to_string()),
                    ..commit::CommitArgs::default()
                },
                output,
            )
            .await
            .expect("commit file");
            Head::current_commit().await.expect("HEAD commit")
        }

        // Base commit c0 on main.
        let c0 = commit_file(&repo_dir, "shared.txt", "base\n", "c0 base", &output).await;

        // 1. AC1: Fast-forward merge + 3-way merge + conflict pause/abort + merge-base.
        branch::execute_safe(
            branch::BranchArgs::try_parse_from(["branch", "ff-branch"]).expect("parse branch"),
            &output,
        )
        .await
        .expect("branch ff-branch");
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "ff-branch"]).expect("parse switch"),
            &output,
        )
        .await
        .expect("switch ff-branch");
        let c_ff = commit_file(&repo_dir, "ff.txt", "ff\n", "c_ff", &output).await;
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "main"]).expect("parse switch main"),
            &output,
        )
        .await
        .expect("switch main");
        execute_safe(
            MergeArgs::try_parse_from(["merge", "ff-branch"]).expect("parse ff merge"),
            &output,
        )
        .await
        .expect("fast-forward merge on redb");
        assert_eq!(Head::current_commit().await, Some(c_ff));

        // 3-way clean merge.
        branch::execute_safe(
            branch::BranchArgs::try_parse_from(["branch", "side"]).expect("parse branch side"),
            &output,
        )
        .await
        .expect("branch side");
        let c_main_2 = commit_file(&repo_dir, "main_only.txt", "m\n", "main side", &output).await;
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "side"]).expect("parse switch side"),
            &output,
        )
        .await
        .expect("switch side");
        let c_side_1 = commit_file(&repo_dir, "side_only.txt", "s\n", "side work", &output).await;
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "main"]).expect("parse switch main"),
            &output,
        )
        .await
        .expect("switch main");
        merge_base::execute_safe(
            merge_base::MergeBaseArgs::try_parse_from([
                "merge-base",
                &c_main_2.to_string(),
                &c_side_1.to_string(),
            ])
            .expect("parse merge-base"),
            &output,
        )
        .await
        .expect("merge-base on redb");
        execute_safe(
            MergeArgs::try_parse_from(["merge", "side", "-m", "merge side"]).expect("parse merge"),
            &output,
        )
        .await
        .expect("3-way merge on redb");
        assert!(repo_dir.join("side_only.txt").is_file());

        // 2. AC3: Cherry-pick (clean pick + conflict pause + abort).
        branch::execute_safe(
            branch::BranchArgs::try_parse_from(["branch", "pick-src"]).expect("parse branch"),
            &output,
        )
        .await
        .expect("branch pick-src");
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "pick-src"]).expect("parse switch"),
            &output,
        )
        .await
        .expect("switch pick-src");
        let c_pick = commit_file(
            &repo_dir,
            "picked.txt",
            "pick payload\n",
            "pick me",
            &output,
        )
        .await;
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "main"]).expect("parse switch main"),
            &output,
        )
        .await
        .expect("switch main");
        cherry_pick::execute_safe(
            cherry_pick::CherryPickArgs::try_parse_from(["cherry-pick", &c_pick.to_string()])
                .expect("parse cherry-pick"),
            &output,
        )
        .await
        .expect("cherry-pick on redb");
        assert!(repo_dir.join("picked.txt").is_file());

        // 3. AC2: Rebase (clean replay + conflict pause + --continue + --abort).
        branch::execute_safe(
            branch::BranchArgs::try_parse_from(["branch", "reb-topic"]).expect("parse branch"),
            &output,
        )
        .await
        .expect("branch reb-topic");
        let _c_main_reb = commit_file(
            &repo_dir,
            "shared.txt",
            "main-change\n",
            "main edit",
            &output,
        )
        .await;
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "reb-topic"]).expect("parse switch"),
            &output,
        )
        .await
        .expect("switch reb-topic");
        let _c_topic_clean = commit_file(
            &repo_dir,
            "topic_clean.txt",
            "clean\n",
            "topic clean",
            &output,
        )
        .await;
        let _c_topic_conflict = commit_file(
            &repo_dir,
            "shared.txt",
            "topic-conflict\n",
            "topic conflict",
            &output,
        )
        .await;

        // Rebase onto main should pause with conflict on shared.txt.
        let reb_res = rebase::execute_safe(
            rebase::RebaseArgs::try_parse_from(["rebase", "main"]).expect("parse rebase"),
            &output,
        )
        .await;
        assert!(reb_res.is_err(), "rebase must pause on conflict");
        // Resolve conflict and `--continue`.
        std::fs::write(repo_dir.join("shared.txt"), "resolved\n").expect("resolve shared.txt");
        add::execute_safe(
            add::AddArgs::try_parse_from(["add", "shared.txt"]).expect("parse add resolved"),
            &output,
        )
        .await
        .expect("add resolved");
        rebase::execute_safe(
            rebase::RebaseArgs::try_parse_from(["rebase", "--continue"])
                .expect("parse rebase --continue"),
            &output,
        )
        .await
        .expect("rebase --continue on redb");
        assert_eq!(
            std::fs::read_to_string(repo_dir.join("shared.txt")).expect("read shared.txt"),
            "resolved\n"
        );

        // 4. AC4: Bisect `start` / `bad` / `good` / `reset` roundtrip on Redb.
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "main"]).expect("parse switch main"),
            &output,
        )
        .await
        .expect("switch main");
        let bad_tip = Head::current_commit().await.expect("main tip");
        bisect::execute_safe(
            crate::cli::Bisect::Start {
                bad: Some(bad_tip.to_string()),
                good: vec![c0.to_string()],
                good_opt: None,
                first_parent: false,
                term_old: Vec::new(),
                term_new: Vec::new(),
            },
            &output,
        )
        .await
        .expect("bisect start on redb");
        assert!(
            bisect::BisectState::has_state()
                .await
                .expect("bisect has_state")
        );
        bisect::execute_safe(crate::cli::Bisect::Reset { rev: None }, &output)
            .await
            .expect("bisect reset on redb");
        assert!(
            !bisect::BisectState::has_state()
                .await
                .expect("bisect cleared after reset")
        );
        assert_eq!(Head::current_commit().await, Some(bad_tip));

        assert!(
            !dot_libra.join("libra.db").exists(),
            "merge/rebase/cherry-pick/bisect on Redb must never create libra.db"
        );
    }

    // -----------------------------------------------------------------------
    // issues/974 I974-01: target classification unit tests (AC1-AC4, AC24, AC35)
    // -----------------------------------------------------------------------

    async fn setup_classification_repo() -> Result<
        (
            tempfile::TempDir,
            crate::utils::test::ChangeDirGuard,
            ObjectHash,
        ),
        String,
    > {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        crate::utils::test::setup_with_new_libra_in(dir.path()).await;
        let guard = crate::utils::test::ChangeDirGuard::new(dir.path());
        crate::internal::config::ConfigKv::set("user.name", "Tester", false)
            .await
            .map_err(|e| e.to_string())?;
        crate::internal::config::ConfigKv::set("user.email", "tester@example.com", false)
            .await
            .map_err(|e| e.to_string())?;
        let blob = Blob::from_content("hello\n");
        save_object(&blob, &blob.id).map_err(|e| e.to_string())?;
        let tree =
            Tree::from_tree_items(vec![git_internal::internal::object::tree::TreeItem::new(
                TreeItemMode::Blob,
                blob.id,
                "a.txt".to_string(),
            )])
            .map_err(|e| e.to_string())?;
        save_object(&tree, &tree.id).map_err(|e| e.to_string())?;
        let sig = git_internal::internal::object::signature::Signature::new(
            git_internal::internal::object::signature::SignatureType::Author,
            "Tester".to_string(),
            "tester@example.com".to_string(),
        );
        let commit = Commit::new(sig.clone(), sig, tree.id, vec![], "init\n");
        save_object(&commit, &commit.id).map_err(|e| e.to_string())?;
        Branch::update_branch("main", &commit.id.to_string(), None)
            .await
            .map_err(|e| e.to_string())?;
        Ok((dir, guard, commit.id))
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_local_branch_target() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        Branch::update_branch("side", &commit_id.to_string(), None)
            .await
            .map_err(|e| e.to_string())?;
        let resolved = resolve_merge_target("side")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resolved.kind, MergeTargetKind::Branch);
        assert_eq!(resolved.name, "side");
        assert_eq!(resolved.oid, commit_id);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_tag_target() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        crate::internal::tag::create("v1", None, false, false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        let resolved = resolve_merge_target("v1")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resolved.kind, MergeTargetKind::Tag);
        assert_eq!(resolved.name, "v1");
        assert_eq!(resolved.oid, commit_id);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_remote_tracking_target() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        Branch::update_branch(
            "refs/remotes/origin/x",
            &commit_id.to_string(),
            Some("origin"),
        )
        .await
        .map_err(|e| e.to_string())?;
        let resolved = resolve_merge_target("refs/remotes/origin/x")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            resolved.kind,
            MergeTargetKind::RemoteTracking {
                remote: "origin".to_string()
            }
        );
        assert_eq!(resolved.name, "origin/x");
        assert_eq!(resolved.oid, commit_id);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_raw_oid_target() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        let hex = commit_id.to_string();
        let resolved = resolve_merge_target(&hex)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(resolved.kind, MergeTargetKind::Commit);
        assert_eq!(resolved.name, hex);
        assert_eq!(resolved.oid, commit_id);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_dwim_order_branch_first() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        Branch::update_branch("ambig", &commit_id.to_string(), None)
            .await
            .map_err(|e| e.to_string())?;
        crate::internal::tag::create("ambig", None, false, false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        let resolved = resolve_merge_target("ambig")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            resolved.kind,
            MergeTargetKind::Branch,
            "branch-first DWIM must classify ambiguous name as Branch"
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn classify_remote_short_name() -> Result<(), String> {
        let (_dir, _guard, commit_id) = setup_classification_repo().await?;
        Branch::update_branch(
            "refs/remotes/origin/x",
            &commit_id.to_string(),
            Some("origin"),
        )
        .await
        .map_err(|e| e.to_string())?;
        let resolved = resolve_merge_target("origin/x")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            resolved.kind,
            MergeTargetKind::RemoteTracking {
                remote: "origin".to_string()
            }
        );
        assert_eq!(resolved.name, "origin/x");
        assert_eq!(resolved.oid, commit_id);
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Issue #978 (I978-01) & Issue #984 (I984-01): mergeOptions & --no-squash
    // ------------------------------------------------------------------------

    #[tokio::test]
    async fn merge_options_ignore_other_branch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        crate::command::init::execute_safe(
            crate::command::init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &OutputConfig::default(),
        )
        .await
        .expect("init repo");
        let _cwd = crate::utils::test::ChangeDirGuard::new(&repo_dir);
        crate::internal::config::ConfigKv::set(
            "branch.other.mergeOptions",
            "--no-ff --squash",
            false,
        )
        .await
        .expect("set other branch mergeOptions");
        let mut args = MergeArgs::try_parse_from(["merge", "left"]).expect("parse MergeArgs");
        apply_branch_merge_options(&mut args, "main")
            .await
            .expect("apply for main");
        assert!(!args.no_ff, "other branch --no-ff must not apply to main");
        assert!(!args.squash, "other branch --squash must not apply to main");
    }

    #[test]
    fn merge_args_has_no_squash_default_false() {
        let args = MergeArgs::try_parse_from(["merge", "left"]).expect("parse");
        assert!(!args.no_squash);
        assert!(!args.squash);
    }

    #[test]
    fn squash_flag_sets_squash() {
        let args = MergeArgs::try_parse_from(["merge", "--squash", "left"]).expect("parse");
        assert!(args.squash);
        assert!(!args.no_squash);
    }

    #[test]
    fn no_squash_flag_clears_squash() {
        let args = MergeArgs::try_parse_from(["merge", "--no-squash", "left"]).expect("parse");
        assert!(!args.squash);
        assert!(args.no_squash);
    }

    #[test]
    fn squash_then_no_squash_last_wins() {
        let args =
            MergeArgs::try_parse_from(["merge", "--squash", "--no-squash", "left"]).expect("parse");
        assert!(!args.squash);
        assert!(args.no_squash);
    }

    #[test]
    fn no_squash_then_squash_last_wins() {
        let args =
            MergeArgs::try_parse_from(["merge", "--no-squash", "--squash", "left"]).expect("parse");
        assert!(args.squash);
        assert!(!args.no_squash);
    }

    #[test]
    fn no_squash_conflicts_with_continue() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--continue"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_abort() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--abort"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_no_commit() {
        assert!(
            MergeArgs::try_parse_from(["merge", "--no-squash", "--no-commit", "left"]).is_err()
        );
    }

    #[test]
    fn no_squash_conflicts_with_dry_run() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--dry-run", "left"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_restart() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--restart"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_quit() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--quit"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_gpg_sign() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--gpg-sign", "left"]).is_err());
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "-S", "left"]).is_err());
    }

    #[test]
    fn no_squash_conflicts_with_no_gpg_sign() {
        assert!(
            MergeArgs::try_parse_from(["merge", "--no-squash", "--no-gpg-sign", "left"]).is_err()
        );
    }

    #[test]
    fn no_squash_conflicts_with_signoff() {
        assert!(MergeArgs::try_parse_from(["merge", "--no-squash", "--signoff", "left"]).is_err());
    }

    #[test]
    fn no_signoff_last_option_wins_and_conflicts_match_signoff() {
        let off_last = MergeArgs::try_parse_from(["merge", "--signoff", "--no-signoff", "left"])
            .expect("parse --signoff --no-signoff");
        assert!(!off_last.signoff);
        assert!(off_last.no_signoff);

        let on_last = MergeArgs::try_parse_from(["merge", "--no-signoff", "--signoff", "left"])
            .expect("parse --no-signoff --signoff");
        assert!(on_last.signoff);
        assert!(!on_last.no_signoff);

        let with_continue = MergeArgs::try_parse_from(["merge", "--continue", "--no-signoff"])
            .expect("parse --continue --no-signoff");
        assert!(with_continue.continue_merge);
        assert!(with_continue.no_signoff);

        for invalid in [
            vec!["merge", "--no-signoff", "--abort"],
            vec!["merge", "--no-signoff", "--restart"],
            vec!["merge", "--no-signoff", "--squash", "left"],
            vec!["merge", "--no-signoff", "--no-squash", "left"],
            vec!["merge", "--no-signoff", "--dry-run", "left"],
            vec!["merge", "--no-signoff", "--quit"],
        ] {
            assert!(
                MergeArgs::try_parse_from(invalid.clone()).is_err(),
                "expected clap conflict for {invalid:?}"
            );
        }
    }

    #[test]
    fn merge_branch_options_signoff_and_stat_cli_precedence() {
        // CLI --no-signoff overrides configured --signoff.
        let mut args =
            MergeArgs::try_parse_from(["merge", "--no-signoff", "left"]).expect("cli args");
        let cfg = MergeArgs::try_parse_from(["merge", "--signoff"]).expect("cfg args");
        merge_branch_options_into_args(&mut args, cfg).expect("merge options");
        assert!(!args.signoff);
        assert!(args.no_signoff);

        // Configured --signoff applies when CLI specifies neither.
        let mut args = MergeArgs::try_parse_from(["merge", "left"]).expect("cli args");
        let cfg = MergeArgs::try_parse_from(["merge", "--signoff"]).expect("cfg args");
        merge_branch_options_into_args(&mut args, cfg).expect("merge options");
        assert!(args.signoff);
        assert!(!args.no_signoff);

        // CLI -n overrides configured --stat and -v.
        let mut args = MergeArgs::try_parse_from(["merge", "-n", "left"]).expect("cli args");
        let cfg = MergeArgs::try_parse_from(["merge", "--stat", "-v"]).expect("cfg args");
        merge_branch_options_into_args(&mut args, cfg).expect("merge options");
        assert!(!args.stat);
        assert!(args.no_stat);

        // CLI --stat overrides configured -n.
        let mut args = MergeArgs::try_parse_from(["merge", "--stat", "left"]).expect("cli args");
        let cfg = MergeArgs::try_parse_from(["merge", "-n"]).expect("cfg args");
        merge_branch_options_into_args(&mut args, cfg).expect("merge options");
        assert!(args.stat);
        assert!(!args.no_stat);
    }

    #[test]
    fn validate_effective_merge_args_rejects_invalid_into_name() {
        for bad in ["", "   ", "bad\nname", "bad\rname", "bad\0name"] {
            let args = MergeArgs::try_parse_from(["merge", "--into-name", bad, "left"])
                .expect("clap accepts raw string");
            let err = validate_effective_merge_args(&args).expect_err("must reject invalid name");
            assert!(matches!(err, MergeError::InvalidOptions(_)), "{err}");
        }
    }

    /// CS-03d AC8 (#783) + MP2-12 (#1004): `verify_merge_commit_signature`
    /// rejects a commit signed by an imported but untrusted GPG key (ownertrust
    /// undefined) with `MergeError::UntrustedMergeSignature` and Git's
    /// `has an untrusted GPG signature, allegedly by` wording.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_merge_signature_rejects_untrusted_gpg_program() {
        use std::{io::Write, os::unix::fs::PermissionsExt};

        use git_internal::internal::object::{ObjectTrait, types::ObjectType};

        let has_gpg = std::process::Command::new("sh")
            .args(["-c", "command -v gpg >/dev/null 2>&1"])
            .status()
            .is_ok_and(|s| s.success());
        assert!(has_gpg, "required host tool 'gpg' is not installed");

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        let home_dir = tmp.path().join("home");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        std::fs::create_dir_all(&home_dir).expect("mkdir home");
        let global_db = home_dir.join(".libra").join("config.db");
        let system_db = home_dir.join(".libra").join("system-config.db");

        let _home_guard = crate::utils::test::ScopedEnvVar::set("HOME", &home_dir);
        let _global_guard =
            crate::utils::test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &global_db);
        let _system_guard =
            crate::utils::test::ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &system_db);

        crate::command::init::execute_safe(
            crate::command::init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &OutputConfig::default(),
        )
        .await
        .expect("init repo");
        let _cwd_guard = crate::utils::test::ChangeDirGuard::new(&repo_dir);

        let gnupg_home = tmp.path().join("gnupg");
        std::fs::create_dir_all(&gnupg_home).expect("mkdir gnupg");
        std::fs::set_permissions(&gnupg_home, std::fs::Permissions::from_mode(0o700))
            .expect("chmod gnupg");
        std::fs::write(gnupg_home.join("gpg.conf"), "trust-model direct\n")
            .expect("write gpg.conf");
        let _gnupg_guard = crate::utils::test::ScopedEnvVar::set("GNUPGHOME", &gnupg_home);

        let gen_out = std::process::Command::new("gpg")
            .args([
                "--batch",
                "--passphrase",
                "",
                "--quick-generate-key",
                "Untrusted U <u@example.com>",
                "default",
                "default",
                "never",
            ])
            .env("GNUPGHOME", &gnupg_home)
            .output()
            .expect("gpg keygen U");
        assert!(gen_out.status.success(), "gpg keygen U failed");

        let fpr_out = std::process::Command::new("gpg")
            .args(["--with-colons", "--fingerprint", "u@example.com"])
            .env("GNUPGHOME", &gnupg_home)
            .output()
            .expect("gpg fingerprint U");
        assert!(fpr_out.status.success(), "gpg fingerprint U failed");
        let fpr = String::from_utf8_lossy(&fpr_out.stdout)
            .lines()
            .find_map(|line| {
                let cols: Vec<&str> = line.split(':').collect();
                (cols.first() == Some(&"fpr") && cols.len() > 9).then(|| cols[9].to_string())
            })
            .expect("parse fingerprint U");

        // Set ownertrust to 2 (undefined / untrusted).
        let mut trust_child = std::process::Command::new("gpg")
            .args(["--import-ownertrust"])
            .env("GNUPGHOME", &gnupg_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn gpg import-ownertrust");
        if let Some(mut stdin) = trust_child.stdin.take() {
            stdin
                .write_all(format!("{fpr}:2:\n").as_bytes())
                .expect("write ownertrust 2");
        }
        let trust_out = trust_child.wait_with_output().expect("wait ownertrust");
        assert!(trust_out.status.success(), "gpg import-ownertrust failed");

        let empty_tree = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let payload = format!(
            "tree {empty_tree}\nauthor U <u@example.com> 1700000000 +0000\ncommitter U <u@example.com> 1700000000 +0000\n\nuntrusted commit\n"
        );
        let mut sign_child = std::process::Command::new("gpg")
            .args(["--status-fd=2", "-bsau", &fpr])
            .env("GNUPGHOME", &gnupg_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn gpg sign");
        if let Some(mut stdin) = sign_child.stdin.take() {
            stdin.write_all(payload.as_bytes()).expect("write payload");
        }
        let sign_out = sign_child.wait_with_output().expect("wait gpg sign");
        assert!(sign_out.status.success(), "gpg sign failed");
        let sig_str = String::from_utf8(sign_out.stdout).expect("utf8 sig");
        let mut gpgsig = String::from("gpgsig ");
        for (i, line) in sig_str.trim_end_matches(['\r', '\n']).lines().enumerate() {
            if i > 0 {
                gpgsig.push_str("\n ");
            }
            gpgsig.push_str(line);
        }
        let raw = format!(
            "tree {empty_tree}\nauthor U <u@example.com> 1700000000 +0000\ncommitter U <u@example.com> 1700000000 +0000\n{gpgsig}\n\nuntrusted commit\n"
        )
        .into_bytes();
        let oid = ObjectHash::from_type_and_data(ObjectType::Commit, &raw);
        let commit_z = Commit::from_bytes(&raw, oid).expect("parse untrusted commit Z");

        crate::internal::config::ConfigKv::set("gpg.program", "gpg", false)
            .await
            .expect("set gpg.program=gpg");

        let err = verify_merge_commit_signature(&commit_z)
            .await
            .expect_err("untrusted GPG commit Z must be rejected");
        assert!(
            matches!(err, MergeError::UntrustedMergeSignature { .. }),
            "expected UntrustedMergeSignature for untrusted commit Z, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("has an untrusted GPG signature, allegedly by"),
            "expected untrusted GPG diagnostic, got: {msg}"
        );
        assert!(
            msg.contains("Untrusted U <u@example.com>"),
            "expected signer identity in untrusted GPG diagnostic, got: {msg}"
        );
    }

    #[test]
    fn map_remote_ref_via_fetch_specs_handles_wildcards_exact_and_negations() {
        let default_specs = vec!["+refs/heads/*:refs/remotes/origin/*".to_string()];
        assert_eq!(
            map_remote_ref_via_fetch_specs("refs/heads/main", &default_specs),
            Some("refs/remotes/origin/main".to_string())
        );
        assert_eq!(
            map_remote_ref_via_fetch_specs("refs/heads/feature/x", &default_specs),
            Some("refs/remotes/origin/feature/x".to_string())
        );
        let custom_specs = vec![
            "^refs/heads/ignored".to_string(),
            "refs/heads/release:refs/remotes/custom/rel".to_string(),
            "+refs/heads/*:refs/remotes/custom/*".to_string(),
        ];
        assert_eq!(
            map_remote_ref_via_fetch_specs("refs/heads/release", &custom_specs),
            Some("refs/remotes/custom/rel".to_string())
        );
        assert_eq!(
            map_remote_ref_via_fetch_specs("refs/heads/main", &custom_specs),
            Some("refs/remotes/custom/main".to_string())
        );
        assert_eq!(
            map_remote_ref_via_fetch_specs("refs/tags/v1", &default_specs),
            None
        );
    }
}

/// MG-13: pure strategy selection rules. These stay independent of repository
/// I/O so the resolve boundary and Git score ordering are pinned directly.
#[cfg(test)]
mod strategy {
    use super::{
        MergeStrategy, PullMergeOptions, StrategyEvaluationScore, merge_options_will_fold,
        select_strategy_bases,
    };

    #[test]
    fn resolve_selects_one_base_and_disables_recursive_folding() {
        assert_eq!(
            select_strategy_bases(vec![1, 2, 3], Some(MergeStrategy::Resolve)),
            vec![1]
        );
        let resolve = PullMergeOptions {
            strategy: Some(MergeStrategy::Resolve),
            ..PullMergeOptions::default()
        };
        assert!(!merge_options_will_fold(&resolve));

        for strategy in [
            None,
            Some(MergeStrategy::Ort),
            Some(MergeStrategy::Recursive),
        ] {
            let options = PullMergeOptions {
                strategy,
                ..PullMergeOptions::default()
            };
            assert!(merge_options_will_fold(&options), "{strategy:?}");
            assert_eq!(
                select_strategy_bases(vec![1, 2, 3], strategy),
                vec![1, 2, 3]
            );
        }
    }

    #[test]
    fn evaluate_result_prefers_lower_scores_and_the_later_tie() {
        let ort = StrategyEvaluationScore {
            differing_files: 1,
            unmerged_entries: 3,
        };
        let resolve = StrategyEvaluationScore {
            differing_files: 1,
            unmerged_entries: 2,
        };
        assert!(resolve.replaces(ort));
        assert!(!ort.replaces(resolve));
        assert!(
            resolve.replaces(resolve),
            "Git's <= comparison makes the later strategy win a tie"
        );
    }
}

/// MG-02: the recursive virtual ancestor that a criss-cross history's several
/// merge bases are folded into.
///
/// Everything here is exercised without an object store: the fold's only
/// contact with one is loading commits, and each unit below drives the pieces
/// below that — the fold order, the depth ceiling, the depth-widened conflict
/// markers, and the pairwise ancestor merge itself (whose blobs are supplied
/// through [`VirtualBlobs`] exactly as a `--dry-run` supplies them).
#[cfg(test)]
mod recursive {
    use std::{
        collections::{HashMap, HashSet},
        path::PathBuf,
        sync::Arc,
    };

    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            blob::Blob,
            commit::Commit,
            signature::{Signature, SignatureType},
            tree::TreeItemMode,
        },
    };

    use super::{
        ConflictStyle, GitlinkEntries, MAX_VIRTUAL_ANCESTOR_BASES, MAX_VIRTUAL_ANCESTOR_DEPTH,
        MAX_XDIFF_SIZE, MergeTreeEntry, PullMergeError, VIRTUAL_OURS_LABEL, VIRTUAL_THEIRS_LABEL,
        VirtualBlobs, conflict_marker_length_at_depth, ensure_virtual_ancestor_depth,
        fold_merge_bases, merge_bases_of_folded, merge_bases_of_folded_with,
        merge_input_exceeds_xdiff_size, merge_input_is_binary, merge_virtual_items,
        recorded_merge_base, virtual_base_fold_order, virtual_merged_mode,
    };

    fn oid(byte: u8) -> ObjectHash {
        ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[byte; 20])
    }

    /// Register `content` as a blob the fold can read back, and return the
    /// entry that names it.
    fn blob_entry(blobs: &mut VirtualBlobs, content: &str, mode: TreeItemMode) -> MergeTreeEntry {
        let blob = Blob::from_content_bytes(content.as_bytes().to_vec());
        blobs.insert(blob.id, blob.data.clone());
        MergeTreeEntry {
            hash: blob.id,
            mode,
        }
    }

    fn items(entries: &[(&str, MergeTreeEntry)]) -> HashMap<PathBuf, MergeTreeEntry> {
        entries
            .iter()
            .map(|(path, entry)| (PathBuf::from(path), *entry))
            .collect()
    }

    fn raw(blobs: &VirtualBlobs, items: &HashMap<PathBuf, MergeTreeEntry>, path: &str) -> Vec<u8> {
        let entry = items
            .get(&PathBuf::from(path))
            .unwrap_or_else(|| panic!("'{path}' present in the folded ancestor"));
        blobs
            .get(&entry.hash)
            .unwrap_or_else(|| panic!("'{path}' content available"))
            .clone()
    }

    fn content(
        blobs: &VirtualBlobs,
        items: &HashMap<PathBuf, MergeTreeEntry>,
        path: &str,
    ) -> String {
        let entry = items
            .get(&PathBuf::from(path))
            .unwrap_or_else(|| panic!("'{path}' present in the folded ancestor"));
        String::from_utf8(
            blobs
                .get(&entry.hash)
                .unwrap_or_else(|| panic!("'{path}' content available"))
                .clone(),
        )
        .expect("utf-8 content")
    }

    fn fold(
        base: &HashMap<PathBuf, MergeTreeEntry>,
        ours: &HashMap<PathBuf, MergeTreeEntry>,
        theirs: &HashMap<PathBuf, MergeTreeEntry>,
        depth: usize,
        blobs: &mut VirtualBlobs,
    ) -> HashMap<PathBuf, MergeTreeEntry> {
        // Virtual content resolution still consults attributes from the
        // ambient worktree. Share ChangeDirGuard's process-wide CWD lock.
        let _cwd_lock = crate::utils::test::cwd_lock_guard();
        merge_virtual_items(
            base,
            ours,
            theirs,
            depth,
            blobs,
            super::VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &super::MergeRenameConfig::default(),
                default_driver: None,
                external_merge_runtime: Arc::new(super::ExternalMergeRuntime::default()),
                input_normalization: super::MergeInputNormalization::default(),
            },
        )
        .expect("folding two ancestors never fails")
    }

    /// G2: the fold order is the bases' ascending hex id, so the same
    /// criss-cross always produces the same virtual ancestor — which is what
    /// lets `--restart` recompute one `maintenance gc` has reclaimed.
    #[test]
    fn folds_bases_in_ascending_hex_order() {
        let ordered = virtual_base_fold_order(&[oid(0xcc), oid(0x11), oid(0x77)]);
        assert_eq!(ordered, vec![oid(0x11), oid(0x77), oid(0xcc)]);
        assert_eq!(
            virtual_base_fold_order(&[oid(0x33), oid(0x33)]),
            vec![oid(0x33)],
            "a base listed twice is folded once"
        );
    }

    /// G3 + G4 at the PRODUCTION entry point: `fold_merge_bases` itself
    /// refuses one level past the ceiling, and at the ceiling it goes on to
    /// read — so the guard, not an accident of the fixture, is what stopped it.
    #[test]
    #[serial_test::serial(cwd)]
    fn the_production_fold_refuses_one_level_past_the_ceiling() {
        let mut blobs = VirtualBlobs::new();
        let bases = [oid(1), oid(2)];
        let refused = fold_merge_bases(
            &bases,
            &GitlinkEntries::new(),
            MAX_VIRTUAL_ANCESTOR_DEPTH + 1,
            &mut blobs,
            super::VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &super::MergeRenameConfig::default(),
                default_driver: None,
                external_merge_runtime: Arc::new(super::ExternalMergeRuntime::default()),
                input_normalization: super::MergeInputNormalization::default(),
            },
        )
        .expect_err("one level past the ceiling is refused");
        assert!(matches!(refused, PullMergeError::VirtualAncestorTooDeep));

        let attempted = fold_merge_bases(
            &bases,
            &GitlinkEntries::new(),
            MAX_VIRTUAL_ANCESTOR_DEPTH,
            &mut blobs,
            super::VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &super::MergeRenameConfig::default(),
                default_driver: None,
                external_merge_runtime: Arc::new(super::ExternalMergeRuntime::default()),
                input_normalization: super::MergeInputNormalization::default(),
            },
        )
        .expect_err("these ids name no object");
        assert!(
            matches!(attempted, PullMergeError::ObjectLoad { .. }),
            "at the ceiling the fold proceeds to load the bases: {attempted}"
        );
    }

    /// The fold's WIDTH has a ceiling too: its work is quadratic in the number
    /// of bases (one merge-base walk per already-folded base, per step), and
    /// the depth ceiling says nothing about width. Enforced by the production
    /// fold before it loads anything.
    #[test]
    #[serial_test::serial(cwd)]
    fn the_production_fold_refuses_more_bases_than_the_width_ceiling() {
        let mut blobs = VirtualBlobs::new();
        let too_many: Vec<ObjectHash> = (1..=MAX_VIRTUAL_ANCESTOR_BASES as u8 + 1)
            .map(oid)
            .collect();
        let refused = fold_merge_bases(
            &too_many,
            &GitlinkEntries::new(),
            1,
            &mut blobs,
            super::VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &super::MergeRenameConfig::default(),
                default_driver: None,
                external_merge_runtime: Arc::new(super::ExternalMergeRuntime::default()),
                input_normalization: super::MergeInputNormalization::default(),
            },
        )
        .expect_err("one base past the width ceiling is refused");
        assert!(
            matches!(refused, PullMergeError::VirtualAncestorTooWide { bases } if bases == MAX_VIRTUAL_ANCESTOR_BASES + 1)
        );

        let at_ceiling: Vec<ObjectHash> = (1..=MAX_VIRTUAL_ANCESTOR_BASES as u8).map(oid).collect();
        let attempted = fold_merge_bases(
            &at_ceiling,
            &GitlinkEntries::new(),
            1,
            &mut blobs,
            super::VirtualFold {
                persist: false,
                conflict_style: ConflictStyle::Merge,
                rename_config: &super::MergeRenameConfig::default(),
                default_driver: None,
                external_merge_runtime: Arc::new(super::ExternalMergeRuntime::default()),
                input_normalization: super::MergeInputNormalization::default(),
            },
        )
        .expect_err("these ids name no object");
        assert!(
            matches!(attempted, PullMergeError::ObjectLoad { .. }),
            "at the ceiling the fold proceeds to load the bases: {attempted}"
        );
    }

    /// The nested collection point has the same ceiling: a fold that somehow
    /// carried more already-folded bases than the ceiling is refused before
    /// the first merge-base walk (the ids below name no object, so any walk
    /// would have failed differently).
    #[test]
    fn nested_candidate_collection_is_refused_past_the_width_ceiling() {
        let too_many: Vec<ObjectHash> = (1..=MAX_VIRTUAL_ANCESTOR_BASES as u8 + 1)
            .map(oid)
            .collect();
        let refused = merge_bases_of_folded(&too_many, &oid(0xee))
            .expect_err("refused before any graph walk");
        assert!(
            matches!(refused, PullMergeError::VirtualAncestorTooWide { bases } if bases == MAX_VIRTUAL_ANCESTOR_BASES + 1)
        );
    }

    /// The maximal filter must compare candidates contributed by different
    /// folded bases. Here `x` is a strict ancestor of `y`, so the virtual
    /// commit whose parents are `left` and `right` has exactly `y` as its merge
    /// base with `next`; retaining `x` would add redundant work to the next
    /// recursive fold.
    #[test]
    fn cross_part_domination_drops_the_strict_ancestor_candidate() {
        fn ancestors(
            parents: &HashMap<ObjectHash, Vec<ObjectHash>>,
            tip: ObjectHash,
        ) -> HashSet<ObjectHash> {
            let mut seen = HashSet::new();
            let mut stack = vec![tip];
            while let Some(commit) = stack.pop() {
                if seen.insert(commit) {
                    stack.extend(parents.get(&commit).into_iter().flatten().copied());
                }
            }
            seen
        }

        fn graph_merge_bases(
            parents: &HashMap<ObjectHash, Vec<ObjectHash>>,
            left: ObjectHash,
            right: ObjectHash,
        ) -> Vec<ObjectHash> {
            let left_ancestors = ancestors(parents, left);
            let right_ancestors = ancestors(parents, right);
            let common: Vec<ObjectHash> = left_ancestors
                .intersection(&right_ancestors)
                .copied()
                .collect();
            let mut maximal: Vec<ObjectHash> = common
                .iter()
                .copied()
                .filter(|candidate| {
                    !common.iter().any(|other| {
                        candidate != other && ancestors(parents, *other).contains(candidate)
                    })
                })
                .collect();
            maximal.sort_by_key(|id| id.to_string());
            maximal
        }

        // root <- x <- y; left descends only from x, while right and next
        // descend from y. Therefore mb(left,next)={x}, mb(right,next)={y}, and
        // the synthetic commit with parents left+right has mb(virtual,next)={y}.
        let root = oid(0x10);
        let x = oid(0x20);
        let y = oid(0x30);
        let left = oid(0x40);
        let right = oid(0x50);
        let next = oid(0x60);
        let virtual_commit = oid(0x70);
        let parents = HashMap::from([
            (root, vec![]),
            (x, vec![root]),
            (y, vec![x]),
            (left, vec![x]),
            (right, vec![y]),
            (next, vec![y]),
            (virtual_commit, vec![left, right]),
        ]);
        let mut ancestry_checks = Vec::new();

        let maximal = merge_bases_of_folded_with(
            &[left, right],
            &next,
            |base, tip| Ok(graph_merge_bases(&parents, *base, *tip)),
            |ancestor, descendant| {
                ancestry_checks.push((*ancestor, *descendant));
                Ok(ancestors(&parents, *descendant).contains(ancestor))
            },
        )
        .expect("the in-memory ancestry graph is valid");

        assert_eq!(
            maximal,
            graph_merge_bases(&parents, virtual_commit, next),
            "filtering the union of per-parent bases matches the equivalent virtual commit"
        );
        assert_eq!(maximal, vec![y]);
        assert_eq!(
            ancestry_checks,
            vec![(x, y), (y, x)],
            "both cross-part directions are considered; only the strict ancestor is dropped"
        );
    }

    /// G3 + G4: the recursion has a ceiling and reports it instead of running
    /// the stack out. Git recurses unbounded (`merge-ort.c:5313`); the ceiling
    /// is Libra's, because the fold recurses for real.
    #[test]
    fn refuses_to_nest_past_the_recursion_ceiling() {
        ensure_virtual_ancestor_depth(0).expect("the outer merge is always allowed");
        ensure_virtual_ancestor_depth(MAX_VIRTUAL_ANCESTOR_DEPTH)
            .expect("the last permitted level still folds");
        let refused = ensure_virtual_ancestor_depth(MAX_VIRTUAL_ANCESTOR_DEPTH + 1)
            .expect_err("one level past the ceiling is refused");
        assert!(matches!(refused, PullMergeError::VirtualAncestorTooDeep));
        assert_eq!(
            refused.to_string(),
            format!(
                "merging these branches needs a virtual common ancestor nested more than \
                 {MAX_VIRTUAL_ANCESTOR_DEPTH} levels deep, which Libra does not build"
            ),
            "the ceiling is named in the message the user sees"
        );
    }

    /// G5: Git widens the markers by two per recursion level (`merge-ort.c`
    /// passes `call_depth * 2` as `extra_marker_size`), so a conflict recorded
    /// inside an ancestor cannot be read as one the outer merge produced.
    #[test]
    fn conflict_markers_widen_two_per_recursion_level() {
        let plain: &[&[u8]] = &[b"a\n", b"b\n", b"c\n"];
        assert_eq!(conflict_marker_length_at_depth(plain, 0), 7);
        assert_eq!(conflict_marker_length_at_depth(plain, 1), 9);
        assert_eq!(conflict_marker_length_at_depth(plain, 2), 11);

        // Composed with Libra's content-driven bump, which keeps a marker run
        // distinguishable from the inputs themselves.
        let marker_like: &[&[u8]] = &[b"<<<<<<<<<<\n", b"b\n", b"c\n"];
        assert_eq!(conflict_marker_length_at_depth(marker_like, 0), 11);
        assert_eq!(
            conflict_marker_length_at_depth(marker_like, 1),
            13,
            "the depth widening applies on top of the content bump, never instead of it"
        );
    }

    /// G1: several ancestors fold pairwise, left to right, into ONE tree —
    /// Git's `merged_merge_bases = merge(merged_merge_bases, next)` loop
    /// (`merge-ort.c` `merge_ort_internal`, lines 5353-5385 at git@`3cb9185f6`).
    #[test]
    #[serial_test::serial(cwd, env)]
    fn folds_three_ancestors_pairwise_into_one_tree() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let root = blob_entry(&mut blobs, "0\n", TreeItemMode::Blob);
        let first = items(&[("f", root), ("g", root), ("h", root)]);
        let second = items(&[
            ("f", blob_entry(&mut blobs, "second\n", TreeItemMode::Blob)),
            ("g", root),
            ("h", root),
        ]);
        let third = items(&[
            ("f", root),
            ("g", blob_entry(&mut blobs, "third\n", TreeItemMode::Blob)),
            ("h", root),
        ]);

        // (first ⊕ second) with `first` as their common ancestor, then that
        // result ⊕ third with `first` again.
        let folded = fold(&first, &first, &second, 1, &mut blobs);
        let folded = fold(&first, &folded, &third, 1, &mut blobs);

        assert_eq!(folded.len(), 3, "one tree, not one per base: {folded:?}");
        assert_eq!(content(&blobs, &folded, "f"), "second\n");
        assert_eq!(content(&blobs, &folded, "g"), "third\n");
        assert_eq!(content(&blobs, &folded, "h"), "0\n");
    }

    /// A conflict inside a virtual ancestor is recorded as content, not
    /// surfaced: the ancestor is a synthetic merge input, and Git records the
    /// conflicted text the same way. The markers carry the depth's width and
    /// Git's temporary-branch labels.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn records_conflicting_ancestor_content_with_labelled_widened_markers() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let base = items(&[("f", blob_entry(&mut blobs, "0\n", TreeItemMode::Blob))]);
        let ours = items(&[("f", blob_entry(&mut blobs, "a\n", TreeItemMode::Blob))]);
        let theirs = items(&[("f", blob_entry(&mut blobs, "b\n", TreeItemMode::Blob))]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        let text = content(&blobs, &folded, "f");

        assert_eq!(
            text,
            format!(
                "<<<<<<<<< {VIRTUAL_OURS_LABEL}\na\n=========\nb\n>>>>>>>>> {VIRTUAL_THEIRS_LABEL}\n"
            ),
            "nine-character markers (7 + 2 × depth 1) labelled the way Git labels a \
             virtual-ancestor merge"
        );
    }

    /// A blob the fold merges CLEANLY is just as absent from the object store
    /// as a conflicted one when nothing may be written, and the outer merge
    /// loads the virtual ancestor's content BY OBJECT ID — so a `--dry-run`
    /// has to keep it addressable in memory too, not only the conflicted ones.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn cleanly_merged_ancestor_content_stays_addressable_without_being_written() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let base = items(&[(
            "m",
            blob_entry(&mut blobs, "1\n2\n3\n4\n5\n", TreeItemMode::Blob),
        )]);
        let ours = items(&[(
            "m",
            blob_entry(&mut blobs, "one\n2\n3\n4\n5\n", TreeItemMode::Blob),
        )]);
        let theirs = items(&[(
            "m",
            blob_entry(&mut blobs, "1\n2\n3\n4\nfive\n", TreeItemMode::Blob),
        )]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        let entry = folded
            .get(&PathBuf::from("m"))
            .expect("the two sides merge cleanly into one entry");
        assert!(
            blobs.contains_key(&entry.hash),
            "the auto-merged ancestor content was neither written nor cached, so the outer \
             merge could not read it back"
        );
        assert_eq!(content(&blobs, &folded, "m"), "one\n2\n3\n4\nfive\n");
    }

    /// Git's rule for a change/delete inside a virtual ancestor: there is no
    /// midpoint between "changed" and "gone", so the ancestor keeps the base
    /// version (`merge-ort.c` `process_entry`, lines 4374-4381 at
    /// git@`3cb9185f6`).
    #[test]
    #[serial_test::serial(cwd, env)]
    fn change_delete_inside_an_ancestor_keeps_the_base_version() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let base_entry = blob_entry(&mut blobs, "0\n", TreeItemMode::Blob);
        let base = items(&[("f", base_entry)]);
        let ours = items(&[("f", blob_entry(&mut blobs, "a\n", TreeItemMode::Blob))]);
        let theirs = items(&[]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        assert_eq!(folded.get(&PathBuf::from("f")), Some(&base_entry));

        // Symmetric: the deleting side may be either one.
        let folded = fold(&base, &theirs, &ours, 1, &mut blobs);
        assert_eq!(folded.get(&PathBuf::from("f")), Some(&base_entry));
    }

    /// Binary content has no line-level midpoint. Git's `ll_binary_merge`
    /// steals the ORIGINAL buffer for a virtual ancestor, so a conflicting
    /// binary keeps the base's content — never a side's.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn binary_conflict_inside_an_ancestor_keeps_the_original_content() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let binary = |blobs: &mut VirtualBlobs, byte: u8| {
            let blob = Blob::from_content_bytes(vec![0xff, byte, 0x00]);
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Blob,
            }
        };
        let base_entry = binary(&mut blobs, 1);
        let base = items(&[("f", base_entry)]);
        let ours = items(&[("f", binary(&mut blobs, 2))]);
        let theirs = items(&[("f", binary(&mut blobs, 3))]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        assert_eq!(folded.get(&PathBuf::from("f")), Some(&base_entry));
    }

    /// With no original at all, Git's binary rule steals an EMPTY buffer
    /// (`read_mmblob` of a null oid), so the ancestor records the empty blob.
    /// Recording nothing instead would turn the outer merge's add/add into a
    /// one-sided add and silently drop a side.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn binary_add_add_inside_an_ancestor_records_the_empty_blob() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let binary = |blobs: &mut VirtualBlobs, byte: u8| {
            let blob = Blob::from_content_bytes(vec![0x00, byte]);
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Blob,
            }
        };
        let base = items(&[]);
        let ours = items(&[("f", binary(&mut blobs, 2))]);
        let theirs = items(&[("f", binary(&mut blobs, 3))]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        assert_eq!(
            raw(&blobs, &folded, "f"),
            Vec::<u8>::new(),
            "an add/add binary ancestor is the empty blob, not one of the sides"
        );
    }

    /// The other half of Git's rule: `ll_xdl_merge` refuses inputs past
    /// `MAX_XDIFF_SIZE` (1023 MiB) regardless of content. Pinned on the length
    /// alone — allocating a gibibyte in a unit test is not an option, and the
    /// predicate is a pure comparison.
    #[test]
    fn inputs_past_gits_xdiff_size_limit_are_binary() {
        assert_eq!(
            MAX_XDIFF_SIZE, 1_072_693_248,
            "1023 MiB, as in xdiff/xdiff.h"
        );
        assert!(!merge_input_exceeds_xdiff_size(MAX_XDIFF_SIZE));
        assert!(merge_input_exceeds_xdiff_size(MAX_XDIFF_SIZE + 1));
        assert!(
            !merge_input_is_binary(b"small text\n"),
            "ordinary text stays on the line-level path"
        );
    }

    /// Binary-ness follows Git's `buffer_is_binary` — a NUL byte in the first
    /// 8000 — not UTF-8 validity. Valid UTF-8 carrying a NUL is binary…
    #[test]
    #[serial_test::serial(cwd, env)]
    fn utf8_content_containing_a_nul_is_binary_like_git() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let entry = |blobs: &mut VirtualBlobs, text: &str| {
            let blob = Blob::from_content_bytes(text.as_bytes().to_vec());
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Blob,
            }
        };
        let base_entry = entry(&mut blobs, "a\u{0}b\n");
        let base = items(&[("f", base_entry)]);
        let ours = items(&[("f", entry(&mut blobs, "a\u{0}ours\n"))]);
        let theirs = items(&[("f", entry(&mut blobs, "a\u{0}theirs\n"))]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        assert_eq!(
            folded.get(&PathBuf::from("f")),
            Some(&base_entry),
            "valid UTF-8 with a NUL byte is binary to Git, so the original is kept"
        );
    }

    /// …and content that is not valid UTF-8 but carries no NUL is TEXT, which
    /// must survive the merge byte for byte (a lossy string round-trip would
    /// rewrite those bytes as U+FFFD).
    #[test]
    #[serial_test::serial(cwd, env)]
    fn non_utf8_content_without_a_nul_merges_as_text_like_git() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let entry = |blobs: &mut VirtualBlobs, bytes: &[u8]| {
            let blob = Blob::from_content_bytes(bytes.to_vec());
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Blob,
            }
        };
        let base = items(&[("f", entry(&mut blobs, b"\xffkeep\n0\n"))]);
        let ours = items(&[("f", entry(&mut blobs, b"\xffkeep\nours\n"))]);
        let theirs = items(&[("f", entry(&mut blobs, b"\xffkeep\ntheirs\n"))]);

        let folded = fold(&base, &ours, &theirs, 1, &mut blobs);
        let merged = raw(&blobs, &folded, "f");
        assert!(
            merged.starts_with(b"\xffkeep\n"),
            "the shared non-UTF-8 line survives verbatim: {merged:?}"
        );
        assert!(
            merged.windows(9).any(|window| window == b"<<<<<<<<<"),
            "the diverging line still conflicts with depth-widened markers: {merged:?}"
        );
    }

    /// Symlinks are not content-merged: `merge-ort.c` keeps the ORIGINAL under
    /// `call_depth`, which is NOTHING when there is no original.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn symlink_conflict_inside_an_ancestor_keeps_the_original() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let link = |blobs: &mut VirtualBlobs, target: &str| {
            let blob = Blob::from_content_bytes(target.as_bytes().to_vec());
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode: TreeItemMode::Link,
            }
        };
        let base_entry = link(&mut blobs, "base");
        let ours = items(&[("l", link(&mut blobs, "ours"))]);
        let theirs = items(&[("l", link(&mut blobs, "theirs"))]);

        let folded = fold(&items(&[("l", base_entry)]), &ours, &theirs, 1, &mut blobs);
        assert_eq!(folded.get(&PathBuf::from("l")), Some(&base_entry));

        let folded = fold(&items(&[]), &ours, &theirs, 1, &mut blobs);
        assert_eq!(
            folded.get(&PathBuf::from("l")),
            None,
            "no original means the ancestor simply does not have the path"
        );
    }

    /// Two sides of DIFFERENT kinds are not a content merge at all in Git
    /// (`handle_content_merge` asserts equal `S_IFMT`); the ancestor keeps the
    /// original.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn mixed_kinds_inside_an_ancestor_keep_the_original() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut blobs = VirtualBlobs::new();
        let entry = |blobs: &mut VirtualBlobs, text: &str, mode| {
            let blob = Blob::from_content_bytes(text.as_bytes().to_vec());
            blobs.insert(blob.id, blob.data.clone());
            MergeTreeEntry {
                hash: blob.id,
                mode,
            }
        };
        let base_entry = entry(&mut blobs, "0\n", TreeItemMode::Blob);
        let ours = items(&[("p", entry(&mut blobs, "ours\n", TreeItemMode::Blob))]);
        let theirs = items(&[("p", entry(&mut blobs, "theirs", TreeItemMode::Link))]);

        let folded = fold(&items(&[("p", base_entry)]), &ours, &theirs, 1, &mut blobs);
        assert_eq!(folded.get(&PathBuf::from("p")), Some(&base_entry));
    }

    /// Git's mode rule for a conflicted content merge (`merge-ort.c`
    /// `handle_content_merge`, lines 2211-2217 at git@`3cb9185f6`).
    #[test]
    fn conflicted_ancestor_mode_follows_gits_rule() {
        let base = MergeTreeEntry {
            hash: oid(1),
            mode: TreeItemMode::Blob,
        };
        let ours_plain = MergeTreeEntry {
            hash: oid(2),
            mode: TreeItemMode::Blob,
        };
        let theirs_exec = MergeTreeEntry {
            hash: oid(3),
            mode: TreeItemMode::BlobExecutable,
        };
        // Ours kept the base's mode → take theirs.
        assert_eq!(
            virtual_merged_mode(Some(&base), &ours_plain, &theirs_exec),
            TreeItemMode::BlobExecutable
        );
        // Both sides changed the mode the same way → take theirs (== ours).
        assert_eq!(
            virtual_merged_mode(Some(&base), &theirs_exec, &theirs_exec),
            TreeItemMode::BlobExecutable
        );
        // Both changed it, differently → keep ours.
        let ours_exec = MergeTreeEntry {
            hash: oid(4),
            mode: TreeItemMode::BlobExecutable,
        };
        let theirs_link = MergeTreeEntry {
            hash: oid(5),
            mode: TreeItemMode::Tree,
        };
        assert_eq!(
            virtual_merged_mode(Some(&base), &ours_exec, &theirs_link),
            TreeItemMode::BlobExecutable
        );
    }

    /// G7: a virtual ancestor is never written into `merge-state.json`, so it
    /// never becomes a GC root (ADR-MG-04). A single real base still is.
    #[test]
    fn only_a_single_real_base_is_recorded_in_the_merge_state() {
        let signature = |signature_type| Signature {
            signature_type,
            name: "Libra".to_string(),
            email: "test@libra.invalid".to_string(),
            timestamp: 0,
            timezone: "+0000".to_string(),
        };
        let commit = |byte: u8| {
            Commit::new(
                signature(SignatureType::Author),
                signature(SignatureType::Committer),
                oid(byte),
                Vec::new(),
                "base",
            )
        };
        let one = commit(1);
        let two = commit(2);

        assert_eq!(recorded_merge_base(&[]), None, "unrelated histories");
        assert_eq!(
            recorded_merge_base(std::slice::from_ref(&one)),
            Some(one.id)
        );
        assert_eq!(
            recorded_merge_base(&[one, two]),
            None,
            "a criss-cross merge's base is virtual and must not be rooted"
        );
    }
}

/// MG-11: comparison-only whitespace normalization and original-byte
/// backfill. These tests pin the shared diff predicate rather than a second
/// merge-specific whitespace implementation.
#[cfg(test)]
mod whitespace {
    use std::path::Path;

    use super::*;

    #[test]
    fn merge_normalizers_use_the_diff_engine() {
        let input = b"a  b \r\n";
        for mode in [
            MergeWhitespace::SpaceChange,
            MergeWhitespace::AllSpace,
            MergeWhitespace::SpaceAtEol,
            MergeWhitespace::CrAtEol,
        ] {
            let normalized = normalize_merge_input(input, Some(mode), false);
            let expected = mode.normalizer()("a  b ");
            assert_eq!(
                normalized.lines[0].key,
                expected.as_bytes(),
                "merge and diff must classify the same logical line under {mode:?}"
            );
            assert_eq!(
                normalized.lines[0].original_body, b"a  b ",
                "comparison normalization must not discard emitted bytes"
            );
        }
    }

    #[test]
    fn whitespace_normalization_keeps_invalid_utf8_distinct() {
        let left = normalize_merge_input(b"\x80  value\n", Some(MergeWhitespace::AllSpace), false);
        let right = normalize_merge_input(b"\x81  value\n", Some(MergeWhitespace::AllSpace), false);
        assert_ne!(
            left.canonical, right.canonical,
            "lossy decoding must not make distinct repository bytes compare equal"
        );
        assert_eq!(left.canonical, b"\x80  value\n");
        assert_eq!(right.canonical, b"\x81  value\n");
    }

    #[test]
    fn text_auto_uses_git_conversion_binary_heuristic() {
        assert!(!text_auto_is_binary(b"plain\r\ntext\n"));
        assert!(text_auto_is_binary(b"bare\rreturn"));
        assert!(text_auto_is_binary(b"nul\0byte"));
        assert!(text_auto_is_binary(b"\x01\x02\x03"));
        assert!(renormalize_text_input(
            TextRenormalization::Auto,
            b"plain\r\ntext\r\n"
        ));
        assert!(!renormalize_text_input(
            TextRenormalization::Auto,
            b"bare\rreturn"
        ));
    }

    #[test]
    fn normalized_clean_merge_backfills_text_and_ours_eol() {
        let outcome = merge_bytes_with_input_normalization(
            BuiltinMergeDriver::Text,
            Path::new("shared.txt"),
            b"top\nvalue = base\nbottom\n",
            b"top\r\nvalue   =   base\r\nbottom\r\n",
            b"top\nvalue = theirs\nbottom\n",
            MergeContentOptions {
                favor: None,
                conflict_style: ConflictStyle::Merge,
                extra_marker_size: 0,
                normalization: MergeInputNormalization {
                    whitespace: Some(MergeWhitespace::SpaceChange),
                    renormalize: false,
                },
            },
        )
        .expect("normalized merge");
        assert_eq!(
            outcome,
            BuiltinMergeOutcome::Clean(b"top\r\nvalue = theirs\r\nbottom\r\n".to_vec())
        );
    }

    #[test]
    fn normalized_conflict_backfills_both_sides_and_ours_eol() {
        let outcome = merge_bytes_with_input_normalization(
            BuiltinMergeDriver::Text,
            Path::new("shared.txt"),
            b"top\nvalue = base\nbottom\n",
            b"top\r\nvalue   = ours\r\nbottom\r\n",
            b"top\nvalue = theirs\nbottom\n",
            MergeContentOptions {
                favor: None,
                conflict_style: ConflictStyle::Merge,
                extra_marker_size: 0,
                normalization: MergeInputNormalization {
                    whitespace: Some(MergeWhitespace::SpaceChange),
                    renormalize: false,
                },
            },
        )
        .expect("normalized conflict");
        let BuiltinMergeOutcome::Conflict(bytes) = outcome else {
            panic!("INVARIANT: two substantive postimages must remain conflicted")
        };
        assert_eq!(
            bytes,
            b"top\r\n<<<<<<< ours\r\nvalue   = ours\r\n=======\r\nvalue = theirs\r\n>>>>>>> theirs\r\nbottom\r\n"
        );
    }

    #[test]
    fn normalized_merge_preserves_an_unterminated_last_line() {
        let outcome = merge_bytes_with_input_normalization(
            BuiltinMergeDriver::Text,
            Path::new("shared.txt"),
            b"base",
            b"base   ",
            b"theirs",
            MergeContentOptions {
                favor: None,
                conflict_style: ConflictStyle::Merge,
                extra_marker_size: 0,
                normalization: MergeInputNormalization {
                    whitespace: Some(MergeWhitespace::SpaceAtEol),
                    renormalize: false,
                },
            },
        )
        .expect("unterminated normalized merge");
        assert_eq!(outcome, BuiltinMergeOutcome::Clean(b"theirs".to_vec()));
    }

    #[test]
    fn repeated_strategy_options_keep_independent_axes() {
        let parsed = parse_merge_strategy_options(&[
            MergeStrategyOption::IgnoreSpaceAtEol,
            MergeStrategyOption::Theirs,
            MergeStrategyOption::Renormalize,
            MergeStrategyOption::Ours,
            MergeStrategyOption::IgnoreAllSpace,
            MergeStrategyOption::NoRenormalize,
        ]);
        assert_eq!(parsed.favor, Some(MergeFavor::Ours));
        assert_eq!(parsed.whitespace, Some(MergeWhitespace::AllSpace));
        assert_eq!(parsed.renormalize, Some(false));
    }
}

/// MG-03: the incremental (directory-pruning) tree merge.
///
/// Every test runs against an in-memory [`TreeSource`] that COUNTS reads, so the
/// pruning guarantees are measured rather than assumed, and against the
/// flattening path on the same trees, so the two paths are proven to decide the
/// same thing.
#[cfg(test)]
mod tree {
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
    };

    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            ObjectTrait,
            tree::{Tree, TreeItem, TreeItemMode},
        },
    };

    use super::{
        GitlinkEntries, IncrementalMergeResult, MergeTreeEntry, PullMergeError, TreeMergeContext,
        TreeSource, VirtualBlobs, incremental_merge_trees, incremental_tree_walk_enabled_for,
        merge_tree_items, split_gitlink_entries,
    };

    /// An in-memory object graph of trees that counts OBJECT-STORE reads the
    /// way the production `ObjectStoreTrees` incurs them: the first read of an
    /// id is a read, later ones come from the per-merge cache. (The gate walk
    /// and the merge walk open the same directories; counting cache hits would
    /// measure the fixture, not the store.)
    #[derive(Default)]
    struct CountingTrees {
        trees: HashMap<ObjectHash, Tree>,
        reads: usize,
        read_ids: Vec<ObjectHash>,
        seen: HashSet<ObjectHash>,
    }

    impl TreeSource for CountingTrees {
        fn tree(&mut self, id: &ObjectHash) -> Result<Tree, PullMergeError> {
            if self.seen.insert(*id) {
                self.reads += 1;
                self.read_ids.push(*id);
            }
            self.trees
                .get(id)
                .cloned()
                .ok_or_else(|| PullMergeError::TreeLoad {
                    tree_id: id.to_string(),
                    detail: "not in the synthetic graph".to_string(),
                })
        }
    }

    /// A directory described as nested leaves; `Dir` builds the tree objects
    /// bottom-up into a [`CountingTrees`] and returns the root id.
    #[derive(Clone)]
    enum Node {
        Blob(u8),
        /// A blob with an arbitrary id (content never loaded).
        Id(ObjectHash),
        Exec(u8),
        Link(u8),
        Gitlink(u8),
        Dir(Vec<(String, Node)>),
    }

    fn blob_id(byte: u8) -> ObjectHash {
        ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[byte; 20])
    }

    fn build(graph: &mut CountingTrees, node: &Node) -> (ObjectHash, TreeItemMode) {
        match node {
            Node::Blob(byte) => (blob_id(*byte), TreeItemMode::Blob),
            Node::Id(id) => (*id, TreeItemMode::Blob),
            Node::Exec(byte) => (blob_id(*byte), TreeItemMode::BlobExecutable),
            Node::Link(byte) => (blob_id(*byte), TreeItemMode::Link),
            Node::Gitlink(byte) => (blob_id(*byte), TreeItemMode::Commit),
            Node::Dir(children) => {
                let items: Vec<TreeItem> = children
                    .iter()
                    .map(|(name, child)| {
                        let (id, mode) = build(graph, child);
                        TreeItem::new(mode, id, name.clone())
                    })
                    .collect();
                let tree = if items.is_empty() {
                    let id = ObjectHash::from_type_and_data(
                        git_internal::internal::object::types::ObjectType::Tree,
                        &[],
                    );
                    Tree::from_bytes(&[], id).expect("empty tree")
                } else {
                    Tree::from_tree_items(items).expect("tree")
                };
                let id = tree.id;
                graph.trees.entry(id).or_insert(tree);
                (id, TreeItemMode::Tree)
            }
        }
    }

    fn dir(children: &[(&str, Node)]) -> Node {
        Node::Dir(
            children
                .iter()
                .map(|(name, node)| (name.to_string(), node.clone()))
                .collect(),
        )
    }

    /// The flattening path on the same synthetic graph: every leaf of every
    /// side, through `merge_tree_items`.
    fn leaves(
        graph: &mut CountingTrees,
        root: ObjectHash,
    ) -> Vec<(PathBuf, ObjectHash, TreeItemMode)> {
        let mut out = Vec::new();
        let mut stack = vec![(PathBuf::new(), root)];
        while let Some((prefix, id)) = stack.pop() {
            let tree = graph.tree(&id).expect("tree");
            for item in &tree.tree_items {
                let path = prefix.join(&item.name);
                if item.mode == TreeItemMode::Tree {
                    // Like `flat_items_with_empty_dirs`: an empty subtree is
                    // kept as a directory marker for the D/F decision.
                    if graph.tree(&item.id).expect("tree").tree_items.is_empty() {
                        out.push((path, item.id, TreeItemMode::Tree));
                    } else {
                        stack.push((path, item.id));
                    }
                } else {
                    out.push((path, item.id, item.mode));
                }
            }
        }
        out
    }

    /// In-memory content for every fake blob id the fixtures use, so both paths
    /// run their line-level content merges without an object store.
    fn fixture_blobs() -> VirtualBlobs {
        (1..=255u8)
            .map(|byte| (blob_id(byte), format!("content {byte}\n").into_bytes()))
            .collect()
    }

    /// What the flattening path produced: merged leaves, sorted conflict paths,
    /// pass-through gitlinks.
    type FlatOutcome = (
        HashMap<PathBuf, MergeTreeEntry>,
        Vec<PathBuf>,
        GitlinkEntries,
    );

    fn flat_merge(
        graph: &mut CountingTrees,
        base: Option<ObjectHash>,
        ours: ObjectHash,
        theirs: ObjectHash,
    ) -> Result<FlatOutcome, PullMergeError> {
        // Content resolution consults the ambient worktree's attributes. Share
        // the process-wide CWD lock with ChangeDirGuard-based tests so that
        // lookup cannot race a temporary worktree being removed.
        let _cwd_lock = crate::utils::test::cwd_lock_guard();
        let (base_items, base_gl) = match base {
            Some(id) => split_gitlink_entries(leaves(graph, id)),
            None => (HashMap::new(), GitlinkEntries::new()),
        };
        let (our_items, our_gl) = split_gitlink_entries(leaves(graph, ours));
        let (their_items, their_gl) = split_gitlink_entries(leaves(graph, theirs));
        let passthrough =
            super::ensure_gitlinks_not_arbitrated("merge", &base_gl, &our_gl, &their_gl)
                .map_err(PullMergeError::GitlinkUnsupported)?;
        let mut blobs = fixture_blobs();
        let result = merge_tree_items(
            &base_items,
            &our_items,
            &their_items,
            &mut TreeMergeContext::top_level(false, None, None, &mut blobs),
        )?;
        let mut conflicts: Vec<PathBuf> = result.conflicts.into_iter().map(|(p, _)| p).collect();
        conflicts.sort();
        Ok((result.merged_items, conflicts, passthrough))
    }

    fn incremental(
        graph: &mut CountingTrees,
        base: Option<ObjectHash>,
        ours: ObjectHash,
        theirs: ObjectHash,
    ) -> Result<(IncrementalMergeResult, GitlinkEntries), PullMergeError> {
        // See flat_merge: the synthetic tree still uses the real attribute
        // resolver for content drivers.
        let _cwd_lock = crate::utils::test::cwd_lock_guard();
        let mut blobs = fixture_blobs();
        let (mut out, passthrough) = incremental_merge_trees(
            graph,
            base,
            ours,
            theirs,
            &mut TreeMergeContext::top_level(false, None, None, &mut blobs),
            false,
        )?;
        // Production settles the collisions after the rename fix-up; this
        // helper detects no renames, so it settles them right away.
        let candidates = std::mem::take(&mut out.df_candidates);
        let mut files_changed = out.changed_paths;
        super::settle_incremental_df_conflicts(
            graph,
            &mut out.merged,
            &mut out.conflicts,
            candidates,
            &mut files_changed,
        )?;
        out.changed_paths = files_changed;
        Ok((out, passthrough))
    }

    /// The same walk with MG-05 candidate collection ON, so a test can measure
    /// what rename detection costs on top of MG-03's pruned reads.
    fn incremental_collecting_renames(
        graph: &mut CountingTrees,
        base: Option<ObjectHash>,
        ours: ObjectHash,
        theirs: ObjectHash,
    ) -> Result<IncrementalMergeResult, PullMergeError> {
        // See flat_merge: the synthetic tree still uses the real attribute
        // resolver for content drivers.
        let _cwd_lock = crate::utils::test::cwd_lock_guard();
        let mut blobs = fixture_blobs();
        let (out, _) = incremental_merge_trees(
            graph,
            base,
            ours,
            theirs,
            &mut TreeMergeContext::top_level(false, None, None, &mut blobs),
            true,
        )?;
        Ok(out)
    }

    /// Expand adopted subtrees so the two paths' results can be compared leaf
    /// for leaf.
    fn expanded(
        graph: &mut CountingTrees,
        mut merged: HashMap<PathBuf, MergeTreeEntry>,
    ) -> HashMap<PathBuf, MergeTreeEntry> {
        super::expand_adopted_subtrees(graph, &mut merged).expect("expand");
        merged
    }

    /// MG-04, verified against real `git merge` (git@3cb9185f6) on crafted
    /// trees: an empty-only subtree is "in the way" of the file at the same
    /// path only when the merge base had NOTHING there — Git defers such a new
    /// directory and adopts its tree verbatim. With the base holding a file at
    /// that path, Git traverses the directory, finds no file and leaves the
    /// file where it is (plain modify/delete). Both walks must agree.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn an_empty_subtree_is_in_the_way_only_when_the_base_had_nothing_there() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let dir_side = dir(&[
            ("keep.txt", Node::Blob(1)),
            ("foo", dir(&[("bar", dir(&[]))])),
        ]);
        let theirs = build(&mut graph, &dir_side).0;

        // (1) base has NOTHING at `foo`; ours adds the file → relocation.
        let base = build(&mut graph, &dir(&[("keep.txt", Node::Blob(1))])).0;
        let ours = build(
            &mut graph,
            &dir(&[("keep.txt", Node::Blob(1)), ("foo", Node::Blob(2))]),
        )
        .0;
        let (flat_merged, flat_conflicts, _) =
            flat_merge(&mut graph, Some(base), ours, theirs).expect("flat");
        let (inc, _) = incremental(&mut graph, Some(base), ours, theirs).expect("incremental");
        assert_eq!(flat_conflicts, vec![PathBuf::from("foo")]);
        let mut inc_conflicts: Vec<PathBuf> =
            inc.conflicts.iter().map(|(p, _)| p.clone()).collect();
        inc_conflicts.sort();
        assert_eq!(inc_conflicts, vec![PathBuf::from("foo")]);
        assert!(matches!(
            inc.conflicts[0].1,
            super::ConflictKind::FileDirectory {
                file_side: super::MergeSide::Ours,
                base_file: None,
                modify_delete: false,
                ..
            }
        ));
        assert!(!flat_merged.contains_key(Path::new("foo")));
        assert!(!expanded(&mut graph, inc.merged).contains_key(Path::new("foo")));

        // (2) base HAS a file at `foo` and ours edits it → no relocation, the
        // ordinary modify/delete conflict stays at `foo`.
        let base = build(
            &mut graph,
            &dir(&[("keep.txt", Node::Blob(1)), ("foo", Node::Blob(3))]),
        )
        .0;
        let (flat_merged, flat_conflicts, _) =
            flat_merge(&mut graph, Some(base), ours, theirs).expect("flat");
        let (inc, _) = incremental(&mut graph, Some(base), ours, theirs).expect("incremental");
        assert_eq!(flat_conflicts, vec![PathBuf::from("foo")]);
        assert!(matches!(
            inc.conflicts[0].1,
            super::ConflictKind::OursModifiedTheirsDeleted { .. }
        ));
        assert!(!flat_merged.contains_key(Path::new("foo")));
        assert!(!expanded(&mut graph, inc.merged).contains_key(Path::new("foo")));

        // (3) an empty directory at the file's OWN path is not beneath it:
        // clean, the file survives on both walks.
        let base = build(&mut graph, &dir(&[("keep.txt", Node::Blob(1))])).0;
        let theirs_empty = build(
            &mut graph,
            &dir(&[("keep.txt", Node::Blob(1)), ("foo", dir(&[]))]),
        )
        .0;
        let (flat_merged, flat_conflicts, _) =
            flat_merge(&mut graph, Some(base), ours, theirs_empty).expect("flat");
        let (inc, _) =
            incremental(&mut graph, Some(base), ours, theirs_empty).expect("incremental");
        assert!(flat_conflicts.is_empty() && inc.conflicts.is_empty());
        assert!(flat_merged.contains_key(Path::new("foo")));
        assert!(expanded(&mut graph, inc.merged).contains_key(Path::new("foo")));
    }

    /// A deep subtree shared by base, ours and theirs, plus one file each side
    /// touches somewhere else.
    fn deep(byte: u8) -> Node {
        dir(&[(
            "level1",
            dir(&[(
                "level2",
                dir(&[("level3", dir(&[("leaf.txt", Node::Blob(byte))]))]),
            )]),
        )])
    }

    /// G1 + G2: a subtree that equals the base on one side is adopted from the
    /// other side WITHOUT opening it — no tree object inside it is read, hence
    /// no blob inside it can be. Here `shared/` is identical on all three sides
    /// and `moved/` equals the base on ours while theirs rewrote a leaf deep
    /// inside: the walk must open neither `shared/` nor ours' `moved/`.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn pruned_subtrees_are_not_read() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let shared = deep(1);
        let (base, _) = build(
            &mut graph,
            &dir(&[
                ("shared", shared.clone()),
                ("moved", deep(2)),
                ("top.txt", Node::Blob(3)),
            ]),
        );
        let (ours, _) = build(
            &mut graph,
            &dir(&[
                ("shared", shared.clone()),
                ("moved", deep(2)),
                ("top.txt", Node::Blob(4)),
            ]),
        );
        let (theirs, _) = build(
            &mut graph,
            &dir(&[
                ("shared", shared),
                ("moved", deep(5)),
                ("top.txt", Node::Blob(3)),
            ]),
        );
        let shared_trees: HashSet<ObjectHash> = {
            let mut g = CountingTrees::default();
            build(&mut g, &deep(1));
            g.trees.keys().copied().collect()
        };
        let ours_moved_trees: HashSet<ObjectHash> = {
            let mut g = CountingTrees::default();
            build(&mut g, &deep(2));
            g.trees.keys().copied().collect()
        };

        graph.reads = 0;
        graph.read_ids.clear();
        graph.seen.clear();
        let (result, _) = incremental(&mut graph, Some(base), ours, theirs).expect("merge");

        assert!(
            !graph.read_ids.iter().any(|id| shared_trees.contains(id)),
            "a subtree all three sides agree on is never opened: {:?}",
            graph.read_ids
        );
        // The adopted subtree costs the gate (and the pruned files_changed diff,
        // which hits the cache) one read per side per differing level — `moved/
        // level1/level2/level3` differs at every level here, so four levels on
        // two distinct sides — and never the shared `shared/` subtree.
        assert_eq!(
            result.merged.get(Path::new("top.txt")),
            Some(&MergeTreeEntry {
                hash: blob_id(4),
                mode: TreeItemMode::Blob
            }),
            "ours changed top.txt, theirs did not"
        );
        assert_eq!(
            result.changed_paths, 1,
            "exactly moved/…/leaf.txt changed relative to ours"
        );
        // Three roots + moved on both differing sides down four levels = 3 + 8.
        assert!(
            graph.reads <= 3 + 8,
            "reads are confined to the roots and the differing path: {} reads of {:?}",
            graph.reads,
            graph.read_ids
        );
        assert!(
            graph
                .read_ids
                .iter()
                .filter(|id| ours_moved_trees.contains(id))
                .count()
                <= 4,
            "ours' copy of moved/ is opened at most once per differing level (the pruned diff), \
             never re-read: {:?}",
            graph.read_ids
        );
    }

    /// When theirs equals the base and ours changed a deep leaf, ours' subtree is
    /// the result — adopted verbatim, so the MERGE walk opens nothing under
    /// `moved/` (there is nothing to count: the result IS ours). What does open
    /// it is the ADR-MG-01 gate, which must look along the changed chain on both
    /// sides for a pointer ours could have added or moved: one read per
    /// differing level per distinct tree, never more (the walk hits the cache).
    /// No blob is read anywhere.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn a_subtree_only_we_changed_is_adopted_with_only_the_gates_reads() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let (base, _) = build(
            &mut graph,
            &dir(&[("moved", deep(2)), ("top.txt", Node::Blob(3))]),
        );
        let (ours, _) = build(
            &mut graph,
            &dir(&[("moved", deep(5)), ("top.txt", Node::Blob(3))]),
        );
        let (theirs, _) = build(
            &mut graph,
            &dir(&[("moved", deep(2)), ("top.txt", Node::Blob(9))]),
        );
        graph.reads = 0;
        graph.read_ids.clear();
        graph.seen.clear();
        let (result, _) = incremental(&mut graph, Some(base), ours, theirs).expect("merge");
        // Roots: 3 distinct. `moved/` chain: base's copy (== theirs') and ours'
        // copy, four levels each, opened once by the gate = 8.
        assert_eq!(
            graph.reads,
            3 + 8,
            "roots plus one read per side per differing level, nothing else: {:?}",
            graph.read_ids
        );
        assert!(
            matches!(result.merged.get(Path::new("moved")), Some(entry) if entry.mode == TreeItemMode::Tree),
            "moved/ is adopted as a whole subtree"
        );
        assert_eq!(
            result.changed_paths, 1,
            "top.txt is the only path that differs from ours"
        );
    }

    /// G3: the two paths decide every leaf identically — merged entries and the
    /// conflict set — across the shapes that matter: unchanged, one-sided,
    /// same-change, add/add, modify/delete, mode-only, symlink, and a
    /// directory replaced by a file.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn incremental_and_flattening_paths_agree() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let (base, _) = build(
            &mut graph,
            &dir(&[
                ("same", deep(1)),
                (
                    "ours_only",
                    dir(&[("a.txt", Node::Blob(2)), ("b.txt", Node::Blob(3))]),
                ),
                ("theirs_only", dir(&[("c.txt", Node::Blob(4))])),
                ("both_same", dir(&[("d.txt", Node::Blob(5))])),
                ("conflict.txt", Node::Blob(6)),
                ("mode.txt", Node::Blob(7)),
                ("link", Node::Link(8)),
                ("gone_dir", dir(&[("x.txt", Node::Blob(9))])),
                ("del_mod.txt", Node::Blob(10)),
            ]),
        );
        let (ours, _) = build(
            &mut graph,
            &dir(&[
                ("same", deep(1)),
                (
                    "ours_only",
                    dir(&[("a.txt", Node::Blob(20)), ("b.txt", Node::Blob(3))]),
                ),
                ("theirs_only", dir(&[("c.txt", Node::Blob(4))])),
                ("both_same", dir(&[("d.txt", Node::Blob(50))])),
                ("conflict.txt", Node::Blob(60)),
                ("mode.txt", Node::Exec(7)),
                ("link", Node::Link(80)),
                ("gone_dir", Node::Blob(90)),
                ("added.txt", Node::Blob(11)),
            ]),
        );
        let (theirs, _) = build(
            &mut graph,
            &dir(&[
                ("same", deep(1)),
                (
                    "ours_only",
                    dir(&[("a.txt", Node::Blob(2)), ("b.txt", Node::Blob(3))]),
                ),
                (
                    "theirs_only",
                    dir(&[("c.txt", Node::Blob(40)), ("new.txt", Node::Blob(41))]),
                ),
                ("both_same", dir(&[("d.txt", Node::Blob(50))])),
                ("conflict.txt", Node::Blob(61)),
                ("mode.txt", Node::Blob(7)),
                ("link", Node::Link(8)),
                ("gone_dir", dir(&[("x.txt", Node::Blob(9))])),
                ("del_mod.txt", Node::Blob(100)),
                ("added.txt", Node::Blob(12)),
                // An EMPTY directory inside a subtree theirs added: the flattening
                // path has no leaf to emit for it; the incremental path adopts the
                // subtree verbatim (empty tree and all). Leaves agree; the written
                // tree ids may not — Git's own "adopt as-is" semantics, documented
                // as the one known difference (G3 is leaf-level).
                (
                    "theirs_added",
                    dir(&[("empty", dir(&[])), ("z.txt", Node::Blob(13))]),
                ),
            ]),
        );

        let (flat_merged, flat_conflicts, _) =
            flat_merge(&mut graph, Some(base), ours, theirs).expect("flat");
        let (walk, _) = incremental(&mut graph, Some(base), ours, theirs).expect("incremental");
        let mut walk_conflicts: Vec<PathBuf> =
            walk.conflicts.iter().map(|(p, _)| p.clone()).collect();
        walk_conflicts.sort();
        assert_eq!(walk_conflicts, flat_conflicts, "same conflict set");
        let walk_merged = expanded(&mut graph, walk.merged);
        assert_eq!(walk_merged, flat_merged, "same resolution for every leaf");
        assert_eq!(
            walk.changed_paths,
            super::count_item_map_changes(
                &split_gitlink_entries(leaves(&mut graph, ours)).0,
                &flat_merged
            ),
            "same files_changed"
        );
        assert!(flat_conflicts.contains(&PathBuf::from("conflict.txt")));
        assert!(flat_conflicts.contains(&PathBuf::from("del_mod.txt")));
    }

    /// No base (unrelated histories): the empty virtual base gives the same
    /// answers on both paths, including the add/add conflict.
    #[test]
    #[serial_test::serial(cwd, env)]
    fn incremental_and_flattening_paths_agree_without_a_base() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let (ours, _) = build(
            &mut graph,
            &dir(&[
                ("a.txt", Node::Blob(1)),
                ("both.txt", Node::Blob(2)),
                ("d", deep(3)),
            ]),
        );
        let (theirs, _) = build(
            &mut graph,
            &dir(&[
                ("b.txt", Node::Blob(4)),
                ("both.txt", Node::Blob(5)),
                ("d", deep(3)),
            ]),
        );
        let (flat_merged, flat_conflicts, _) =
            flat_merge(&mut graph, None, ours, theirs).expect("flat");
        let (walk, _) = incremental(&mut graph, None, ours, theirs).expect("incremental");
        let mut walk_conflicts: Vec<PathBuf> =
            walk.conflicts.iter().map(|(p, _)| p.clone()).collect();
        walk_conflicts.sort();
        assert_eq!(walk_conflicts, flat_conflicts);
        assert_eq!(expanded(&mut graph, walk.merged), flat_merged);
        assert_eq!(flat_conflicts, vec![PathBuf::from("both.txt")]);
    }

    /// The unopened-tree invariant `incremental_merge_trees` relies on instead
    /// of a validation pass: every `Tree` entry the result carries by id that
    /// the walk never opened is a tree `ours` already references. Checked on
    /// the shape with the most unopened trees — a large shared subtree, an
    /// adopted-from-theirs subtree with unchanged nested parts, and a
    /// theirs-added subtree (which the gate enumerates in full).
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn unopened_trees_are_heads_own() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let mut graph = CountingTrees::default();
        let shared = deep(1);
        let nested_unchanged = deep(7);
        let (base, _) = build(
            &mut graph,
            &dir(&[
                ("shared", shared.clone()),
                (
                    "moved",
                    dir(&[("keep", nested_unchanged.clone()), ("x.txt", Node::Blob(2))]),
                ),
            ]),
        );
        let ours = base;
        let (theirs, _) = build(
            &mut graph,
            &dir(&[
                ("shared", shared),
                (
                    "moved",
                    dir(&[("keep", nested_unchanged), ("x.txt", Node::Blob(3))]),
                ),
                ("added", deep(9)),
            ]),
        );
        let ours_trees: HashSet<ObjectHash> = {
            let mut g = CountingTrees::default();
            let (root, _) = build(
                &mut g,
                &dir(&[
                    ("shared", deep(1)),
                    ("moved", dir(&[("keep", deep(7)), ("x.txt", Node::Blob(2))])),
                ]),
            );
            assert_eq!(root, ours);
            g.trees.keys().copied().collect()
        };
        graph.reads = 0;
        graph.read_ids.clear();
        graph.seen.clear();
        let (walk, _) = incremental(&mut graph, Some(base), ours, theirs).expect("merge");
        let opened: HashSet<ObjectHash> = graph.read_ids.iter().copied().collect();
        // Every subtree carried by id: expand ITS tree closure from the fixture
        // graph and check each tree the walk did not open is one of ours'.
        let mut stack: Vec<ObjectHash> = walk
            .merged
            .values()
            .filter(|e| e.mode == TreeItemMode::Tree)
            .map(|e| e.hash)
            .collect();
        assert!(!stack.is_empty(), "the fixture carries subtrees by id");
        let mut unopened = 0;
        while let Some(id) = stack.pop() {
            if !opened.contains(&id) {
                unopened += 1;
                assert!(
                    ours_trees.contains(&id),
                    "an unopened carried tree must already be referenced by ours: {id}"
                );
            }
            let tree = graph.trees.get(&id).expect("fixture tree");
            stack.extend(
                tree.tree_items
                    .iter()
                    .filter(|i| i.mode == TreeItemMode::Tree)
                    .map(|i| i.id),
            );
        }
        assert!(
            unopened > 0,
            "the shape really leaves trees unopened (shared/, moved/keep/)"
        );
        assert_eq!(
            walk.changed_paths,
            1 + 1,
            "moved/x.txt and added/…/leaf.txt"
        );
    }

    /// G4: the flattening path is selectable only by the exact test-sentinel pair.
    #[test]
    #[serial_test::serial(env)]
    fn flat_walk_switch_requires_the_test_sentinel() {
        use std::ffi::OsStr;
        assert!(incremental_tree_walk_enabled_for(None, None));
        assert!(
            incremental_tree_walk_enabled_for(None, Some(OsStr::new("flat"))),
            "no sentinel: production walk"
        );
        assert!(incremental_tree_walk_enabled_for(
            Some(OsStr::new("1")),
            Some(OsStr::new("tree"))
        ));
        assert!(!incremental_tree_walk_enabled_for(
            Some(OsStr::new("1")),
            Some(OsStr::new("flat"))
        ));
    }

    /// G9 + G10 on the pruning path: a gitlink hidden inside an adopted subtree
    /// that theirs CHANGED is arbitration and fails closed even though the walk
    /// never visited it; one inside a subtree all three sides share passes
    /// through untouched, unvisited.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn gitlinks_inside_pruned_subtrees_follow_adr_mg_01() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        // Pass-through: identical everywhere, buried, never opened.
        let mut graph = CountingTrees::default();
        let sub = dir(&[("vendor", dir(&[("lib", Node::Gitlink(1))]))]);
        let (base, _) = build(
            &mut graph,
            &dir(&[("deps", sub.clone()), ("f.txt", Node::Blob(2))]),
        );
        let (ours, _) = build(
            &mut graph,
            &dir(&[("deps", sub.clone()), ("f.txt", Node::Blob(3))]),
        );
        let (theirs, _) = build(&mut graph, &dir(&[("deps", sub), ("f.txt", Node::Blob(2))]));
        graph.reads = 0;
        let (walk, passthrough) = incremental(&mut graph, Some(base), ours, theirs).expect("merge");
        assert_eq!(
            graph.reads, 2,
            "only the two distinct root trees are opened (base and theirs are the same \
             tree), never deps/: {:?}",
            graph.read_ids
        );
        assert!(
            passthrough.is_empty(),
            "nothing visited, nothing to pass through explicitly"
        );
        assert!(
            matches!(walk.merged.get(Path::new("deps")), Some(e) if e.mode == TreeItemMode::Tree)
        );

        // Arbitrated but hidden: ours == base under deps/, theirs moved the pointer.
        let mut graph = CountingTrees::default();
        let (base, _) = build(
            &mut graph,
            &dir(&[
                (
                    "deps",
                    dir(&[("vendor", dir(&[("lib", Node::Gitlink(1))]))]),
                ),
                ("f.txt", Node::Blob(2)),
            ]),
        );
        let (ours, _) = build(
            &mut graph,
            &dir(&[
                (
                    "deps",
                    dir(&[("vendor", dir(&[("lib", Node::Gitlink(1))]))]),
                ),
                ("f.txt", Node::Blob(2)),
            ]),
        );
        let (theirs, _) = build(
            &mut graph,
            &dir(&[
                (
                    "deps",
                    dir(&[("vendor", dir(&[("lib", Node::Gitlink(9))]))]),
                ),
                ("f.txt", Node::Blob(2)),
            ]),
        );
        let refused =
            incremental(&mut graph, Some(base), ours, theirs).expect_err("hidden arbitration");
        assert!(
            matches!(&refused, PullMergeError::GitlinkUnsupported(g) if g.path.as_path() == Path::new("deps/vendor/lib")),
            "{refused}"
        );

        // Visited arbitration (theirs added a gitlink next to a changed file) is
        // still refused, exactly as on the flattening path.
        let mut graph = CountingTrees::default();
        let (base, _) = build(&mut graph, &dir(&[("f.txt", Node::Blob(2))]));
        let (ours, _) = build(&mut graph, &dir(&[("f.txt", Node::Blob(3))]));
        let (theirs, _) = build(
            &mut graph,
            &dir(&[("f.txt", Node::Blob(2)), ("sub", Node::Gitlink(1))]),
        );
        let refused =
            incremental(&mut graph, Some(base), ours, theirs).expect_err("visited arbitration");
        assert!(
            matches!(&refused, PullMergeError::GitlinkUnsupported(g) if g.path.as_path() == Path::new("sub"))
        );
    }

    /// G5 performance budget: a synthetic tree of ~10^5 files with 1% of them
    /// changed on one side. Reads must scale with the changed paths (their
    /// depth and their directories' siblings), not with the tree.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn synthetic_large_tree_reads_scale_with_changes_not_size() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        const DIRS: usize = 100;
        const SUBDIRS: usize = 40;
        const FILES: usize = 25; // 100 × 40 × 25 = 100_000 files
        fn tree(changed: &dyn Fn(usize, usize, usize) -> bool) -> Node {
            let dirs: Vec<(String, Node)> = (0..DIRS)
                .map(|d| {
                    let subs: Vec<(String, Node)> = (0..SUBDIRS)
                        .map(|s| {
                            let files: Vec<(String, Node)> = (0..FILES)
                                .map(|f| {
                                    let mut bytes = [0u8; 20];
                                    bytes[0] = d as u8;
                                    bytes[1] = s as u8;
                                    bytes[2] = f as u8;
                                    bytes[3] = if changed(d, s, f) { 1 } else { 0 };
                                    let node = Node::Id(ObjectHash::new_for_kind(
                                        git_internal::hash::get_hash_kind(),
                                        &bytes,
                                    ));
                                    (format!("f{f}.txt"), node)
                                })
                                .collect();
                            (format!("s{s}"), Node::Dir(files))
                        })
                        .collect();
                    (format!("d{d}"), Node::Dir(subs))
                })
                .collect();
            Node::Dir(dirs)
        }
        let mut graph = CountingTrees::default();
        let (base, _) = build(&mut graph, &tree(&|_, _, _| false));
        // Ours: untouched. Theirs: 1% of files (every 100th) rewritten — they
        // fall in 1000 distinct subdirectories across all 100 directories.
        let (theirs, _) = build(
            &mut graph,
            &tree(&|d, s, f| (d * SUBDIRS * FILES + s * FILES + f).is_multiple_of(100)),
        );
        let total_trees = graph.trees.len();
        assert!(
            total_trees > 4_000,
            "the fixture really is large: {total_trees} trees"
        );

        graph.reads = 0;
        graph.seen.clear();
        let (walk, _) = incremental(&mut graph, Some(base), base, theirs).expect("merge");
        let changed_files = DIRS * SUBDIRS * FILES / 100;
        assert_eq!(walk.changed_paths, changed_files);
        // Every changed subdirectory is opened on both sides (the pruned diff
        // that counts changed files) plus its parent directory and the roots;
        // nothing else. Bound: roots + 100 changed dirs × 2 sides + 1000 changed
        // subdirs × 2 sides.
        let changed_subdirs = 1_000;
        let bound = 3 + DIRS * 2 + changed_subdirs * 2;
        assert!(
            walk.merged
                .values()
                .filter(|e| e.mode == TreeItemMode::Tree)
                .count()
                >= 1,
            "adopted subtrees exist"
        );
        assert!(
            graph.reads <= bound,
            "reads {} exceed the changed-path bound {bound} (tree has {total_trees} trees)",
            graph.reads
        );
        assert!(
            graph.reads * 2 < total_trees,
            "reads {} are not a fraction of the {total_trees} trees the flattening path opens",
            graph.reads
        );
    }

    /// MG-05's read contract, measured on the same ~10^5-file fixture (Codex
    /// R10). Rename candidates are collected inside the diffs the walk already
    /// runs, and the subtrees the walk SKIPPED are opened only when the side
    /// could hold both a rename source and a rename destination — and then only
    /// the ones that DIFFER on that side, which is the side's own diff against
    /// the base and exactly what per-side detection has to read. A subtree
    /// identical on both sides is never opened, so the pruning MG-03 bought is
    /// kept for everything a rename cannot reach.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn rename_collection_reads_only_the_subtrees_that_differ() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        const DIRS: usize = 60;
        const SUBDIRS: usize = 20;
        const FILES: usize = 20; // 60 × 20 × 20 = 24_000 files
        /// Extra top-level entries a fixture appends after the directories.
        type TopLevel = Vec<(String, Node)>;
        fn tree(extra: &dyn Fn(&mut TopLevel), touch_dir_zero: bool) -> Node {
            let mut dirs: Vec<(String, Node)> = (0..DIRS)
                .map(|d| {
                    let subs: Vec<(String, Node)> = (0..SUBDIRS)
                        .map(|s| {
                            let files: Vec<(String, Node)> = (0..FILES)
                                .map(|f| {
                                    let mut bytes = [0u8; 20];
                                    bytes[0] = d as u8;
                                    bytes[1] = s as u8;
                                    bytes[2] = f as u8;
                                    bytes[3] = u8::from(touch_dir_zero && d == 0);
                                    (
                                        format!("f{f}.txt"),
                                        Node::Id(ObjectHash::new_for_kind(
                                            git_internal::hash::get_hash_kind(),
                                            &bytes,
                                        )),
                                    )
                                })
                                .collect();
                            (format!("s{s}"), Node::Dir(files))
                        })
                        .collect();
                    (format!("d{d}"), Node::Dir(subs))
                })
                .collect();
            extra(&mut dirs);
            Node::Dir(dirs)
        }

        // Ours rewrites every file under `d0` — a subtree theirs never touches,
        // so MG-03 skips it wholesale — and additionally deletes one top-level
        // file while adding another, which is what gives ours BOTH a possible
        // rename source and a possible rename destination.
        let mut graph = CountingTrees::default();
        let (base, _) = build(
            &mut graph,
            &tree(&|dirs| dirs.push(("gone.txt".into(), Node::Blob(7))), false),
        );
        let (ours, _) = build(
            &mut graph,
            &tree(&|dirs| dirs.push(("added.txt".into(), Node::Blob(7))), true),
        );
        // Theirs changes one file in a different directory and nothing else.
        let (theirs, _) = build(
            &mut graph,
            &tree(
                &|dirs| {
                    dirs.push(("gone.txt".into(), Node::Blob(7)));
                    dirs.push(("theirs.txt".into(), Node::Blob(8)));
                },
                false,
            ),
        );
        let total_trees = graph.trees.len();
        assert!(total_trees > 1_000, "the fixture is large: {total_trees}");

        graph.reads = 0;
        graph.seen.clear();
        let walk = incremental_collecting_renames(&mut graph, Some(base), ours, theirs)
            .expect("merge with rename collection");
        let with_renames = graph.reads;
        // `d0` differs on ours, so detection opens it: its 20 subdirectories on
        // both sides, plus the roots and the top-level directory. Everything
        // else — 59 identical directories and their 1 180 subdirectories — is
        // never touched.
        let opened_by_detection = 1 + SUBDIRS * 2;
        let bound = 6 + opened_by_detection;
        assert!(
            with_renames <= bound,
            "reads {with_renames} exceed the differing-subtree bound {bound} \
             (fixture has {total_trees} trees)"
        );
        assert!(
            with_renames * 10 < total_trees,
            "reads {with_renames} are still a small fraction of {total_trees} trees"
        );
        assert!(
            !walk.rename_sources[0].is_empty() && !walk.rename_dests[0].is_empty(),
            "ours really did offer both a source and a destination"
        );

        // What detection actually COSTS is the delta against the same walk with
        // collection off — MG-03's pruned bound on the identical fixture.
        graph.reads = 0;
        graph.seen.clear();
        incremental(&mut graph, Some(base), ours, theirs).expect("merge without collection");
        let without_renames = graph.reads;
        let added_by_detection = with_renames.saturating_sub(without_renames);
        assert!(
            added_by_detection <= opened_by_detection,
            "detection added {added_by_detection} reads, more than the differing \
             subtree costs ({opened_by_detection}); MG-03 alone read {without_renames}"
        );

        // The same merge with NO rename destination on ours: nothing can pair,
        // so the deferred subtree is never opened and detection costs nothing.
        let mut graph = CountingTrees::default();
        let (base, _) = build(
            &mut graph,
            &tree(&|dirs| dirs.push(("gone.txt".into(), Node::Blob(7))), false),
        );
        let (ours, _) = build(&mut graph, &tree(&|_| {}, true));
        let (theirs, _) = build(
            &mut graph,
            &tree(
                &|dirs| {
                    dirs.push(("gone.txt".into(), Node::Blob(7)));
                    dirs.push(("theirs.txt".into(), Node::Blob(8)));
                },
                false,
            ),
        );
        graph.reads = 0;
        graph.seen.clear();
        let walk = incremental_collecting_renames(&mut graph, Some(base), ours, theirs)
            .expect("merge with no rename destination");
        let collecting = graph.reads;
        assert!(
            walk.rename_dests[0].is_empty(),
            "ours offers no rename destination"
        );
        graph.reads = 0;
        graph.seen.clear();
        incremental(&mut graph, Some(base), ours, theirs).expect("merge without collection");
        assert_eq!(
            collecting, graph.reads,
            "with no destination to pair, detection opens nothing extra"
        );
    }
}

#[cfg(test)]
mod dir_rename {
    use super::*;

    fn pair(old: &str, new: &str) -> rename_detect::RenameMatch {
        rename_detect::RenameMatch {
            old: PathBuf::from(old),
            new: PathBuf::from(new),
            exact: true,
            internal_score: 60_000,
        }
    }

    #[test]
    fn unique_highest_destination_wins_without_a_strict_majority() {
        let plan = infer_provisional_directory_renames(
            &[
                pair("old/a", "winner/a"),
                pair("old/b", "winner/b"),
                pair("old/c", "second/c"),
                pair("old/d", "third/d"),
            ],
            MergeSide::Ours,
        );
        assert_eq!(
            plan.renames,
            [DirectoryRename {
                old: PathBuf::from("old"),
                new: PathBuf::from("winner"),
                side: MergeSide::Ours,
            }]
        );
        assert!(plan.splits.is_empty());
    }

    #[test]
    fn tied_highest_destinations_are_sorted_and_not_inferred() {
        let plan = infer_provisional_directory_renames(
            &[pair("old/a", "z/a"), pair("old/b", "a/b")],
            MergeSide::Theirs,
        );
        assert!(plan.renames.is_empty());
        assert_eq!(
            plan.splits,
            [DirectoryRenameSplit {
                old: PathBuf::from("old"),
                destinations: vec![PathBuf::from("a"), PathBuf::from("z")],
                side: MergeSide::Theirs,
            }]
        );
    }

    #[test]
    fn nested_pairs_vote_for_their_parent_and_ancestor_directories() {
        let plan =
            infer_provisional_directory_renames(&[pair("old/sub/a", "new/sub/a")], MergeSide::Ours);
        assert!(plan.renames.contains(&DirectoryRename {
            old: PathBuf::from("old/sub"),
            new: PathBuf::from("new/sub"),
            side: MergeSide::Ours,
        }));
        assert!(plan.renames.contains(&DirectoryRename {
            old: PathBuf::from("old"),
            new: PathBuf::from("new"),
            side: MergeSide::Ours,
        }));
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn a_file_rename_within_one_directory_casts_no_directory_vote() {
        let plan =
            infer_provisional_directory_renames(&[pair("same/old", "same/new")], MergeSide::Ours);
        assert_eq!(plan, DirectoryRenamePlan::default());
    }
}

#[cfg(test)]
mod rename {
    //! MG-05: per-side rename detection feeding the three-way match.
    use std::collections::HashMap;

    use git_internal::internal::object::blob::Blob;

    use super::*;

    pub(super) fn file(content: &str) -> MergeTreeEntry {
        MergeTreeEntry {
            hash: Blob::from_content(content).id,
            mode: TreeItemMode::Blob,
        }
    }

    pub(super) fn items(entries: &[(&str, MergeTreeEntry)]) -> HashMap<PathBuf, MergeTreeEntry> {
        entries
            .iter()
            .map(|(path, entry)| (PathBuf::from(path), *entry))
            .collect()
    }

    /// MG-06: [`apply_renames`] now merges content for the collision and 1to2
    /// shapes, so the unit tests hand it a blob store already holding the
    /// fixtures' contents. `persist` is false, so nothing reaches the object
    /// store and every merged blob stays addressable in memory.
    pub(super) fn apply_for_test(
        base: &mut HashMap<PathBuf, MergeTreeEntry>,
        ours: &mut HashMap<PathBuf, MergeTreeEntry>,
        theirs: &mut HashMap<PathBuf, MergeTreeEntry>,
        decisions: &[RenameDecision],
        contents: &[&str],
    ) -> (Vec<(PathBuf, ConflictKind)>, Vec<RenameConflictNote>) {
        // Content resolution still consults attributes through the ambient
        // worktree. Share ChangeDirGuard's process-wide lock with command tests.
        let _cwd_lock = crate::utils::test::cwd_lock_guard();
        let mut blobs = VirtualBlobs::new();
        for content in contents {
            let blob = Blob::from_content(content);
            blobs.insert(blob.id, blob.data.clone());
        }
        let mut forced = Vec::new();
        let notes = apply_renames(
            base,
            ours,
            theirs,
            decisions,
            &mut forced,
            ConflictStyle::Merge,
            ("HEAD", "feature"),
            &mut TreeMergeContext::top_level(false, None, None, &mut blobs),
        )
        .expect("the rename pass succeeds");
        (forced, notes)
    }

    pub(super) fn pair(old: &str, new: &str) -> rename_detect::RenameMatch {
        rename_detect::RenameMatch {
            old: PathBuf::from(old),
            new: PathBuf::from(new),
            exact: true,
            internal_score: 60_000,
        }
    }

    /// Only paths one side deleted and paths it added become candidates, and
    /// gitlinks never do (ADR-MG-01 refuses arbitrating a submodule long
    /// before this).
    #[test]
    fn the_snapshot_holds_only_this_sides_deletions_and_additions() {
        let base = items(&[
            ("gone.txt", file("gone\n")),
            ("kept.txt", file("kept\n")),
            (
                "sub",
                MergeTreeEntry {
                    hash: file("x\n").hash,
                    mode: TreeItemMode::Commit,
                },
            ),
        ]);
        let side = items(&[
            ("kept.txt", file("kept\n")),
            ("added.txt", file("added\n")),
            (
                "sub",
                MergeTreeEntry {
                    hash: file("y\n").hash,
                    mode: TreeItemMode::Commit,
                },
            ),
        ]);
        let snapshot = rename_snapshot(&base, &side, false);
        let mut old: Vec<&PathBuf> = snapshot.old_map.keys().collect();
        let mut new: Vec<&PathBuf> = snapshot.new_map.keys().collect();
        old.sort();
        new.sort();
        assert_eq!(old, vec![&PathBuf::from("gone.txt")]);
        assert_eq!(new, vec![&PathBuf::from("added.txt")]);
    }

    /// The three-way match sees ONE triple at the new path: the base entry and
    /// the other side's entry are moved there, and the source disappears
    /// (Git's `process_renames`).
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn an_accepted_rename_moves_the_base_and_the_other_side_onto_the_new_path() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base_entry = file("base\n");
        let theirs_entry = file("theirs\n");
        let ours_entry = file("base\n");
        let mut base = items(&[("old.txt", base_entry)]);
        let mut ours = items(&[("new.txt", ours_entry)]);
        let mut theirs = items(&[("old.txt", theirs_entry)]);
        let decisions = decide_renames(&base, &ours, &theirs, &[pair("old.txt", "new.txt")], &[]);
        assert!(decisions[0].declined.is_none());
        apply_for_test(
            &mut base,
            &mut ours,
            &mut theirs,
            &decisions,
            &["base\n", "theirs\n"],
        );
        assert_eq!(base.get(Path::new("new.txt")), Some(&base_entry));
        assert_eq!(theirs.get(Path::new("new.txt")), Some(&theirs_entry));
        assert!(!base.contains_key(Path::new("old.txt")));
        assert!(!theirs.contains_key(Path::new("old.txt")));
    }

    /// Every shape MG-05 leaves to MG-06 is declined with a reason, and
    /// declining changes nothing about the maps.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn path_level_rename_shapes_are_classified_and_the_collision_is_settled() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base_entry = file("base\n");
        // Both sides renamed the source, to different paths and to the same.
        let base = items(&[("old.txt", base_entry)]);
        let ours = items(&[("ours.txt", base_entry)]);
        let theirs = items(&[("theirs.txt", base_entry)]);
        let decisions = decide_renames(
            &base,
            &ours,
            &theirs,
            &[pair("old.txt", "ours.txt")],
            &[pair("old.txt", "theirs.txt")],
        );
        assert!(matches!(
            decisions[0].declined,
            Some(RenameDeclined::DivergentRenames { ref theirs }) if theirs == Path::new("theirs.txt")
        ));
        let same = items(&[("new.txt", base_entry)]);
        let decisions = decide_renames(
            &base,
            &same,
            &same,
            &[pair("old.txt", "new.txt")],
            &[pair("old.txt", "new.txt")],
        );
        assert_eq!(decisions[0].declined, Some(RenameDeclined::SameDestination));
        // The other side deleted the source: rename/delete.
        let theirs = items(&[("unrelated.txt", file("u\n"))]);
        let decisions = decide_renames(&base, &ours, &theirs, &[pair("old.txt", "ours.txt")], &[]);
        assert_eq!(decisions[0].declined, Some(RenameDeclined::SourceDeleted));
        // The other side replaced the source with a different KIND of entry:
        // Git's `type_changed` branch, NOT a rename/delete (`merge-ort.c:3205`).
        let link = MergeTreeEntry {
            hash: Blob::from_content("target").id,
            mode: TreeItemMode::Link,
        };
        let theirs = items(&[("old.txt", link)]);
        let decisions = decide_renames(&base, &ours, &theirs, &[pair("old.txt", "ours.txt")], &[]);
        assert_eq!(
            decisions[0].declined,
            Some(RenameDeclined::SourceTypeChanged)
        );
        // A file at the exact destination is rename/add, and the collision
        // consumes the source. Structural occupancy is classified separately
        // because it leaves the source in place.
        let collision_theirs =
            items(&[("old.txt", base_entry), ("ours.txt", file("theirs add\n"))]);
        let decisions = decide_renames(
            &base,
            &ours,
            &collision_theirs,
            &[pair("old.txt", "ours.txt")],
            &[],
        );
        assert_eq!(
            decisions[0].declined,
            Some(RenameDeclined::DestinationCollision)
        );
        let theirs = items(&[
            ("old.txt", base_entry),
            ("ours.txt/child", file("theirs child\n")),
        ]);
        let blocked = decide_renames(&base, &ours, &theirs, &[pair("old.txt", "ours.txt")], &[]);
        assert_eq!(
            blocked[0].declined,
            Some(RenameDeclined::DestinationBlocked)
        );

        // MG-06: a collision no longer degrades to "no rename". Git merges the
        // rename itself first — base source, the renaming side's landing spot,
        // the other side's source — parks that result at the renaming side's
        // stage of the destination, and resolves the SOURCE by removal
        // (`merge-ort.c:3137-3179`), leaving the destination an add/add with no
        // base stage.
        let mut base_copy = base.clone();
        let mut ours_copy = ours.clone();
        let mut theirs_copy = collision_theirs.clone();
        let (forced, notes) = apply_for_test(
            &mut base_copy,
            &mut ours_copy,
            &mut theirs_copy,
            &decisions,
            &["base\n", "ours\n", "theirs add\n"],
        );
        assert!(
            !base_copy.contains_key(Path::new("old.txt"))
                && !ours_copy.contains_key(Path::new("old.txt"))
                && !theirs_copy.contains_key(Path::new("old.txt")),
            "the source is resolved by removal on every side"
        );
        assert!(
            !base_copy.contains_key(Path::new("ours.txt")),
            "the destination records no merge base, so it is an add/add"
        );
        assert_eq!(
            ours_copy.get(Path::new("ours.txt")).map(|entry| entry.hash),
            Some(base_entry.hash),
            "the destination holds the rename's OWN merge — base, ours' landing \
             spot and theirs' source are all the base content here, so that \
             merge is the base content"
        );
        assert_eq!(
            theirs_copy.get(Path::new("ours.txt")),
            collision_theirs.get(Path::new("ours.txt")),
            "the other side's entry stays where it is"
        );
        assert!(
            forced.is_empty(),
            "a collision needs no forced conflict: the add/add is the ordinary match's own verdict"
        );
        assert!(
            notes.is_empty(),
            "the rename's own merge is clean here, so Git prints nothing extra"
        );
    }

    /// G6: past `merge.renameLimit` the engine drops the inexact stage —
    /// exact renames still pair, and the caller is told (the merge never
    /// fails over it).
    #[test]
    fn passing_the_rename_limit_degrades_to_exact_pairs_only() {
        let mut base = HashMap::new();
        let mut side = HashMap::new();
        // One exact pair plus TWO inexact candidates per side: after the exact
        // stage each side still holds more than the limit, so the gate closes.
        base.insert(PathBuf::from("exact-old.txt"), file("exactly the same\n"));
        side.insert(PathBuf::from("exact-new.txt"), file("exactly the same\n"));
        for index in 0..2 {
            base.insert(
                PathBuf::from(format!("similar-old-{index}.txt")),
                file(&format!("aaaa\nbbbb\ncccc\ndddd{index}\n")),
            );
            side.insert(
                PathBuf::from(format!("similar-new-{index}.txt")),
                file(&format!("aaaa\nbbbb\ncccc\nchanged{index}\n")),
            );
        }
        let blobs = VirtualBlobs::new();
        let mut reader = MergeRenameReader::new();
        let limited = detect_side_renames(
            &base,
            &side,
            &MergeRenameConfig {
                rename_limit: 1,
                ..MergeRenameConfig::default()
            },
            &blobs,
            &mut reader,
        );
        assert!(
            limited.skipped_by_limit,
            "the caller can report the degradation"
        );
        // `all` alone would pass on an EMPTY list (Codex R14 P2), which is
        // exactly the regression this guards: past the limit the exact pair
        // must still be there, and be the only one.
        assert_eq!(
            limited.matches.len(),
            1,
            "exactly the exact pair survives: {:?}",
            limited.matches
        );
        assert_eq!(limited.matches[0].old, Path::new("exact-old.txt"));
        assert_eq!(limited.matches[0].new, Path::new("exact-new.txt"));
        assert!(
            limited.matches[0].exact,
            "and it survives as an EXACT pair: {:?}",
            limited.matches
        );
    }
}

#[cfg(test)]
mod df {
    //! MG-04: directory/file collisions.
    use std::collections::HashMap;

    use git_internal::internal::object::blob::Blob;

    use super::*;

    fn file(content: &str) -> MergeTreeEntry {
        MergeTreeEntry {
            hash: Blob::from_content(content).id,
            mode: TreeItemMode::Blob,
        }
    }

    fn marker(byte: u8) -> MergeTreeEntry {
        MergeTreeEntry {
            hash: ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[byte; 20]),
            mode: TreeItemMode::Tree,
        }
    }

    fn items(entries: &[(&str, MergeTreeEntry)]) -> HashMap<PathBuf, MergeTreeEntry> {
        entries
            .iter()
            .map(|(path, entry)| (PathBuf::from(path), *entry))
            .collect()
    }

    fn candidate(path: &str, base_file: Option<MergeTreeEntry>, base_present: bool) -> DfCandidate {
        DfCandidate {
            path: PathBuf::from(path),
            file_side: MergeSide::Ours,
            file: file("ours\n"),
            base_file,
            base_present,
        }
    }

    /// No subtree ever needs reading in these fixtures.
    fn no_subtrees() -> impl FnMut(&ObjectHash) -> Result<bool, PullMergeError> {
        |_| Ok(false)
    }

    fn resolve(
        merged: &mut HashMap<PathBuf, MergeTreeEntry>,
        conflicts: &mut Vec<(PathBuf, ConflictKind)>,
        candidates: Vec<DfCandidate>,
    ) -> isize {
        let mut reader = no_subtrees();
        resolve_df_conflicts(merged, conflicts, candidates, &mut reader).expect("resolve")
    }

    #[test]
    fn unique_df_path_flattens_the_branch_and_suffixes_taken_names() {
        let mut taken = HashSet::new();
        assert_eq!(
            unique_df_path(Path::new("dir/foo"), "topic/x", &taken),
            PathBuf::from("dir/foo~topic_x")
        );
        taken.insert(PathBuf::from("foo~HEAD"));
        taken.insert(PathBuf::from("foo~HEAD_0"));
        assert_eq!(
            unique_df_path(Path::new("foo"), "HEAD", &taken),
            PathBuf::from("foo~HEAD_1")
        );
    }

    /// The rule measured against real `git merge` (see
    /// [`directory_is_in_the_way`]): a file beneath the path always blocks it;
    /// an empty-only subtree blocks it only when the base had nothing there;
    /// an entry AT the path itself is not beneath it.
    #[test]
    fn a_directory_is_in_the_way_exactly_as_git_decides() {
        let mut reader = no_subtrees();
        let with_file = [
            (PathBuf::from("foo"), file("f\n")),
            (PathBuf::from("foo/bar.txt"), file("b\n")),
        ];
        let empty_only = [
            (PathBuf::from("foo"), file("f\n")),
            (PathBuf::from("foo/bar"), marker(7)),
        ];
        let at_the_path = [(PathBuf::from("foo"), file("f\n"))];
        for (entries, base_present, expected) in [
            (&with_file[..], true, true),
            (&with_file[..], false, true),
            // Base had a file (or anything) at `foo`: Git traverses the
            // directory, finds no file, and leaves the file where it is.
            (&empty_only[..], true, false),
            // Base had nothing: Git adopts the new subtree verbatim.
            (&empty_only[..], false, true),
            (&at_the_path[..], false, false),
        ] {
            assert_eq!(
                directory_is_in_the_way(Path::new("foo"), entries, base_present, &mut reader)
                    .expect("decide"),
                expected,
                "entries {entries:?}, base_present {base_present}"
            );
        }
    }

    /// A carried subtree (the incremental engine's `TreeItemMode::Tree` entry)
    /// beneath a collision is read to see whether it holds a file.
    #[test]
    fn a_carried_subtree_is_read_to_decide_whether_it_holds_a_file() {
        let entries = [
            (PathBuf::from("foo"), file("f\n")),
            (PathBuf::from("foo/sub"), marker(9)),
        ];
        let mut reads = Vec::new();
        let mut holds = |id: &ObjectHash| {
            reads.push(*id);
            Ok(true)
        };
        assert!(
            directory_is_in_the_way(Path::new("foo"), &entries, true, &mut holds).expect("decide")
        );
        assert_eq!(
            reads,
            vec![marker(9).hash],
            "only the subtree beneath is read"
        );
        let mut empty = |_: &ObjectHash| Ok(false);
        assert!(
            !directory_is_in_the_way(Path::new("foo"), &entries, true, &mut empty).expect("decide")
        );
    }

    /// A modify/delete conflict under a surviving directory is settled into a
    /// `modify_delete` file/directory conflict (Git: D/F relocation runs
    /// before the modify/delete branch, so `foo~HEAD` carries stages 1 and 2)
    /// and PLACED at the unique name; a modify/delete with no directory
    /// beneath it stays where it is.
    #[test]
    fn modify_delete_under_a_surviving_directory_moves_and_keeps_its_report_kind() {
        let base = file("base\n");
        let ours = file("edited\n");
        let mut merged = items(&[("foo/bar.txt", file("b\n")), ("foo~HEAD", file("x\n"))]);
        let mut conflicts = vec![
            (
                PathBuf::from("foo"),
                ConflictKind::OursModifiedTheirsDeleted { ours: ours.hash },
            ),
            (
                PathBuf::from("other.txt"),
                ConflictKind::TheirsModifiedOursDeleted {
                    theirs: file("t\n").hash,
                },
            ),
        ];
        resolve(
            &mut merged,
            &mut conflicts,
            vec![DfCandidate {
                path: PathBuf::from("foo"),
                file_side: MergeSide::Ours,
                file: ours,
                base_file: Some(base),
                base_present: true,
            }],
        );
        assert!(matches!(
            conflicts[0].1,
            ConflictKind::FileDirectory {
                file_side: MergeSide::Ours,
                modify_delete: true,
                base_file: Some(b),
                file: f,
                content_conflict: None,
            } if b == base && f == ours
        ));
        let occupied = df_occupied_names(&[], &merged, &conflicts);
        let placed = conflict_placements(&conflicts, &occupied, "feature");
        assert_eq!(placed.len(), 2);
        // `foo~HEAD` is taken by the merge result, so the suffix kicks in.
        assert_eq!(placed[0].0, PathBuf::from("foo~HEAD_0"));
        assert_eq!(placed[0].2.as_deref(), Some(Path::new("foo")));
        // No directory beneath `other.txt`: it stays where it is.
        assert_eq!(placed[1].0, PathBuf::from("other.txt"));
        assert!(placed[1].2.is_none());
        let reports = conflict_reports(&placed);
        assert_eq!(reports[0].kind, "modify-delete");
        assert_eq!(reports[1].kind, "modify-delete");
        assert!(reports[1].original_path.is_none());
    }

    /// `-X ours/theirs` does not settle a modify/delete under a directory:
    /// whether the favoured resolution kept the edited file or dropped it, the
    /// post-pass re-raises Git's conflict at the moved name (verified against
    /// `git merge -X theirs` / `-X ours`).
    #[test]
    fn a_favoured_modify_delete_under_a_directory_stays_a_conflict() {
        let base = file("base\n");
        let ours = file("edited\n");
        let candidate = || DfCandidate {
            path: PathBuf::from("foo"),
            file_side: MergeSide::Ours,
            file: ours,
            base_file: Some(base),
            base_present: true,
        };
        // `-X theirs`: the deletion won, `foo` is gone from the result.
        let mut merged = items(&[("foo/bar.txt", file("b\n"))]);
        let mut conflicts = Vec::new();
        resolve(&mut merged, &mut conflicts, vec![candidate()]);
        assert!(matches!(
            conflicts.as_slice(),
            [(
                _,
                ConflictKind::FileDirectory {
                    modify_delete: true,
                    ..
                }
            )]
        ));
        // `-X ours`: the edited file won and sits in the result.
        let mut merged = items(&[("foo/bar.txt", file("b\n")), ("foo", ours)]);
        let mut conflicts = Vec::new();
        resolve(&mut merged, &mut conflicts, vec![candidate()]);
        assert!(!merged.contains_key(Path::new("foo")));
        assert!(matches!(
            conflicts.as_slice(),
            [(
                _,
                ConflictKind::FileDirectory {
                    modify_delete: true,
                    ..
                }
            )]
        ));
        // Untouched file (equal to the base) replaced by a directory: a clean
        // deletion, never re-raised.
        let mut merged = items(&[("foo/bar.txt", file("b\n"))]);
        let mut conflicts = Vec::new();
        resolve(
            &mut merged,
            &mut conflicts,
            vec![DfCandidate {
                path: PathBuf::from("foo"),
                file_side: MergeSide::Ours,
                file: base,
                base_file: Some(base),
                base_present: true,
            }],
        );
        assert!(conflicts.is_empty());
    }

    /// Git's `unique_path` treats a DIRECTORY named `foo~HEAD` as taken, and
    /// so is every INPUT path even when the merge deleted it (verified against
    /// `git merge`: the file becomes `foo~HEAD_0` in both cases).
    #[test]
    fn placements_treat_occupied_directories_and_deleted_inputs_as_taken() {
        let merged = items(&[
            ("foo/bar.txt", file("b\n")),
            ("foo~HEAD/deep/bar.txt", file("t\n")),
        ]);
        let conflicts = vec![(
            PathBuf::from("foo"),
            ConflictKind::FileDirectory {
                file: file("f\n"),
                file_side: MergeSide::Ours,
                base_file: None,
                modify_delete: false,
                content_conflict: None,
            },
        )];
        let occupied = df_occupied_names(&[], &merged, &conflicts);
        let placed = conflict_placements(&conflicts, &occupied, "feature");
        assert_eq!(placed[0].0, PathBuf::from("foo~HEAD_0"));
        let mut names = occupied_names(merged.keys());
        assert!(names.remove(Path::new("foo~HEAD")) && names.remove(Path::new("foo~HEAD/deep")));
        assert!(names.remove(Path::new("foo")) && !names.contains(Path::new("")));

        // A `foo~HEAD` only the base had — deleted on both sides, absent from
        // the result — still occupies its name.
        let base = items(&[("foo", file("base\n")), ("foo~HEAD", file("gone\n"))]);
        let merged = items(&[("foo/bar.txt", file("b\n"))]);
        let occupied = df_occupied_names(&[&base], &merged, &conflicts);
        let placed = conflict_placements(&conflicts, &occupied, "feature");
        assert_eq!(placed[0].0, PathBuf::from("foo~HEAD_0"));

        // Nothing to relocate: the occupancy set is never even built.
        let plain = vec![(
            PathBuf::from("foo"),
            ConflictKind::OursModifiedTheirsDeleted {
                ours: file("f\n").hash,
            },
        )];
        assert!(df_occupied_names_if_needed(&[&base], &merged, &plain).is_empty());
        assert!(!df_occupied_names_if_needed(&[&base], &merged, &conflicts).is_empty());
    }

    /// Codex R3: the post-pass is linear in the candidate count — one slot
    /// lookup, one sorted view of the result — not a per-candidate walk of the
    /// conflict list. Thousands of independent file/directory collisions
    /// resolve in one pass and every one of them moves.
    #[test]
    fn resolve_df_conflicts_scales_linearly_with_the_candidate_count() {
        const N: usize = 4000;
        let mut merged = HashMap::new();
        let mut candidates = Vec::with_capacity(N);
        for i in 0..N {
            let content = format!("{i}\n");
            merged.insert(PathBuf::from(format!("d{i}")), file(&content));
            merged.insert(PathBuf::from(format!("d{i}/leaf.txt")), file("leaf\n"));
            candidates.push(DfCandidate {
                path: PathBuf::from(format!("d{i}")),
                file_side: MergeSide::Ours,
                file: file(&content),
                base_file: None,
                base_present: false,
            });
        }
        let mut conflicts = Vec::new();
        let delta = resolve(&mut merged, &mut conflicts, candidates);
        assert_eq!(conflicts.len(), N);
        assert_eq!(delta, N as isize);
        assert_eq!(merged.len(), N, "only the leaves remain");
    }

    /// Wave-V Finding #15: `remove_prefix_files` strips file entries that are
    /// strict directory ancestors of another entry in O(total path components)
    /// time rather than an O(N²) nested scan, while keeping non-prefix siblings
    /// (e.g. `d0` vs `d00`, `foo` vs `foobar`) intact.
    #[test]
    fn remove_prefix_files_scales_linearly_and_preserves_non_prefix_siblings() {
        const N: usize = 3000;
        let leaf_entry = file("leaf\n");
        let mut merged = HashMap::with_capacity(N * 5);
        for i in 0..N {
            merged.insert(PathBuf::from(format!("d{i}")), leaf_entry);
            merged.insert(PathBuf::from(format!("d{i}/sub")), leaf_entry);
            merged.insert(PathBuf::from(format!("d{i}/sub/leaf.txt")), leaf_entry);
            merged.insert(PathBuf::from(format!("d{i}extra")), leaf_entry);
            merged.insert(PathBuf::from(format!("d{i}_sibling")), leaf_entry);
        }

        remove_prefix_files(&mut merged);

        assert_eq!(merged.len(), N * 3);
        for i in 0..N {
            assert!(!merged.contains_key(Path::new(&format!("d{i}"))));
            assert!(!merged.contains_key(Path::new(&format!("d{i}/sub"))));
            assert!(merged.contains_key(Path::new(&format!("d{i}/sub/leaf.txt"))));
            assert!(merged.contains_key(Path::new(&format!("d{i}extra"))));
            assert!(merged.contains_key(Path::new(&format!("d{i}_sibling"))));
        }
    }

    /// Wave-V Finding #15: forced rename/delete conflict D/F relocation runs in
    /// linear time across thousands of merged paths and preserves stage 1+2
    /// `FileDirectory` semantics (`CSR-21`) as well as dry-run filtering.
    #[test]
    fn apply_forced_rename_conflicts_scales_linearly_and_relocates_df() {
        const N: usize = 2000;
        let mut base = HashMap::with_capacity(N);
        let mut ours = HashMap::with_capacity(N);
        let theirs = HashMap::new();
        let mut merged = HashMap::with_capacity(N * 2);
        let mut forced = Vec::with_capacity(N * 2);

        for i in 0..N {
            let base_entry = file(&format!("base-{i}\n"));
            let our_entry = file(&format!("ours-{i}\n"));
            let dir_path = PathBuf::from(format!("destdir_{i}"));
            let child_path = PathBuf::from(format!("destdir_{i}/child.txt"));
            let plain_path = PathBuf::from(format!("plain_{i}"));

            base.insert(dir_path.clone(), base_entry);
            ours.insert(dir_path.clone(), our_entry);
            merged.insert(child_path, file("child\n"));
            merged.insert(plain_path.clone(), our_entry);

            forced.push((
                dir_path,
                ConflictKind::OursModifiedTheirsDeleted {
                    ours: our_entry.hash,
                },
            ));
            forced.push((
                plain_path,
                ConflictKind::OursModifiedTheirsDeleted {
                    ours: our_entry.hash,
                },
            ));
            forced.push((
                PathBuf::from(format!("src_{i}")),
                ConflictKind::RenameSourceOnly { entry: base_entry },
            ));
        }

        let mut conflicts = Vec::new();
        apply_forced_rename_conflicts(
            &forced,
            true,
            &base,
            &ours,
            &theirs,
            &mut merged,
            &mut conflicts,
        );

        assert_eq!(conflicts.len(), N * 2);
        assert_eq!(merged.len(), N, "all surviving child files stay in merged");

        let df_count = conflicts
            .iter()
            .filter(|(p, kind)| {
                p.to_string_lossy().starts_with("destdir_")
                    && matches!(
                        kind,
                        ConflictKind::FileDirectory {
                            file_side: MergeSide::Ours,
                            base_file: Some(_),
                            modify_delete: true,
                            ..
                        }
                    )
            })
            .count();
        assert_eq!(df_count, N);

        let plain_count = conflicts
            .iter()
            .filter(|(p, kind)| {
                p.to_string_lossy().starts_with("plain_")
                    && matches!(kind, ConflictKind::OursModifiedTheirsDeleted { .. })
            })
            .count();
        assert_eq!(plain_count, N);
    }

    /// Wave-V Finding #15: non-colliding D/F candidates prune empty-directory
    /// markers beneath them via sorted range lookup without rescanning `merged`.
    #[test]
    fn resolve_df_conflicts_non_colliding_pruning_scales_linearly() {
        const N: usize = 3000;
        let mut merged = HashMap::with_capacity(N * 2);
        let mut candidates = Vec::with_capacity(N);
        for i in 0..N {
            let entry = file(&format!("keep-{i}\n"));
            merged.insert(PathBuf::from(format!("f{i}")), entry);
            merged.insert(PathBuf::from(format!("f{i}/empty")), marker(i as u8));
            candidates.push(DfCandidate {
                path: PathBuf::from(format!("f{i}")),
                file_side: MergeSide::Ours,
                file: entry,
                base_file: None,
                base_present: true,
            });
        }
        let mut conflicts = Vec::new();
        let delta = resolve(&mut merged, &mut conflicts, candidates);
        assert_eq!(delta, 0);
        assert!(conflicts.is_empty());
        assert_eq!(merged.len(), N);
        for i in 0..N {
            assert!(merged.contains_key(Path::new(&format!("f{i}"))));
            assert!(!merged.contains_key(Path::new(&format!("f{i}/empty"))));
        }
    }

    /// The post-pass moves a file only when the directory is in the way, and
    /// reports the delta the incremental engine adds to `files_changed`.
    #[test]
    fn resolve_df_conflicts_moves_only_when_the_directory_is_in_the_way() {
        let mut merged = items(&[("foo", file("f\n")), ("foo/bar.txt", file("b\n"))]);
        let mut conflicts = Vec::new();
        let delta = resolve(
            &mut merged,
            &mut conflicts,
            vec![candidate("foo", None, false)],
        );
        assert_eq!(delta, 1, "ours' kept file left the result");
        assert!(!merged.contains_key(Path::new("foo")));
        assert!(matches!(
            conflicts.as_slice(),
            [(
                path,
                ConflictKind::FileDirectory {
                    file_side: MergeSide::Ours,
                    base_file: None,
                    modify_delete: false,
                    ..
                }
            )] if path == Path::new("foo")
        ));

        // Nothing beneath it: the file stays, no conflict, no delta.
        let mut merged = items(&[("foo", file("f\n"))]);
        let mut conflicts = Vec::new();
        let delta = resolve(
            &mut merged,
            &mut conflicts,
            vec![candidate("foo", None, false)],
        );
        assert!(merged.contains_key(Path::new("foo")) && conflicts.is_empty() && delta == 0);

        // An empty-only subtree the BASE already had: not in the way.
        let mut merged = items(&[("foo", file("f\n")), ("foo/bar", marker(3))]);
        let mut conflicts = Vec::new();
        resolve(
            &mut merged,
            &mut conflicts,
            vec![candidate("foo", Some(file("base\n")), true)],
        );
        assert!(merged.contains_key(Path::new("foo")) && conflicts.is_empty());
    }

    /// Inside the fold nobody is asked: the file is moved under the temporary
    /// branch label so the ancestor tree never holds a blob and a subtree
    /// under one name (`merge-ort.c:4120-4198` at `call_depth > 0`), and the
    /// occupancy covers names only an input had.
    #[test]
    fn relocate_virtual_df_files_uses_the_temporary_branch_labels() {
        let base = items(&[("keep.txt", file("k\n"))]);
        let ours = items(&[("keep.txt", file("k\n")), ("foo", file("file\n"))]);
        let theirs = items(&[("keep.txt", file("k\n")), ("foo/bar.txt", file("bar\n"))]);
        let mut merged = items(&[
            ("keep.txt", file("k\n")),
            ("foo", file("file\n")),
            ("foo/bar.txt", file("bar\n")),
        ]);
        relocate_virtual_df_files(&mut merged, &base, &ours, &theirs);
        let mut paths: Vec<String> = merged.keys().map(|p| p.display().to_string()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "foo/bar.txt".to_string(),
                "foo~Temporary merge branch 1".to_string(),
                "keep.txt".to_string()
            ]
        );

        // The mirror image labels the file after the fold's theirs, and a name
        // only the base had pushes the relocation to `_0`.
        let base = items(&[
            ("keep.txt", file("k\n")),
            ("foo~Temporary merge branch 2", file("gone\n")),
        ]);
        let mut merged = items(&[
            ("keep.txt", file("k\n")),
            ("foo", file("file\n")),
            ("foo/bar.txt", file("bar\n")),
        ]);
        relocate_virtual_df_files(&mut merged, &base, &theirs, &ours);
        assert!(merged.contains_key(Path::new("foo~Temporary merge branch 2_0")));
        assert!(merged.contains_key(Path::new("foo/bar.txt")));
    }
}

/// MG-06 G9: the index stage combination each path-level rename shape leaves,
/// asserted where it is decided — on the three maps a conflict's stages are
/// read from (`merge.rs` builds stage 1/2/3 from base/ours/theirs at the
/// conflict path) plus the conflicts the rename pass forces. Every expectation
/// is the shape measured on git 2.50.1; the CLI cases in
/// `command::merge_test::merge_rename_conflict*` pin the same combinations end
/// to end, on both walks.
#[cfg(test)]
mod rename_conflict {
    use git_internal::internal::object::blob::Blob;

    use super::{
        rename::{apply_for_test, file, items, pair},
        *,
    };

    /// Which stages a path would get, in the order the index writer reads them.
    fn stages_at(
        base: &HashMap<PathBuf, MergeTreeEntry>,
        ours: &HashMap<PathBuf, MergeTreeEntry>,
        theirs: &HashMap<PathBuf, MergeTreeEntry>,
        path: &str,
    ) -> Vec<u8> {
        let path = PathBuf::from(path);
        let mut stages = Vec::new();
        for (stage, map) in [(1u8, base), (2, ours), (3, theirs)] {
            if map
                .get(&path)
                .is_some_and(|entry| entry.mode != TreeItemMode::Tree)
            {
                stages.push(stage);
            }
        }
        stages
    }

    /// rename/rename(1to2): stage 1 stays under the OLD name, each destination
    /// carries only its own side, and both destinations hold the SAME merged
    /// object (`merge-ort.c:3021-3068`). Measured: `1 old`, `2 a`, `3 b`.
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn one_to_two_records_both_destinations_and_drops_the_source() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base_entry = file("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n");
        let ours_entry = file("l1\nOURS\nl3\nl4\nl5\nl6\nl7\nl8\n");
        let theirs_entry = file("l1\nl2\nTHEIRS\nl4\nl5\nl6\nl7\nl8\n");
        let mut base = items(&[("old", base_entry)]);
        let mut ours = items(&[("a", ours_entry)]);
        let mut theirs = items(&[("b", theirs_entry)]);
        let decisions = decide_renames(
            &base,
            &ours,
            &theirs,
            &[pair("old", "a")],
            &[pair("old", "b")],
        );
        let (forced, notes) = apply_for_test(
            &mut base,
            &mut ours,
            &mut theirs,
            &decisions,
            &[
                "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n",
                "l1\nOURS\nl3\nl4\nl5\nl6\nl7\nl8\n",
                "l1\nl2\nTHEIRS\nl4\nl5\nl6\nl7\nl8\n",
            ],
        );
        // Deviation from Git, documented in `apply_renames`: the source is
        // resolved by removal so the conflict stays resolvable.
        assert!(stages_at(&base, &ours, &theirs, "old").is_empty());
        assert_eq!(stages_at(&base, &ours, &theirs, "a"), vec![2]);
        assert_eq!(stages_at(&base, &ours, &theirs, "b"), vec![3]);
        assert_eq!(
            ours.get(Path::new("a")),
            theirs.get(Path::new("b")),
            "ONE content merge is recorded at both destinations"
        );
        let forced_paths: Vec<&Path> = forced.iter().map(|(path, _)| path.as_path()).collect();
        assert!(
            forced_paths.contains(&Path::new("a")) && forced_paths.contains(&Path::new("b")),
            "both destinations are conflicts the ordinary match must not decide: {forced_paths:?}"
        );
        assert!(
            forced.iter().any(|(path, kind)| {
                path == Path::new("old")
                    && matches!(kind, ConflictKind::RenameSourceOnly { entry } if *entry == base_entry)
            }),
            "the source stays at stage 1 via RenameSourceOnly: {forced:?}"
        );
        assert!(matches!(
            notes.as_slice(),
            [RenameConflictNote::RenameRename { .. }]
        ));
    }

    /// rename/delete: the base moves to the NEW path's stage 1, the renaming
    /// side keeps its stage, the deleting side has none, and the conflict is
    /// forced even for a PURE rename (`merge-ort.c:3202-3221`).
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn rename_delete_moves_the_base_to_the_new_path() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base_entry = file("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n");
        let mut base = items(&[("old", base_entry)]);
        let mut ours = items(&[("new", base_entry)]);
        let mut theirs = items(&[("unrelated", file("u\n"))]);
        let decisions = decide_renames(&base, &ours, &theirs, &[pair("old", "new")], &[]);
        assert_eq!(decisions[0].declined, Some(RenameDeclined::SourceDeleted));
        let (forced, notes) = apply_for_test(
            &mut base,
            &mut ours,
            &mut theirs,
            &decisions,
            &["l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n"],
        );
        assert_eq!(stages_at(&base, &ours, &theirs, "new"), vec![1, 2]);
        assert!(stages_at(&base, &ours, &theirs, "old").is_empty());
        assert!(
            matches!(
                forced.as_slice(),
                [(path, ConflictKind::OursModifiedTheirsDeleted { .. })] if path == Path::new("new")
            ),
            "a pure rename plus a delete is still forced to conflict: {forced:?}"
        );
        assert!(matches!(
            notes.as_slice(),
            [RenameConflictNote::RenameDelete { .. }]
        ));
    }

    /// A source the other side TYPE-changed is not a rename/delete: the base
    /// still follows the rename, but the type-changed entry SURVIVES under the
    /// old name and Git says nothing about a rename (`merge-ort.c:3205-3212`).
    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn a_type_changed_source_survives_and_is_not_announced() {
        let _repository = super::repository_fixture::MergeTestRepository::new();
        let base_entry = file("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n");
        let link = MergeTreeEntry {
            hash: Blob::from_content("target").id,
            mode: TreeItemMode::Link,
        };
        let mut base = items(&[("old", base_entry)]);
        let mut ours = items(&[("new", base_entry)]);
        let mut theirs = items(&[("old", link)]);
        let decisions = decide_renames(&base, &ours, &theirs, &[pair("old", "new")], &[]);
        assert_eq!(
            decisions[0].declined,
            Some(RenameDeclined::SourceTypeChanged)
        );
        let (_, notes) = apply_for_test(
            &mut base,
            &mut ours,
            &mut theirs,
            &decisions,
            &["l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n"],
        );
        assert_eq!(stages_at(&base, &ours, &theirs, "new"), vec![1, 2]);
        assert_eq!(
            theirs.get(Path::new("old")),
            Some(&link),
            "the type-changed entry keeps the old name"
        );
        assert!(
            notes.is_empty(),
            "Git prints no rename line for a type change: {notes:?}"
        );
    }

    /// MP2-20: verify `RequestedMergeStrategy` clap parsing and in-process
    /// multi-`-s` external strategy fallback chains directly through
    /// `MergeArgs::try_parse_from` + `execute_safe` (independent of the
    /// coordinator's `src/cli.rs` join-pass cleanup).
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env, hash_kind)]
    async fn mp2_20_external_strategy_cli_parse_and_chain_fallback() {
        use std::os::unix::fs::PermissionsExt as _;

        let bin = tempfile::tempdir().expect("tempdir bin");
        let fail2 = bin.path().join("git-merge-fail2");
        fs::write(&fail2, "#!/bin/sh\necho broken > shared.txt\nexit 2\n").expect("write fail2");
        fs::set_permissions(&fail2, fs::Permissions::from_mode(0o755)).expect("chmod fail2");

        let fail2b = bin.path().join("git-merge-fail2b");
        fs::write(&fail2b, "#!/bin/sh\nexit 2\n").expect("write fail2b");
        fs::set_permissions(&fail2b, fs::Permissions::from_mode(0o755)).expect("chmod fail2b");

        let prev_path = std::env::var_os("PATH");
        let combined_path = format!(
            "{}:{}",
            bin.path().display(),
            prev_path
                .as_deref()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
        );
        // SAFETY: serialized via `#[serial_test::serial(cwd, env, hash_kind)]`.
        unsafe { std::env::set_var("PATH", &combined_path) };

        let parsed = <super::MergeArgs as clap::Parser>::try_parse_from([
            "merge", "-s", "fail2", "-s", "ours", "topic",
        ])
        .expect("parse multi-strategy with external strategy");
        assert_eq!(
            parsed.strategy,
            vec![
                super::RequestedMergeStrategy::External("fail2".to_string()),
                super::RequestedMergeStrategy::Builtin(super::MergeStrategy::Ours),
            ]
        );

        let missing = <super::MergeArgs as clap::Parser>::try_parse_from([
            "merge",
            "-s",
            "nonexistent_strat_xyz",
            "-s",
            "ours",
            "topic",
        ]);
        assert!(
            missing
                .unwrap_err()
                .to_string()
                .contains("Could not find merge strategy 'nonexistent_strat_xyz'."),
            "missing strategy must report Git diagnostic"
        );

        // Execute `-s fail2 -s ours` in-process on a diverged repository.
        let repo = tempfile::tempdir().expect("tempdir repo");
        let _cwd = crate::utils::test::ChangeDirGuard::new(repo.path());
        crate::command::init::execute_safe(
            <crate::command::init::InitArgs as clap::Parser>::try_parse_from(["init"])
                .expect("init args"),
            &crate::utils::output::OutputConfig {
                quiet: true,
                ..Default::default()
            },
        )
        .await
        .expect("init repo");
        crate::internal::config::ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("user.name");
        crate::internal::config::ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("user.email");
        let quiet = crate::utils::output::OutputConfig {
            quiet: true,
            ..Default::default()
        };

        fs::write(repo.path().join("shared.txt"), "base\n").expect("write base");
        crate::command::add::execute_safe(
            <crate::command::add::AddArgs as clap::Parser>::try_parse_from(["add", "shared.txt"])
                .expect("add args"),
            &quiet,
        )
        .await
        .expect("add base");
        crate::command::commit::execute_safe(
            <crate::command::commit::CommitArgs as clap::Parser>::try_parse_from([
                "commit",
                "-m",
                "base",
                "--no-verify",
            ])
            .expect("commit args"),
            &quiet,
        )
        .await
        .expect("commit base");

        crate::command::branch::execute_safe(
            <crate::command::branch::BranchArgs as clap::Parser>::try_parse_from([
                "branch", "topic",
            ])
            .expect("branch args"),
            &quiet,
        )
        .await
        .expect("branch topic");

        fs::write(repo.path().join("shared.txt"), "ours\n").expect("write ours");
        crate::command::add::execute_safe(
            <crate::command::add::AddArgs as clap::Parser>::try_parse_from(["add", "shared.txt"])
                .expect("add args"),
            &quiet,
        )
        .await
        .expect("add ours");
        crate::command::commit::execute_safe(
            <crate::command::commit::CommitArgs as clap::Parser>::try_parse_from([
                "commit",
                "-m",
                "ours",
                "--no-verify",
            ])
            .expect("commit args"),
            &quiet,
        )
        .await
        .expect("commit ours");
        let main_before = crate::internal::head::Head::current_commit()
            .await
            .expect("main head");

        crate::command::switch::execute_safe(
            <crate::command::switch::SwitchArgs as clap::Parser>::try_parse_from([
                "switch", "topic",
            ])
            .expect("switch args"),
            &quiet,
        )
        .await
        .expect("switch topic");
        fs::write(repo.path().join("shared.txt"), "theirs\n").expect("write theirs");
        crate::command::add::execute_safe(
            <crate::command::add::AddArgs as clap::Parser>::try_parse_from(["add", "shared.txt"])
                .expect("add args"),
            &quiet,
        )
        .await
        .expect("add theirs");
        crate::command::commit::execute_safe(
            <crate::command::commit::CommitArgs as clap::Parser>::try_parse_from([
                "commit",
                "-m",
                "theirs",
                "--no-verify",
            ])
            .expect("commit args"),
            &quiet,
        )
        .await
        .expect("commit theirs");

        crate::command::switch::execute_safe(
            <crate::command::switch::SwitchArgs as clap::Parser>::try_parse_from([
                "switch", "main",
            ])
            .expect("switch main"),
            &quiet,
        )
        .await
        .expect("switch main");

        // All-unhandled chain returns exit 2 ("No merge strategy handled the merge.").
        let err = super::execute_safe(
            <super::MergeArgs as clap::Parser>::try_parse_from([
                "merge", "-s", "fail2", "-s", "fail2b", "topic",
            ])
            .expect("parse all-unhandled"),
            &quiet,
        )
        .await
        .expect_err("all-unhandled chain must fail");
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.render()
                .contains("No merge strategy handled the merge."),
            "{}",
            err.render()
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).expect("read shared.txt"),
            "ours\n",
            "failed external strategy edits must be rewound to pristine HEAD"
        );
        assert_eq!(
            crate::internal::head::Head::current_commit()
                .await
                .expect("head after fail"),
            main_before
        );

        // `-s fail2 -s ours` falls back to `ours` cleanly.
        super::execute_safe(parsed, &quiet)
            .await
            .expect("-s fail2 -s ours must succeed");
        let merged_head = crate::internal::head::Head::current_commit()
            .await
            .expect("merged head");
        assert_ne!(merged_head, main_before);
        let merged_commit: Commit = load_object(&merged_head).expect("load merged commit");
        assert_eq!(merged_commit.parent_commit_ids.len(), 2);
        assert_eq!(
            fs::read_to_string(repo.path().join("shared.txt")).expect("read shared.txt"),
            "ours\n"
        );

        // Restore PATH.
        // SAFETY: serialized via `#[serial_test::serial(cwd, env, hash_kind)]`.
        unsafe {
            match prev_path {
                Some(old) => std::env::set_var("PATH", old),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    #[tokio::test]
    async fn sparse_merge_preflight_config_propagates_errors_and_handles_valueless_bool() {
        use crate::{
            command::history_config::HistoryConfigError,
            internal::config::{ConfigKvEntry, VALUELESS_CONFIG_SENTINEL},
        };

        // 1. Valueless `core.sparseCheckout` sentinel is treated as `true`.
        let (partial, sparse) = super::resolve_sparse_merge_preflight_config_with(
            || async { Ok(None) },
            || async { Ok(Some(VALUELESS_CONFIG_SENTINEL.to_string())) },
        )
        .await
        .expect("valueless core.sparseCheckout must parse as true");
        assert_eq!(partial, None);
        assert!(
            sparse,
            "valueless core.sparseCheckout must enable sparse mode"
        );

        // 2. Standard Git booleans and integer bools work via shared parser.
        let (partial, sparse) = super::resolve_sparse_merge_preflight_config_with(
            || async {
                Ok(Some(ConfigKvEntry {
                    key: "extensions.partialClone".to_string(),
                    value: "origin".to_string(),
                    encrypted: false,
                }))
            },
            || async { Ok(Some("0".to_string())) },
        )
        .await
        .expect("false core.sparseCheckout with partialClone must succeed");
        assert_eq!(partial.as_deref(), Some("origin"));
        assert!(!sparse);

        // 3. Malformed `core.sparseCheckout` fails closed.
        let err = super::resolve_sparse_merge_preflight_config_with(
            || async { Ok(None) },
            || async { Ok(Some("not-a-bool".to_string())) },
        )
        .await
        .expect_err("malformed core.sparseCheckout must fail closed");
        assert!(matches!(
            err,
            super::PullMergeError::HistoryConfig(HistoryConfigError::Invalid { ref key, .. })
                if key == "core.sparseCheckout"
        ));

        // 4. `extensions.partialClone` read error propagates fail-closed.
        let err = super::resolve_sparse_merge_preflight_config_with(
            || async { Err(anyhow::anyhow!("sqlite config_kv missing")) },
            || async { Ok(None) },
        )
        .await
        .expect_err("extensions.partialClone read error must fail closed");
        assert!(matches!(
            err,
            super::PullMergeError::HistoryConfig(HistoryConfigError::Read { ref key, .. })
                if key == "extensions.partialClone"
        ));

        // 5. `core.sparseCheckout` read error propagates fail-closed.
        let err = super::resolve_sparse_merge_preflight_config_with(
            || async { Ok(None) },
            || async { Err(anyhow::anyhow!("config db unreadable")) },
        )
        .await
        .expect_err("core.sparseCheckout read error must fail closed");
        assert!(matches!(
            err,
            super::PullMergeError::HistoryConfig(HistoryConfigError::Read { ref key, .. })
                if key == "core.sparseCheckout"
        ));

        // 6. Valueless `extensions.partialClone` fails closed instead of passing sentinel.
        let err = super::resolve_sparse_merge_preflight_config_with(
            || async { Ok(Some(ConfigKvEntry::valueless("extensions.partialClone"))) },
            || async { Ok(None) },
        )
        .await
        .expect_err("valueless extensions.partialClone must fail closed");
        assert!(matches!(
            err,
            super::PullMergeError::HistoryConfig(HistoryConfigError::Invalid { ref key, .. })
                if key == "extensions.partialClone"
        ));
    }
}
