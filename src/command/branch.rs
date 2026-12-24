//! Branch management subcommand (`libra branch`).
//!
//! Implements creation, deletion, listing, renaming, upstream tracking, and
//! current-branch reporting. The single `run_branch` entry inspects the
//! parsed [`BranchArgs`] and delegates to one of the `*_impl` helpers.
//!
//! Non-obvious responsibilities:
//! - Maps [`branch::BranchStoreError`] to the local `BranchError` domain so
//!   the CLI surface is decoupled from the storage layer; see
//!   `map_branch_store_error`.
//! - For deletes, walks reachable commits from HEAD via
//!   [`get_reachable_commits`] to detect "not fully merged" branches before
//!   permitting deletion (skipped under `-D`).
//! - Suggests near-matches via Levenshtein distance when the user names a
//!   missing branch.
//! - For listing, supports `--contains` / `--no-contains` commit filters
//!   that BFS-walk the commit graph from each branch tip.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::IsTerminal,
};

use clap::{ArgGroup, Parser};
use colored::Colorize;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use sea_orm::{ConnectionTrait, DbErr};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::{
    command::{get_target_commit, load_object, log::get_reachable_commits},
    info_println,
    internal::{
        ai::automation::{VCS_EVENT_POST_BRANCH, dispatch_current_repo_vcs_event_to_history},
        branch::{self, Branch},
        config::ConfigKv,
        db::get_db_conn_instance,
        head::Head,
        operation::{current_operation_id, store},
        workspace::RepoIdentity,
        worktree_scope::WorktreeScope,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_warning},
        output::{OutputConfig, emit_json_data},
        text::{levenshtein, short_display_hash},
        util::require_repo,
    },
};

/// Which branch namespace to enumerate during `libra branch -l`.
#[derive(Clone, Copy)]
pub enum BranchListMode {
    /// Only branches stored under `refs/heads/`.
    Local,
    /// Only branches stored under `refs/remotes/<remote>/`.
    Remote,
    /// Combined local + remote listing (`-a`).
    All,
}

const BRANCH_AFTER_HELP: &str = "\
NOTES:
    `libra branch diff [<base>] [<branch>]` is a Libra verb — tip-to-tip diff
    (see `libra branch diff --help`); `diff` is reserved as a branch name here.

    Libra's global --quiet suppresses the branch listing itself.
    This differs from `git branch --quiet`, which still prints the primary list.

EXAMPLES:
    libra branch feature-x                Create a branch from HEAD
    libra branch feature-x main           Create a branch from another branch
    libra branch --track t1 main          Create t1 tracking local main
    libra branch --track=inherit t3 t1    Copy t1's upstream onto t3
    libra branch --no-track t4 main       Create without tracking
    libra branch -d topic                 Delete a fully merged branch
    libra branch -D topic                 Force-delete a branch
    libra branch -c topic topic-backup    Copy a branch, keeping the original
    libra branch -u origin/main           Set upstream for the current branch
    libra branch -u main alpha            Point alpha at the local branch main
    libra branch --track t1 main          Create t1 tracking local branch main
    libra branch --track=inherit t3 t1    Create t3 copying t1's upstream
    libra branch --no-track t4 main       Create t4 without tracking
    libra branch --edit-description       Edit the current branch's description in an editor
    libra branch --merged main            List branches already merged into main
    libra branch --sort version:refname   List branches sorted by version-aware name
    libra branch --sort=-committerdate    List branches by tip commit date (newest first)
    libra branch --format='%(refname:short) %(objectname:short)'  Render branches with a for-each-ref format
    libra branch --column                 List branches laid out in columns
    libra branch -v                       List branches with tip sha and subject
    libra branch -vv                      Also show upstream tracking [ahead/behind]
    libra branch --json --show-current    Structured JSON output for agents";

/// Tagged-union output type for `libra branch`.
///
/// Each variant corresponds to one of the action paths in `run_branch`.
/// JSON serialisation is driven by `#[serde(tag = "action")]` so each
/// variant produces an object with a distinct `"action"` field.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action")]
pub enum BranchOutput {
    /// Result of a list operation. The `head_name`, `detached_head`, and
    /// `show_unborn_head` fields are skipped from JSON; they only exist to
    /// drive the human renderer's "*"-prefixed current-branch line and
    /// detached/unborn HEAD banners.
    #[serde(rename = "list")]
    List {
        branches: Vec<BranchListEntry>,
        #[serde(skip_serializing)]
        head_name: Option<String>,
        #[serde(skip_serializing)]
        detached_head: Option<String>,
        #[serde(skip_serializing)]
        show_unborn_head: bool,
        #[serde(skip_serializing)]
        ignore_case: bool,
        /// When set, `branches` is already ordered (`--sort`, `branch.sort`, or
        /// the default refname order). The renderer must not re-promote the
        /// current branch to the top.
        #[serde(skip_serializing)]
        sorted: bool,
    },
    /// `branch reset <name> <target>` succeeded (lore.md 1.13).
    #[serde(rename = "reset")]
    Reset {
        name: String,
        old_commit: String,
        new_commit: String,
        target: String,
    },
    /// `branch <name> [base]` succeeded.
    #[serde(rename = "create")]
    Create { name: String, commit: String },
    /// `-d` / `-D` succeeded. `force = true` corresponds to `-D` (the merged
    /// check was bypassed). `remote = true` corresponds to `-r -d` / `-r -D`
    /// (deleting a remote-tracking branch) and is omitted from JSON so the
    /// envelope stays `{name, commit, force}`.
    #[serde(rename = "delete")]
    Delete {
        name: String,
        commit: String,
        force: bool,
        #[serde(skip_serializing)]
        remote: bool,
        #[serde(skip_serializing)]
        symbolic_target: Option<String>,
    },
    /// `-m` succeeded. Both names are recorded so callers can update local
    /// state references.
    #[serde(rename = "rename")]
    Rename { old_name: String, new_name: String },
    /// `-c`/`-C` succeeded. The source (`old_name`) is preserved; `new_name` is
    /// the created copy.
    #[serde(rename = "copy")]
    Copy { old_name: String, new_name: String },
    /// `--set-upstream-to` succeeded. `upstream` is the user-supplied spec.
    /// `local` is skipped from JSON so the envelope stays `{branch,upstream}`.
    #[serde(rename = "set-upstream")]
    SetUpstream {
        branch: String,
        upstream: String,
        #[serde(skip_serializing)]
        local: bool,
    },
    /// `-u <branch> <branch>` (self-upstream): warning only, no config write.
    #[serde(rename = "set-upstream-unchanged")]
    SetUpstreamUnchanged { branch: String },
    /// `--unset-upstream` succeeded.
    #[serde(rename = "unset-upstream")]
    UnsetUpstream { branch: String },
    /// `--edit-description` succeeded. `set` is true when a non-empty
    /// description was stored, false when the (empty) buffer unset it.
    #[serde(rename = "edit-description")]
    EditDescription { branch: String, set: bool },
    /// `--show-current` result. `detached` is true when HEAD is detached;
    /// `name` is `None` in that case.
    #[serde(rename = "show-current")]
    ShowCurrent {
        name: Option<String>,
        detached: bool,
        commit: Option<String>,
    },
    /// `--delete-merged` (with optional `--dry-run`) result.
    #[serde(rename = "delete-merged")]
    DeleteMerged {
        dry_run: bool,
        deleted: Vec<BranchDeleteMergedEntry>,
        #[serde(skip_serializing)]
        skipped_by_config: Vec<String>,
    },
}

/// One branch selected by `libra branch --delete-merged`.
#[derive(Debug, Clone, Serialize)]
pub struct BranchDeleteMergedEntry {
    pub name: String,
    pub commit: String,
}

impl BranchOutput {
    fn mutated_repo_state(&self) -> bool {
        match self {
            Self::Create { .. }
            | Self::Reset { .. }
            | Self::Delete { .. }
            | Self::Rename { .. }
            | Self::Copy { .. }
            | Self::SetUpstream { .. }
            | Self::UnsetUpstream { .. }
            | Self::EditDescription { .. } => true,
            Self::DeleteMerged {
                dry_run, deleted, ..
            } => !*dry_run && !deleted.is_empty(),
            Self::List { .. } | Self::SetUpstreamUnchanged { .. } | Self::ShowCurrent { .. } => {
                false
            }
        }
    }
}

/// One row in [`BranchOutput::List`]. `display_name` carries the colorised
/// label for the human renderer and is omitted from JSON.
#[derive(Debug, Clone, Serialize)]
pub struct BranchListEntry {
    pub name: String,
    pub current: bool,
    /// True when this local branch is currently checked out in ANOTHER linked
    /// or main worktree (Git's `+ ` marker and `color.branch.worktree`).
    #[serde(skip_serializing)]
    pub checked_out_worktree: bool,
    pub commit: String,
    #[serde(skip_serializing)]
    pub display_name: String,
    /// Uncolored human label (used by the `--column` layout). Omitted from JSON.
    #[serde(skip_serializing)]
    pub plain_name: String,
    /// For symbolic refs (`refs/heads/*` symrefs and `refs/remotes/*/HEAD`),
    /// the resolved canonical target refname (drives `%(symref)` in `--format`
    /// and ` -> <short>` rendering in non-verbose human output). Omitted from JSON.
    #[serde(skip_serializing)]
    pub symref_target: Option<String>,
}

// action options are mutually exclusive with query options
// query options can be combined
pub const BRANCH_DIFF_EXAMPLES: &str = "\
EXAMPLES:
    libra branch diff                     Current branch vs its upstream
    libra branch diff main                What the current branch changes vs main
    libra branch diff main feature       What feature changes vs main (diff main..feature)
    libra branch diff --merge-base main feature   Three-dot: merge-base(main,feature)..feature
    libra branch diff main -- src/       Limit to a path
    libra branch diff main --stat        Diffstat only

NOTES:
    Tip-to-tip only — the working tree is never involved. Full diff options
    live on `libra diff <base>..<branch>`. Exit 0 even with differences
    (use --exit-code for 1-on-diff).";

/// Branch verbs (Libra extensions to the flat Git-style flag surface).
#[derive(clap::Subcommand, Debug)]
pub enum BranchSubcommand {
    /// Show what a branch changes relative to a base (tip-to-tip diff;
    /// reuses the diff engine — Lore's `branch diff`).
    #[command(after_help = BRANCH_DIFF_EXAMPLES)]
    Diff(BranchDiffArgs),
    /// Move a branch tip to a target commit without touching the worktree
    /// (Lore's `branch reset`; enforces protect/archive metadata).
    #[command(after_help = BRANCH_RESET_EXAMPLES)]
    Reset(BranchResetArgs),
}

pub const BRANCH_RESET_EXAMPLES: &str = "\
EXAMPLES:
    libra branch reset feature main~2     Move feature's tip to main~2
    libra branch reset hotfix abc123      Move hotfix to a commit by OID prefix
    libra metadata set --branch rel protect true    Protect rel from resets
    libra metadata unset --branch rel protect       Lift the protection

NOTES:
    The index and working tree are NEVER touched — resetting the CURRENTLY
    checked-out branch is refused (use `libra reset` for that). Protected or
    archived branches (metadata) refuse with LBR-POLICY-001; there is no
    --force — lift the flag explicitly, reset, then re-protect (auditable).
    A reflog entry is written for the moved branch.";

#[derive(Parser, Debug)]
pub struct BranchResetArgs {
    /// The LOCAL branch whose tip to move.
    #[clap(value_name = "BRANCH")]
    pub branch: String,

    /// The commit-ish to move it to (branch, tag, OID prefix, HEAD~n, …).
    #[clap(value_name = "TARGET")]
    pub target: String,
}

#[derive(Parser, Debug)]
pub struct BranchDiffArgs {
    /// The base (old side). Defaults to the current branch's upstream.
    #[clap(value_name = "BASE")]
    pub base: Option<String>,

    /// The branch (new side). Defaults to the current branch.
    #[clap(value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Three-dot semantics: diff from merge-base(BASE, BRANCH) to BRANCH
    /// (mirrors `git diff --merge-base`).
    #[clap(long = "merge-base")]
    pub merge_base: bool,

    /// Exit 1 when differences exist (0 when clean), like `diff --exit-code`.
    #[clap(long = "exit-code")]
    pub exit_code: bool,

    /// Show a diffstat instead of the patch.
    #[clap(long)]
    pub stat: bool,

    /// Show only names of changed files.
    #[clap(long = "name-only", conflicts_with = "name_status")]
    pub name_only: bool,

    /// Show names and status letters of changed files.
    #[clap(long = "name-status")]
    pub name_status: bool,

    /// Limit the diff to the given paths (always after `--`).
    #[clap(last = true, value_name = "PATH")]
    pub paths: Vec<String>,
}

/// `--track[=direct|inherit]` mode for branch creation (ADR-HF-08).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchTrackMode {
    Direct,
    Inherit,
}

pub(crate) fn parse_track_mode(raw: &str) -> Result<BranchTrackMode, String> {
    match raw {
        "direct" => Ok(BranchTrackMode::Direct),
        "inherit" => Ok(BranchTrackMode::Inherit),
        other => Err(format!(
            "invalid tracking mode '{other}'; expected 'direct' or 'inherit'"
        )),
    }
}

/// Sentinel stored by clap when `-m`/`-M` is given without inline values
/// (e.g. `branch -m -f old new`), distinguished from any valid branch name
/// without embedding a NUL byte (Redb rejects NUL bytes in operation metadata).
pub(crate) const RENAME_FLAG_SENTINEL: &str = "\x1f";

/// Sentinel stored by clap when bare `--abbrev` is passed without `=<n>`.
const BARE_ABBREV_SENTINEL: &str = "\0";

/// Resolved human `-v`/`-vv` object ID display width for `libra branch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchVerboseAbbrev {
    /// Truncate object IDs to `width` hex characters (clamped to OID length).
    Width(usize),
    /// Show the full object ID (`--no-abbrev`, `--abbrev=0`, `core.abbrev=no`).
    Full,
}

/// Parsed `--sort` / `--no-sort` CLI sequence preserving exact left-to-right
/// precedence (BR-18 / BR-19): every `--no-sort` clears all earlier `--sort`
/// keys AND marks configured `branch.sort` as cancelled, while subsequent
/// `--sort <key>` flags append new keys without re-enabling `branch.sort`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BranchSortCliArgs {
    /// True if `--no-sort` appeared anywhere on the command line (cancelling
    /// configured `branch.sort`).
    pub cleared_config: bool,
    /// `--sort` keys that appeared after the last `--no-sort` (in CLI order).
    pub keys: Vec<String>,
}

impl clap::FromArgMatches for BranchSortCliArgs {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let mut out = Self::default();
        out.update_from_arg_matches(matches)?;
        Ok(out)
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        let no_sort_from_cli = matches.value_source("no_sort")
            == Some(clap::parser::ValueSource::CommandLine)
            && matches.get_count("no_sort") > 0;
        let last_no_sort_idx = if no_sort_from_cli {
            matches.indices_of("no_sort").and_then(Iterator::max)
        } else {
            None
        };
        self.cleared_config = no_sort_from_cli;
        self.keys.clear();
        if let (Some(indices), Some(values)) = (
            matches.indices_of("sort"),
            matches.get_many::<String>("sort"),
        ) {
            for (idx, val) in indices.zip(values) {
                if last_no_sort_idx.is_none_or(|clear_idx| idx > clear_idx) {
                    self.keys.push(val.clone());
                }
            }
        }
        Ok(())
    }
}

impl clap::Args for BranchSortCliArgs {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg(
            clap::Arg::new("no_sort")
                .long("no-sort")
                .group("query")
                .action(clap::ArgAction::Count)
                .help(
                    "Cancel the sort keys given so far and configured `branch.sort` \
                     (Git's `--no-sort`): listing falls back to refname order. A later \
                     `--sort` re-enables sorting.",
                ),
        )
        .arg(
            clap::Arg::new("sort")
                .long("sort")
                .group("query")
                .value_name("key")
                .action(clap::ArgAction::Append)
                .help(
                    "Sort the listed branches by key: `refname` (default), `version:refname` / \
                     `v:refname` (numeric-aware), `committerdate` / `creatordate` / `authordate`, \
                     `objecttype`, `type`, `objectsize`, `objectname`, or `ahead-behind:<committish>`. \
                     A leading `-` reverses. Repeatable: later keys have higher priority and \
                     earlier keys break ties. Implies --list.",
                ),
        )
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

#[derive(Parser, Debug, Default)]
#[command(after_help = BRANCH_AFTER_HELP)]
#[command(args_conflicts_with_subcommands = true)]
#[command(group(
    ArgGroup::new("action")
        .multiple(false)
        .conflicts_with("query")
))]
#[command(group(
    ArgGroup::new("query")
        .required(false)
        .multiple(true)
        .conflicts_with("action")
))]
pub struct BranchArgs {
    /// Branch verbs (Libra extensions). NOTE: when flags make clap fall back
    /// to the positional parse, a literal `diff` in `new_branch` is refused
    /// at execute time (never silently creates a branch named `diff`).
    #[command(subcommand)]
    pub subcommand: Option<BranchSubcommand>,

    /// New branch name, or the first wildcard pattern when listing (`--list` / `-l`)
    #[clap(conflicts_with_all = [
        "delete",
        "delete_safe",
        "unset_upstream",
        "edit_description",
        "show_current",
    ])]
    pub new_branch: Option<String>,

    /// Base branch name or commit hash, or the second wildcard pattern when listing
    #[clap(requires = "new_branch")]
    pub commit_hash: Option<String>,

    /// Additional wildcard patterns when listing branches (`--list <pattern>...`)
    #[clap(requires = "commit_hash", value_name = "PATTERN")]
    pub list_patterns: Vec<String>,

    /// Reset `<new_branch>` to `<start-point>` even when it already exists, or
    /// combine with `-m`/`--move` to force-rename (Git's `-f` / `--force`).
    #[clap(short = 'f', long = "force")]
    pub force: bool,

    /// Create the branch's reflog (Git's `--create-reflog`). Branch creation
    /// and forced resets already record a reflog entry by default.
    #[clap(long = "create-reflog")]
    pub create_reflog: bool,

    /// Programmatic compatibility field for callers constructing `BranchArgs`
    /// directly; CLI `--no-sort` is parsed via `sort_cli`.
    #[clap(skip)]
    pub no_sort: bool,

    /// CLI `--sort` / `--no-sort` parser preserving left-to-right reset order.
    #[command(flatten)]
    pub sort_cli: BranchSortCliArgs,

    /// list all branches, don't include remote branches
    #[clap(short, long, group = "query")]
    pub list: bool,

    /// force delete branch
    #[clap(short = 'D', long = "delete-force", group = "action")]
    pub delete: Option<String>,

    /// safe delete branch (checks if merged before deletion)
    #[clap(short = 'd', long = "delete", group = "action")]
    pub delete_safe: Option<String>,

    /// Delete local branches whose configured upstream matches `<pattern>` and
    /// whose tip is reachable from that upstream (repeatable).
    #[clap(
        long = "delete-merged",
        group = "action",
        value_name = "pattern",
        action = clap::ArgAction::Append,
        conflicts_with_all = ["remotes", "set_upstream_to"]
    )]
    pub delete_merged: Vec<String>,

    /// With `--delete-merged`, only print which branches would be deleted.
    #[clap(long = "dry-run", overrides_with = "no_dry_run")]
    pub dry_run: bool,

    /// Cancel an earlier `--dry-run`.
    #[clap(long = "no-dry-run", overrides_with = "dry_run")]
    pub no_dry_run: bool,

    /// Set the branch's tracking information so UPSTREAM is considered its
    /// upstream. An optional positional branch name selects which local branch
    /// to configure (defaults to the current branch).
    #[clap(
        short = 'u',
        long,
        value_name = "UPSTREAM",
        conflicts_with_all = [
            "delete",
            "delete_safe",
            "unset_upstream",
            "edit_description",
            "show_current",
            "rename",
            "rename_force",
            "copy",
            "copy_force"
        ]
    )]
    pub set_upstream_to: Option<String>,

    /// When creating a branch, set up tracking (`direct`, default) or copy the
    /// start-point's upstream (`inherit`). Ignored with delete/rename/list.
    /// Mode is accepted only as `--track=direct|inherit`; `-t` / `--track`
    /// alone means `direct`.
    #[clap(
        short = 't',
        long = "track",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "direct",
        value_name = "MODE",
        value_parser = parse_track_mode,
        overrides_with = "no_track"
    )]
    pub track: Option<BranchTrackMode>,

    /// When creating a branch, do not write tracking configuration.
    #[clap(long = "no-track", overrides_with = "track")]
    pub no_track: bool,

    /// Remove the branch's upstream configuration. Defaults to current branch.
    #[clap(long = "unset-upstream", group = "action", value_name = "BRANCH", num_args = 0..=1, default_missing_value = "")]
    pub unset_upstream: Option<String>,

    /// Edit the description of a branch (defaults to the current branch) in an
    /// editor, storing it as `branch.<name>.description`. Saving an empty
    /// (comment-only) buffer unsets the description.
    #[clap(long = "edit-description", group = "action", value_name = "BRANCH", num_args = 0..=1, default_missing_value = "")]
    pub edit_description: Option<String>,

    /// show current branch
    #[clap(long, group = "action")]
    pub show_current: bool,

    /// Rename a branch. With one argument, renames the current branch. With two arguments, renames OLD_BRANCH to NEW_BRANCH. Combine with `-f`/`--force` (or use `-M`) to overwrite a non-AI-managed destination.
    #[clap(
        short = 'm',
        long = "move",
        group = "action",
        value_names = ["OLD_BRANCH", "NEW_BRANCH"],
        num_args = 0..=2,
        default_missing_value = RENAME_FLAG_SENTINEL
    )]
    pub rename: Vec<String>,

    /// Like `-m`, but overwrite an existing non-AI-managed destination branch.
    #[clap(
        short = 'M',
        long = "move-force",
        group = "action",
        value_names = ["OLD_BRANCH", "NEW_BRANCH"],
        num_args = 0..=2,
        default_missing_value = RENAME_FLAG_SENTINEL
    )]
    pub rename_force: Vec<String>,

    /// Copy a branch (and its upstream config and reflog) to a new name, keeping
    /// the original. With one argument, copies the current branch. Combine with
    /// `-f`/`--force` (or use `-C`) to overwrite an existing destination.
    #[clap(
        short = 'c',
        long = "copy",
        group = "action",
        value_names = ["OLD_BRANCH", "NEW_BRANCH"],
        num_args = 0..=2,
        default_missing_value = RENAME_FLAG_SENTINEL
    )]
    pub copy: Vec<String>,

    /// Like `-c`, but overwrite the destination branch if it already exists.
    #[clap(
        short = 'C',
        long = "copy-force",
        group = "action",
        value_names = ["OLD_BRANCH", "NEW_BRANCH"],
        num_args = 0..=2,
        default_missing_value = RENAME_FLAG_SENTINEL
    )]
    pub copy_force: Vec<String>,

    /// List remote-tracking branches, or combine with `-d`/`-D` to delete a
    /// remote-tracking branch (`<remote>/<branch>`).
    #[clap(
        short,
        long,
        conflicts_with_all = [
            "unset_upstream",
            "edit_description",
            "show_current",
            "rename",
            "rename_force",
            "copy",
            "copy_force",
            "set_upstream_to"
        ]
    )]
    pub remotes: bool,

    /// show all branches (includes local and remote)
    #[clap(short, long, group = "query")]
    pub all: bool,

    /// Only list branches which contain the specified commit (HEAD if not specified). Implies --list.
    #[clap(long, group = "query", alias = "with", value_name = "commit", num_args = 0..=1, default_missing_value = "HEAD", action = clap::ArgAction::Append)]
    pub contains: Vec<String>,

    /// Only list branches which don’t contain the specified commit (HEAD if not specified). Implies --list.
    #[clap(long, group = "query", alias = "without", value_name = "commit", num_args = 0..=1, default_missing_value = "HEAD", action = clap::ArgAction::Append)]
    pub no_contains: Vec<String>,

    /// Only list branches pointing at the given object. Implies --list.
    #[clap(long = "points-at", group = "query", value_name = "object")]
    pub points_at: Option<String>,

    /// Only list branches already merged into any of the specified commits (HEAD if not specified). Repeatable; implies --list.
    #[clap(long, group = "query", value_name = "commit", num_args = 0..=1, default_missing_value = "HEAD", action = clap::ArgAction::Append)]
    pub merged: Option<Vec<String>>,

    /// Only list branches not yet merged into any of the specified commits (HEAD if not specified). Repeatable; implies --list.
    #[clap(long = "no-merged", group = "query", value_name = "commit", num_args = 0..=1, default_missing_value = "HEAD", action = clap::ArgAction::Append)]
    pub no_merged: Option<Vec<String>>,

    /// Only list local branches whose configured upstream matches `<pattern>`
    /// (a branch name or wildcard pattern). Repeatable (union); implies --list.
    #[clap(
        long = "forked",
        group = "query",
        value_name = "pattern",
        action = clap::ArgAction::Append
    )]
    pub forked: Vec<String>,

    /// Programmatic compatibility field for callers constructing `BranchArgs`
    /// directly; CLI `--sort` is parsed via `sort_cli`.
    #[clap(skip)]
    pub sort: Option<Vec<String>>,

    /// Sorting and name comparisons ignore case where applicable.
    #[clap(short = 'i', long = "ignore-case")]
    pub ignore_case: bool,

    /// Render each branch with a for-each-ref format string (e.g.
    /// `%(refname:short)` / `%(objectname:short)` / `%(HEAD)` / `%(upstream)`).
    /// Replaces the default `* name` listing (and `-v`/`--column`). Implies
    /// --list.
    #[clap(long, group = "query", value_name = "format")]
    pub format: Option<String>,

    /// Do not print a newline after formatted refs that expand to an empty
    /// string (Git's `--omit-empty`). Implies --list.
    #[clap(long = "omit-empty", group = "query")]
    pub omit_empty: bool,

    /// Display the branch list in columns. Modes: `always`, `auto` (only when
    /// stdout is a terminal), `never`. Bare `--column` means `always`.
    #[clap(long, num_args = 0..=1, default_missing_value = "always", value_name = "MODE", overrides_with = "no_column")]
    pub column: Option<String>,

    /// Do not display the branch list in columns (equivalent to
    /// `--column=never`), countermanding an earlier `--column` (last one on the
    /// command line wins), matching `git branch --no-column`. Branches list one
    /// per line by default, so on its own this is a no-op.
    #[clap(long = "no-column", overrides_with = "column")]
    pub no_column: bool,

    /// Show the sha1 and commit subject line for each branch (`-v`). Repeat
    /// (`-vv`) to also show the upstream-tracking segment
    /// `[<upstream>: ahead N, behind M]` for branches with a configured upstream.
    #[clap(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Abbreviate object IDs in `-v`/`-vv` human output to `<n>` hex characters
    /// (default 7; `0` shows full object IDs). Overrides `core.abbrev`.
    #[clap(
        long = "abbrev",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = BARE_ABBREV_SENTINEL,
        value_name = "n",
        overrides_with = "no_abbrev"
    )]
    pub abbrev: Option<String>,

    /// Show full object IDs in `-v`/`-vv` human output (equivalent to
    /// `--abbrev=0`). Overrides `core.abbrev` and any earlier `--abbrev`.
    #[clap(long = "no-abbrev", overrides_with = "abbrev")]
    pub no_abbrev: bool,

    /// Explicit Git-compatibility opt-in for `branch -m`: renames only the
    /// currently checked-out `main` branch to a new, valid, non-reserved branch
    /// name with the stricter compatibility checks.
    #[clap(long = "git-compat")]
    pub git_compat: bool,
}

impl BranchArgs {
    /// True when `--no-sort` was passed (cancelling configured `branch.sort`).
    fn effective_no_sort(&self) -> bool {
        self.no_sort || self.sort_cli.cleared_config
    }

    /// Effective CLI `--sort` keys in CLI order (after the last `--no-sort`).
    fn effective_cli_sort_keys(&self) -> Vec<&str> {
        let mut keys = Vec::new();
        if let Some(direct) = &self.sort {
            keys.extend(direct.iter().map(String::as_str));
        }
        keys.extend(self.sort_cli.keys.iter().map(String::as_str));
        keys
    }

    /// True when flags explicitly or implicitly request branch listing.
    fn implies_list_mode(&self) -> bool {
        self.list
            || !self.contains.is_empty()
            || !self.no_contains.is_empty()
            || self.points_at.is_some()
            || self.merged.as_ref().is_some_and(|v| !v.is_empty())
            || self.no_merged.as_ref().is_some_and(|v| !v.is_empty())
            || !self.forked.is_empty()
            || !self.effective_cli_sort_keys().is_empty()
            || self.effective_no_sort()
            || self.format.is_some()
            || self.omit_empty
    }

    /// True when `-m`/`--move` or `-M`/`--move-force` was requested.
    fn is_rename_mode(&self) -> bool {
        !self.rename.is_empty() || !self.rename_force.is_empty()
    }

    /// True when rename should force-overwrite (`-M`/`--move-force` or `-m -f`).
    fn is_force_rename(&self) -> bool {
        !self.rename_force.is_empty() || self.force
    }

    /// Collect the `[<old>] <new>` arguments for `-m`/`-M`, merging inline flag
    /// values with trailing positionals (as in `branch -m -f old new`).
    fn collected_rename_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for raw in self.rename.iter().chain(self.rename_force.iter()) {
            if raw != RENAME_FLAG_SENTINEL {
                out.push(raw.clone());
            }
        }
        if let Some(first) = &self.new_branch {
            out.push(first.clone());
        }
        if let Some(second) = &self.commit_hash {
            out.push(second.clone());
        }
        out.extend(self.list_patterns.iter().cloned());
        out
    }

    /// True when `-c`/`--copy` or `-C`/`--copy-force` was requested.
    fn is_copy_mode(&self) -> bool {
        !self.copy.is_empty() || !self.copy_force.is_empty()
    }

    /// True when copy should force-overwrite (`-C`/`--copy-force` or `-c -f`).
    fn is_force_copy(&self) -> bool {
        !self.copy_force.is_empty() || self.force
    }

    /// Collect the `[<old>] <new>` arguments for `-c`/`-C`, merging inline flag
    /// values with trailing positionals (as in `branch -c -f old new`).
    fn collected_copy_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for raw in self.copy.iter().chain(self.copy_force.iter()) {
            if raw != RENAME_FLAG_SENTINEL {
                out.push(raw.clone());
            }
        }
        if let Some(first) = &self.new_branch {
            out.push(first.clone());
        }
        if let Some(second) = &self.commit_hash {
            out.push(second.clone());
        }
        out.extend(self.list_patterns.iter().cloned());
        out
    }

    /// Positional arguments interpreted as wildcard patterns in list mode.
    fn positional_list_patterns(&self) -> Vec<&str> {
        let mut patterns = Vec::new();
        if let Some(first) = self.new_branch.as_deref() {
            patterns.push(first);
        }
        if let Some(second) = self.commit_hash.as_deref() {
            patterns.push(second);
        }
        patterns.extend(self.list_patterns.iter().map(String::as_str));
        patterns
    }
}
/// Fire-and-forget entry: prints the rendered error to stderr but does not
/// signal exit code.
/// `branch reset` (lore.md §1.13): move a LOCAL branch tip to a target
/// commit through the authoritative SQLite transaction — reference update +
/// branch reflog entry — WITHOUT touching the index or worktree. The first
/// enforcement consumer of the 1.5 protect/archive metadata: both flags are
/// re-checked fail-closed INSIDE the transaction (a metadata read error or a
/// concurrently-set flag rolls back before any write), and the checked-out
/// branch is re-checked in-txn too (a concurrent `switch` cannot slip a
/// phantom-staged-diff state through). No `--force`: lift the flag
/// explicitly via `metadata unset`, reset, re-protect — auditable.
async fn execute_reset_safe(args: BranchResetArgs, output: &OutputConfig) -> CliResult<()> {
    crate::utils::util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let branch = args.branch.clone();

    if crate::internal::branch::is_ai_managed_branch(&branch) {
        return Err(CliError::failure(format!(
            "branch '{branch}' is AI-managed; refusing to reset it"
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
    }
    // Existence (with suggestions) + current-branch preflights (UX; both are
    // re-verified authoritatively inside the txn).
    let existing = Branch::find_branch_result(&branch, None)
        .await
        .map_err(map_branch_store_error)
        .map_err(CliError::from)?;
    let Some(_) = existing else {
        return Err(CliError::from(branch_not_found_error(&branch).await));
    };
    if let Head::Branch(current) = Head::current().await
        && current == branch
    {
        return Err(CliError::from(BranchError::ResetCurrentBranch(branch)));
    }
    // Part C W0 (§C.11): refuse to reset a branch checked out in ANOTHER
    // worktree — moving its tip would silently diverge that worktree's working
    // tree from its branch. The current worktree's branch is caught above.
    if let Some(other) = checked_out_elsewhere_or_refuse(&branch).await? {
        return Err(CliError::from(BranchError::CheckedOutElsewhere(
            "reset", branch, other,
        )));
    }
    // Target must resolve AND load as a commit — a ref is never pointed at a
    // missing or non-commit object.
    let target_commit = get_target_commit(&args.target).await.map_err(|_| {
        CliError::fatal(format!("cannot resolve target '{}'", args.target))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;
    let _: Commit = load_object(&target_commit).map_err(|error| {
        CliError::fatal(format!(
            "target '{}' does not point at a loadable commit: {error}",
            args.target
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;
    // Preflight policy checks (friendly errors; authoritative re-check in-txn).
    match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let meta = crate::storage::runtime::open_current_repo_metadata_store_read_only()
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to read branch policy metadata: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            if crate::internal::metadata::MetadataKv::is_protected_with_store(&*meta, &branch)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to read branch policy metadata: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            {
                return Err(CliError::from(BranchError::Protected(branch)));
            }
            if crate::internal::metadata::MetadataKv::is_archived_with_store(&*meta, &branch)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to read branch policy metadata: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            {
                return Err(CliError::from(BranchError::Archived(branch)));
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            if crate::internal::metadata::MetadataKv::is_protected_with_conn(&db, &branch)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to read branch policy metadata: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            {
                return Err(CliError::from(BranchError::Protected(branch)));
            }
            if crate::internal::metadata::MetadataKv::is_archived_with_conn(&db, &branch)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to read branch policy metadata: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            {
                return Err(CliError::from(BranchError::Archived(branch)));
            }
        }
    }

    let new_commit = target_commit.to_string();
    record_branch_reset_operation_digest(&branch, &new_commit).await?;
    let old_commit = match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let meta = crate::storage::runtime::open_current_repo_metadata_store_read_only()
                .await
                .map_err(|e| CliError::fatal(format!("branch reset metadata failed: {e}")))?;
            if crate::internal::metadata::MetadataKv::is_protected_with_store(&*meta, &branch)
                .await
                .map_err(|e| CliError::fatal(format!("policy metadata read failed: {e}")))?
            {
                return Err(CliError::from(BranchError::Protected(branch)));
            }
            if crate::internal::metadata::MetadataKv::is_archived_with_store(&*meta, &branch)
                .await
                .map_err(|e| CliError::fatal(format!("policy metadata read failed: {e}")))?
            {
                return Err(CliError::from(BranchError::Archived(branch)));
            }
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| CliError::fatal(format!("branch reset store failed: {e}")))?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|e| CliError::fatal(format!("branch reset config failed: {e}")))?;
            let scope = WorktreeScope::for_request();
            if let Ok(Head::Branch(current)) =
                Head::current_for_scope_result_with_store(&*git_store, &scope).await
                && current == branch
            {
                return Err(CliError::from(BranchError::ResetCurrentBranch(branch)));
            }
            let live = Branch::find_branch_result_with_store(&*git_store, &branch, None)
                .await
                .map_err(|e| CliError::fatal(format!("branch reset failed: {e}")))?
                .ok_or_else(|| {
                    CliError::fatal(format!("branch '{branch}' vanished mid-reset"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            let context = crate::internal::reflog::ReflogContext {
                old_oid: live.commit.to_string(),
                new_oid: target_commit.to_string(),
                action: crate::internal::reflog::ReflogAction::Reset {
                    target: args.target.clone(),
                },
            };
            let reflog_write = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*config_store,
                &context,
                &format!("refs/heads/{branch}"),
            )
            .await
            .map_err(|e| {
                CliError::fatal(format!("branch reset failed: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let key = crate::storage::git_store::RefKey::LocalBranch {
                name: branch.clone(),
            };
            let expected = crate::storage::git_store::RefTarget::Direct(live.commit.to_string());
            let new_target =
                crate::storage::git_store::RefTarget::Direct(target_commit.to_string());
            let outcome = git_store
                .update_ref_cas(&key, Some(&expected), Some(&new_target), &[reflog_write])
                .await
                .map_err(|e| {
                    CliError::fatal(format!("branch reset failed: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            if !matches!(
                outcome,
                crate::storage::git_store::RefCasOutcome::Applied { .. }
            ) {
                return Err(CliError::fatal(format!(
                    "branch reset failed: concurrent update on '{branch}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            live.commit.to_string()
        }
        crate::storage::StorageBackendKind::Sqlite => {
            // Sentinel prefixes preserve the TYPED refusal through DbErr::Custom so a
            // race-window refusal still surfaces as LBR-POLICY-001 / the current-
            // branch message rather than a generic storage error.
            const SENTINEL_PROTECTED: &str = "LIBRA_POLICY_PROTECTED:";
            const SENTINEL_ARCHIVED: &str = "LIBRA_POLICY_ARCHIVED:";
            const SENTINEL_CURRENT: &str = "LIBRA_RESET_CURRENT:";
            let branch_for_txn = branch.clone();
            let target_for_txn = args.target.clone();
            let new_for_txn = target_commit;
            let database = crate::internal::db::get_db_conn_instance().await;
            let transaction = crate::internal::db::begin_write_transaction(&database)
                .await
                .map_err(|error| {
                    CliError::fatal(format!("branch reset transaction failed: {error}"))
                })?;
            let result = async {
                // Authoritative, fail-closed policy gate (the 1.5 contract).
                let protected = crate::internal::metadata::MetadataKv::is_protected_with_conn(
                    &transaction,
                    &branch_for_txn,
                )
                .await
                .map_err(|e| DbErr::Custom(format!("policy metadata read failed: {e}")))?;
                if protected {
                    return Err(DbErr::Custom(format!(
                        "{SENTINEL_PROTECTED}{branch_for_txn}"
                    )));
                }
                let archived = crate::internal::metadata::MetadataKv::is_archived_with_conn(
                    &transaction,
                    &branch_for_txn,
                )
                .await
                .map_err(|e| DbErr::Custom(format!("policy metadata read failed: {e}")))?;
                if archived {
                    return Err(DbErr::Custom(format!(
                        "{SENTINEL_ARCHIVED}{branch_for_txn}"
                    )));
                }
                if let Head::Branch(current) = Head::current_with_conn(&transaction).await
                    && current == branch_for_txn
                {
                    return Err(DbErr::Custom(format!("{SENTINEL_CURRENT}{branch_for_txn}")));
                }
                let live =
                    Branch::find_branch_result_with_conn(&transaction, &branch_for_txn, None)
                        .await
                        .map_err(|e| DbErr::Custom(e.to_string()))?
                        .ok_or_else(|| {
                            DbErr::Custom(format!("branch '{branch_for_txn}' vanished mid-reset"))
                        })?;
                Branch::update_branch_with_conn(
                    &transaction,
                    &branch_for_txn,
                    &new_for_txn.to_string(),
                    None,
                )
                .await?;
                let context = crate::internal::reflog::ReflogContext {
                    old_oid: live.commit.to_string(),
                    new_oid: new_for_txn.to_string(),
                    action: crate::internal::reflog::ReflogAction::Reset {
                        target: target_for_txn,
                    },
                };
                crate::internal::reflog::Reflog::insert_single_entry(
                    &transaction,
                    &context,
                    &format!("refs/heads/{branch_for_txn}"),
                )
                .await
                .map_err(|e| DbErr::Custom(format!("reflog write failed: {e}")))?;
                Ok::<String, DbErr>(live.commit.to_string())
            }
            .await;
            match result {
                Ok(old_commit) => {
                    transaction.commit().await.map_err(|error| {
                        CliError::fatal(format!("branch reset commit failed: {error}"))
                    })?;
                    old_commit
                }
                Err(error) => {
                    let _ = transaction.rollback().await;
                    let text = error.to_string();
                    if let Some(name) = text.split(SENTINEL_PROTECTED).nth(1) {
                        return Err(CliError::from(BranchError::Protected(name.to_string())));
                    }
                    if let Some(name) = text.split(SENTINEL_ARCHIVED).nth(1) {
                        return Err(CliError::from(BranchError::Archived(name.to_string())));
                    }
                    if let Some(name) = text.split(SENTINEL_CURRENT).nth(1) {
                        return Err(CliError::from(BranchError::ResetCurrentBranch(
                            name.to_string(),
                        )));
                    }
                    return Err(CliError::fatal(format!("branch reset failed: {text}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
    };

    let reset_output = BranchOutput::Reset {
        name: branch,
        old_commit,
        new_commit,
        target: args.target,
    };
    render_branch_output(
        &reset_output,
        output,
        None,
        0,
        None,
        false,
        BranchVerboseAbbrev::Width(crate::utils::text::SHORT_HASH_LEN),
    )
    .await?;
    if reset_output.mutated_repo_state() {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_BRANCH).await;
    }
    Ok(())
}

async fn record_branch_reset_operation_digest(branch: &str, new_commit: &str) -> CliResult<()> {
    let Some(operation_id) = current_operation_id() else {
        return Ok(());
    };

    let payload = format!("reset\0{branch}\0{new_commit}");
    let args_digest = format!("sha256:{}", hex::encode(Sha256::digest(payload.as_bytes())));
    let scope = WorktreeScope::for_request();
    let worktree_id = scope.storage_key();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| CliError::fatal(format!("failed to detect repository backend: {error}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository identity: {error}"))
                })?;
            let repo_id = RepoIdentity::resolve_with_store(&*config_store)
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository identity: {error}"))
                })?;
            let state_store = crate::storage::runtime::open_current_git_state_store_read_write()
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to open operation log: {error}"))
                })?;
            if let Some(previous_operation) = store::find_recent_success_by_args_digest_with_store(
                &*state_store,
                repo_id.as_str(),
                worktree_id,
                "branch",
                &args_digest,
            )
            .await
            .map_err(|error| CliError::fatal(format!("failed to read operation log: {error}")))?
            {
                return Err(CliError::fatal(format!(
                    "duplicate operation: branch reset matches recent operation {previous_operation}"
                )));
            }
            store::update_operation_args_digest_with_store(
                &*state_store,
                repo_id.as_str(),
                &operation_id,
                &args_digest,
            )
            .await
            .map_err(|error| CliError::fatal(format!("failed to update operation log: {error}")))?;
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let database = get_db_conn_instance().await;
            let repo_id = RepoIdentity::resolve(&database).await.map_err(|error| {
                CliError::fatal(format!("failed to read repository identity: {error}"))
            })?;
            if let Some(previous_operation) = store::find_recent_success_by_args_digest(
                &database,
                repo_id.as_str(),
                worktree_id,
                "branch",
                &args_digest,
            )
            .await
            .map_err(|error| CliError::fatal(format!("failed to read operation log: {error}")))?
            {
                return Err(CliError::fatal(format!(
                    "duplicate operation: branch reset matches recent operation {previous_operation}"
                )));
            }
            store::update_operation_args_digest(
                &database,
                repo_id.as_str(),
                &operation_id,
                &args_digest,
            )
            .await
            .map_err(|error| CliError::fatal(format!("failed to update operation log: {error}")))?;
        }
    }
    Ok(())
}

/// `branch diff` (lore.md §1.12): thin sugar over the diff engine — resolve
/// branch-flavored defaults, then delegate. Tip-to-tip only (the working
/// tree is never involved), byte-identical output to `libra diff BASE..BRANCH`.
async fn execute_diff_safe(args: BranchDiffArgs, output: &OutputConfig) -> CliResult<()> {
    crate::utils::util::require_repo().map_err(|_| CliError::repo_not_found())?;

    // Subject (new side): explicit or the current branch.
    let subject = match &args.branch {
        Some(explicit) => explicit.clone(),
        None => match Head::current().await {
            Head::Branch(name) => name,
            Head::Detached(_) => {
                if args.base.is_some() && args.branch.is_some() {
                    unreachable!("both sides explicit");
                }
                return Err(CliError::from(BranchError::DetachedHead));
            }
        },
    };
    // Base (old side): explicit or the current branch's upstream.
    let base = match &args.base {
        Some(explicit) => explicit.clone(),
        None => {
            let current = match Head::current().await {
                Head::Branch(name) => name,
                Head::Detached(_) => return Err(CliError::from(BranchError::DetachedHead)),
            };
            // Propagate real config-store failures — only a genuine ABSENCE
            // of tracking config gets the setup hint.
            let remote = ConfigKv::get(&format!("branch.{current}.remote"))
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read branch.{current}.remote: {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .map(|entry| entry.value);
            let merge = ConfigKv::get(&format!("branch.{current}.merge"))
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read branch.{current}.merge: {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .map(|entry| entry.value);
            match (remote, merge) {
                (Some(remote), Some(merge)) => {
                    let merge_short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
                    format_upstream_ref(&remote, merge_short)
                }
                _ => {
                    return Err(CliError::failure(format!(
                        "there is no tracking information for branch '{current}'"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("set one with 'libra branch --set-upstream-to=<remote>/<branch>'")
                    .with_hint(
                        "or name the base explicitly: 'libra branch diff <base> [<branch>]'",
                    ));
                }
            }
        }
    };
    // Branch-flavored preflight: convert unknown sides into the branch UX
    // (with the levenshtein suggestion) BEFORE delegating. On success the
    // ORIGINAL strings are forwarded (the engine re-resolves identically).
    for side in [&base, &subject] {
        if get_target_commit(side).await.is_err() {
            return Err(CliError::from(branch_not_found_error(side).await));
        }
    }

    let mut argv: Vec<String> = vec!["diff".to_string()];
    if args.merge_base {
        // Three-dot: reuse the engine's own merge-base computation and
        // NoMergeBase error. Refnames cannot contain '..', so the glued
        // form cannot mis-split.
        argv.push(format!("{base}...{subject}"));
    } else {
        // --old/--new route: skips the revision/path ambiguity walk entirely
        // (a file named like the branch cannot shadow it).
        argv.push("--old".to_string());
        argv.push(base);
        argv.push("--new".to_string());
        argv.push(subject);
    }
    if args.exit_code {
        argv.push("--exit-code".to_string());
    }
    if args.stat {
        argv.push("--stat".to_string());
    }
    if args.name_only {
        argv.push("--name-only".to_string());
    }
    if args.name_status {
        argv.push("--name-status".to_string());
    }
    crate::command::diff_plumbing::push_paths(&mut argv, &args.paths);
    crate::command::diff_plumbing::delegate_to_diff(argv, output, None).await
}

pub async fn execute(args: BranchArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Structured entry: returns [`CliResult`] for the dispatcher.
///
/// Functional scope:
/// - Runs `run_branch` then forwards to `render_branch_output`.
///
/// Boundary conditions:
/// - All `BranchError` variants are mapped to [`CliError`] via the
///   `From` impl which sets stable codes and hints.
pub async fn execute_safe(args: BranchArgs, output: &OutputConfig) -> CliResult<()> {
    match args.subcommand {
        Some(BranchSubcommand::Diff(diff_args)) => {
            return execute_diff_safe(diff_args, output).await;
        }
        Some(BranchSubcommand::Reset(reset_args)) => {
            return execute_reset_safe(reset_args, output).await;
        }
        None => {}
    }
    if args.dry_run && args.delete_merged.is_empty() {
        return Err(CliError::fatal("--dry-run requires --delete-merged")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }
    // Reserved verb guard: when flags force clap into the positional parse
    // (`branch -v diff`, `branch --no-column diff main`, …), the `diff` token
    // lands in `new_branch` — refuse rather than silently create a branch
    // literally named `diff` (documented; escape hatch: `libra switch -c diff`).
    // List mode and `--delete-merged` treat positionals as wildcard patterns,
    // so `branch --list diff` and `branch --delete-merged origin/main diff` are allowed.
    if !args.implies_list_mode()
        && args.delete_merged.is_empty()
        && !args.remotes
        && !args.all
        && !args.is_rename_mode()
        && !args.is_copy_mode()
        && let Some(verb @ ("diff" | "reset")) = args.new_branch.as_deref()
    {
        return Err(CliError::command_usage(format!(
            "`{verb}` is a reserved branch verb here (`libra branch {verb} …`) and branch \
             flags cannot be combined with it"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint(format!(
            "to create a branch literally named `{verb}`: `libra switch -c {verb}`"
        )));
    }
    if (args.remotes || args.all) && !args.implies_list_mode() && args.new_branch.is_some() {
        return Err(CliError::fatal(
            "the -a, and -r, options to 'libra branch' do not take a branch name",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
        .with_hint("did you mean to use: -a|-r --list <pattern>?"));
    }
    // Validate the `--column` mode up front so an invalid mode is rejected
    // regardless of output path; the enable decision is recomputed at render.
    if let Some(mode) = args.column.as_deref() {
        let column_enabled = super::tag::resolve_column_enabled(mode)?;
        if column_enabled && args.verbose > 0 {
            return Err(CliError::command_usage(
                "options '--column' and '--verbose' cannot be used together",
            )
            .with_exit_code(128));
        }
    }
    // Validate explicit CLI `--abbrev` up front so bad CLI values fail closed
    // before any repository mutation or stdout output (I677-01 / ADR-I677-02).
    let cli_abbrev = parse_cli_branch_abbrev(&args).map_err(CliError::from)?;
    let result = run_branch(&args).await.map_err(CliError::from)?;
    let verbose_abbrev = if matches!(result, BranchOutput::List { .. })
        && args.verbose >= 1
        && args.format.is_none()
    {
        resolve_branch_verbose_abbrev(cli_abbrev)
            .await
            .map_err(CliError::from)?
    } else {
        cli_abbrev.unwrap_or(BranchVerboseAbbrev::Width(
            crate::utils::text::SHORT_HASH_LEN,
        ))
    };
    render_branch_output(
        &result,
        output,
        args.column.as_deref(),
        args.verbose,
        args.format.as_deref(),
        args.omit_empty,
        verbose_abbrev,
    )
    .await?;
    if result.mutated_repo_state() {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_BRANCH).await;
    }
    Ok(())
}

/// Domain error for `libra branch`.
///
/// `DelegatedCli` exists to forward already-built [`CliError`]s (typically
/// from upstream helpers like [`get_reachable_commits`]) without
/// double-wrapping their stable codes.
#[derive(Debug, thiserror::Error)]
enum BranchError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("'{0}' is not a valid branch name")]
    InvalidName(String),

    #[error("a branch named '{0}' already exists")]
    AlreadyExists(String),

    #[error(
        "cannot lock ref 'refs/heads/{target}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{target}'"
    )]
    RefNamespaceConflict { target: String, conflicting: String },

    #[error("branch '{name}' not found")]
    NotFound { name: String, similar: Vec<String> },

    /// `-d` / `--delete` missing-branch refusal. Same wording and stable
    /// code as [`Self::NotFound`], but Git exits 1 here.
    #[error("branch '{name}' not found")]
    DeleteNotFound { name: String, similar: Vec<String> },

    /// `-r -d` / `-r -D` missing remote-tracking branch refusal (BR-22 / #866).
    /// Matches Git's `remote-tracking branch '<name>' not found` (exit 1).
    #[error("remote-tracking branch '{0}' not found")]
    RemoteDeleteNotFound(String),

    #[error("branch '{0}' is protected; refusing to reset it")]
    Protected(String),

    #[error("branch '{0}' is archived; refusing to reset it")]
    Archived(String),

    #[error("cannot reset branch '{0}': it is currently checked out")]
    ResetCurrentBranch(String),

    #[error("Cannot delete the branch '{0}' which you are currently on")]
    DeleteCurrent(String),

    /// The branch is checked out in ANOTHER worktree (Part C W0 §C.11): a
    /// destructive change would leave that worktree's HEAD dangling. `.0` is the
    /// operation verb, `.1` the branch, `.2` the other worktree's id/path.
    #[error("Cannot {0} branch '{1}': it is checked out at worktree '{2}'")]
    CheckedOutElsewhere(&'static str, String, String),

    /// The branch is the original branch (`orig_head_name`) of an active
    /// `bisect` session in this or another worktree (`GIC-07` / `TC-0233`).
    #[error("cannot delete branch '{0}' used by worktree at '{1}' for bisect")]
    UsedByBisect(String, String),

    #[error("the branch '{0}' is not fully merged")]
    NotFullyMerged(String),

    #[error("the '{0}' branch is locked and cannot be modified")]
    Locked(String),

    #[error("HEAD is detached")]
    DetachedHead,

    #[error("cannot force-copy onto the currently checked-out branch '{0}'")]
    CopyOntoCurrentBranch(String),

    #[error("cannot force-rename onto the currently checked-out branch '{0}'")]
    RenameOntoCurrentBranch(String),

    #[error("refname {0} is a symbolic ref, renaming it is not supported")]
    RenameSymbolicRef(String),

    #[error("branch name required")]
    RenameMissingName,

    #[error("option 'abbrev' expects a non-negative integer, got '{0}'")]
    InvalidAbbrevValue(String),

    #[error("bad config value '{value}' for 'core.abbrev'")]
    InvalidAbbrevConfig { value: String },

    #[error("failed to read config 'core.abbrev': {detail}")]
    AbbrevConfigRead { detail: String },

    #[error("not a valid object name: '{0}'")]
    InvalidCommit(String),

    #[error("'{0}' is not a valid branch or pattern")]
    InvalidForkedPattern(String),

    #[error("unsupported sort key '{0}'")]
    InvalidSortKey(String),

    #[error("bad config value '{value}' for '{key}' (expected a for-each-ref sort key)")]
    InvalidSortConfig { key: &'static str, value: String },

    #[error("failed to read config '{key}': {detail}")]
    SortConfigRead { key: &'static str, detail: String },

    #[error("the requested upstream branch '{0}' does not exist")]
    UpstreamMissing(String),

    #[error("branch '{0}' does not exist")]
    UpstreamTargetMissing(String),

    #[error("branch '{0}' has no upstream information")]
    NoUpstream(String),

    #[error("too many arguments to set new upstream")]
    TooManyUpstreamArgs,

    #[error("cannot set up tracking information; starting point '{0}' is not a branch")]
    TrackStartNotBranch(String),

    #[error("{0}")]
    ConfigReadFailed(String),

    #[error("failed to persist branch config '{key}': {detail}")]
    ConfigWriteFailed { key: String, detail: String },

    #[error("failed to query branch storage: {0}")]
    StorageQueryFailed(String),

    #[error("{0}")]
    StoredReferenceCorrupt(String),

    #[error("failed to create branch '{branch}': {detail}")]
    CreateFailed { branch: String, detail: String },

    #[error("failed to update branch '{branch}': {detail}")]
    RefUpdateFailed { branch: String, detail: String },

    #[error("failed to delete branch '{branch}': {detail}")]
    DeleteFailed { branch: String, detail: String },

    #[error("failed to load commit {commit}: {detail}")]
    CommitLoadFailed { commit: String, detail: String },

    #[error("no editor configured for --edit-description")]
    NoEditor,

    #[error("failed to edit branch description: {0}")]
    EditorFailed(String),

    #[error("too many arguments for a rename operation")]
    RenameTooManyArgs,

    #[error("too many arguments for a copy operation")]
    CopyTooManyArgs,

    #[error("too many arguments")]
    CreateTooManyArgs,

    #[error("{0}")]
    GitCompatUnsupported(String),

    #[error(transparent)]
    DelegatedCli(#[from] CliError),
}

impl From<BranchError> for CliError {
    fn from(error: BranchError) -> Self {
        match error {
            BranchError::NotInRepo => CliError::repo_not_found(),
            BranchError::Protected(name) => {
                CliError::fatal(format!("branch '{name}' is protected; refusing to reset it"))
                    .with_stable_code(StableErrorCode::PolicyRefUpdateBlocked)
                    .with_hint(format!(
                        "lift it explicitly: 'libra metadata unset --branch {name} protect', \
                         reset, then re-protect (auditable; there is no --force)"
                    ))
            }
            BranchError::Archived(name) => {
                CliError::fatal(format!("branch '{name}' is archived; refusing to reset it"))
                    .with_stable_code(StableErrorCode::PolicyRefUpdateBlocked)
                    .with_hint(format!(
                        "unarchive first: 'libra metadata unset --branch {name} archive'"
                    ))
            }
            BranchError::ResetCurrentBranch(name) => {
                CliError::fatal(format!(
                    "cannot reset branch '{name}': it is currently checked out"
                ))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "use 'libra reset [--soft|--mixed|--hard] <target>' to move the checked-out \
                     branch (it updates HEAD, index and worktree consistently)",
                )
            }
            BranchError::InvalidName(name) => {
                CliError::fatal(format!("'{name}' is not a valid branch name"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(
                        "branch names cannot contain spaces, '..', '@{', or control characters.",
                    )
            }
            BranchError::AlreadyExists(name) => {
                CliError::fatal(format!("a branch named '{name}' already exists"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint("delete it first or choose a different name.")
            }
            BranchError::RefNamespaceConflict {
                target,
                conflicting,
            } => CliError::fatal(format!(
                "cannot lock ref 'refs/heads/{target}': 'refs/heads/{conflicting}' exists; cannot create 'refs/heads/{target}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
            BranchError::NotFound { name, similar } => {
                let mut err = CliError::fatal(format!("branch '{name}' not found"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra branch -l' to list branches");
                for suggestion in similar {
                    err = err.with_hint(format!("did you mean '{suggestion}'?"));
                }
                err
            }
            BranchError::DeleteNotFound { name, similar } => {
                let mut err = CliError::failure(format!("branch '{name}' not found"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_exit_code(1)
                    .with_hint("use 'libra branch -l' to list branches");
                for suggestion in similar {
                    err = err.with_hint(format!("did you mean '{suggestion}'?"));
                }
                err
            }
            BranchError::RemoteDeleteNotFound(name) => {
                CliError::failure(format!("remote-tracking branch '{name}' not found"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_exit_code(1)
            }
            BranchError::DeleteCurrent(name) => CliError::failure(format!(
                "Cannot delete the branch '{name}' which you are currently on"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(1)
            .with_hint("switch to another branch first."),
            // §C.13: "branch checked out in another worktree" is a
            // CONFLICT, carrying the occupying worktree's id — not a
            // generic "unsupported", which tells the user nothing about
            // what to do next.
            BranchError::CheckedOutElsewhere(verb, name, other) => CliError::fatal(format!(
                "Cannot {verb} branch '{name}': it is checked out at worktree '{other}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(
                "switch that worktree to another branch first, or run the command there",
            ),
            BranchError::UsedByBisect(name, worktree) => CliError::failure(format!(
                "cannot delete branch '{name}' used by worktree at '{worktree}' for bisect"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(1)
            .with_hint("finish or reset the bisect session first ('libra bisect reset')"),
            BranchError::NotFullyMerged(name) => {
                CliError::failure(format!("the branch '{name}' is not fully merged"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_exit_code(1)
                    .with_hint(format!(
                        "If you are sure you want to delete it, run 'libra branch -D {name}'."
                    ))
            }
            BranchError::Locked(name) => CliError::fatal(format!(
                "the '{name}' branch is locked and cannot be modified"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            BranchError::DetachedHead => CliError::fatal("HEAD is detached")
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("checkout a branch first"),
            BranchError::CopyOntoCurrentBranch(name) => CliError::fatal(format!(
                "cannot force-copy onto the currently checked-out branch '{name}'"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("switch to a different branch first, or copy to a new name"),
            BranchError::RenameOntoCurrentBranch(name) => CliError::fatal(format!(
                "cannot force-rename onto the currently checked-out branch '{name}'"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("switch to a different branch first, or rename to a different name"),
            BranchError::RenameSymbolicRef(ref_name) => CliError::failure(format!(
                "refname {ref_name} is a symbolic ref, renaming it is not supported\nfatal: branch rename failed"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
            BranchError::RenameMissingName => CliError::fatal("branch name required")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
            BranchError::InvalidAbbrevValue(raw) => CliError::command_usage(format!(
                "option 'abbrev' expects a non-negative integer, got '{raw}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments),
            BranchError::InvalidAbbrevConfig { value } => {
                CliError::command_usage(format!("bad config value '{value}' for 'core.abbrev'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            BranchError::AbbrevConfigRead { detail } => {
                CliError::fatal(format!("failed to read config 'core.abbrev': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            BranchError::InvalidCommit(target) => {
                CliError::fatal(format!("not a valid object name: '{target}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra log --oneline' to see available commits.")
            }
            BranchError::InvalidForkedPattern(pattern) => {
                CliError::fatal(format!("'{pattern}' is not a valid branch or pattern"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
            }
            BranchError::InvalidSortKey(key) => CliError::command_usage(format!(
                "unsupported sort key '{key}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(
                "supported keys: refname, version:refname (v:refname), committerdate, creatordate, authordate, objecttype, type, objectsize, objectname, ahead-behind:<committish>, each reversible with a leading '-'",
            ),
            BranchError::InvalidSortConfig { key, value } => {
                CliError::command_usage(format!(
                    "bad config value '{value}' for '{key}' (expected a for-each-ref sort key)"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(format!(
                    "fix the offending value with 'libra config {key} <key>' (e.g. refname, -committerdate, version:refname)"
                ))
            }
            BranchError::SortConfigRead { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoReadFailed),
            BranchError::UpstreamMissing(upstream) => CliError::command_usage(format!(
                "the requested upstream branch '{upstream}' does not exist"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint(
                "If you meant to set the upstream to a local branch, use -u <local-branch> \
                 or --set-upstream-to=<local-branch>. If the upstream is on a remote, \
                 run 'libra fetch' first.",
            ),
            BranchError::UpstreamTargetMissing(name) => {
                CliError::command_usage(format!("branch '{name}' does not exist"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra branch -l' to list branches")
            }
            BranchError::NoUpstream(name) => {
                CliError::fatal(format!("branch '{name}' has no upstream information"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint(format!(
                        "use 'libra branch --set-upstream-to=<upstream> {name}' to configure an upstream"
                    ))
            }
            BranchError::TooManyUpstreamArgs => {
                CliError::command_usage("too many arguments to set new upstream")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("usage: libra branch -u <upstream> [<branch>]")
            }
            BranchError::TrackStartNotBranch(start) => CliError::command_usage(format!(
                "cannot set up tracking information; starting point '{start}' is not a branch"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("use a local branch or a remote-tracking name such as origin/main"),
            BranchError::ConfigReadFailed(detail) => CliError::fatal(detail)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check whether the repository database is readable."),
            BranchError::ConfigWriteFailed { key, detail } => {
                CliError::fatal(format!("failed to persist branch config '{key}': {detail}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                    .with_hint("check whether the repository database is writable.")
            }
            BranchError::NoEditor => CliError::fatal(
                "no editor configured; set core.editor, $GIT_EDITOR, $VISUAL, or $EDITOR",
            )
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_hint("configure an editor, e.g. `libra config core.editor vim`"),
            BranchError::EditorFailed(detail) => CliError::fatal(detail)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("set core.editor/$GIT_EDITOR to a working editor command"),
            BranchError::StorageQueryFailed(detail) => {
                CliError::fatal(format!("failed to query branch storage: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            BranchError::StoredReferenceCorrupt(detail) => {
                CliError::fatal(detail).with_stable_code(StableErrorCode::RepoCorrupt)
            }
            BranchError::CreateFailed { branch, detail } => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&detail).unwrap_or_else(
                    || {
                        CliError::fatal(format!("failed to create branch '{branch}': {detail}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    },
                )
            }
            BranchError::RefUpdateFailed { branch, detail } => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&detail).unwrap_or_else(
                    || {
                        CliError::fatal(format!("failed to update branch '{branch}': {detail}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                            .with_hint("check whether the repository database is writable.")
                    },
                )
            }
            BranchError::DeleteFailed { branch, detail } => {
                CliError::fatal(format!("failed to delete branch '{branch}': {detail}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            }
            BranchError::CommitLoadFailed { commit, detail } => {
                CliError::fatal(format!("failed to load commit {commit}: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
            BranchError::RenameTooManyArgs => {
                CliError::fatal("too many arguments for a rename operation")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
                    .with_hint("usage: libra branch -m [old-name] new-name")
            }
            BranchError::CopyTooManyArgs => {
                CliError::fatal("too many arguments for a copy operation")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
                    .with_hint("usage: libra branch -c [old-name] new-name")
            }
            BranchError::CreateTooManyArgs => CliError::command_usage("too many arguments")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("usage: libra branch <new-branch> [<start-point>]"),
            BranchError::GitCompatUnsupported(msg) => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
            BranchError::DelegatedCli(cli_error) => cli_error,
        }
    }
}

/// Sentinel constructor — keeps the call site readable when building errors
/// at multiple branches that all need the same `DetachedHead` message.
fn detached_head_branch_error() -> BranchError {
    BranchError::DetachedHead
}

/// plan-20260714 §C.4.4: the ONE cross-worktree checkout probe every branch
/// writer in this module uses.
///
/// The infallible `Head::branch_checked_out_elsewhere` folded a database error
/// into `None` — indistinguishable from "no other worktree has it". Every
/// destructive caller then read a transient query failure as permission to
/// move or delete a branch another worktree was sitting on. This variant makes
/// the failure a refusal.
async fn checked_out_elsewhere_or_refuse(branch: &str) -> Result<Option<String>, BranchError> {
    Head::branch_checked_out_elsewhere_result(branch)
        .await
        .map_err(|error| {
            BranchError::StorageQueryFailed(format!(
                "cannot determine whether branch '{branch}' is checked out in another worktree: \
                 {error}"
            ))
        })
}

fn resolve_worktree_display_path(worktree_id: &str) -> String {
    let Ok(common_storage) = crate::utils::util::try_get_storage_path(None) else {
        return worktree_id.to_string();
    };
    if worktree_id == "(main)" {
        return common_storage
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| worktree_id.to_string());
    }
    let gitdir_file = common_storage
        .join("worktrees")
        .join(worktree_id)
        .join("gitdir");
    if let Ok(raw) = std::fs::read_to_string(&gitdir_file) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let pointer_path = std::path::Path::new(trimmed);
            if let Some(checkout_dir) = pointer_path.parent() {
                return checkout_dir.display().to_string();
            }
            return trimmed.to_string();
        }
    }
    worktree_id.to_string()
}

/// Fail-closed check for whether `branch` is held by an active `bisect`
/// session in THIS or ANY OTHER worktree (`GIC-07` / `TC-0233` / `t3200#95`).
async fn used_by_bisect_or_refuse(branch: &str) -> Result<Option<String>, BranchError> {
    Head::branch_used_by_bisect_anywhere_result(branch)
        .await
        .map(|opt| opt.map(|wt| resolve_worktree_display_path(&wt)))
        .map_err(|error| {
            BranchError::StorageQueryFailed(format!(
                "cannot determine whether branch '{branch}' is used by an active bisect session: \
                 {error}"
            ))
        })
}

/// Translate an internal storage error into the user-facing [`BranchError`].
///
/// Boundary conditions:
/// - `NotFound` is mapped without similarity suggestions; callers that want
///   "did you mean…" hints must use [`branch_not_found_error`] instead.
fn map_branch_store_error(error: branch::BranchStoreError) -> BranchError {
    match error {
        branch::BranchStoreError::Query(detail) => BranchError::StorageQueryFailed(detail),
        branch::BranchStoreError::AlreadyExists(name) => BranchError::AlreadyExists(name),
        branch::BranchStoreError::Corrupt { name, detail } => BranchError::StoredReferenceCorrupt(
            format!("stored branch reference '{name}' is corrupt: {detail}"),
        ),
        branch::BranchStoreError::NotFound(name) => BranchError::NotFound {
            name,
            similar: Vec::new(),
        },
        branch::BranchStoreError::Delete { name, detail } => BranchError::DeleteFailed {
            branch: name,
            detail,
        },
        // §C.13 LBR-CONFLICT-002 — the SAME variant the preflight raises, so
        // a collision detected at the storage seam (after the preflight, in
        // the window this card closed) is reported identically to one caught
        // before it. Routing it through `DeleteFailed` instead would report a
        // storage failure for a branch that is perfectly healthy and in use.
        branch::BranchStoreError::CheckedOutElsewhere { name, worktree } => {
            BranchError::CheckedOutElsewhere("modify", name, worktree)
        }
    }
}

/// Translate a storage error encountered while resolving HEAD's commit.
///
/// Functional scope:
/// - Query failures map to `IoReadFailed`; everything else is treated as
///   structural corruption (`RepoCorrupt`).
///
/// See: tests::test_head_commit_query_error_maps_to_io_read_failed in
/// src/command/branch.rs:1104.
fn map_head_commit_store_error(error: branch::BranchStoreError) -> BranchError {
    let cli_error = match error {
        branch::BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to resolve HEAD commit: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to resolve HEAD commit: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    };
    BranchError::DelegatedCli(cli_error)
}

/// Suggest a "did you mean…" alternative for `branch_name` based on
/// Levenshtein distance.
///
/// Functional scope:
/// - Skips candidates whose name length differs by more than 2 chars.
/// - Returns the single best (lowest distance, lexicographically smallest)
///   match within distance 2; returns an empty vector if no candidate
///   qualifies.
fn find_similar_branch_names(branch_name: &str, branches: &[Branch]) -> Vec<String> {
    let target_len = branch_name.chars().count();
    let mut best: Option<(usize, String)> = None;

    for branch in branches {
        if branch.name.chars().count().abs_diff(target_len) > 2 {
            continue;
        }

        let distance = levenshtein(&branch.name, branch_name);
        if distance > 2 {
            continue;
        }

        match &mut best {
            Some((best_distance, best_name))
                if distance < *best_distance
                    || (distance == *best_distance && branch.name < *best_name) =>
            {
                *best_distance = distance;
                *best_name = branch.name.clone();
            }
            None => best = Some((distance, branch.name.clone())),
            _ => {}
        }
    }

    best.into_iter().map(|(_, name)| name).collect()
}

/// Build a `NotFound` error with similarity suggestions; falls back to a
/// store error if the branch listing itself fails.
async fn branch_not_found_error(branch_name: &str) -> BranchError {
    match Branch::list_branches_result(None).await {
        Ok(branches) => BranchError::NotFound {
            name: branch_name.to_string(),
            similar: find_similar_branch_names(branch_name, &branches),
        },
        Err(error) => map_branch_store_error(error),
    }
}

/// Resolve `branch_name` to a [`Branch`], returning a friendly NotFound
/// error (with suggestions) when missing.
async fn require_existing_local_branch(branch_name: &str) -> Result<Branch, BranchError> {
    match Branch::find_branch_result(branch_name, None)
        .await
        .map_err(map_branch_store_error)?
    {
        Some(branch) => Ok(branch),
        None => Err(branch_not_found_error(branch_name).await),
    }
}

/// Build a config-read error, prefixing with a human-readable `scope`
/// (e.g. "remote configuration").
fn branch_config_read_error(scope: impl Into<String>, error: impl ToString) -> BranchError {
    let scope = scope.into();
    BranchError::ConfigReadFailed(format!("failed to read {scope}: {}", error.to_string()))
}

/// Build a config-write error tagged with the offending key.
fn branch_config_write_error(key: &str, error: impl ToString) -> BranchError {
    BranchError::ConfigWriteFailed {
        key: key.to_string(),
        detail: error.to_string(),
    }
}

/// Resolved form of an `-u/--set-upstream-to` argument (ADR-HF-08).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedUpstream {
    Remote { remote: String, merge: String },
    Local { name: String },
}

enum SetUpstreamOutcome {
    Written { local: bool },
    Unchanged,
}

fn split_remote_tracking_name(upstream: &str) -> Option<(&str, &str)> {
    let (remote, branch) = upstream.split_once('/')?;
    if remote.is_empty() || branch.is_empty() {
        None
    } else {
        Some((remote, branch))
    }
}

async fn local_branch_exists(name: &str) -> Result<bool, BranchError> {
    Ok(Branch::find_branch_result(name, None)
        .await
        .map_err(map_branch_store_error)?
        .is_some())
}

async fn remote_tracking_exists(remote: &str, branch: &str) -> Result<bool, BranchError> {
    let full = format!("refs/remotes/{remote}/{branch}");
    if Branch::find_branch_result(&full, Some(remote))
        .await
        .map_err(map_branch_store_error)?
        .is_some()
    {
        return Ok(true);
    }
    Ok(Branch::find_branch_result(branch, Some(remote))
        .await
        .map_err(map_branch_store_error)?
        .is_some())
}

/// ADR-HF-08 parse order: configured `remote/branch` (preferring an existing
/// tracking ref, accepting a fully-qualified `refs/remotes/...` spec and a bare
/// remote name resolved through its cached HEAD), then a local
/// `refs/heads/<upstream>`, otherwise missing. A fully-qualified
/// `refs/heads/<branch>` spec always resolves as a local branch (BR-04 / #681).
async fn resolve_upstream_spec(upstream: &str) -> Result<ResolvedUpstream, BranchError> {
    let expanded_push = match crate::utils::util::resolve_push_spec(upstream).await {
        Ok(Some(full_ref)) => Some(full_ref),
        Ok(None) => None,
        Err(error) => return Err(map_branch_name_interpret_error(upstream, error)),
    };
    let upstream = expanded_push.as_deref().unwrap_or(upstream);
    if let Some(local) = upstream.strip_prefix("refs/heads/") {
        if local_branch_exists(local).await? {
            return Ok(ResolvedUpstream::Local {
                name: local.to_string(),
            });
        }
        return Err(BranchError::UpstreamMissing(upstream.to_string()));
    }
    let short = upstream.strip_prefix("refs/remotes/").unwrap_or(upstream);
    if let Some((remote, branch)) = split_remote_tracking_name(short) {
        let configured = ConfigKv::remote_config(remote)
            .await
            .map_err(|e| branch_config_read_error(format!("remote '{remote}' configuration"), e))?
            .is_some();
        if configured {
            let tracking = remote_tracking_exists(remote, branch).await?;
            let local_same_name = local_branch_exists(upstream).await?;
            if tracking || !local_same_name {
                return Ok(ResolvedUpstream::Remote {
                    remote: remote.to_string(),
                    merge: branch.to_string(),
                });
            }
        }
    }
    if !short.contains('/')
        && let Some(branch) = remote_head_branch(short).await?
    {
        return Ok(ResolvedUpstream::Remote {
            remote: short.to_string(),
            merge: branch,
        });
    }
    if local_branch_exists(upstream).await? {
        return Ok(ResolvedUpstream::Local {
            name: upstream.to_string(),
        });
    }
    Err(BranchError::UpstreamMissing(upstream.to_string()))
}

/// Resolve a bare remote name to the branch its cached HEAD
/// (`refs/remotes/<remote>/HEAD`) points at, or `None` when the remote is
/// unknown or its HEAD is detached.
async fn remote_head_branch(remote: &str) -> Result<Option<String>, BranchError> {
    let configured = ConfigKv::remote_config(remote)
        .await
        .map_err(|e| branch_config_read_error(format!("remote '{remote}' configuration"), e))?
        .is_some();
    if !configured {
        return Ok(None);
    }
    match Head::remote_current_result(remote)
        .await
        .map_err(map_head_commit_store_error)?
    {
        Some(Head::Branch(name)) => Ok(Some(name)),
        _ => Ok(None),
    }
}

fn format_upstream_ref(remote: &str, merge_branch: &str) -> String {
    if remote == "." {
        merge_branch.to_string()
    } else {
        format!("{remote}/{merge_branch}")
    }
}

async fn write_upstream_config(
    branch: &str,
    remote: &str,
    merge_short: &str,
) -> Result<(), BranchError> {
    let branch_config = ConfigKv::branch_config(branch).await.map_err(|e| {
        branch_config_read_error(format!("upstream config for branch '{branch}'"), e)
    })?;
    let merge_ref = format!("refs/heads/{merge_short}");
    // `branch_config()` normalizes `refs/heads/<name>` to `<name>`,
    // so the idempotency check must compare against the short branch name.
    let should_write = branch_config
        .as_ref()
        .map(|config| config.remote != remote || config.merge != merge_short)
        .unwrap_or(true);

    if should_write {
        let remote_key = format!("branch.{branch}.remote");
        ConfigKv::set(&remote_key, remote, false)
            .await
            .map_err(|e| branch_config_write_error(&remote_key, e))?;
        let merge_key = format!("branch.{branch}.merge");
        ConfigKv::set(&merge_key, &merge_ref, false)
            .await
            .map_err(|e| branch_config_write_error(&merge_key, e))?;
    }

    Ok(())
}

async fn set_upstream_impl(
    branch: &str,
    upstream: &str,
) -> Result<SetUpstreamOutcome, BranchError> {
    if !local_branch_exists(branch).await? {
        return Err(BranchError::UpstreamTargetMissing(branch.to_string()));
    }
    let resolved = resolve_upstream_spec(upstream).await?;
    let (remote, merge_short, local) = match &resolved {
        ResolvedUpstream::Remote { remote, merge } => (remote.as_str(), merge.as_str(), false),
        ResolvedUpstream::Local { name } => (".", name.as_str(), true),
    };
    if local && merge_short == branch {
        emit_warning(format!("not setting branch '{branch}' as its own upstream"));
        return Ok(SetUpstreamOutcome::Unchanged);
    }
    write_upstream_config(branch, remote, merge_short).await?;
    Ok(SetUpstreamOutcome::Written { local })
}

/// Structural mode of a parsed `branch` invocation, shared by the CLI
/// operation census and [`run_branch`] so classification cannot drift from
/// dispatch (ADR-BRL-01 / issue #574).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BranchMode {
    Diff,
    Reset,
    /// `-u` / `--set-upstream-to`. `branch` is the target local branch
    /// (`new_branch` when present, otherwise the current HEAD branch name
    /// when known). `idempotent` is true when that branch already tracks
    /// `upstream` — a read-only no-op that must not enter the write boundary.
    SetUpstream {
        branch: Option<String>,
        upstream: String,
        idempotent: bool,
    },
    Create,
    DeleteForce,
    DeleteSafe,
    DeleteMerged {
        dry_run: bool,
    },
    ShowCurrent,
    UnsetUpstream,
    EditDescription,
    Rename,
    Copy,
    CopyForce,
    /// Default list / query fallthrough (`-l`/`-r`/`-a`/filters/`--format`/…).
    List,
}

impl BranchMode {
    /// Whether this mode must skip Operation v2 persistence.
    pub(crate) fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::ShowCurrent
                | Self::List
                | Self::DeleteMerged { dry_run: true }
                | Self::SetUpstream {
                    idempotent: true,
                    ..
                }
        )
    }
}

/// Sync structural classification (no DB). Used by unit tables; `SetUpstream`
/// always reports `idempotent: false` here — the async resolver fills that in.
pub(crate) fn branch_mode_structural(args: &BranchArgs) -> BranchMode {
    if args.subcommand.is_some() {
        return match args.subcommand.as_ref() {
            Some(BranchSubcommand::Diff(_)) => BranchMode::Diff,
            Some(BranchSubcommand::Reset(_)) => BranchMode::Reset,
            None => unreachable!("checked is_some"),
        };
    }
    if let Some(upstream) = args.set_upstream_to.clone() {
        return BranchMode::SetUpstream {
            branch: args.new_branch.clone(),
            upstream,
            idempotent: false,
        };
    }
    if args.is_rename_mode() {
        return BranchMode::Rename;
    }
    if args.is_copy_mode() {
        return if args.is_force_copy() {
            BranchMode::CopyForce
        } else {
            BranchMode::Copy
        };
    }
    if !args.delete_merged.is_empty() {
        return BranchMode::DeleteMerged {
            dry_run: args.dry_run,
        };
    }
    if args.delete.is_some() {
        return BranchMode::DeleteForce;
    }
    if args.delete_safe.is_some() {
        return BranchMode::DeleteSafe;
    }
    if args.implies_list_mode() || args.remotes || args.all {
        return BranchMode::List;
    }
    if args.new_branch.is_some() {
        return BranchMode::Create;
    }
    if args.show_current {
        return BranchMode::ShowCurrent;
    }
    if args.unset_upstream.is_some() {
        return BranchMode::UnsetUpstream;
    }
    if args.edit_description.is_some() {
        return BranchMode::EditDescription;
    }
    BranchMode::List
}

async fn upstream_matches_configured(branch: &str, upstream: &str) -> bool {
    let Some((remote, remote_branch)) = upstream.split_once('/') else {
        return false;
    };
    if remote.is_empty() || remote_branch.is_empty() {
        return false;
    }
    let config = match ConfigKv::branch_config(branch).await {
        Ok(config) => config,
        Err(_) => return false,
    };
    config.is_some_and(|config| config.remote == remote && config.merge == remote_branch)
}

/// Resolve the mode used by both census and dispatch, including the
/// idempotent `-u` check against the **same** target branch `run_branch` uses
/// (`new_branch` when present, else current HEAD branch).
pub(crate) async fn resolve_branch_mode(args: &BranchArgs) -> BranchMode {
    let mut mode = branch_mode_structural(args);
    if let BranchMode::SetUpstream {
        branch,
        upstream,
        idempotent: _,
    } = &mode
    {
        let target = match branch {
            Some(name) => Some(
                interpret_upstream_target_branch_name(name)
                    .await
                    .unwrap_or_else(|_| name.clone()),
            ),
            None => match Head::current().await {
                Head::Branch(name) => Some(name),
                Head::Detached(_) => None,
            },
        };
        let idempotent = match &target {
            Some(name) => upstream_matches_configured(name, upstream).await,
            None => false,
        };
        mode = BranchMode::SetUpstream {
            branch: target,
            upstream: upstream.clone(),
            idempotent,
        };
    }
    mode
}

/// Census predicate: true when the invocation must be `MutationClass::ReadOnly`.
pub(crate) async fn branch_is_read_only_query(args: &BranchArgs) -> bool {
    resolve_branch_mode(args).await.is_read_only()
}

/// An already configured upstream is a read-only branch invocation.  Keeping
/// this small preflight outside the v2 mutation boundary preserves the
/// idempotent path even when the repository database is read-only.
///
/// Target branch matches [`run_branch`]: `new_branch` when present, else HEAD.
/// Prefer [`branch_is_read_only_query`] for census; this remains for focused
/// upstream-idempotency assertions.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn set_upstream_is_idempotent(args: &BranchArgs) -> bool {
    matches!(
        resolve_branch_mode(args).await,
        BranchMode::SetUpstream {
            idempotent: true,
            ..
        }
    )
}

async fn unset_upstream_impl(branch: &str) -> Result<(), BranchError> {
    require_existing_local_branch(branch).await?;
    let remote_key = format!("branch.{branch}.remote");
    let merge_key = format!("branch.{branch}.merge");
    let has_remote = ConfigKv::get(&remote_key)
        .await
        .map_err(|e| branch_config_read_error(format!("config '{remote_key}'"), e))?
        .is_some();
    let has_merge = ConfigKv::get(&merge_key)
        .await
        .map_err(|e| branch_config_read_error(format!("config '{merge_key}'"), e))?
        .is_some();
    if !has_remote && !has_merge {
        return Err(BranchError::NoUpstream(branch.to_string()));
    }
    for key in [remote_key, merge_key] {
        ConfigKv::unset_all(&key)
            .await
            .map_err(|e| branch_config_write_error(&key, e))?;
    }
    Ok(())
}

/// `--edit-description`: open the configured editor seeded with the branch's
/// current `branch.<name>.description`, then store the cleaned result — or unset
/// the key when the saved buffer is empty (comment-only). Returns `true` when a
/// non-empty description was stored, `false` when it was unset.
async fn edit_description_impl(branch: &str) -> Result<bool, BranchError> {
    require_existing_local_branch(branch).await?;

    let key = format!("branch.{branch}.description");
    let current = crate::internal::config::ConfigKv::get(&key)
        .await
        .map_err(|e| branch_config_read_error(format!("config '{key}'"), e))?
        .map(|entry| entry.value)
        .unwrap_or_default();

    // Seed the editor with the existing description followed by a comment block;
    // lines starting with '#' are stripped on save (Git convention).
    let template = format!(
        "{current}\n\
         # Please edit the description for the branch:\n\
         #   {branch}\n\
         # Lines starting with '#' will be stripped.\n"
    );

    // An explicitly configured editor runs even without a TTY (so scripted
    // editors work in tests/automation); `vi` is only assumed on a terminal.
    let editor_cmd = match crate::command::editor::resolve_editor().await {
        Some(cmd) => cmd,
        None if std::io::stdin().is_terminal() => "vi".to_string(),
        None => return Err(BranchError::NoEditor),
    };

    // Part C §C.4.3: transient per-worktree editor scratch — on shared storage
    // two worktrees composing a message concurrently would truncate each other's
    // buffer. Identical path for the main worktree (local == common storage).
    let path =
        crate::utils::util::request_worktree_gitdir_strict().join("BRANCH_DESCRIPTION_EDITMSG");
    let raw = crate::command::editor::edit_message(&path, &template, &editor_cmd, true)
        .await
        .map_err(|e| BranchError::EditorFailed(e.to_string()))?;

    let description = clean_branch_description(&raw);
    if description.is_empty() {
        crate::internal::config::ConfigKv::unset_all(&key)
            .await
            .map_err(|e| branch_config_write_error(&key, e))?;
        Ok(false)
    } else {
        crate::internal::config::ConfigKv::set(&key, &description, false)
            .await
            .map_err(|e| branch_config_write_error(&key, e))?;
        Ok(true)
    }
}

/// Clean an edited branch-description buffer with `git stripspace` semantics
/// (as `git branch --edit-description` does):
/// - drop lines whose **first character** is the comment char `#` (an indented
///   `  # heading` is content and is kept);
/// - trim trailing whitespace from each line but preserve leading indentation;
/// - collapse runs of blank lines into a single blank and drop leading/trailing
///   blank lines.
fn clean_branch_description(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut pending_blank = false;
    for line in raw.lines() {
        if line.starts_with('#') {
            continue;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            // Remember a blank only once we have content, so leading blanks are
            // dropped and interior runs collapse to a single blank line.
            pending_blank = !out.is_empty();
            continue;
        }
        if pending_blank {
            out.push(String::new());
            pending_blank = false;
        }
        out.push(trimmed.to_string());
    }
    out.join("\n")
}

/// Enumerate every branch stored under each known remote.
///
/// Functional scope:
/// - Reads all `[remote "..."]` sections, then asks the branch store for
///   branches scoped to each remote, concatenating results.
///
/// Boundary conditions:
/// - Config read failures raise [`BranchError::ConfigReadFailed`].
/// - Per-remote enumeration failures bubble up as
///   [`BranchError::StorageQueryFailed`] via [`map_branch_store_error`].
///
/// See: tests::test_load_remote_branches_with_conn_surfaces_config_read_failure
/// in src/command/branch.rs:1090.
async fn load_remote_branches_with_conn<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<Branch>, BranchError> {
    // Validate remote configuration readability so corrupted/unreadable config
    // still surfaces `BranchError::ConfigReadFailed`.
    let _ = ConfigKv::all_remote_configs_with_conn(db)
        .await
        .map_err(|e| branch_config_read_error("remote configuration", e))?;
    Branch::list_all_remote_branches_result_with_conn(db)
        .await
        .map_err(map_branch_store_error)
}

/// Convenience wrapper around [`load_remote_branches_with_conn`] that uses
/// the process-wide SQLite handle.
async fn load_remote_branches() -> Result<Vec<Branch>, BranchError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let _ = ConfigKv::all_remote_configs()
                .await
                .map_err(|e| branch_config_read_error("remote configuration", e))?;
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            Branch::list_all_remote_branches_result_with_store(&*git_store)
                .await
                .map_err(map_branch_store_error)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            load_remote_branches_with_conn(&db).await
        }
    }
}

/// Body of `libra branch <new> [base]`.
///
/// Functional scope:
/// - Validates the new name, refuses locked names and pre-existing
///   branches, then resolves either an explicit base ref or HEAD.
/// - Loads the resolved commit object to confirm it actually exists in the
///   object store before writing the branch row.
///
/// Boundary conditions:
/// - HEAD with no commit (unborn branch) and no explicit base produces
///   [`BranchError::InvalidCommit`] tagged with the current HEAD label so
///   the user sees something actionable.
/// - Branch/reflog write failures map to [`BranchError::RefUpdateFailed`].
async fn should_write_branch_reflog(create_reflog: bool) -> bool {
    if create_reflog {
        return true;
    }
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.logAllRefUpdates",
    )
    .await
    {
        Ok(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("always") {
                true
            } else {
                crate::internal::config::parse_git_bool(trimmed).unwrap_or(true)
            }
        }
        _ => true,
    }
}

#[cfg(debug_assertions)]
pub(crate) fn branch_create_race_competing_oid() -> Option<String> {
    (std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1"))
        .then(|| std::env::var("LIBRA_TEST_BRANCH_CREATE_RACE_OID").ok())
        .flatten()
        .filter(|value| !value.is_empty())
}

#[cfg(not(debug_assertions))]
pub(crate) fn branch_create_race_competing_oid() -> Option<String> {
    None
}

async fn destination_policy_with_store(
    store: &dyn crate::storage::MetadataStore,
    name: &str,
) -> Result<Option<BranchError>, BranchError> {
    use crate::internal::metadata::MetadataKv;
    if MetadataKv::is_protected_with_store(store, name)
        .await
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        return Ok(Some(BranchError::Protected(name.to_owned())));
    }
    if MetadataKv::is_archived_with_store(store, name)
        .await
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        return Ok(Some(BranchError::Archived(name.to_owned())));
    }
    Ok(None)
}

async fn check_destination_policy_with_conn<C: ConnectionTrait>(
    conn: &C,
    name: &str,
) -> Result<(), BranchError> {
    use crate::internal::metadata::MetadataKv;
    if MetadataKv::is_protected_with_conn(conn, name)
        .await
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        return Err(BranchError::Protected(name.to_owned()));
    }
    if MetadataKv::is_archived_with_conn(conn, name)
        .await
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        return Err(BranchError::Archived(name.to_owned()));
    }
    Ok(())
}

async fn create_branch_impl(
    new_branch: String,
    branch_or_commit: Option<String>,
    record_operation: bool,
    force: bool,
    create_reflog: bool,
) -> Result<BranchOutput, BranchError> {
    tracing::debug!("create branch: {} from {:?}", new_branch, branch_or_commit);

    if !is_valid_git_branch_name(&new_branch) {
        return Err(BranchError::InvalidName(new_branch));
    }
    let exists = Branch::find_branch_result(&new_branch, None)
        .await
        .map_err(map_branch_store_error)?
        .is_some();
    // AI-managed branches (`intent`, `traces`, `agent-traces`) can never be
    // created by user branch commands.
    if branch::is_ai_managed_branch(&new_branch) {
        return Err(BranchError::Locked(new_branch));
    }

    // `-f`/`--force` resets an existing branch to the start point (Git's
    // `git branch -f <name> <start>`), so the existence check only applies
    // without it.
    if !force && exists {
        return Err(BranchError::AlreadyExists(new_branch));
    }

    if let Some(conflicting) = Branch::find_df_conflict_result(&new_branch, None, None)
        .await
        .map_err(map_branch_store_error)?
    {
        return Err(BranchError::RefNamespaceConflict {
            target: new_branch,
            conflicting,
        });
    }

    let base_name = branch_or_commit.clone();
    let commit_id = match branch_or_commit {
        Some(branch_or_commit) => get_target_commit(&branch_or_commit)
            .await
            .map_err(|_| BranchError::InvalidCommit(branch_or_commit))?,
        None => {
            if let Some(commit_id) = Head::current_commit_result()
                .await
                .map_err(map_head_commit_store_error)?
            {
                commit_id
            } else {
                let current = match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(commit_hash) => commit_hash.to_string(),
                };
                return Err(BranchError::InvalidCommit(current));
            }
        }
    };

    let commit_id_display = commit_id.to_string();
    load_object::<Commit>(&commit_id).map_err(|_| {
        BranchError::InvalidCommit(
            base_name
                .as_deref()
                .unwrap_or(commit_id_display.as_str())
                .to_string(),
        )
    })?;

    let mut previous_commit = None;
    if record_operation {
        let write_reflog = should_write_branch_reflog(create_reflog).await;
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

                // Redb cannot put the ref CAS and every worktree HEAD in one
                // SQLite-style transaction, so serialize with branch attachment
                // from the ownership checks through the final ref update.
                let _attach_lock =
                    crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
                        BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: format!("cannot acquire the branch-attach lock: {error}"),
                        }
                    })?;
                let git_store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|error| BranchError::RefUpdateFailed {
                        branch: new_branch.clone(),
                        detail: error.to_string(),
                    })?;
                let config_store =
                    crate::storage::runtime::open_current_repo_config_store_read_write()
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: error.to_string(),
                        })?;
                let meta_store =
                    crate::storage::runtime::open_current_repo_metadata_store_read_write()
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: error.to_string(),
                        })?;

                let key = RefKey::LocalBranch {
                    name: new_branch.clone(),
                };
                let existing_target = git_store
                    .get_ref(&key)
                    .await
                    .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?;
                let exists = existing_target.is_some();
                if exists && !force {
                    return Err(BranchError::AlreadyExists(new_branch.clone()));
                }
                if let Some(conflicting) =
                    Branch::find_df_conflict_with_store(&*git_store, &new_branch, None, None)
                        .await
                        .map_err(map_branch_store_error)?
                {
                    return Err(BranchError::RefNamespaceConflict {
                        target: new_branch.clone(),
                        conflicting,
                    });
                }
                if exists {
                    if crate::internal::metadata::MetadataKv::is_protected_with_store(
                        &*meta_store,
                        &new_branch,
                    )
                    .await
                    .map_err(|error| {
                        BranchError::StorageQueryFailed(format!(
                            "failed to read protect policy for '{new_branch}': {error}"
                        ))
                    })? {
                        return Err(BranchError::Protected(new_branch.clone()));
                    }
                    if crate::internal::metadata::MetadataKv::is_archived_with_store(
                        &*meta_store,
                        &new_branch,
                    )
                    .await
                    .map_err(|error| {
                        BranchError::StorageQueryFailed(format!(
                            "failed to read archive policy for '{new_branch}': {error}"
                        ))
                    })? {
                        return Err(BranchError::Archived(new_branch.clone()));
                    }
                    if let Head::Branch(current) = Head::current_result_with_store(&*git_store)
                        .await
                        .map_err(map_branch_store_error)?
                        && current == new_branch
                    {
                        return Err(BranchError::ResetCurrentBranch(new_branch.clone()));
                    }
                    if let Some(other) = Head::branch_checked_out_elsewhere_result_with_store(
                        &*git_store,
                        &new_branch,
                    )
                    .await
                    .map_err(|error| {
                        BranchError::StorageQueryFailed(format!(
                            "failed to check other worktrees for branch '{new_branch}': {error}"
                        ))
                    })? {
                        return Err(BranchError::CheckedOutElsewhere(
                            "reset",
                            new_branch.clone(),
                            other,
                        ));
                    }
                } else if let Some(other) =
                    Head::branch_checked_out_elsewhere_result_with_store(&*git_store, &new_branch)
                        .await
                        .map_err(|error| {
                            BranchError::StorageQueryFailed(format!(
                                "failed to check other worktrees for branch '{new_branch}': {error}"
                            ))
                        })?
                {
                    return Err(BranchError::CheckedOutElsewhere(
                        "create",
                        new_branch.clone(),
                        other,
                    ));
                }

                let zero_oid =
                    ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
                let old_commit = existing_target.as_ref().map(|target| match target {
                    RefTarget::Direct(oid) | RefTarget::Symbolic(oid) => oid.clone(),
                });
                let context = crate::internal::reflog::ReflogContext {
                    old_oid: old_commit.clone().unwrap_or(zero_oid),
                    new_oid: commit_id_display.clone(),
                    action: crate::internal::reflog::ReflogAction::Branch {
                        message: if old_commit.is_some() {
                            format!("Reset to {}", base_name.as_deref().unwrap_or("HEAD"))
                        } else {
                            format!("Created from {}", base_name.as_deref().unwrap_or("HEAD"))
                        },
                    },
                };
                let reflogs = if write_reflog {
                    vec![
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            &*config_store,
                            &context,
                            &format!("refs/heads/{new_branch}"),
                        )
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: error.to_string(),
                        })?,
                    ]
                } else {
                    Vec::new()
                };
                let new_target = RefTarget::Direct(commit_id_display.clone());
                let expected_target = if force {
                    existing_target.as_ref()
                } else {
                    None
                };
                if let Some(competing_oid) = branch_create_race_competing_oid() {
                    let race_target = RefTarget::Direct(competing_oid);
                    let _ = git_store
                        .update_ref_cas(&key, expected_target, Some(&race_target), &[])
                        .await;
                }
                match git_store
                    .update_ref_cas(&key, expected_target, Some(&new_target), &reflogs)
                    .await
                    .map_err(|error| match error {
                        crate::storage::error::StorageBackendError::RefNamespaceConflict {
                            target,
                            conflicting,
                        } => BranchError::RefNamespaceConflict {
                            target,
                            conflicting,
                        },
                        other => BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: other.to_string(),
                        },
                    })? {
                    RefCasOutcome::Applied { .. } => {
                        previous_commit = old_commit;
                    }
                    RefCasOutcome::CasConflict { .. } => {
                        if !force {
                            return Err(BranchError::AlreadyExists(new_branch.clone()));
                        }
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: "concurrent modification detected while updating branch"
                                .to_string(),
                        });
                    }
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let database = crate::internal::db::get_db_conn_instance().await;
                let transaction = crate::internal::db::begin_write_transaction(&database)
                    .await
                    .map_err(|error| BranchError::RefUpdateFailed {
                        branch: new_branch.clone(),
                        detail: error.to_string(),
                    })?;
                let branch_for_operation = new_branch.clone();
                let commit_for_operation = commit_id_display.clone();
                enum SqliteBranchUpdate {
                    Applied(Option<String>),
                    Conflict,
                }
                let result = async {
                    let exists =
                        Branch::exists_result_with_conn(&transaction, &branch_for_operation, None)
                            .await
                            .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?;
                    let existing = Branch::find_branch_result_with_conn(
                        &transaction,
                        &branch_for_operation,
                        None,
                    )
                    .await
                    .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?;
                    if exists && !force {
                        return Err(BranchError::AlreadyExists(branch_for_operation.clone()));
                    }
                    if let Some(conflicting) = Branch::find_df_conflict_with_conn(
                        &transaction,
                        &branch_for_operation,
                        None,
                        None,
                    )
                    .await
                    .map_err(map_branch_store_error)?
                    {
                        return Err(BranchError::RefNamespaceConflict {
                            target: branch_for_operation.clone(),
                            conflicting,
                        });
                    }
                    if exists {
                        // A forced create is a branch reset. Keep the same policy and
                        // checked-out-worktree boundary as `branch reset`, on the
                        // writer's transaction so a concurrent policy change cannot
                        // slip between preflight and the ref update.
                        if crate::internal::metadata::MetadataKv::is_protected_with_conn(
                            &transaction,
                            &branch_for_operation,
                        )
                        .await
                        .map_err(|error| {
                            BranchError::StorageQueryFailed(format!(
                                "failed to read protect policy for '{branch_for_operation}': {error}"
                            ))
                        })? {
                            return Err(BranchError::Protected(branch_for_operation.clone()));
                        }
                        if crate::internal::metadata::MetadataKv::is_archived_with_conn(
                            &transaction,
                            &branch_for_operation,
                        )
                        .await
                        .map_err(|error| {
                            BranchError::StorageQueryFailed(format!(
                                "failed to read archive policy for '{branch_for_operation}': {error}"
                            ))
                        })? {
                            return Err(BranchError::Archived(branch_for_operation.clone()));
                        }
                        if let Head::Branch(current) =
                            Head::current_result_with_conn(&transaction)
                                .await
                                .map_err(map_branch_store_error)?
                            && current == branch_for_operation
                        {
                            return Err(BranchError::ResetCurrentBranch(
                                branch_for_operation.clone(),
                            ));
                        }
                        if let Some(other) = Head::branch_checked_out_elsewhere_result_with_conn(
                            &transaction,
                            &branch_for_operation,
                        )
                        .await
                        .map_err(|error| {
                            BranchError::StorageQueryFailed(format!(
                                "failed to check other worktrees for branch '{branch_for_operation}': {error}"
                            ))
                        })? {
                            return Err(BranchError::CheckedOutElsewhere(
                                "reset",
                                branch_for_operation.clone(),
                                other,
                            ));
                        }
                    }
                    let expected_commit = existing
                        .as_ref()
                        .map(|branch| branch.commit.to_string());
                    if let Some(competing_oid) = branch_create_race_competing_oid() {
                        Branch::update_branch_with_conn(
                            &transaction,
                            &branch_for_operation,
                            &competing_oid,
                            None,
                        )
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: branch_for_operation.clone(),
                            detail: error.to_string(),
                        })?;
                    }
                    let updated = Branch::update_branch_if_current_with_conn(
                        &transaction,
                        &branch_for_operation,
                        &commit_for_operation,
                        None,
                        expected_commit.as_deref(),
                    )
                    .await
                    .map_err(|error| BranchError::RefUpdateFailed {
                        branch: branch_for_operation.clone(),
                        detail: error.to_string(),
                    })?;
                    if !updated {
                        return Ok(SqliteBranchUpdate::Conflict);
                    }
                    let zero_oid =
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
                    let old_commit = exists.then(|| {
                        existing
                            .map(|branch| branch.commit.to_string())
                            .unwrap_or_else(|| zero_oid.clone())
                    });
                    let context = crate::internal::reflog::ReflogContext {
                        old_oid: old_commit.clone().unwrap_or(zero_oid),
                        new_oid: commit_for_operation.clone(),
                        action: crate::internal::reflog::ReflogAction::Branch {
                            message: if old_commit.is_some() {
                                format!("Reset to {}", base_name.as_deref().unwrap_or("HEAD"))
                            } else {
                                format!("Created from {}", base_name.as_deref().unwrap_or("HEAD"))
                            },
                        },
                    };
                    if write_reflog {
                        crate::internal::reflog::Reflog::insert_single_entry(
                            &transaction,
                            &context,
                            &format!("refs/heads/{branch_for_operation}"),
                        )
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: branch_for_operation.clone(),
                            detail: format!("could not write branch reflog: {error}"),
                        })?;
                    }
                    Ok::<SqliteBranchUpdate, BranchError>(SqliteBranchUpdate::Applied(old_commit))
                }
                .await;
                match result {
                    Ok(SqliteBranchUpdate::Applied(old_commit)) => {
                        transaction.commit().await.map_err(|error| {
                            BranchError::RefUpdateFailed {
                                branch: new_branch.clone(),
                                detail: error.to_string(),
                            }
                        })?;
                        previous_commit = old_commit;
                    }
                    Ok(SqliteBranchUpdate::Conflict) => {
                        transaction.commit().await.map_err(|error| {
                            BranchError::RefUpdateFailed {
                                branch: new_branch.clone(),
                                detail: error.to_string(),
                            }
                        })?;
                        return Err(if force {
                            BranchError::RefUpdateFailed {
                                branch: new_branch.clone(),
                                detail: "concurrent modification detected while updating branch"
                                    .to_string(),
                            }
                        } else {
                            BranchError::AlreadyExists(new_branch.clone())
                        });
                    }
                    Err(error) => {
                        let _ = transaction.rollback().await;
                        return Err(error);
                    }
                }
            }
        }
    } else {
        match crate::storage::runtime::detect_current_repo_backend()
            .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?
        {
            crate::storage::StorageBackendKind::Redb => {
                use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

                let _attach_lock =
                    crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
                        BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: format!("cannot acquire the branch-attach lock: {error}"),
                        }
                    })?;

                let git_store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|error| BranchError::RefUpdateFailed {
                        branch: new_branch.clone(),
                        detail: error.to_string(),
                    })?;
                let key = RefKey::LocalBranch {
                    name: new_branch.clone(),
                };
                let expected_target = if force {
                    git_store
                        .get_ref(&key)
                        .await
                        .map_err(|error| BranchError::StorageQueryFailed(error.to_string()))?
                } else {
                    None
                };
                if expected_target.is_some() {
                    let meta =
                        crate::storage::runtime::open_current_repo_metadata_store_read_only()
                            .await
                            .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
                    if let Some(error) = destination_policy_with_store(&*meta, &new_branch).await? {
                        return Err(error);
                    }
                }
                if let Some(other) =
                    Head::branch_checked_out_elsewhere_result_with_store(&*git_store, &new_branch)
                        .await
                        .map_err(map_branch_store_error)?
                {
                    return Err(BranchError::CheckedOutElsewhere(
                        if force { "reset" } else { "create" },
                        new_branch.clone(),
                        other,
                    ));
                }
                if let Some(competing_oid) = branch_create_race_competing_oid() {
                    let race_target = RefTarget::Direct(competing_oid);
                    let _ = git_store
                        .update_ref_cas(&key, expected_target.as_ref(), Some(&race_target), &[])
                        .await;
                }
                let new_target = RefTarget::Direct(commit_id_display.clone());
                match git_store
                    .update_ref_cas(&key, expected_target.as_ref(), Some(&new_target), &[])
                    .await
                    .map_err(|error| match error {
                        crate::storage::error::StorageBackendError::RefNamespaceConflict {
                            target,
                            conflicting,
                        } => BranchError::RefNamespaceConflict {
                            target,
                            conflicting,
                        },
                        other => BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: other.to_string(),
                        },
                    })? {
                    RefCasOutcome::Applied { .. } => {}
                    RefCasOutcome::CasConflict { .. } => {
                        if !force {
                            return Err(BranchError::AlreadyExists(new_branch.clone()));
                        }
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: "concurrent modification detected while updating branch"
                                .to_string(),
                        });
                    }
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                if force {
                    let database = crate::internal::db::get_db_conn_instance().await;
                    let transaction = crate::internal::db::begin_write_transaction(&database)
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: error.to_string(),
                        })?;
                    let result = async {
                        let existing =
                            Branch::find_branch_result_with_conn(&transaction, &new_branch, None)
                                .await
                                .map_err(|error| {
                                    BranchError::StorageQueryFailed(error.to_string())
                                })?;
                        if existing.is_some() {
                            check_destination_policy_with_conn(&transaction, &new_branch).await?;
                        }
                        let expected_commit =
                            existing.as_ref().map(|branch| branch.commit.to_string());
                        if let Some(competing_oid) = branch_create_race_competing_oid() {
                            Branch::update_branch_with_conn(
                                &transaction,
                                &new_branch,
                                &competing_oid,
                                None,
                            )
                            .await
                            .map_err(|error| {
                                BranchError::RefUpdateFailed {
                                    branch: new_branch.clone(),
                                    detail: error.to_string(),
                                }
                            })?;
                        }
                        Branch::update_branch_if_current_with_conn(
                            &transaction,
                            &new_branch,
                            &commit_id_display,
                            None,
                            expected_commit.as_deref(),
                        )
                        .await
                        .map_err(|error| BranchError::RefUpdateFailed {
                            branch: new_branch.clone(),
                            detail: error.to_string(),
                        })
                    }
                    .await;
                    match result {
                        Ok(true) => {
                            transaction.commit().await.map_err(|error| {
                                BranchError::RefUpdateFailed {
                                    branch: new_branch.clone(),
                                    detail: error.to_string(),
                                }
                            })?;
                        }
                        Ok(false) => {
                            transaction.commit().await.map_err(|error| {
                                BranchError::RefUpdateFailed {
                                    branch: new_branch.clone(),
                                    detail: error.to_string(),
                                }
                            })?;
                            return Err(BranchError::RefUpdateFailed {
                                branch: new_branch.clone(),
                                detail: "concurrent modification detected while updating branch"
                                    .to_string(),
                            });
                        }
                        Err(error) => {
                            let _ = transaction.rollback().await;
                            return Err(error);
                        }
                    }
                } else {
                    if let Some(competing_oid) = branch_create_race_competing_oid() {
                        Branch::create_branch_exclusive(&new_branch, &competing_oid, None, None)
                            .await
                            .map_err(map_branch_store_error)?;
                    }
                    Branch::create_branch_exclusive(&new_branch, &commit_id_display, None, None)
                        .await
                        .map_err(map_branch_store_error)?;
                }
            }
        }
    }

    if let Some(old_commit) = previous_commit {
        Ok(BranchOutput::Reset {
            name: new_branch,
            old_commit,
            new_commit: commit_id_display,
            target: base_name.unwrap_or_else(|| "HEAD".to_string()),
        })
    } else {
        Ok(BranchOutput::Create {
            name: new_branch,
            commit: commit_id_display,
        })
    }
}

enum PlannedCreateTracking {
    Write {
        remote: String,
        merge: String,
        local: bool,
        display: String,
    },
    None,
}

async fn start_point_label(explicit: Option<&str>) -> String {
    match explicit {
        Some(start) => start.to_string(),
        None => match Head::current().await {
            Head::Branch(name) => name,
            Head::Detached(hash) => hash.to_string(),
        },
    }
}

async fn plan_create_tracking(
    mode: BranchTrackMode,
    start: &str,
) -> Result<PlannedCreateTracking, BranchError> {
    match mode {
        BranchTrackMode::Direct => match resolve_upstream_spec(start).await {
            Ok(ResolvedUpstream::Remote { remote, merge }) => Ok(PlannedCreateTracking::Write {
                display: format_upstream_ref(&remote, &merge),
                remote,
                merge,
                local: false,
            }),
            Ok(ResolvedUpstream::Local { name }) => Ok(PlannedCreateTracking::Write {
                display: name.clone(),
                remote: ".".to_string(),
                merge: name,
                local: true,
            }),
            Err(BranchError::UpstreamMissing(_)) => {
                Err(BranchError::TrackStartNotBranch(start.to_string()))
            }
            Err(error) => Err(error),
        },
        BranchTrackMode::Inherit => {
            if local_branch_exists(start).await? {
                match ConfigKv::branch_config(start).await.map_err(|error| {
                    branch_config_read_error(
                        format!("upstream configuration for branch '{start}'"),
                        error,
                    )
                })? {
                    Some(config) => {
                        let local = config.remote == ".";
                        Ok(PlannedCreateTracking::Write {
                            display: format_upstream_ref(&config.remote, &config.merge),
                            remote: config.remote,
                            merge: config.merge,
                            local,
                        })
                    }
                    None => Ok(PlannedCreateTracking::None),
                }
            } else {
                match resolve_upstream_spec(start).await {
                    Ok(ResolvedUpstream::Remote { remote, merge }) => {
                        Ok(PlannedCreateTracking::Write {
                            display: format_upstream_ref(&remote, &merge),
                            remote,
                            merge,
                            local: false,
                        })
                    }
                    Ok(ResolvedUpstream::Local { name }) => Ok(PlannedCreateTracking::Write {
                        display: name.clone(),
                        remote: ".".to_string(),
                        merge: name,
                        local: true,
                    }),
                    Err(BranchError::UpstreamMissing(_)) => {
                        Err(BranchError::TrackStartNotBranch(start.to_string()))
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }
}

/// Parsed `branch.autoSetupMerge` policy used by `checkout -b`/`-B` (CSR-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoSetupMerge {
    False,
    True,
    Always,
    Inherit,
    Simple,
}

/// Resolved upstream configuration planned for a newly created/reset branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedBranchUpstream {
    pub remote: String,
    pub merge: String,
    pub local: bool,
    pub display: String,
}

async fn read_auto_setup_merge() -> Result<AutoSetupMerge, BranchError> {
    let raw = match ConfigKv::get("branch.autoSetupMerge")
        .await
        .map_err(|e| branch_config_read_error("branch.autoSetupMerge configuration", e))?
    {
        Some(entry) => entry.value,
        None => return Ok(AutoSetupMerge::True),
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "false" | "no" | "off" | "0" => Ok(AutoSetupMerge::False),
        "true" | "yes" | "on" | "1" => Ok(AutoSetupMerge::True),
        "always" => Ok(AutoSetupMerge::Always),
        "inherit" => Ok(AutoSetupMerge::Inherit),
        "simple" => Ok(AutoSetupMerge::Simple),
        other => Err(BranchError::DelegatedCli(
            CliError::fatal(format!("invalid branch.autoSetupMerge value '{other}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("expected one of: true, false, always, inherit, simple"),
        )),
    }
}

async fn resolve_existing_remote_tracking_spec(
    spec: &str,
) -> Result<Option<(String, String, ObjectHash)>, BranchError> {
    if spec.starts_with("refs/heads/") {
        return Ok(None);
    }
    let short = spec.strip_prefix("refs/remotes/").unwrap_or(spec);
    for (remote, branch) in crate::utils::util::remote_tracking_candidates(short) {
        let full = format!("refs/remotes/{remote}/{branch}");
        if let Some(found) = Branch::find_branch_result(&full, Some(remote))
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some((remote.to_string(), branch.to_string(), found.commit)));
        }
        if let Some(found) = Branch::find_branch_result(branch, Some(remote))
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some((remote.to_string(), branch.to_string(), found.commit)));
        }
    }
    if !short.contains('/')
        && !short.is_empty()
        && let Some(branch) = remote_head_branch(short).await?
    {
        let full = format!("refs/remotes/{short}/{branch}");
        if let Some(found) = Branch::find_branch_result(&full, Some(short))
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some((short.to_string(), branch, found.commit)));
        }
        if let Some(found) = Branch::find_branch_result(&branch, Some(short))
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some((short.to_string(), branch, found.commit)));
        }
    }
    // CSR2-13 (#724): evaluate custom `remote.<name>.fetch` refspecs for both
    // `<remote>/<branch>` specs and custom destination tracking refs
    // (e.g. `refs/remotes/other_b/baz`, `refs/remotes/extra_dir/repo_c/extra_dir/spam`,
    // `refs/repo_d/eggs`).
    if let Some(found) = super::switch::resolve_custom_fetch_remote_tracking_spec(spec)
        .await
        .map_err(|err| BranchError::DelegatedCli(CliError::from(err)))?
    {
        return Ok(Some(found));
    }
    Ok(None)
}

async fn local_branch_name_of(spec: &str) -> Result<Option<String>, BranchError> {
    if let Some(local) = spec.strip_prefix("refs/heads/") {
        return Ok(local_branch_exists(local).await?.then(|| local.to_string()));
    }
    Ok(local_branch_exists(spec).await?.then(|| spec.to_string()))
}

async fn inherit_upstream_from_local(
    local_name: &str,
    new_branch: &str,
) -> Result<Option<PlannedBranchUpstream>, BranchError> {
    match ConfigKv::branch_config(local_name).await.map_err(|error| {
        branch_config_read_error(
            format!("upstream configuration for branch '{local_name}'"),
            error,
        )
    })? {
        Some(config) => {
            let local = config.remote == ".";
            if local && config.merge == new_branch {
                emit_warning(format!(
                    "not setting branch '{new_branch}' as its own upstream"
                ));
                return Ok(None);
            }
            let display = format_upstream_ref(&config.remote, &config.merge);
            Ok(Some(PlannedBranchUpstream {
                remote: config.remote,
                merge: config.merge,
                local,
                display,
            }))
        }
        None => Ok(None),
    }
}

async fn plan_checkout_branch_tracking_impl(
    new_branch: &str,
    start_point: Option<&str>,
    track: Option<BranchTrackMode>,
    no_track: bool,
) -> Result<Option<PlannedBranchUpstream>, BranchError> {
    if no_track {
        return Ok(None);
    }

    let effective_start: Option<String> = match start_point {
        Some(spec) => Some(spec.to_string()),
        None => match Head::current_result()
            .await
            .map_err(map_head_commit_store_error)?
        {
            Head::Branch(name) => Some(name),
            Head::Detached(_) => None,
        },
    };

    match track {
        Some(BranchTrackMode::Direct) => {
            let Some(start) = effective_start else {
                return Err(BranchError::TrackStartNotBranch("HEAD".to_string()));
            };
            match plan_create_tracking(BranchTrackMode::Direct, &start).await? {
                PlannedCreateTracking::Write {
                    remote,
                    merge,
                    local,
                    display,
                } => {
                    if local && merge == new_branch {
                        emit_warning(format!(
                            "not setting branch '{new_branch}' as its own upstream"
                        ));
                        Ok(None)
                    } else {
                        Ok(Some(PlannedBranchUpstream {
                            remote,
                            merge,
                            local,
                            display,
                        }))
                    }
                }
                PlannedCreateTracking::None => Ok(None),
            }
        }
        Some(BranchTrackMode::Inherit) => {
            let Some(start) = effective_start else {
                return Err(BranchError::TrackStartNotBranch("HEAD".to_string()));
            };
            if let Some(local_name) = local_branch_name_of(&start).await? {
                inherit_upstream_from_local(&local_name, new_branch).await
            } else if resolve_existing_remote_tracking_spec(&start)
                .await?
                .is_some()
            {
                emit_warning(format!(
                    "asked to inherit tracking from '{start}', but no remote is set"
                ));
                Ok(None)
            } else {
                Err(BranchError::TrackStartNotBranch(start))
            }
        }
        None => match read_auto_setup_merge().await? {
            AutoSetupMerge::False => Ok(None),
            AutoSetupMerge::True => {
                let Some(spec) = start_point else {
                    return Ok(None);
                };
                match resolve_existing_remote_tracking_spec(spec).await? {
                    Some((remote, merge, _)) => {
                        let display = format_upstream_ref(&remote, &merge);
                        Ok(Some(PlannedBranchUpstream {
                            remote,
                            merge,
                            local: false,
                            display,
                        }))
                    }
                    None => Ok(None),
                }
            }
            AutoSetupMerge::Simple => {
                let Some(spec) = start_point else {
                    return Ok(None);
                };
                match resolve_existing_remote_tracking_spec(spec).await? {
                    Some((remote, merge, _)) if merge == new_branch => {
                        let display = format_upstream_ref(&remote, &merge);
                        Ok(Some(PlannedBranchUpstream {
                            remote,
                            merge,
                            local: false,
                            display,
                        }))
                    }
                    _ => Ok(None),
                }
            }
            AutoSetupMerge::Always => {
                let Some(start) = effective_start else {
                    return Ok(None);
                };
                if let Some((remote, merge, _)) =
                    resolve_existing_remote_tracking_spec(&start).await?
                {
                    let display = format_upstream_ref(&remote, &merge);
                    return Ok(Some(PlannedBranchUpstream {
                        remote,
                        merge,
                        local: false,
                        display,
                    }));
                }
                if let Some(local_name) = local_branch_name_of(&start).await? {
                    if local_name == new_branch {
                        return Ok(None);
                    }
                    return Ok(Some(PlannedBranchUpstream {
                        remote: ".".to_string(),
                        display: local_name.clone(),
                        merge: local_name,
                        local: true,
                    }));
                }
                Ok(None)
            }
            AutoSetupMerge::Inherit => {
                let Some(start) = effective_start else {
                    return Ok(None);
                };
                if let Some(local_name) = local_branch_name_of(&start).await? {
                    inherit_upstream_from_local(&local_name, new_branch).await
                } else {
                    Ok(None)
                }
            }
        },
    }
}

/// Plan upstream tracking for `checkout -b`/`-B` and `checkout --track`
/// honoring explicit `--track[=direct|inherit]`, `--no-track`, and
/// `branch.autoSetupMerge` (CSR-10 / CSR-10a).
pub(crate) async fn plan_checkout_branch_tracking(
    new_branch: &str,
    start_point: Option<&str>,
    track: Option<BranchTrackMode>,
    no_track: bool,
) -> CliResult<Option<PlannedBranchUpstream>> {
    plan_checkout_branch_tracking_impl(new_branch, start_point, track, no_track)
        .await
        .map_err(CliError::from)
}

/// Plan upstream tracking for an already-resolved DWIM remote-tracking target
/// (`CSR2-13` / `#724`), including remotes with custom `remote.<name>.fetch`
/// refspecs (e.g. `refs/remotes/other_b/*`, `refs/repo_d/*`).
pub(crate) async fn plan_dwim_branch_tracking(
    new_branch: &str,
    remote: &str,
    remote_branch: &str,
    track: Option<BranchTrackMode>,
    no_track: bool,
) -> CliResult<Option<PlannedBranchUpstream>> {
    if no_track {
        return Ok(None);
    }
    let should_track = match track {
        Some(BranchTrackMode::Direct) => true,
        Some(BranchTrackMode::Inherit) => {
            emit_warning(format!(
                "asked to inherit tracking from '{remote}/{remote_branch}', but no remote is set"
            ));
            false
        }
        None => match read_auto_setup_merge().await.map_err(CliError::from)? {
            AutoSetupMerge::False => false,
            AutoSetupMerge::Simple => remote_branch == new_branch,
            AutoSetupMerge::True | AutoSetupMerge::Always => true,
            AutoSetupMerge::Inherit => true,
        },
    };
    if !should_track {
        return Ok(None);
    }
    let display = format_upstream_ref(remote, remote_branch);
    Ok(Some(PlannedBranchUpstream {
        remote: remote.to_string(),
        merge: remote_branch.to_string(),
        local: false,
        display,
    }))
}

/// Persist a previously planned upstream configuration onto `branch`.
pub(crate) async fn apply_planned_branch_upstream(
    branch: &str,
    planned: &PlannedBranchUpstream,
    output: &OutputConfig,
) -> CliResult<()> {
    write_upstream_config(branch, &planned.remote, &planned.merge)
        .await
        .map_err(CliError::from)?;
    if planned.local {
        info_println!(
            output,
            "branch '{branch}' set up to track '{}'.",
            planned.display
        );
    } else {
        info_println!(
            output,
            "Branch '{branch}' set up to track remote branch '{}'",
            planned.display
        );
    }
    Ok(())
}

/// Resolve an existing remote-tracking reference (`<remote>/<branch>`,
/// `refs/remotes/<remote>/<branch>`, or a bare remote with cached HEAD) for
/// `checkout --track <remote>/<branch>` branch-name derivation (CSR-10a).
pub(crate) async fn resolve_remote_tracking_for_checkout(
    spec: &str,
) -> CliResult<Option<(String, String, ObjectHash)>> {
    resolve_existing_remote_tracking_spec(spec)
        .await
        .map_err(CliError::from)
}

/// Interpret `@{upstream}` / `<branch>@{upstream}` as a local branch name for
/// branch-management commands (e.g. `libra branch -f @{upstream} <start-point>`).
///
/// Matches Git's `interpret_branch_name` for `@{upstream}` / `@{u}` (case-insensitive)
/// and `<branch>@{upstream}` / `<branch>@{u}` (BR-06, BR-32, BR-31 / #684):
/// - Local upstream (`branch.<name>.remote = .`) resolves to the short local
///   branch name (even on detached HEAD when `<branch>` is specified explicitly).
/// - Implicit `@{upstream}` / `@{u}` on detached HEAD fails closed with
///   `HEAD does not point to a branch`.
/// - Remote-tracking upstream (`refs/remotes/<r>/<b>`) is NOT a local branch
///   name and fails closed with [`BranchError::InvalidName`] without updating
///   any reference (`t3204#4`).
/// - Plain branch names pass through untouched.
fn map_branch_name_interpret_error(
    raw: &str,
    error: crate::utils::util::CommitBaseError,
) -> BranchError {
    match error {
        crate::utils::util::CommitBaseError::ReadFailure(detail) => BranchError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::IoReadFailed),
        ),
        crate::utils::util::CommitBaseError::CorruptReference(detail) => BranchError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::RepoCorrupt),
        ),
        crate::utils::util::CommitBaseError::InvalidReference(detail)
            if detail == "HEAD does not point to a branch" =>
        {
            BranchError::DelegatedCli(
                CliError::fatal(detail).with_stable_code(StableErrorCode::RepoStateInvalid),
            )
        }
        _ => BranchError::InvalidName(raw.to_string()),
    }
}

fn parse_prior_branch_selector_nth(raw: &str) -> Option<usize> {
    let inner = raw.strip_prefix("@{")?.strip_suffix('}')?;
    if inner.contains("@{") || inner.contains('}') {
        return None;
    }
    let digits = inner.strip_prefix('-')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nth = digits.parse::<usize>().ok()?;
    (nth >= 1).then_some(nth)
}

fn parse_reflog_checkout_source(message: &str) -> Option<&str> {
    let movement = message.strip_prefix("moving from ")?;
    let (from, to) = movement.rsplit_once(" to ")?;
    if from.is_empty() || to.is_empty() {
        return None;
    }
    Some(from)
}

fn reflog_source_looks_detached(source: &str, old_oid: &str) -> bool {
    source.len() >= 4
        && source.len() <= old_oid.len()
        && source.bytes().all(|b| b.is_ascii_hexdigit())
        && old_oid.starts_with(source)
}

/// Resolve an exact `@{-N}` branch-name shorthand from the current worktree's
/// `HEAD` reflog — even if that prior branch was subsequently deleted (so
/// `checkout -b @{-1}` and `branch @{-1}` can recreate it, matching Git
/// `t2018#11` / `RBT-08`).
///
/// Returns `Ok(None)` when `raw` is not a `@{-N}` selector, when the N-th prior
/// checkout was detached, or when fewer than `N` navigation entries exist in
/// `HEAD`'s reflog. Storage read failures are propagated cleanly.
pub(crate) async fn resolve_prior_branch_name_even_if_deleted(
    raw: &str,
) -> Result<Option<String>, CliError> {
    let Some(nth) = parse_prior_branch_selector_nth(raw) else {
        return Ok(None);
    };
    let entries = match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(format!(
            "failed to detect repository backend while resolving '{raw}': {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to open reflog store while resolving '{raw}': {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            crate::internal::reflog::Reflog::find_all_with_store(&*store, "HEAD")
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to read HEAD reflog while resolving '{raw}': {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            crate::internal::reflog::Reflog::find_all(&db, "HEAD")
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to read HEAD reflog while resolving '{raw}': {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        }
    };

    let Some(entry) = entries
        .into_iter()
        .filter(|entry| {
            (entry.action == "switch" || entry.action == "checkout")
                && parse_reflog_checkout_source(&entry.message).is_some()
        })
        .nth(nth - 1)
    else {
        return Ok(None);
    };

    let Some(source) = parse_reflog_checkout_source(&entry.message) else {
        return Ok(None);
    };
    if reflog_source_looks_detached(source, &entry.old_oid) {
        return Ok(None);
    }
    Ok(Some(source.to_string()))
}

async fn interpret_local_branch_name(raw: &str) -> Result<String, BranchError> {
    if let Some(local_name) = resolve_prior_branch_name_even_if_deleted(raw)
        .await
        .map_err(BranchError::DelegatedCli)?
    {
        return Ok(local_name);
    }
    if let Some(full_ref) = crate::utils::util::resolve_push_spec(raw)
        .await
        .map_err(|error| map_branch_name_interpret_error(raw, error))?
    {
        return full_ref
            .strip_prefix("refs/heads/")
            .map(str::to_string)
            .ok_or_else(|| BranchError::InvalidName(raw.to_string()));
    }
    match crate::utils::util::resolve_upstream_spec(raw).await {
        Ok(Some(crate::utils::util::UpstreamRef::Local(local_name))) => Ok(local_name),
        Ok(Some(crate::utils::util::UpstreamRef::Remote { .. })) => {
            Err(BranchError::InvalidName(raw.to_string()))
        }
        Ok(None) => Ok(raw.to_string()),
        Err(error) => Err(map_branch_name_interpret_error(raw, error)),
    }
}

/// Interpret `@{-N}`, `@{-N}@{upstream}`, `@{upstream}`, or `<branch>@{upstream}`
/// as a local branch name for `--set-upstream-to` / `--unset-upstream` (BR-07 / #685).
async fn interpret_upstream_target_branch_name(raw: &str) -> Result<String, BranchError> {
    match crate::utils::util::resolve_prior_branch_name(raw).await {
        Ok(Some(local_name)) => return Ok(local_name),
        Ok(None) => {}
        Err(error) => return Err(map_branch_name_interpret_error(raw, error)),
    }
    interpret_local_branch_name(raw).await
}

fn map_delete_branch_name_interpret_error(
    raw: &str,
    remote_mode: bool,
    error: crate::utils::util::CommitBaseError,
) -> BranchError {
    match error {
        crate::utils::util::CommitBaseError::ReadFailure(detail) => BranchError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::IoReadFailed),
        ),
        crate::utils::util::CommitBaseError::CorruptReference(detail) => BranchError::DelegatedCli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::RepoCorrupt),
        ),
        crate::utils::util::CommitBaseError::InvalidReference(detail) => {
            if detail.starts_with("invalid reference:")
                || detail.starts_with("no @{-")
                || detail.starts_with("invalid prior checkout selector")
                || detail.ends_with(" does not refer to a branch")
            {
                if remote_mode {
                    BranchError::RemoteDeleteNotFound(raw.to_string())
                } else {
                    BranchError::DeleteNotFound {
                        name: raw.to_string(),
                        similar: Vec::new(),
                    }
                }
            } else {
                BranchError::DelegatedCli(
                    CliError::fatal(detail).with_stable_code(StableErrorCode::RepoStateInvalid),
                )
            }
        }
        _ => {
            if remote_mode {
                BranchError::RemoteDeleteNotFound(raw.to_string())
            } else {
                BranchError::DeleteNotFound {
                    name: raw.to_string(),
                    similar: Vec::new(),
                }
            }
        }
    }
}

/// Resolve `@{push}`, `@{upstream}`/`@{u}`, and `@{-N}` branch-name shorthand
/// for `libra branch -d`/`-D` and `-r -d`/`-r -D` (`RBT-07` / `#684`).
///
/// - When `remote_mode == false`, only `refs/heads/<local>` targets are
///   accepted; a remote-tracking `@{upstream}`/`@{push}` fails closed with
///   [`BranchError::DeleteNotFound`] (exit 1) so local lookalike branches
///   (`origin/<name>`, `remotes/origin/<name>`) are never touched (`t3204#10`).
/// - When `remote_mode == true`, only `refs/remotes/<remote>/<branch>` targets
///   from `@{upstream}`/`@{push}` are accepted; local upstreams and `@{-N}`
///   fail closed with [`BranchError::RemoteDeleteNotFound`] (`t3204#11`).
async fn interpret_delete_branch_name(raw: &str, remote_mode: bool) -> Result<String, BranchError> {
    if let Some(full_ref) = crate::utils::util::resolve_push_spec(raw)
        .await
        .map_err(|error| map_delete_branch_name_interpret_error(raw, remote_mode, error))?
    {
        return if remote_mode {
            full_ref
                .strip_prefix("refs/remotes/")
                .map(str::to_string)
                .ok_or_else(|| BranchError::RemoteDeleteNotFound(raw.to_string()))
        } else {
            full_ref
                .strip_prefix("refs/heads/")
                .map(str::to_string)
                .ok_or_else(|| BranchError::DeleteNotFound {
                    name: raw.to_string(),
                    similar: Vec::new(),
                })
        };
    }

    match crate::utils::util::resolve_upstream_spec(raw).await {
        Ok(Some(crate::utils::util::UpstreamRef::Local(local_name))) => {
            return if remote_mode {
                Err(BranchError::RemoteDeleteNotFound(raw.to_string()))
            } else {
                Ok(local_name)
            };
        }
        Ok(Some(crate::utils::util::UpstreamRef::Remote { remote, branch })) => {
            return if remote_mode {
                Ok(format!("{remote}/{branch}"))
            } else {
                Err(BranchError::DeleteNotFound {
                    name: raw.to_string(),
                    similar: Vec::new(),
                })
            };
        }
        Ok(None) => {}
        Err(error) => {
            return Err(map_delete_branch_name_interpret_error(
                raw,
                remote_mode,
                error,
            ));
        }
    }

    if !remote_mode {
        match crate::utils::util::resolve_prior_branch_name(raw).await {
            Ok(Some(local_name)) => return Ok(local_name),
            Ok(None) => {}
            Err(error) => {
                return Err(map_delete_branch_name_interpret_error(
                    raw,
                    remote_mode,
                    error,
                ));
            }
        }
    }

    Ok(raw.to_string())
}

async fn create_branch_with_optional_track(
    new_branch: String,
    args: &BranchArgs,
) -> Result<BranchOutput, BranchError> {
    let new_branch = interpret_local_branch_name(&new_branch).await?;
    let track_mode = if args.no_track { None } else { args.track };
    let start_label = start_point_label(args.commit_hash.as_deref()).await;
    let planned = match track_mode {
        Some(mode) => Some(plan_create_tracking(mode, &start_label).await?),
        None => None,
    };

    let created = create_branch_impl(
        new_branch.clone(),
        args.commit_hash.clone(),
        true,
        args.force,
        args.create_reflog,
    )
    .await?;
    match planned {
        Some(PlannedCreateTracking::Write {
            remote,
            merge,
            local,
            display,
        }) => {
            if local && merge == new_branch {
                emit_warning(format!(
                    "not setting branch '{new_branch}' as its own upstream"
                ));
                Ok(created)
            } else {
                write_upstream_config(&new_branch, &remote, &merge).await?;
                Ok(BranchOutput::SetUpstream {
                    branch: new_branch,
                    upstream: display,
                    local,
                })
            }
        }
        Some(PlannedCreateTracking::None) | None => Ok(created),
    }
}

/// Body of `libra branch -d <name>` / `-D <name>`.
///
/// Functional scope:
/// - Refuses to delete a locked branch or the currently checked-out branch.
/// - When `force == false`, walks `get_reachable_commits` from HEAD and
///   ensures the branch tip is reachable; otherwise reports
///   [`BranchError::NotFullyMerged`] (recoverable failure, exit code stays
///   non-fatal).
///
/// Boundary conditions:
/// - In detached HEAD mode the merged-check uses the detached commit hash.
async fn delete_branch_impl(branch_name: String, force: bool) -> Result<BranchOutput, BranchError> {
    if branch::is_locked_branch(&branch_name) {
        return Err(BranchError::Locked(branch_name));
    }

    // SY-04: recognize `refs/heads/<branch_name>` generic symbolic refs BEFORE
    // direct-branch lookup and BEFORE merge reachability checks. Both `-d` and
    // `-D` take the same atomic symbolic delete path without touching the
    // target ref, and print the stored target verbatim.
    let full_sym_ref = format!("refs/heads/{branch_name}");
    match crate::internal::symbolic_ref::find_symbolic_ref(&full_sym_ref, &WorktreeScope::Main)
        .await
    {
        Ok(Some(_)) => {
            let head = Head::current_result()
                .await
                .map_err(map_head_commit_store_error)?;
            if let Head::Branch(name) = &head
                && name == &branch_name
            {
                return Err(BranchError::DeleteCurrent(branch_name));
            }
            if let Some(other) = checked_out_elsewhere_or_refuse(&branch_name).await? {
                return Err(BranchError::CheckedOutElsewhere(
                    "delete",
                    branch_name,
                    other,
                ));
            }
            if let Some(bisect_wt) = used_by_bisect_or_refuse(&branch_name).await? {
                return Err(BranchError::UsedByBisect(branch_name, bisect_wt));
            }
            let deleted_target =
                crate::internal::symbolic_ref::delete_branch_symbolic_ref_with_reflog(&branch_name)
                    .await
                    .map_err(|err| BranchError::RefUpdateFailed {
                        branch: branch_name.clone(),
                        detail: err.to_string(),
                    })?
                    .ok_or_else(|| BranchError::DeleteNotFound {
                        name: branch_name.clone(),
                        similar: Vec::new(),
                    })?;
            return Ok(BranchOutput::Delete {
                name: branch_name,
                commit: deleted_target.clone(),
                force,
                remote: false,
                symbolic_target: Some(deleted_target),
            });
        }
        Ok(None)
        | Err(crate::internal::symbolic_ref::SymbolicRefError::InvalidName { .. })
        | Err(crate::internal::symbolic_ref::SymbolicRefError::ReservedName { .. }) => {}
        Err(err) => {
            return Err(BranchError::StorageQueryFailed(err.to_string()));
        }
    }

    let branch = match require_existing_local_branch(&branch_name).await {
        Ok(branch) => branch,
        Err(BranchError::NotFound { name, similar }) => {
            return Err(BranchError::DeleteNotFound { name, similar });
        }
        Err(error) => return Err(error),
    };
    let head = Head::current().await;
    if let Head::Branch(name) = &head
        && name == &branch_name
    {
        return Err(BranchError::DeleteCurrent(branch_name));
    }
    // Part C W0 (§C.11): refuse to delete a branch checked out in ANOTHER
    // worktree — that worktree's HEAD would be left dangling (Git parity). The
    // current worktree's own branch is caught by DeleteCurrent above.
    if let Some(other) = checked_out_elsewhere_or_refuse(&branch_name).await? {
        return Err(BranchError::CheckedOutElsewhere(
            "delete",
            branch_name,
            other,
        ));
    }
    // GIC-07 / TC-0233 (`t3200#95`): refuse to delete a branch currently held
    // by an active `bisect` session in THIS or ANY OTHER worktree.
    if let Some(bisect_wt) = used_by_bisect_or_refuse(&branch_name).await? {
        return Err(BranchError::UsedByBisect(branch_name, bisect_wt));
    }

    if !force {
        let head_commit = match head {
            Head::Branch(_) => Head::current_commit_result()
                .await
                .map_err(map_head_commit_store_error)?,
            Head::Detached(commit_hash) => Some(commit_hash),
        };
        let upstream = resolve_upstream_for_delete_merged(&branch_name).await?;
        let is_merged_into = |tip: &ObjectHash| -> Result<bool, BranchError> {
            crate::internal::merge_base::is_ancestor(&branch.commit, tip).map_err(|err| {
                BranchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to check merge ancestry for branch '{branch_name}': {err}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                )
            })
        };

        if let Some(up) = upstream {
            let merged_into_upstream = is_merged_into(&up.upstream_commit)?;
            let merged_into_head = match head_commit {
                Some(ref hc) => is_merged_into(hc)?,
                None => false,
            };
            if merged_into_upstream {
                if head_commit.is_some() && !merged_into_head {
                    crate::utils::error::emit_warning(format!(
                        "deleting branch '{branch_name}' that has been merged to '{}', but not yet merged to HEAD",
                        up.upstream_full
                    ));
                }
            } else {
                if merged_into_head {
                    crate::utils::error::emit_warning(format!(
                        "not deleting branch '{branch_name}' that is not yet merged to '{}', even though it is merged to HEAD",
                        up.upstream_full
                    ));
                }
                return Err(BranchError::NotFullyMerged(branch_name));
            }
        } else {
            let merged_into_head = match head_commit {
                Some(ref hc) => is_merged_into(hc)?,
                // On an unborn HEAD (e.g. `checkout --orphan orphan` in t3200#41-#43),
                // no commit is reachable from HEAD, so any branch without a merged
                // upstream is reported as "not fully merged" rather than failing with
                // "cannot get HEAD commit".
                None => false,
            };
            if !merged_into_head {
                return Err(BranchError::NotFullyMerged(branch_name));
            }
        }
    }

    Branch::delete_branch_result(&branch_name, None)
        .await
        .map_err(map_branch_store_error)?;

    Ok(BranchOutput::Delete {
        name: branch_name,
        commit: branch.commit.to_string(),
        force,
        remote: false,
        symbolic_target: None,
    })
}

/// Body of `libra branch -r -d <remote>/<branch>` / `-r -D <remote>/<branch>`
/// (BR-22 / #866).
///
/// Functional scope:
/// - Rejects full `refs/remotes/...` names and missing specs with Git's
///   `remote-tracking branch '<spec>' not found` (exit 1) and zero writes.
/// - Matches Git by deleting the remote-tracking branch without a merged check
///   for both `-r -d` and `-r -D`, atomically removing the `reference` row and
///   all associated `reflog` rows (`ref_name = 'refs/remotes/<spec>'`) while
///   leaving any same-named local branch, `branch.<name>.*` config, and
///   `metadata_kv` untouched.
async fn delete_remote_branch_impl(spec: String, force: bool) -> Result<BranchOutput, BranchError> {
    if spec.is_empty() || spec.starts_with("refs/remotes/") || !spec.contains('/') {
        return Err(BranchError::RemoteDeleteNotFound(spec));
    }

    let full_ref = format!("refs/remotes/{spec}");
    let mut remote_configs = ConfigKv::all_remote_configs()
        .await
        .map_err(|e| branch_config_read_error("remote configuration", e))?;
    // Match longer remote names first so multi-segment remote names like `a/b`
    // take precedence over a prefix remote `a`.
    remote_configs.sort_by_key(|a| std::cmp::Reverse(a.name.len()));

    let mut found: Option<(String, Option<String>, ObjectHash)> = None;
    for remote in &remote_configs {
        let prefix = format!("{}/", remote.name);
        let Some(branch_short) = spec.strip_prefix(&prefix) else {
            continue;
        };
        if branch_short.is_empty() {
            continue;
        }
        if let Some(branch) = Branch::find_branch_result(&full_ref, Some(&remote.name))
            .await
            .map_err(map_branch_store_error)?
        {
            found = Some((full_ref.clone(), Some(remote.name.clone()), branch.commit));
            break;
        }
        if let Some(branch) = Branch::find_branch_result(branch_short, Some(&remote.name))
            .await
            .map_err(map_branch_store_error)?
        {
            found = Some((
                branch_short.to_string(),
                Some(remote.name.clone()),
                branch.commit,
            ));
            break;
        }
    }

    if found.is_none() {
        for (remote, branch_short) in crate::utils::util::remote_tracking_candidates(&spec) {
            if let Some(branch) = Branch::find_branch_result(&full_ref, Some(remote))
                .await
                .map_err(map_branch_store_error)?
            {
                found = Some((full_ref.clone(), Some(remote.to_string()), branch.commit));
                break;
            }
            if let Some(branch) = Branch::find_branch_result(branch_short, Some(remote))
                .await
                .map_err(map_branch_store_error)?
            {
                found = Some((
                    branch_short.to_string(),
                    Some(remote.to_string()),
                    branch.commit,
                ));
                break;
            }
        }
    }

    if found.is_none()
        && let Some(branch) = Branch::find_branch_result(&full_ref, None)
            .await
            .map_err(map_branch_store_error)?
    {
        found = Some((full_ref.clone(), None, branch.commit));
    }

    let Some((storage_name, remote_opt, commit)) = found else {
        return Err(BranchError::RemoteDeleteNotFound(spec));
    };

    Branch::delete_remote_branch_with_reflog_result(
        &storage_name,
        remote_opt.as_deref(),
        &full_ref,
    )
    .await
    .map_err(|err| match err {
        branch::BranchStoreError::NotFound(_) => BranchError::RemoteDeleteNotFound(spec.clone()),
        other => map_branch_store_error(other),
    })?;

    Ok(BranchOutput::Delete {
        name: spec,
        commit: commit.to_string(),
        force,
        remote: true,
        symbolic_target: None,
    })
}

async fn restore_branch_metadata(
    meta: &dyn crate::storage::MetadataStore,
    old_name: &str,
    new_name: &str,
    old_rows: &[crate::internal::metadata::MetadataEntry],
    new_rows: &[crate::internal::metadata::MetadataEntry],
) -> Result<(), String> {
    let mut errs = Vec::new();
    if let Err(err) = crate::internal::metadata::MetadataKv::delete_all_for_target_with_store(
        meta,
        crate::internal::metadata::MetadataScope::Branch,
        old_name,
    )
    .await
    {
        errs.push(format!("clear metadata '{old_name}': {err}"));
    }
    if let Err(err) = crate::internal::metadata::MetadataKv::delete_all_for_target_with_store(
        meta,
        crate::internal::metadata::MetadataScope::Branch,
        new_name,
    )
    .await
    {
        errs.push(format!("clear metadata '{new_name}': {err}"));
    }
    for (target, rows) in [(old_name, old_rows), (new_name, new_rows)] {
        for entry in rows {
            let vtype = match entry.value_type.as_str() {
                "numeric" => crate::internal::metadata::MetadataValueType::Numeric,
                "binary" => crate::internal::metadata::MetadataValueType::Binary,
                _ => crate::internal::metadata::MetadataValueType::Text,
            };
            if let Err(err) = crate::internal::metadata::MetadataKv::set_with_store(
                meta,
                crate::internal::metadata::MetadataScope::Branch,
                target,
                &entry.key,
                &entry.value,
                vtype,
            )
            .await
            {
                errs.push(format!("restore metadata '{target}.{}': {err}", entry.key));
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

async fn restore_branch_config(
    config_store: &dyn crate::storage::ConfigStore,
    old_cfg_prefix: &str,
    new_cfg_prefix: &str,
    old_rows: &[(String, String)],
    new_rows: &[(String, String)],
) -> Result<(), String> {
    let mut errs = Vec::new();
    match config_store.list_all().await {
        Ok(current) => {
            let mut keys_to_clear = HashSet::new();
            for entry in current {
                if !entry.encrypted
                    && (entry
                        .key
                        .strip_prefix(old_cfg_prefix)
                        .is_some_and(|var| !var.contains('.'))
                        || entry
                            .key
                            .strip_prefix(new_cfg_prefix)
                            .is_some_and(|var| !var.contains('.')))
                {
                    keys_to_clear.insert(entry.key);
                }
            }
            for key in keys_to_clear {
                if let Err(err) = config_store.unset_all(&key).await {
                    errs.push(format!("clear config '{key}': {err}"));
                }
            }
        }
        Err(err) => {
            errs.push(format!("list config for rollback: {err}"));
        }
    }
    for (k, v) in old_rows.iter().chain(new_rows.iter()) {
        if let Err(err) = config_store.add(k, v, false).await {
            errs.push(format!("restore config '{k}': {err}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

struct AppliedBranchMetadataOp {
    key: String,
    before: Option<(String, String)>,
    written: Option<(String, String)>,
}

struct AppliedBranchConfigOp {
    key: String,
    before: Vec<String>,
    written: Vec<String>,
}

async fn rollback_copied_branch_metadata(
    meta: &dyn crate::storage::MetadataStore,
    dst_name: &str,
    applied: &[AppliedBranchMetadataOp],
) -> Result<(), String> {
    let mut errs = Vec::new();
    let scope = crate::internal::metadata::MetadataScope::Branch.as_str();
    for op in applied.iter().rev() {
        let expected = op.written.as_ref().map(|(v, t)| (v.as_str(), t.as_str()));
        let restore_to = op.before.as_ref().map(|(v, t)| (v.as_str(), t.as_str()));
        match meta
            .cas_metadata_typed(scope, dst_name, &op.key, expected, restore_to)
            .await
        {
            Ok(crate::storage::MetadataCasOutcome::Swapped { .. }) => {}
            Ok(crate::storage::MetadataCasOutcome::Conflict { .. }) => {
                errs.push(format!(
                    "restore metadata '{dst_name}.{}': concurrent modification",
                    op.key
                ));
            }
            Err(err) => {
                errs.push(format!("restore metadata '{dst_name}.{}': {err}", op.key));
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

async fn rollback_copied_branch_config(
    config_store: &dyn crate::storage::ConfigStore,
    applied: &[AppliedBranchConfigOp],
) -> Result<(), String> {
    let mut errs = Vec::new();
    for op in applied.iter().rev() {
        match config_store
            .cas_plaintext_values(&op.key, &op.written, &op.before)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                errs.push(format!(
                    "restore config '{}': concurrent modification",
                    op.key
                ));
            }
            Err(err) => {
                errs.push(format!("restore config '{}': {err}", op.key));
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

fn attach_rollback_errors(
    primary: BranchError,
    branch: &str,
    rollback_errs: Vec<String>,
) -> BranchError {
    if rollback_errs.is_empty() {
        return primary;
    }
    let joined = rollback_errs.join("; ");
    match primary {
        BranchError::ConfigWriteFailed { key, detail } => BranchError::ConfigWriteFailed {
            key,
            detail: format!("{detail}; rollback failed: {joined}"),
        },
        BranchError::RefUpdateFailed { branch, detail } => BranchError::RefUpdateFailed {
            branch,
            detail: format!("{detail}; rollback failed: {joined}"),
        },
        other => BranchError::RefUpdateFailed {
            branch: branch.to_string(),
            detail: format!("{other}; rollback failed: {joined}"),
        },
    }
}

/// Test failpoint (`I1040-03`): when `LIBRA_TEST=1` and
/// `LIBRA_TEST_BRANCH_RENAME_FAIL=before-commit`, abort a branch rename write
/// transaction right before commit so atomic rollback can be verified.
#[cfg(debug_assertions)]
fn branch_rename_fail_before_commit() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_BRANCH_RENAME_FAIL")
            .is_ok_and(|value| value == "before-commit")
}

#[cfg(not(debug_assertions))]
fn branch_rename_fail_before_commit() -> bool {
    false
}

/// Test race hook (`I1040-09`): when `LIBRA_TEST=1` and
/// `LIBRA_TEST_BRANCH_RENAME_RACE=create-dest-before-txn`, commit the
/// destination branch via an independent connection/transaction after
/// preflight checks and before the rename write transaction begins, verifying
/// that in-transaction re-validation observes the concurrent destination and
/// aborts without mutating the source branch, HEAD, metadata, or reflog.
#[cfg(debug_assertions)]
fn branch_rename_race_create_dest_before_txn(fallback_oid: &str) -> Option<String> {
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_BRANCH_RENAME_RACE")
            .is_ok_and(|value| value == "create-dest-before-txn")
    {
        let oid = std::env::var("LIBRA_TEST_BRANCH_RENAME_RACE_OID")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| fallback_oid.to_string());
        Some(oid)
    } else {
        None
    }
}

#[cfg(not(debug_assertions))]
fn branch_rename_race_create_dest_before_txn(_fallback_oid: &str) -> Option<String> {
    None
}

/// Test race hook: when `LIBRA_TEST=1` and
/// `LIBRA_TEST_BRANCH_COPY_RACE=update-dest-before-cas`, concurrently update
/// the destination ref right before the Redb copy CAS so CAS-conflict
/// compensation (preserving destination reflog, config, and metadata) can be
/// verified end-to-end.
#[cfg(debug_assertions)]
fn branch_copy_race_update_dest_before_cas(fallback_oid: &str) -> Option<String> {
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_BRANCH_COPY_RACE")
            .is_ok_and(|value| value == "update-dest-before-cas")
    {
        let oid = std::env::var("LIBRA_TEST_BRANCH_COPY_RACE_OID")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| fallback_oid.to_string());
        Some(oid)
    } else {
        None
    }
}

#[cfg(not(debug_assertions))]
fn branch_copy_race_update_dest_before_cas(_fallback_oid: &str) -> Option<String> {
    None
}

/// Test failpoint: when `LIBRA_TEST=1` and
/// `LIBRA_TEST_BRANCH_COPY_FAIL=stale-reflog-cleanup`, inject a failure when
/// pruning pre-existing destination reflog rows after `-C` ref CAS succeeds,
/// exercising full post-CAS compensation.
#[cfg(debug_assertions)]
fn branch_copy_fail_stale_reflog_cleanup() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_BRANCH_COPY_FAIL")
            .is_ok_and(|value| value == "stale-reflog-cleanup")
}

#[cfg(not(debug_assertions))]
fn branch_copy_fail_stale_reflog_cleanup() -> bool {
    false
}

/// Test race hook: when `LIBRA_TEST=1` and
/// `LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE` is set, return its mode so tests can
/// inject concurrent source/destination config, metadata, and ref/reflog edits
/// after copy CAS succeeds and before stale-reflog cleanup fails.
#[cfg(debug_assertions)]
fn branch_copy_post_cas_race_mode() -> Option<String> {
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1") {
        std::env::var("LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE")
            .ok()
            .filter(|value| !value.is_empty())
    } else {
        None
    }
}

#[cfg(not(debug_assertions))]
fn branch_copy_post_cas_race_mode() -> Option<String> {
    None
}

#[cfg(debug_assertions)]
fn branch_copy_pre_cas_concurrent_edits_enabled() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_BRANCH_COPY_RACE_EDITS").is_ok_and(|value| value == "1")
}

#[cfg(not(debug_assertions))]
fn branch_copy_pre_cas_concurrent_edits_enabled() -> bool {
    false
}

#[cfg(debug_assertions)]
fn branch_copy_pre_meta_race_mode() -> Option<String> {
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1") {
        std::env::var("LIBRA_TEST_BRANCH_COPY_PRE_META_RACE")
            .ok()
            .filter(|value| !value.is_empty())
    } else {
        None
    }
}

#[cfg(not(debug_assertions))]
fn branch_copy_pre_meta_race_mode() -> Option<String> {
    None
}

/// Rename a branch (`git branch -m` / `-M`).
///
/// Functional scope:
/// - With one argument, renames the current branch; with two arguments,
///   renames `args[0]` to `args[1]`.
/// - Rejects AI-managed sources and destinations even with `-M`, and refuses
///   when the destination already exists and `force == false`. `git_compat`
///   additionally limits the source to the currently checked-out `main` branch.
/// - Refuses atomically before any write if either source or an overwritten
///   destination is checked out in another worktree (or if an overwritten
///   destination is currently checked out in this worktree).
async fn rename_branch_impl(
    args: &[String],
    force: bool,
    git_compat: bool,
) -> Result<BranchOutput, BranchError> {
    if git_compat && force {
        return Err(BranchError::GitCompatUnsupported(
            "--git-compat cannot be combined with force rename (-M / -f)".to_string(),
        ));
    }
    let (old_name, new_name) = match args.len() {
        0 => return Err(BranchError::RenameMissingName),
        1 => match Head::current().await {
            Head::Branch(name) => (name, interpret_local_branch_name(&args[0]).await?),
            Head::Detached(_) => return Err(detached_head_branch_error()),
        },
        2 => (
            interpret_local_branch_name(&args[0]).await?,
            interpret_local_branch_name(&args[1]).await?,
        ),
        _ => return Err(BranchError::RenameTooManyArgs),
    };

    if !is_valid_git_branch_name(&new_name) {
        return Err(BranchError::InvalidName(new_name));
    }
    if git_compat {
        if branch::is_ai_managed_branch(&old_name) {
            return Err(BranchError::Locked(old_name));
        }
        if old_name != branch::DEFAULT_BRANCH {
            return Err(BranchError::GitCompatUnsupported(
                "--git-compat only allows renaming the currently checked-out 'main' branch"
                    .to_string(),
            ));
        }
        match Head::current().await {
            Head::Branch(current) if current == branch::DEFAULT_BRANCH => {}
            _ => {
                return Err(BranchError::GitCompatUnsupported(
                    "--git-compat only allows renaming the currently checked-out 'main' branch"
                        .to_string(),
                ));
            }
        }
        if branch::is_ai_managed_branch(&new_name) {
            return Err(BranchError::Locked(new_name));
        }
    } else {
        if branch::is_ai_managed_branch(&old_name) {
            return Err(BranchError::Locked(old_name));
        }
        // AI-managed branches are never valid rename destinations, even with `-M`.
        if branch::is_ai_managed_branch(&new_name) {
            return Err(BranchError::Locked(new_name));
        }
    }

    // SY-05: refuse to rename a symbolic ref source (`refs/heads/<old_name>`)
    // without recursion or writes (covers self-references too).
    let old_sym_ref = format!("refs/heads/{old_name}");
    match crate::internal::symbolic_ref::find_symbolic_ref(&old_sym_ref, &WorktreeScope::Main).await
    {
        Ok(Some(_)) => return Err(BranchError::RenameSymbolicRef(old_sym_ref)),
        Ok(None)
        | Err(crate::internal::symbolic_ref::SymbolicRefError::InvalidName { .. })
        | Err(crate::internal::symbolic_ref::SymbolicRefError::ReservedName { .. }) => {}
        Err(err) => return Err(BranchError::StorageQueryFailed(err.to_string())),
    }

    let mut destination_exists = Branch::find_branch_result(&new_name, None)
        .await
        .map_err(map_branch_store_error)?
        .is_some();

    // SY-05: check whether destination `refs/heads/<new_name>` is a symbolic
    // ref. A live symref requires `-M` (`force`), while a broken/dangling/self
    // symref can be replaced directly even with `-m` (matching Git TC-0239).
    if !destination_exists {
        let new_sym_ref = format!("refs/heads/{new_name}");
        match crate::internal::symbolic_ref::find_symbolic_ref(&new_sym_ref, &WorktreeScope::Main)
            .await
        {
            Ok(Some(_)) => {
                match crate::internal::symbolic_ref::resolve_symbolic_ref(
                    &new_sym_ref,
                    &WorktreeScope::for_request(),
                    true,
                )
                .await
                {
                    Ok(resolved) if resolved.target_is_direct => {
                        destination_exists = true;
                    }
                    Ok(_)
                    | Err(crate::internal::symbolic_ref::SymbolicRefResolveError::NotSymbolic {
                        ..
                    })
                    | Err(crate::internal::symbolic_ref::SymbolicRefResolveError::Cycle {
                        ..
                    })
                    | Err(
                        crate::internal::symbolic_ref::SymbolicRefResolveError::MaxDepthExceeded {
                            ..
                        },
                    )
                    | Err(
                        crate::internal::symbolic_ref::SymbolicRefResolveError::DetachedHeadTarget {
                            ..
                        },
                    ) => {}
                    Err(err) => return Err(BranchError::StorageQueryFailed(err.to_string())),
                }
            }
            Ok(None)
            | Err(crate::internal::symbolic_ref::SymbolicRefError::InvalidName { .. })
            | Err(crate::internal::symbolic_ref::SymbolicRefError::ReservedName { .. }) => {}
            Err(err) => return Err(BranchError::StorageQueryFailed(err.to_string())),
        }
    }

    let old_branch = require_existing_local_branch(&old_name).await?;
    // Part C W0 (§C.11): refuse to rename a branch checked out in ANOTHER
    // worktree — that worktree's HEAD would be left pointing at the deleted old
    // name. The current worktree's own HEAD is re-pointed to the new name below.
    if let Some(other) = checked_out_elsewhere_or_refuse(&old_name).await? {
        return Err(BranchError::CheckedOutElsewhere("rename", old_name, other));
    }

    if destination_exists && !force {
        return Err(BranchError::AlreadyExists(new_name));
    }
    if old_name != new_name {
        if let Some(other) = checked_out_elsewhere_or_refuse(&new_name).await? {
            return Err(BranchError::CheckedOutElsewhere("rename", new_name, other));
        }
        if let Head::Branch(current) = Head::current().await
            && current == new_name
        {
            return Err(BranchError::RenameOntoCurrentBranch(new_name));
        }
    }

    if old_name == new_name {
        return Ok(BranchOutput::Rename { old_name, new_name });
    }

    if let Some(conflicting) = Branch::find_df_conflict_result(&new_name, None, Some(&old_name))
        .await
        .map_err(map_branch_store_error)?
    {
        return Err(BranchError::RefNamespaceConflict {
            target: new_name,
            conflicting,
        });
    }

    let commit_hash = old_branch.commit.to_string();
    let old_ref_name = format!("refs/heads/{old_name}");
    let new_ref_name = format!("refs/heads/{new_name}");
    let old_cfg_prefix = format!("branch.{old_name}.");
    let new_cfg_prefix = format!("branch.{new_name}.");
    let rename_reflog_context = crate::internal::reflog::ReflogContext {
        old_oid: commit_hash.clone(),
        new_oid: commit_hash.clone(),
        action: crate::internal::reflog::ReflogAction::Branch {
            message: format!("Branch: renamed {old_ref_name} to {new_ref_name}"),
        },
    };

    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| branch_config_write_error("branch metadata", anyhow::anyhow!(e)))?
    {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RenameBranchOutcome, RenameBranchRequest};

            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: e.to_string(),
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| branch_config_write_error("branch config", anyhow::anyhow!(e)))?;
            let meta = crate::storage::runtime::open_current_repo_metadata_store_read_write()
                .await
                .map_err(|e| branch_config_write_error("branch metadata", anyhow::anyhow!(e)))?;

            let destination_policy = if force {
                destination_policy_with_store(&*meta, &new_name).await?
            } else {
                None
            };
            if destination_exists && let Some(error) = destination_policy {
                return Err(error);
            }
            let append_write = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*config_store,
                &rename_reflog_context,
                &new_ref_name,
            )
            .await
            .map_err(|e| BranchError::RefUpdateFailed {
                branch: new_name.clone(),
                detail: e.to_string(),
            })?;

            // Snapshot metadata and branch config before mutating companion
            // Redb stores so any failure (or atomic git.redb rejection) rolls
            // back cleanly without leaving partial state.
            let old_meta_snapshot = crate::internal::metadata::MetadataKv::list_with_store(
                &*meta,
                crate::internal::metadata::MetadataScope::Branch,
                &old_name,
                None,
            )
            .await
            .map_err(|e| branch_config_read_error("branch metadata", e))?;
            let new_meta_snapshot = crate::internal::metadata::MetadataKv::list_with_store(
                &*meta,
                crate::internal::metadata::MetadataScope::Branch,
                &new_name,
                None,
            )
            .await
            .map_err(|e| branch_config_read_error("branch metadata", e))?;
            let all_cfg_snapshot = config_store
                .list_all()
                .await
                .map_err(|e| branch_config_read_error("branch config", anyhow::anyhow!(e)))?;
            let old_cfg_snapshot: Vec<(String, String)> = all_cfg_snapshot
                .iter()
                .filter(|entry| {
                    !entry.encrypted
                        && entry
                            .key
                            .strip_prefix(&old_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                })
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect();
            let new_cfg_snapshot: Vec<(String, String)> = all_cfg_snapshot
                .iter()
                .filter(|entry| {
                    !entry.encrypted
                        && entry
                            .key
                            .strip_prefix(&new_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                })
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect();

            if let Err(err) = crate::internal::metadata::MetadataKv::rename_target_with_store(
                &*meta,
                crate::internal::metadata::MetadataScope::Branch,
                &old_name,
                &new_name,
            )
            .await
            {
                let mut rb_errs = Vec::new();
                if let Err(rb_err) = restore_branch_metadata(
                    &*meta,
                    &old_name,
                    &new_name,
                    &old_meta_snapshot,
                    &new_meta_snapshot,
                )
                .await
                {
                    rb_errs.push(rb_err);
                }
                return Err(attach_rollback_errors(
                    branch_config_write_error("branch metadata", err),
                    &new_name,
                    rb_errs,
                ));
            }

            // Migrate all non-encrypted `branch.<old>.*` config entries to
            // `branch.<new>.*`, preserving insertion order and multi-value duplicates.
            let cfg_result: Result<(), BranchError> = async {
                if force && destination_exists {
                    let mut dst_keys = HashSet::new();
                    for (key, _) in &new_cfg_snapshot {
                        dst_keys.insert(key.clone());
                    }
                    for key in dst_keys {
                        config_store
                            .unset_all(&key)
                            .await
                            .map_err(|e| branch_config_write_error(&key, anyhow::anyhow!(e)))?;
                    }
                }
                let mut src_keys_to_remove = HashSet::new();
                for (src_key, val) in &old_cfg_snapshot {
                    if let Some(var) = src_key.strip_prefix(&old_cfg_prefix)
                        && !var.contains('.')
                    {
                        let dst_key = format!("{new_cfg_prefix}{var}");
                        config_store
                            .add(&dst_key, val, false)
                            .await
                            .map_err(|e| branch_config_write_error(&dst_key, anyhow::anyhow!(e)))?;
                        src_keys_to_remove.insert(src_key.clone());
                    }
                }
                for src_key in src_keys_to_remove {
                    config_store
                        .unset_all(&src_key)
                        .await
                        .map_err(|e| branch_config_write_error(&src_key, anyhow::anyhow!(e)))?;
                }
                Ok(())
            }
            .await;
            if let Err(err) = cfg_result {
                let mut rb_errs = Vec::new();
                if let Err(rb_err) = restore_branch_config(
                    &*config_store,
                    &old_cfg_prefix,
                    &new_cfg_prefix,
                    &old_cfg_snapshot,
                    &new_cfg_snapshot,
                )
                .await
                {
                    rb_errs.push(rb_err);
                }
                if let Err(rb_err) = restore_branch_metadata(
                    &*meta,
                    &old_name,
                    &new_name,
                    &old_meta_snapshot,
                    &new_meta_snapshot,
                )
                .await
                {
                    rb_errs.push(rb_err);
                }
                return Err(attach_rollback_errors(err, &new_name, rb_errs));
            }

            if branch_rename_fail_before_commit() {
                let mut rb_errs = Vec::new();
                if let Err(rb_err) = restore_branch_config(
                    &*config_store,
                    &old_cfg_prefix,
                    &new_cfg_prefix,
                    &old_cfg_snapshot,
                    &new_cfg_snapshot,
                )
                .await
                {
                    rb_errs.push(rb_err);
                }
                if let Err(rb_err) = restore_branch_metadata(
                    &*meta,
                    &old_name,
                    &new_name,
                    &old_meta_snapshot,
                    &new_meta_snapshot,
                )
                .await
                {
                    rb_errs.push(rb_err);
                }
                return Err(attach_rollback_errors(
                    BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: "injected branch rename failure before commit".to_string(),
                    },
                    &new_name,
                    rb_errs,
                ));
            }

            if let Some(race_oid) = branch_rename_race_create_dest_before_txn(&commit_hash) {
                use crate::storage::git_store::{RefKey, RefTarget};

                let race_key = RefKey::LocalBranch {
                    name: new_name.clone(),
                };
                let race_target = RefTarget::Direct(race_oid);
                let _ = git_store
                    .update_ref_cas(&race_key, None, Some(&race_target), &[])
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: format!("race hook failed: {e}"),
                    })?;
            }

            let rename_req = RenameBranchRequest {
                old_name: old_name.clone(),
                new_name: new_name.clone(),
                force,
                current_worktree_id: WorktreeScope::for_request()
                    .worktree_id()
                    .map(str::to_owned),
                destination_locked: destination_policy.is_some(),
                append_reflog: append_write,
            };
            let outcome = git_store.rename_local_branch_atomic(&rename_req).await;
            match outcome {
                Ok(RenameBranchOutcome::Applied { .. }) => {}
                other => {
                    let mut rb_errs = Vec::new();
                    if let Err(rb_err) = restore_branch_config(
                        &*config_store,
                        &old_cfg_prefix,
                        &new_cfg_prefix,
                        &old_cfg_snapshot,
                        &new_cfg_snapshot,
                    )
                    .await
                    {
                        rb_errs.push(rb_err);
                    }
                    if let Err(rb_err) = restore_branch_metadata(
                        &*meta,
                        &old_name,
                        &new_name,
                        &old_meta_snapshot,
                        &new_meta_snapshot,
                    )
                    .await
                    {
                        rb_errs.push(rb_err);
                    }
                    let primary = match other {
                        Ok(RenameBranchOutcome::SourceNotFound) => BranchError::NotFound {
                            name: old_name,
                            similar: Vec::new(),
                        },
                        Ok(RenameBranchOutcome::DestinationExists) => {
                            BranchError::AlreadyExists(new_name.clone())
                        }
                        Ok(RenameBranchOutcome::DestinationLocked) => destination_policy
                            .unwrap_or_else(|| BranchError::Locked(new_name.clone())),
                        Ok(RenameBranchOutcome::NamespaceConflict { conflicting }) => {
                            BranchError::RefNamespaceConflict {
                                target: new_name.clone(),
                                conflicting,
                            }
                        }
                        Ok(RenameBranchOutcome::CheckedOutElsewhere {
                            branch,
                            worktree_id,
                        }) => BranchError::CheckedOutElsewhere("rename", branch, worktree_id),
                        Ok(RenameBranchOutcome::DestinationCheckedOutInCurrentWorktree) => {
                            BranchError::RenameOntoCurrentBranch(new_name.clone())
                        }
                        Ok(RenameBranchOutcome::Applied { .. }) => {
                            return Ok(BranchOutput::Rename { old_name, new_name });
                        }
                        Err(e) => BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: e.to_string(),
                        },
                    };
                    return Err(attach_rollback_errors(primary, &new_name, rb_errs));
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::{
                ActiveModelTrait,
                ActiveValue::{Set, Unchanged},
                ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
            };

            let db = get_db_conn_instance().await;
            if let Some(race_oid) = branch_rename_race_create_dest_before_txn(&commit_hash) {
                let db_path = crate::utils::path::database();
                let race_conn =
                    crate::internal::db::establish_connection(&db_path.to_string_lossy())
                        .await
                        .map_err(|e| BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: format!("race hook connection failed: {e}"),
                        })?;
                let race_res =
                    Branch::update_branch_with_conn(&race_conn, &new_name, &race_oid, None)
                        .await
                        .map_err(|e| BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: format!("race hook commit failed: {e}"),
                        });
                let _ = race_conn.close().await;
                race_res?;
            }
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: e.to_string(),
                })?;

            let result: Result<(), BranchError> = async {
                if git_compat {
                    if force {
                        return Err(BranchError::GitCompatUnsupported(
                            "--git-compat cannot be combined with force rename (-M / -f)"
                                .to_string(),
                        ));
                    }
                    if branch::is_ai_managed_branch(&new_name) {
                        return Err(BranchError::Locked(new_name.clone()));
                    }
                    match Head::current_result_with_conn(&txn)
                        .await
                        .map_err(map_branch_store_error)?
                    {
                        Head::Branch(current)
                            if current == branch::DEFAULT_BRANCH
                                && old_name == branch::DEFAULT_BRANCH => {}
                        _ => {
                            return Err(BranchError::GitCompatUnsupported(
                                "--git-compat only allows renaming the currently checked-out 'main' branch"
                                    .to_string(),
                            ));
                        }
                    }
                }
                // SY-05: re-verify source is not a symbolic ref inside the
                // write transaction (zero TOCTOU).
                match crate::internal::symbolic_ref::find_with_conn(
                    &txn,
                    &old_ref_name,
                    &WorktreeScope::Main,
                )
                .await
                {
                    Ok(Some(_)) => {
                        return Err(BranchError::RenameSymbolicRef(old_ref_name.clone()));
                    }
                    Ok(None)
                    | Err(crate::internal::symbolic_ref::SymbolicRefError::InvalidName { .. })
                    | Err(crate::internal::symbolic_ref::SymbolicRefError::ReservedName { .. }) => {}
                    Err(err) => return Err(BranchError::StorageQueryFailed(err.to_string())),
                }

                let live_old_branch = Branch::find_branch_result_with_conn(&txn, &old_name, None)
                    .await
                    .map_err(map_branch_store_error)?
                    .ok_or_else(|| BranchError::NotFound {
                        name: old_name.clone(),
                        similar: Vec::new(),
                    })?;
                let live_commit_hash = live_old_branch.commit.to_string();
                let pre_old_meta_count = if git_compat {
                    crate::internal::metadata::MetadataKv::list_with_conn(
                        &txn,
                        crate::internal::metadata::MetadataScope::Branch,
                        &old_name,
                        None,
                    )
                    .await
                    .map_err(|e| branch_config_read_error("branch metadata", e))?
                    .len()
                } else {
                    0
                };
                let pre_old_reflog_count = if git_compat {
                    crate::internal::reflog::Reflog::find_all(&txn, &old_ref_name)
                        .await
                        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
                        .len()
                } else {
                    0
                };
                let live_destination_exists =
                    Branch::find_branch_result_with_conn(&txn, &new_name, None)
                        .await
                        .map_err(map_branch_store_error)?
                        .is_some();
                // SY-05: check destination symbolic_reference row inside the
                // same write transaction. Live symrefs require `-M`; broken
                // symrefs (dangling/self/cycle) are replaced atomically.
                let mut live_dst_is_symref = false;
                let mut live_dst_resolves = false;
                if !live_destination_exists {
                    match crate::internal::symbolic_ref::find_with_conn(
                        &txn,
                        &new_ref_name,
                        &WorktreeScope::Main,
                    )
                    .await
                    {
                        Ok(Some(_)) => {
                            let is_live = match crate::internal::symbolic_ref::resolve_symbolic_ref_with_conn(
                                &txn,
                                &new_ref_name,
                                &WorktreeScope::for_request(),
                                true,
                            )
                            .await
                            {
                                Ok(resolved) => resolved.target_is_direct,
                                Err(
                                    crate::internal::symbolic_ref::SymbolicRefResolveError::NotSymbolic {
                                        ..
                                    }
                                    | crate::internal::symbolic_ref::SymbolicRefResolveError::Cycle {
                                        ..
                                    }
                                    | crate::internal::symbolic_ref::SymbolicRefResolveError::MaxDepthExceeded {
                                        ..
                                    }
                                    | crate::internal::symbolic_ref::SymbolicRefResolveError::DetachedHeadTarget {
                                        ..
                                    },
                                ) => false,
                                Err(err) => {
                                    return Err(BranchError::StorageQueryFailed(err.to_string()));
                                }
                            };
                            if is_live && !force {
                                return Err(BranchError::AlreadyExists(new_name.clone()));
                            }
                            live_dst_resolves = is_live;
                            live_dst_is_symref = true;
                        }
                        Ok(None)
                        | Err(
                            crate::internal::symbolic_ref::SymbolicRefError::InvalidName { .. },
                        )
                        | Err(
                            crate::internal::symbolic_ref::SymbolicRefError::ReservedName { .. },
                        ) => {}
                        Err(err) => return Err(BranchError::StorageQueryFailed(err.to_string())),
                    }
                }
                if branch::is_ai_managed_branch(&new_name) {
                    return Err(BranchError::Locked(new_name.clone()));
                }
                if live_destination_exists && !force {
                    return Err(BranchError::AlreadyExists(new_name.clone()));
                }
                if force && (live_destination_exists || live_dst_resolves) {
                    check_destination_policy_with_conn(&txn, &new_name).await?;
                }
                if let Some(conflicting) =
                    Branch::find_df_conflict_with_conn(&txn, &new_name, None, Some(&old_name))
                        .await
                        .map_err(map_branch_store_error)?
                {
                    return Err(BranchError::RefNamespaceConflict {
                        target: new_name.clone(),
                        conflicting,
                    });
                }
                if let Some(other) =
                    Head::branch_checked_out_elsewhere_result_with_conn(&txn, &old_name)
                        .await
                        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
                {
                    return Err(BranchError::CheckedOutElsewhere(
                        "rename",
                        old_name.clone(),
                        other,
                    ));
                }
                if let Some(other) =
                    Head::branch_checked_out_elsewhere_result_with_conn(&txn, &new_name)
                        .await
                        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
                {
                    return Err(BranchError::CheckedOutElsewhere(
                        "rename",
                        new_name.clone(),
                        other,
                    ));
                }
                if let Head::Branch(current) = Head::current_result_with_conn(&txn)
                    .await
                    .map_err(map_branch_store_error)?
                    && current == new_name
                {
                    return Err(BranchError::RenameOntoCurrentBranch(new_name.clone()));
                }

                let live_rename_reflog_context = crate::internal::reflog::ReflogContext {
                    old_oid: live_commit_hash.clone(),
                    new_oid: live_commit_hash.clone(),
                    action: crate::internal::reflog::ReflogAction::Branch {
                        message: format!("Branch: renamed {old_ref_name} to {new_ref_name}"),
                    },
                };

                // SY-05: remove replaced destination symbolic_reference row
                // inside the same write transaction BEFORE inserting the new
                // direct branch row so the SY-14 trigger accepts the insert.
                if live_dst_is_symref {
                    crate::internal::symbolic_ref::delete_with_conn(
                        &txn,
                        &new_ref_name,
                        &WorktreeScope::Main,
                    )
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: format!("could not replace destination symbolic ref: {e}"),
                    })?;
                }

                Branch::update_branch_with_conn(&txn, &new_name, &live_commit_hash, None)
                    .await
                    .map_err(|e| BranchError::CreateFailed {
                        branch: new_name.clone(),
                        detail: e.to_string(),
                    })?;

                if let Head::Branch(name) = Head::current_result_with_conn(&txn)
                    .await
                    .map_err(map_branch_store_error)?
                    && name == old_name
                {
                    Head::update_result_with_conn(&txn, Head::Branch(new_name.clone()), None)
                        .await
                        .map_err(map_branch_store_error)?;
                }

                // Move branch metadata (lore.md §1.5) BEFORE deleting the old
                // ref so the delete's metadata cascade does not wipe the rows.
                crate::internal::metadata::MetadataKv::rename_target_with_conn(
                    &txn,
                    crate::internal::metadata::MetadataScope::Branch,
                    &old_name,
                    &new_name,
                )
                .await
                .map_err(|e| branch_config_write_error("branch metadata", e))?;

                // Migrate all non-encrypted `branch.<old>.*` config rows to
                // `branch.<new>.*`, preserving `id` order and multi-value duplicates.
                if force && live_destination_exists {
                    let stale_dst_rows = crate::internal::model::config_kv::Entity::find()
                        .filter(
                            crate::internal::model::config_kv::Column::Key
                                .starts_with(&new_cfg_prefix),
                        )
                        .filter(crate::internal::model::config_kv::Column::Encrypted.eq(0))
                        .all(&txn)
                        .await
                        .map_err(|e| {
                            branch_config_read_error("branch config", anyhow::anyhow!(e))
                        })?;
                    for row in stale_dst_rows {
                        if row
                            .key
                            .strip_prefix(&new_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                        {
                            let key = row.key.clone();
                            let active: crate::internal::model::config_kv::ActiveModel = row.into();
                            active
                                .delete(&txn)
                                .await
                                .map_err(|e| branch_config_write_error(&key, anyhow::anyhow!(e)))?;
                        }
                    }
                }

                let src_cfg_rows = crate::internal::model::config_kv::Entity::find()
                    .filter(
                        crate::internal::model::config_kv::Column::Key.starts_with(&old_cfg_prefix),
                    )
                    .filter(crate::internal::model::config_kv::Column::Encrypted.eq(0))
                    .order_by_asc(crate::internal::model::config_kv::Column::Id)
                    .all(&txn)
                    .await
                    .map_err(|e| branch_config_read_error("branch config", anyhow::anyhow!(e)))?;
                for row in src_cfg_rows {
                    if let Some(var) = row.key.strip_prefix(&old_cfg_prefix)
                        && !var.contains('.')
                    {
                        let dst_key = format!("{new_cfg_prefix}{var}");
                        let active = crate::internal::model::config_kv::ActiveModel {
                            id: Unchanged(row.id),
                            key: Set(dst_key.clone()),
                            ..Default::default()
                        };
                        active
                            .update(&txn)
                            .await
                            .map_err(|e| branch_config_write_error(&dst_key, anyhow::anyhow!(e)))?;
                    }
                }

                // Migrate source branch reflog to the new branch and append the
                // Git-compatible rename record inside the same write transaction.
                crate::internal::reflog::Reflog::rename_branch_with_conn(
                    &txn,
                    &old_name,
                    &new_name,
                    Some(&live_rename_reflog_context),
                )
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: format!("could not migrate branch reflog: {e}"),
                })?;

                Branch::delete_branch_result_with_conn(&txn, &old_name, None)
                    .await
                    .map_err(map_branch_store_error)?;

                if git_compat {
                    // Verify post-write, pre-commit invariants inside the same
                    // write transaction before committing.
                    let post_head = Head::current_result_with_conn(&txn)
                        .await
                        .map_err(map_branch_store_error)?;
                    if !matches!(post_head, Head::Branch(ref name) if name == &new_name) {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "post-write invariant failed: HEAD does not point to renamed branch"
                                .to_string(),
                        });
                    }
                    let post_new = Branch::find_branch_result_with_conn(&txn, &new_name, None)
                        .await
                        .map_err(map_branch_store_error)?;
                    if post_new.as_ref().map(|b| b.commit) != Some(live_old_branch.commit) {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "post-write invariant failed: renamed branch OID mismatch"
                                .to_string(),
                        });
                    }
                    let post_old = Branch::find_branch_result_with_conn(&txn, &old_name, None)
                        .await
                        .map_err(map_branch_store_error)?;
                    if post_old.is_some() {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "post-write invariant failed: old branch ref still exists"
                                .to_string(),
                        });
                    }
                    let post_old_meta = crate::internal::metadata::MetadataKv::list_with_conn(
                        &txn,
                        crate::internal::metadata::MetadataScope::Branch,
                        &old_name,
                        None,
                    )
                    .await
                    .map_err(|e| branch_config_read_error("branch metadata", e))?;
                    let post_new_meta = crate::internal::metadata::MetadataKv::list_with_conn(
                        &txn,
                        crate::internal::metadata::MetadataScope::Branch,
                        &new_name,
                        None,
                    )
                    .await
                    .map_err(|e| branch_config_read_error("branch metadata", e))?;
                    if !post_old_meta.is_empty() || post_new_meta.len() < pre_old_meta_count {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "post-write invariant failed: branch metadata not migrated"
                                .to_string(),
                        });
                    }
                    let post_old_reflog =
                        crate::internal::reflog::Reflog::find_all(&txn, &old_ref_name)
                            .await
                            .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
                    let post_new_reflog =
                        crate::internal::reflog::Reflog::find_all(&txn, &new_ref_name)
                            .await
                            .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
                    if !post_old_reflog.is_empty() || post_new_reflog.len() < pre_old_reflog_count {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "post-write invariant failed: branch reflog not migrated"
                                .to_string(),
                        });
                    }
                }

                if branch_rename_fail_before_commit() {
                    return Err(BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: "injected branch rename failure before commit".to_string(),
                    });
                }

                Ok(())
            }
            .await;

            match result {
                Ok(()) => {
                    txn.commit()
                        .await
                        .map_err(|e| BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: e.to_string(),
                        })?;
                }
                Err(error) => {
                    let _ = txn.rollback().await;
                    return Err(error);
                }
            }
        }
    }

    Ok(BranchOutput::Rename { old_name, new_name })
}

/// Copy a branch to a new name, keeping the original (`git branch -c`/`-C`).
/// With one argument the current branch is the source. The new branch is
/// created at the source's commit and all non-encrypted `branch.<old>.*`
/// config entries, branch metadata, and the source branch's reflog (plus a
/// trailing `Branch: copied ...` entry) are copied atomically. Copying a
/// branch onto itself (`old_name == new_name`) succeeds without mutating the
/// ref, config, or metadata, appending a `Branch: copied ...` reflog entry
/// (matching Git). `force` (`-C`) overwrites an existing distinct destination;
/// otherwise a clashing distinct destination is an error. HEAD is never moved
/// (the source remains intact).
async fn copy_branch_impl(args: &[String], force: bool) -> Result<BranchOutput, BranchError> {
    let (old_name, new_name) = match args.len() {
        0 => return Err(BranchError::RenameMissingName),
        1 => match Head::current().await {
            Head::Branch(name) => (name, interpret_local_branch_name(&args[0]).await?),
            Head::Detached(_) => return Err(detached_head_branch_error()),
        },
        2 => (
            interpret_local_branch_name(&args[0]).await?,
            interpret_local_branch_name(&args[1]).await?,
        ),
        _ => return Err(BranchError::CopyTooManyArgs),
    };

    if !is_valid_git_branch_name(&new_name) {
        return Err(BranchError::InvalidName(new_name));
    }
    if branch::is_ai_managed_branch(&new_name) && old_name != new_name {
        return Err(BranchError::Locked(new_name));
    }

    let old_branch = require_existing_local_branch(&old_name).await?;
    let commit_hash = old_branch.commit.to_string();
    let old_ref_name = format!("refs/heads/{old_name}");
    let new_ref_name = format!("refs/heads/{new_name}");
    let copy_reflog_context = crate::internal::reflog::ReflogContext {
        old_oid: commit_hash.clone(),
        new_oid: commit_hash.clone(),
        action: crate::internal::reflog::ReflogAction::Branch {
            message: format!("Branch: copied {old_ref_name} to {new_ref_name}"),
        },
    };

    // BR-12 (#691): copying a branch onto itself succeeds with ref, config,
    // and metadata untouched, while appending a `Branch: copied` reflog entry.
    if old_name == new_name {
        match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
            BranchError::RefUpdateFailed {
                branch: new_name.clone(),
                detail: e.to_string(),
            }
        })? {
            crate::storage::StorageBackendKind::Redb => {
                use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget};

                let git_store = crate::storage::runtime::open_current_git_store_read_write()
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: e.to_string(),
                    })?;
                let config_store =
                    crate::storage::runtime::open_current_repo_config_store_read_only()
                        .await
                        .map_err(|e| {
                            branch_config_read_error("branch config", anyhow::anyhow!(e))
                        })?;

                let mut append_write =
                    crate::internal::reflog::Reflog::build_reflog_write_with_store(
                        &*config_store,
                        &copy_reflog_context,
                        &new_ref_name,
                    )
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: e.to_string(),
                    })?;
                let existing_reflog = git_store
                    .list_reflog(&old_ref_name, None, None)
                    .await
                    .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
                if let Some(max_ts) = existing_reflog.iter().map(|r| r.timestamp).max() {
                    append_write.timestamp = append_write.timestamp.max(max_ts);
                }
                let key = RefKey::LocalBranch {
                    name: new_name.clone(),
                };
                let target = RefTarget::Direct(commit_hash.clone());
                match git_store
                    .update_ref_cas(&key, Some(&target), Some(&target), &[append_write])
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: format!("could not copy branch reflog: {e}"),
                    })? {
                    RefCasOutcome::Applied { .. } => {}
                    RefCasOutcome::CasConflict { .. } => {
                        return Err(BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: "concurrent modification while updating branch reflog"
                                .to_string(),
                        });
                    }
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                let txn = crate::internal::db::begin_write_transaction(&db)
                    .await
                    .map_err(|e| BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: e.to_string(),
                    })?;
                let result = crate::internal::reflog::Reflog::copy_reflog_with_conn(
                    &txn,
                    &old_ref_name,
                    &new_ref_name,
                    Some(&copy_reflog_context),
                )
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: format!("could not copy branch reflog: {e}"),
                });
                match result {
                    Ok(()) => {
                        txn.commit()
                            .await
                            .map_err(|e| BranchError::RefUpdateFailed {
                                branch: new_name.clone(),
                                detail: e.to_string(),
                            })?;
                    }
                    Err(error) => {
                        let _ = txn.rollback().await;
                        return Err(error);
                    }
                }
            }
        }
        return Ok(BranchOutput::Copy { old_name, new_name });
    }

    let destination_exists = Branch::find_branch_result(&new_name, None)
        .await
        .map_err(map_branch_store_error)?
        .is_some();
    if !force && destination_exists {
        return Err(BranchError::AlreadyExists(new_name));
    }
    // Even with -C, refuse to overwrite the checked-out branch: its ref would
    // move but HEAD / the working tree would not, leaving an inconsistent state
    // (Git likewise refuses to force-update the current branch).
    if force
        && let Head::Branch(current) = Head::current().await
        && current == new_name
    {
        return Err(BranchError::CopyOntoCurrentBranch(new_name));
    }

    // BR-36 (#689): reject hierarchical D/F ref-namespace collisions on copy
    // for both `-c` and `-C` (source branch is retained, so `exclude` is None).
    if let Some(conflicting) = Branch::find_df_conflict_result(&new_name, None, None)
        .await
        .map_err(map_branch_store_error)?
    {
        return Err(BranchError::RefNamespaceConflict {
            target: new_name,
            conflicting,
        });
    }

    let old_cfg_prefix = format!("branch.{old_name}.");
    let new_cfg_prefix = format!("branch.{new_name}.");

    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| branch_config_write_error("branch metadata", anyhow::anyhow!(e)))?
    {
        crate::storage::StorageBackendKind::Redb => {
            use crate::storage::git_store::{RefCasOutcome, RefKey, RefTarget, ReflogWrite};

            let _attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|e| {
                BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: format!("cannot acquire the branch-attach lock: {e}"),
                }
            })?;
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: e.to_string(),
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_write()
                .await
                .map_err(|e| branch_config_write_error("branch config", anyhow::anyhow!(e)))?;
            let meta = crate::storage::runtime::open_current_repo_metadata_store_read_write()
                .await
                .map_err(|e| branch_config_write_error("branch metadata", anyhow::anyhow!(e)))?;

            // Complete ALL fallible reads and pre-mutation validation before
            // modifying metadata, config, reflog, or refs.
            let src_key = RefKey::LocalBranch {
                name: old_name.clone(),
            };
            let live_src = git_store
                .get_ref(&src_key)
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
                .ok_or_else(|| BranchError::NotFound {
                    name: old_name.clone(),
                    similar: Vec::new(),
                })?;
            let live_commit_hash = match live_src {
                RefTarget::Direct(oid) => oid,
                RefTarget::Symbolic(_) => {
                    return Err(BranchError::StorageQueryFailed(format!(
                        "unexpected symbolic target for local branch '{old_name}'"
                    )));
                }
            };

            let dst_key = RefKey::LocalBranch {
                name: new_name.clone(),
            };
            let expected_dst = git_store
                .get_ref(&dst_key)
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            if expected_dst.is_some() && !force {
                return Err(BranchError::AlreadyExists(new_name.clone()));
            }
            if expected_dst.is_some()
                && let Some(error) = destination_policy_with_store(&*meta, &new_name).await?
            {
                return Err(error);
            }
            if force
                && let Head::Branch(current) = Head::current_result_with_store(&*git_store)
                    .await
                    .map_err(map_branch_store_error)?
                && current == new_name
            {
                return Err(BranchError::CopyOntoCurrentBranch(new_name.clone()));
            }
            if let Some(other) =
                Head::branch_checked_out_elsewhere_result_with_store(&*git_store, &new_name)
                    .await
                    .map_err(map_branch_store_error)?
            {
                return Err(BranchError::CheckedOutElsewhere(
                    "copy",
                    new_name.clone(),
                    other,
                ));
            }

            let old_meta_snapshot = crate::internal::metadata::MetadataKv::list_with_store(
                &*meta,
                crate::internal::metadata::MetadataScope::Branch,
                &old_name,
                None,
            )
            .await
            .map_err(|e| branch_config_read_error("branch metadata", e))?;
            let new_meta_snapshot = crate::internal::metadata::MetadataKv::list_with_store(
                &*meta,
                crate::internal::metadata::MetadataScope::Branch,
                &new_name,
                None,
            )
            .await
            .map_err(|e| branch_config_read_error("branch metadata", e))?;
            let all_cfg_snapshot = config_store
                .list_all()
                .await
                .map_err(|e| branch_config_read_error("branch config", anyhow::anyhow!(e)))?;
            let old_cfg_snapshot: Vec<(String, String)> = all_cfg_snapshot
                .iter()
                .filter(|entry| {
                    !entry.encrypted
                        && entry
                            .key
                            .strip_prefix(&old_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                })
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect();
            let new_cfg_snapshot: Vec<(String, String)> = all_cfg_snapshot
                .iter()
                .filter(|entry| {
                    !entry.encrypted
                        && entry
                            .key
                            .strip_prefix(&new_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                })
                .map(|entry| (entry.key.clone(), entry.value.clone()))
                .collect();

            let src_reflogs = git_store
                .list_reflog(&old_ref_name, None, None)
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            let stale_dst_reflogs = if force && expected_dst.is_some() {
                git_store
                    .list_reflog(&new_ref_name, None, None)
                    .await
                    .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
            } else {
                Vec::new()
            };

            let live_copy_reflog_context = crate::internal::reflog::ReflogContext {
                old_oid: live_commit_hash.clone(),
                new_oid: live_commit_hash.clone(),
                action: crate::internal::reflog::ReflogAction::Branch {
                    message: format!("Branch: copied {old_ref_name} to {new_ref_name}"),
                },
            };
            let mut max_src_ts: i64 = 0;
            let mut reflog_writes = Vec::with_capacity(src_reflogs.len() + 1);
            for entry in src_reflogs.iter().rev() {
                if entry.timestamp > max_src_ts {
                    max_src_ts = entry.timestamp;
                }
                reflog_writes.push(ReflogWrite {
                    ref_name: new_ref_name.clone(),
                    old_oid: entry.old_oid.clone(),
                    new_oid: entry.new_oid.clone(),
                    committer_name: entry.committer_name.clone(),
                    committer_email: entry.committer_email.clone(),
                    timestamp: entry.timestamp,
                    action: entry.action.clone(),
                    message: entry.message.clone(),
                    worktree_id: entry.worktree_id.clone(),
                });
            }
            let mut append_write = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                &*config_store,
                &live_copy_reflog_context,
                &new_ref_name,
            )
            .await
            .map_err(|e| BranchError::RefUpdateFailed {
                branch: new_name.clone(),
                detail: e.to_string(),
            })?;
            append_write.timestamp = append_write.timestamp.max(max_src_ts);
            reflog_writes.push(append_write);

            // Step 1: Apply the ref CAS and append the copied reflog rows FIRST
            // (before mutating any config/metadata or pruning pre-existing `-C`
            // destination reflog rows). On a CAS conflict or error, zero config,
            // zero metadata, and zero destination reflogs have been touched, so
            // concurrent edits to either source or destination are never erased.
            if let Some(race_oid) = branch_copy_race_update_dest_before_cas(&live_commit_hash) {
                if branch_copy_pre_cas_concurrent_edits_enabled() {
                    let _ = config_store
                        .set(&format!("{old_cfg_prefix}custom"), "src-concurrent", false)
                        .await;
                    let _ = config_store
                        .set(&format!("{new_cfg_prefix}remote"), "dst-concurrent", false)
                        .await;
                    let _ = meta
                        .set_metadata("branch", &old_name, "owner", "src-concurrent", "text")
                        .await;
                    let _ = meta
                        .set_metadata("branch", &new_name, "owner", "dst-concurrent", "text")
                        .await;
                }
                let race_target = RefTarget::Direct(race_oid);
                let _ = git_store
                    .update_ref_cas(&dst_key, expected_dst.as_ref(), Some(&race_target), &[])
                    .await;
            }

            let new_target = RefTarget::Direct(live_commit_hash.clone());
            let (written_reflog_ids, written_ref_gen) = match git_store
                .update_ref_cas_with_reflog_ops(
                    &dst_key,
                    expected_dst.as_ref(),
                    None,
                    Some(&new_target),
                    None,
                    &reflog_writes,
                )
                .await
            {
                Ok((RefCasOutcome::Applied { .. }, ids, Some(ref_gen))) => (ids, ref_gen),
                Ok((RefCasOutcome::Applied { .. }, _, None)) => {
                    return Err(BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: "storage backend did not return a per-ref generation for Redb copy"
                            .to_string(),
                    });
                }
                Ok((RefCasOutcome::CasConflict { .. }, _, _)) => {
                    if !force {
                        return Err(BranchError::AlreadyExists(new_name.clone()));
                    }
                    return Err(BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: "concurrent modification while copying branch".to_string(),
                    });
                }
                Err(e) => {
                    return Err(BranchError::RefUpdateFailed {
                        branch: new_name.clone(),
                        detail: format!("could not copy branch reflog: {e}"),
                    });
                }
            };

            // Helper closure for atomic ABA-safe ref + exact-ID reflog
            // compensation: reverts `dst_key` from `(Some(&new_target),
            // written_ref_gen)` back to `expected_dst` and deletes ONLY the
            // exact `written_reflog_ids` created by THIS copy in a single write
            // transaction. If a concurrent ref update moved `dst_key` (even if
            // it later moved back to `new_target` in an ABA sequence), the CAS
            // detects the target or generation conflict and leaves both the ref
            // and all reflog rows completely untouched.
            let rollback_ref_and_reflog = || {
                let git_store = std::sync::Arc::clone(&git_store);
                let dst_key = dst_key.clone();
                let new_target = new_target.clone();
                let expected_dst = expected_dst.clone();
                let new_ref_name = new_ref_name.clone();
                let new_name = new_name.clone();
                let written_reflog_ids = written_reflog_ids.clone();
                async move {
                    let mut errs = Vec::new();
                    match git_store
                        .update_ref_cas_with_reflog_ops(
                            &dst_key,
                            Some(&new_target),
                            Some(written_ref_gen),
                            expected_dst.as_ref(),
                            Some((&new_ref_name, None, &written_reflog_ids)),
                            &[],
                        )
                        .await
                    {
                        Ok((RefCasOutcome::Applied { .. }, _, _)) => {}
                        Ok((RefCasOutcome::CasConflict { .. }, _, _)) => {
                            errs.push(format!(
                                "restore branch ref '{new_name}': concurrent modification"
                            ));
                        }
                        Err(rb_err) => {
                            errs.push(format!("restore branch ref '{new_name}': {rb_err}"));
                        }
                    }
                    errs
                }
            };

            // Step 2: Copy branch metadata (lore.md §1.5) to `new_name` ONLY
            // using per-key conditional `(value, value_type)` CAS so source
            // (`old_name`) is never mutated and rollback can revert only keys
            // written by THIS copy without erasing concurrent edits (including
            // type-only edits that keep `value` unchanged).
            if branch_copy_pre_meta_race_mode().as_deref() == Some("type-only-edit") {
                let _ = meta
                    .set_metadata("branch", &new_name, "tier", "prod", "json")
                    .await;
                let _ = meta
                    .set_metadata("branch", &new_name, "owner", "bob", "json")
                    .await;
            }
            let before_meta: std::collections::BTreeMap<String, (String, String)> =
                new_meta_snapshot
                    .iter()
                    .map(|e| (e.key.clone(), (e.value.clone(), e.value_type.clone())))
                    .collect();
            let target_meta: std::collections::BTreeMap<String, (String, String)> =
                old_meta_snapshot
                    .iter()
                    .map(|e| (e.key.clone(), (e.value.clone(), e.value_type.clone())))
                    .collect();
            let meta_scope = crate::internal::metadata::MetadataScope::Branch.as_str();
            let mut applied_meta_ops: Vec<AppliedBranchMetadataOp> = Vec::new();
            let meta_copy_res: Result<(), anyhow::Error> = async {
                for (key, (before_val, before_type)) in &before_meta {
                    if !target_meta.contains_key(key) {
                        match meta
                            .cas_metadata_typed(
                                meta_scope,
                                &new_name,
                                key,
                                Some((before_val.as_str(), before_type.as_str())),
                                None,
                            )
                            .await
                        {
                            Ok(crate::storage::MetadataCasOutcome::Swapped { .. }) => {
                                applied_meta_ops.push(AppliedBranchMetadataOp {
                                    key: key.clone(),
                                    before: Some((before_val.clone(), before_type.clone())),
                                    written: None,
                                });
                            }
                            Ok(crate::storage::MetadataCasOutcome::Conflict { .. }) => {}
                            Err(err) => return Err(anyhow::anyhow!(err)),
                        }
                    }
                }
                for (key, (target_val, target_type)) in &target_meta {
                    let before_opt = before_meta.get(key);
                    if before_opt.is_some_and(|(bv, bt)| bv == target_val && bt == target_type) {
                        continue;
                    }
                    let expected = before_opt.map(|(v, t)| (v.as_str(), t.as_str()));
                    match meta
                        .cas_metadata_typed(
                            meta_scope,
                            &new_name,
                            key,
                            expected,
                            Some((target_val.as_str(), target_type.as_str())),
                        )
                        .await
                    {
                        Ok(crate::storage::MetadataCasOutcome::Swapped { .. }) => {
                            applied_meta_ops.push(AppliedBranchMetadataOp {
                                key: key.clone(),
                                before: before_opt.cloned(),
                                written: Some((target_val.clone(), target_type.clone())),
                            });
                        }
                        Ok(crate::storage::MetadataCasOutcome::Conflict { .. }) => {}
                        Err(err) => return Err(anyhow::anyhow!(err)),
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = meta_copy_res {
                let mut rb_errs = Vec::new();
                if let Err(rb_err) =
                    rollback_copied_branch_metadata(&*meta, &new_name, &applied_meta_ops).await
                {
                    rb_errs.push(rb_err);
                }
                rb_errs.extend(rollback_ref_and_reflog().await);
                return Err(attach_rollback_errors(
                    branch_config_write_error("branch metadata", err),
                    &new_name,
                    rb_errs,
                ));
            }

            // Step 3: Copy all non-encrypted `branch.<old>.*` config entries to
            // `branch.<new>.*` using per-key atomic `cas_plaintext_values`,
            // preserving insertion order and multi-value duplicates, and
            // tracking only destination keys mutated by THIS copy.
            let mut before_cfg: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for (k, v) in &new_cfg_snapshot {
                before_cfg.entry(k.clone()).or_default().push(v.clone());
            }
            let mut copied_cfg: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for (src_key, val) in &old_cfg_snapshot {
                if let Some(var) = src_key.strip_prefix(&old_cfg_prefix)
                    && !var.contains('.')
                {
                    let dst_key = format!("{new_cfg_prefix}{var}");
                    copied_cfg.entry(dst_key).or_default().push(val.clone());
                }
            }
            let target_cfg: std::collections::BTreeMap<String, Vec<String>> =
                if force && expected_dst.is_some() {
                    copied_cfg
                } else {
                    let mut merged = before_cfg.clone();
                    for (k, vals) in copied_cfg {
                        merged.entry(k).or_default().extend(vals);
                    }
                    merged
                };
            let mut all_dst_cfg_keys: std::collections::BTreeSet<String> =
                before_cfg.keys().cloned().collect();
            all_dst_cfg_keys.extend(target_cfg.keys().cloned());

            let mut applied_cfg_ops: Vec<AppliedBranchConfigOp> = Vec::new();
            let cfg_result: Result<(), BranchError> = async {
                for dst_key in all_dst_cfg_keys {
                    let before_vals = before_cfg.get(&dst_key).cloned().unwrap_or_default();
                    let target_vals = target_cfg.get(&dst_key).cloned().unwrap_or_default();
                    if before_vals == target_vals {
                        continue;
                    }
                    let applied = config_store
                        .cas_plaintext_values(&dst_key, &before_vals, &target_vals)
                        .await
                        .map_err(|e| branch_config_write_error(&dst_key, anyhow::anyhow!(e)))?;
                    if applied {
                        applied_cfg_ops.push(AppliedBranchConfigOp {
                            key: dst_key,
                            before: before_vals,
                            written: target_vals,
                        });
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = cfg_result {
                let mut rb_errs = Vec::new();
                if let Err(rb_err) =
                    rollback_copied_branch_config(&*config_store, &applied_cfg_ops).await
                {
                    rb_errs.push(rb_err);
                }
                if let Err(rb_err) =
                    rollback_copied_branch_metadata(&*meta, &new_name, &applied_meta_ops).await
                {
                    rb_errs.push(rb_err);
                }
                rb_errs.extend(rollback_ref_and_reflog().await);
                return Err(attach_rollback_errors(err, &new_name, rb_errs));
            }

            // Step 4: Prune pre-existing destination reflog rows on `-C` now
            // that ref, metadata, and config updates have all succeeded.
            if force && !stale_dst_reflogs.is_empty() {
                if let Some(post_race) = branch_copy_post_cas_race_mode() {
                    if post_race == "ref-and-edits" {
                        let _ = config_store
                            .set(&format!("{old_cfg_prefix}custom"), "src-post-cas", false)
                            .await;
                        let _ = config_store
                            .set(&format!("{new_cfg_prefix}remote"), "dst-post-cas", false)
                            .await;
                        let _ = config_store
                            .set(&format!("{new_cfg_prefix}extra"), "dst-extra-live", false)
                            .await;
                        let _ = meta
                            .set_metadata("branch", &old_name, "owner", "src-post-cas", "text")
                            .await;
                        let _ = meta
                            .set_metadata("branch", &new_name, "owner", "dst-post-cas", "text")
                            .await;
                        let _ = meta
                            .set_metadata("branch", &new_name, "extra", "dst-extra-live", "text")
                            .await;
                        let concurrent_oid = std::env::var("LIBRA_TEST_BRANCH_COPY_POST_CAS_OID")
                            .ok()
                            .filter(|v| !v.is_empty())
                            .unwrap_or_else(|| "1".repeat(live_commit_hash.len()));
                        let concurrent_target = RefTarget::Direct(concurrent_oid.clone());
                        let concurrent_reflog = ReflogWrite {
                            ref_name: new_ref_name.clone(),
                            old_oid: live_commit_hash.clone(),
                            new_oid: concurrent_oid,
                            timestamp: max_src_ts.saturating_add(10),
                            committer_name: "Concurrent Writer".to_string(),
                            committer_email: "concurrent@example.com".to_string(),
                            action: "commit".to_string(),
                            message: "concurrent post-cas branch update".to_string(),
                            worktree_id: None,
                        };
                        let _ = git_store
                            .update_ref_cas(
                                &dst_key,
                                Some(&new_target),
                                Some(&concurrent_target),
                                &[concurrent_reflog],
                            )
                            .await;
                    } else if post_race == "same-oid-reflog" {
                        let concurrent_reflog = ReflogWrite {
                            ref_name: new_ref_name.clone(),
                            old_oid: live_commit_hash.clone(),
                            new_oid: live_commit_hash.clone(),
                            timestamp: max_src_ts.saturating_add(10),
                            committer_name: "Concurrent Writer".to_string(),
                            committer_email: "concurrent@example.com".to_string(),
                            action: "update-ref".to_string(),
                            message: "concurrent same-oid reflog entry".to_string(),
                            worktree_id: None,
                        };
                        let _ = git_store
                            .update_ref_cas(
                                &dst_key,
                                Some(&new_target),
                                Some(&new_target),
                                &[concurrent_reflog],
                            )
                            .await;
                    } else if post_race == "ref-aba" {
                        let other_oid = std::env::var("LIBRA_TEST_BRANCH_COPY_POST_CAS_OID")
                            .ok()
                            .filter(|v| !v.is_empty())
                            .unwrap_or_else(|| "1".repeat(live_commit_hash.len()));
                        let other_target = RefTarget::Direct(other_oid.clone());
                        let move_away_reflog = ReflogWrite {
                            ref_name: new_ref_name.clone(),
                            old_oid: live_commit_hash.clone(),
                            new_oid: other_oid.clone(),
                            timestamp: max_src_ts.saturating_add(10),
                            committer_name: "Concurrent Writer".to_string(),
                            committer_email: "concurrent@example.com".to_string(),
                            action: "commit".to_string(),
                            message: "concurrent aba move away".to_string(),
                            worktree_id: None,
                        };
                        let _ = git_store
                            .update_ref_cas(
                                &dst_key,
                                Some(&new_target),
                                Some(&other_target),
                                &[move_away_reflog],
                            )
                            .await;
                        let move_back_reflog = ReflogWrite {
                            ref_name: new_ref_name.clone(),
                            old_oid: other_oid,
                            new_oid: live_commit_hash.clone(),
                            timestamp: max_src_ts.saturating_add(11),
                            committer_name: "Concurrent Writer".to_string(),
                            committer_email: "concurrent@example.com".to_string(),
                            action: "reset".to_string(),
                            message: "concurrent aba move back".to_string(),
                            worktree_id: None,
                        };
                        let _ = git_store
                            .update_ref_cas(
                                &dst_key,
                                Some(&other_target),
                                Some(&new_target),
                                &[move_back_reflog],
                            )
                            .await;
                    } else if post_race == "meta-type-only-edit" {
                        let _ = meta
                            .set_metadata("branch", &new_name, "owner", "alice", "json")
                            .await;
                    }
                }

                let stale_ids: Vec<i64> = stale_dst_reflogs.iter().map(|r| r.id).collect();
                let cleanup_res = if branch_copy_fail_stale_reflog_cleanup() {
                    Err(crate::storage::StorageBackendError::BackendInternal {
                        detail: "injected stale destination reflog cleanup failure".to_string(),
                    })
                } else {
                    git_store
                        .delete_reflog_entries(&new_ref_name, None, &stale_ids)
                        .await
                        .map(|_| ())
                };
                if let Err(err) = cleanup_res {
                    let mut rb_errs = Vec::new();
                    rb_errs.extend(rollback_ref_and_reflog().await);
                    if let Err(rb_err) =
                        rollback_copied_branch_config(&*config_store, &applied_cfg_ops).await
                    {
                        rb_errs.push(rb_err);
                    }
                    if let Err(rb_err) =
                        rollback_copied_branch_metadata(&*meta, &new_name, &applied_meta_ops).await
                    {
                        rb_errs.push(rb_err);
                    }
                    return Err(attach_rollback_errors(
                        BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: format!("could not clear destination reflog: {err}"),
                        },
                        &new_name,
                        rb_errs,
                    ));
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::{
                ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter,
                QueryOrder,
            };

            let db = get_db_conn_instance().await;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: e.to_string(),
                })?;

            let result: Result<(), BranchError> = async {
                let live_old_branch = Branch::find_branch_result_with_conn(&txn, &old_name, None)
                    .await
                    .map_err(map_branch_store_error)?
                    .ok_or_else(|| BranchError::NotFound {
                        name: old_name.clone(),
                        similar: Vec::new(),
                    })?;
                let live_commit_hash = live_old_branch.commit.to_string();
                let live_destination_exists =
                    Branch::find_branch_result_with_conn(&txn, &new_name, None)
                        .await
                        .map_err(map_branch_store_error)?
                        .is_some();
                if !force && live_destination_exists {
                    return Err(BranchError::AlreadyExists(new_name.clone()));
                }
                if live_destination_exists {
                    check_destination_policy_with_conn(&txn, &new_name).await?;
                }
                if force
                    && let Head::Branch(current) = Head::current_result_with_conn(&txn)
                        .await
                        .map_err(map_branch_store_error)?
                    && current == new_name
                {
                    return Err(BranchError::CopyOntoCurrentBranch(new_name.clone()));
                }
                if force
                    && let Some(other) =
                        Head::branch_checked_out_elsewhere_result_with_conn(&txn, &new_name)
                            .await
                            .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
                {
                    return Err(BranchError::CheckedOutElsewhere(
                        "copy",
                        new_name.clone(),
                        other,
                    ));
                }
                if let Some(conflicting) =
                    Branch::find_df_conflict_with_conn(&txn, &new_name, None, None)
                        .await
                        .map_err(map_branch_store_error)?
                {
                    return Err(BranchError::RefNamespaceConflict {
                        target: new_name.clone(),
                        conflicting,
                    });
                }

                let live_copy_reflog_context = crate::internal::reflog::ReflogContext {
                    old_oid: live_commit_hash.clone(),
                    new_oid: live_commit_hash.clone(),
                    action: crate::internal::reflog::ReflogAction::Branch {
                        message: format!("Branch: copied {old_ref_name} to {new_ref_name}"),
                    },
                };

                Branch::update_branch_with_conn(&txn, &new_name, &live_commit_hash, None)
                    .await
                    .map_err(|e| BranchError::CreateFailed {
                        branch: new_name.clone(),
                        detail: e.to_string(),
                    })?;

                // Copy branch metadata (lore.md §1.5) inside the same write
                // transaction so any downstream failure rolls it back.
                crate::internal::metadata::MetadataKv::copy_target_with_conn(
                    &txn,
                    crate::internal::metadata::MetadataScope::Branch,
                    &old_name,
                    &new_name,
                )
                .await
                .map_err(|e| branch_config_write_error("branch metadata", e))?;

                // Copy all non-encrypted `branch.<old>.*` config rows to
                // `branch.<new>.*`, preserving `id` order and multi-value duplicates.
                if force && live_destination_exists {
                    let stale_dst_rows = crate::internal::model::config_kv::Entity::find()
                        .filter(
                            crate::internal::model::config_kv::Column::Key
                                .starts_with(&new_cfg_prefix),
                        )
                        .filter(crate::internal::model::config_kv::Column::Encrypted.eq(0))
                        .all(&txn)
                        .await
                        .map_err(|e| {
                            branch_config_read_error("branch config", anyhow::anyhow!(e))
                        })?;
                    for row in stale_dst_rows {
                        if row
                            .key
                            .strip_prefix(&new_cfg_prefix)
                            .is_some_and(|var| !var.contains('.'))
                        {
                            let key = row.key.clone();
                            let active: crate::internal::model::config_kv::ActiveModel = row.into();
                            active
                                .delete(&txn)
                                .await
                                .map_err(|e| branch_config_write_error(&key, anyhow::anyhow!(e)))?;
                        }
                    }
                }

                let src_cfg_rows = crate::internal::model::config_kv::Entity::find()
                    .filter(
                        crate::internal::model::config_kv::Column::Key.starts_with(&old_cfg_prefix),
                    )
                    .filter(crate::internal::model::config_kv::Column::Encrypted.eq(0))
                    .order_by_asc(crate::internal::model::config_kv::Column::Id)
                    .all(&txn)
                    .await
                    .map_err(|e| branch_config_read_error("branch config", anyhow::anyhow!(e)))?;
                for row in src_cfg_rows {
                    if let Some(var) = row.key.strip_prefix(&old_cfg_prefix)
                        && !var.contains('.')
                    {
                        let dst_key = format!("{new_cfg_prefix}{var}");
                        let active = crate::internal::model::config_kv::ActiveModel {
                            key: Set(dst_key.clone()),
                            value: Set(row.value),
                            encrypted: Set(0),
                            ..Default::default()
                        };
                        active
                            .insert(&txn)
                            .await
                            .map_err(|e| branch_config_write_error(&dst_key, anyhow::anyhow!(e)))?;
                    }
                }

                // Copy source branch reflog to the new branch and append the
                // Git-compatible copy record inside the same write transaction.
                crate::internal::reflog::Reflog::copy_reflog_with_conn(
                    &txn,
                    &old_ref_name,
                    &new_ref_name,
                    Some(&live_copy_reflog_context),
                )
                .await
                .map_err(|e| BranchError::RefUpdateFailed {
                    branch: new_name.clone(),
                    detail: format!("could not copy branch reflog: {e}"),
                })?;

                Ok(())
            }
            .await;

            match result {
                Ok(()) => {
                    txn.commit()
                        .await
                        .map_err(|e| BranchError::RefUpdateFailed {
                            branch: new_name.clone(),
                            detail: e.to_string(),
                        })?;
                }
                Err(error) => {
                    let _ = txn.rollback().await;
                    return Err(error);
                }
            }
        }
    }

    Ok(BranchOutput::Copy { old_name, new_name })
}

/// Return the set of local branch short names currently checked out as HEAD in
/// any worktree OTHER than the current worktree (`RBT-05` / `#675`).
async fn branches_checked_out_in_other_worktrees() -> Result<HashSet<String>, BranchError> {
    let current_scope = WorktreeScope::current();
    let own_worktree_id = current_scope.worktree_id();
    let mut branches = HashSet::new();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            let heads = store
                .list_all_local_heads()
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            for rec in heads {
                if rec.key.worktree_id() != own_worktree_id
                    && let crate::storage::RefTarget::Symbolic(name) = rec.target
                    && !name.is_empty()
                {
                    let short = name.strip_prefix("refs/heads/").unwrap_or(&name);
                    branches.insert(short.to_string());
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

            use crate::internal::model::reference;

            let db = get_db_conn_instance().await;
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
                .filter(reference::Column::Remote.is_null())
                .all(&db)
                .await
                .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
            for row in rows {
                if row.worktree_id.as_deref() != own_worktree_id
                    && let Some(name) = row.name
                    && !name.is_empty()
                {
                    let short = name.strip_prefix("refs/heads/").unwrap_or(&name);
                    branches.insert(short.to_string());
                }
            }
        }
    }
    Ok(branches)
}

/// Return `true` if `name` matches any Git-style wildcard pattern in `patterns`
/// (`wildmatch` with flags = 0, optionally folded when `ignore_case` is set).
fn matches_any_branch_pattern(name: &str, patterns: &[&str], ignore_case: bool) -> bool {
    if ignore_case {
        let folded_name = name.to_lowercase();
        patterns.iter().any(|pattern| {
            crate::command::log::decorate_filter::wildmatch(&pattern.to_lowercase(), &folded_name)
        })
    } else {
        patterns
            .iter()
            .any(|pattern| crate::command::log::decorate_filter::wildmatch(pattern, name))
    }
}

/// Body of `libra branch -l` / `-r` / `-a` (with optional commit filters).
///
/// Functional scope:
/// - Picks a [`BranchListMode`] from `args.all`/`args.remotes`, fetches
///   the matching branches, and runs [`filter_branches`] for any
///   `--contains`/`--no-contains` arguments.
/// - Records HEAD (branch name vs detached commit) so the human renderer
///   can mark the current branch and emit "HEAD detached at" / "(unborn)"
///   banners.
async fn collect_branch_output(args: &BranchArgs) -> Result<BranchOutput, BranchError> {
    let list_mode = if args.all {
        BranchListMode::All
    } else if args.remotes {
        BranchListMode::Remote
    } else {
        BranchListMode::Local
    };
    let list_patterns = args.positional_list_patterns();
    let merged_specs = args.merged.as_deref().unwrap_or(&[]);
    let no_merged_specs = args.no_merged.as_deref().unwrap_or(&[]);
    let cli_sort_keys = args.effective_cli_sort_keys();
    let effective_no_sort = args.effective_no_sort();
    let has_commit_filters = !args.contains.is_empty()
        || !args.no_contains.is_empty()
        || args.points_at.is_some()
        || !merged_specs.is_empty()
        || !no_merged_specs.is_empty()
        || !args.forked.is_empty()
        || !cli_sort_keys.is_empty()
        || !list_patterns.is_empty();
    let (head_name, mut detached_head) = match Head::current().await {
        Head::Branch(name) => (Some(name), None),
        Head::Detached(commit_hash) => (None, Some(commit_hash.to_string())),
    };
    if matches!(list_mode, BranchListMode::Remote)
        || !list_patterns.is_empty()
        || !args.forked.is_empty()
    {
        // Git omits the detached HEAD pseudo-entry on `-r` (remote-tracking
        // only), when filtering by pattern, or with `--forked` (detached HEAD
        // has no configured upstream).
        detached_head = None;
    }

    // Validate `--forked` patterns upfront so unknown literal branches always
    // fail closed (even when other filters or repo state would yield 0 items).
    let forked_matchers = resolve_forked_matchers(&args.forked).await?;

    let mut local_branches = match list_mode {
        BranchListMode::Local | BranchListMode::All => Branch::list_branches_result(None)
            .await
            .map_err(map_branch_store_error)?,
        BranchListMode::Remote => vec![],
    };
    let mut local_symref_targets: HashMap<String, String> = HashMap::new();
    if matches!(list_mode, BranchListMode::Local | BranchListMode::All) {
        let existing_local: HashSet<String> =
            local_branches.iter().map(|b| b.name.clone()).collect();
        let sym_rows = crate::internal::symbolic_ref::list_symbolic_refs(&WorktreeScope::Main)
            .await
            .map_err(|err| BranchError::StorageQueryFailed(err.to_string()))?;
        for (full_name, _immediate_target) in sym_rows {
            let Some(short_name) = full_name.strip_prefix("refs/heads/") else {
                continue;
            };
            if existing_local.contains(short_name) {
                continue;
            }
            let resolved = match crate::internal::symbolic_ref::resolve_symbolic_ref(
                &full_name,
                &WorktreeScope::Main,
                true,
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(
                    crate::internal::symbolic_ref::SymbolicRefResolveError::Cycle { .. }
                    | crate::internal::symbolic_ref::SymbolicRefResolveError::MaxDepthExceeded {
                        ..
                    }
                    | crate::internal::symbolic_ref::SymbolicRefResolveError::NotSymbolic { .. }
                    | crate::internal::symbolic_ref::SymbolicRefResolveError::DetachedHeadTarget {
                        ..
                    },
                ) => continue,
                Err(
                    crate::internal::symbolic_ref::SymbolicRefResolveError::Database(detail)
                    | crate::internal::symbolic_ref::SymbolicRefResolveError::Corrupt(detail),
                ) => {
                    return Err(BranchError::StorageQueryFailed(detail));
                }
            };
            let Some(commit) = Branch::resolve_full_ref_oid_result(&resolved.final_target)
                .await
                .map_err(map_branch_store_error)?
            else {
                // Dangling symbolic ref: skip cleanly matching Git.
                continue;
            };
            local_symref_targets.insert(short_name.to_string(), resolved.final_target);
            local_branches.push(Branch {
                name: short_name.to_string(),
                commit,
                remote: None,
            });
        }
    }
    let mut remote_branches = if matches!(list_mode, BranchListMode::Remote | BranchListMode::All)
        && forked_matchers.is_empty()
    {
        load_remote_branches().await?
    } else {
        vec![]
    };

    if !forked_matchers.is_empty() {
        local_branches =
            filter_branches_by_forked(local_branches, &forked_matchers, args.ignore_case).await?;
    }

    let points_at = match args.points_at.as_deref() {
        Some(points_at) => Some(
            get_target_commit(points_at)
                .await
                .map_err(|_| BranchError::InvalidCommit(points_at.to_string()))?,
        ),
        None => None,
    };
    if let Some(points_at) = points_at {
        local_branches.retain(|branch| branch.commit == points_at);
        remote_branches.retain(|branch| branch.commit == points_at);
        if detached_head
            .as_deref()
            .is_some_and(|oid| oid != points_at.to_string())
        {
            detached_head = None;
        }
    }

    let contains_set = resolve_commits(&args.contains).await?;
    let no_contains_set = resolve_commits(&args.no_contains).await?;
    // `--merged`/`--no-merged` keep (or drop) branches whose tip is reachable
    // from any target commit (union semantics matching Git `for-each-ref` /
    // `branch` docs) — the inverse of `--contains`.
    let merged_set = resolve_reachable_for_merge(merged_specs).await?;
    let no_merged_set = resolve_reachable_for_merge(no_merged_specs).await?;
    for branches in [&mut local_branches, &mut remote_branches] {
        filter_branches_result(branches, &contains_set, &no_contains_set)?;
        if let Some(set) = &merged_set {
            branches.retain(|branch| set.contains(&branch.commit));
        }
        if let Some(set) = &no_merged_set {
            branches.retain(|branch| !set.contains(&branch.commit));
        }
    }
    if let Some(detached_oid_str) = detached_head.as_deref()
        && let Ok(detached_oid) = crate::internal::object_format::parse_repo_oid(detached_oid_str)
    {
        let mut synthetic = vec![Branch {
            name: "HEAD".to_string(),
            commit: detached_oid,
            remote: None,
        }];
        filter_branches_result(&mut synthetic, &contains_set, &no_contains_set)?;
        if let Some(set) = &merged_set {
            synthetic.retain(|branch| set.contains(&branch.commit));
        }
        if let Some(set) = &no_merged_set {
            synthetic.retain(|branch| !set.contains(&branch.commit));
        }
        if synthetic.is_empty() {
            detached_head = None;
        }
    }
    if !list_patterns.is_empty() {
        local_branches.retain(|branch| {
            matches_any_branch_pattern(&branch.name, &list_patterns, args.ignore_case)
        });
        remote_branches.retain(|branch| {
            let short_name = plain_branch_display_name(branch);
            matches_any_branch_pattern(&short_name, &list_patterns, args.ignore_case)
        });
    }
    let local_branches_empty = local_branches.is_empty();

    let other_worktree_branches = if !local_branches.is_empty() {
        branches_checked_out_in_other_worktrees().await?
    } else {
        HashSet::new()
    };

    let current_name = head_name.as_deref();
    let mut entries = Vec::new();
    for branch in local_branches {
        let is_current = current_name == Some(branch.name.as_str());
        let checked_out_worktree = !is_current && other_worktree_branches.contains(&branch.name);
        let symref_target = local_symref_targets.get(&branch.name).cloned();
        entries.push(BranchListEntry {
            current: is_current,
            checked_out_worktree,
            commit: branch.commit.to_string(),
            display_name: branch.name.clone(),
            plain_name: branch.name.clone(),
            name: branch.name,
            symref_target,
        });
    }
    for branch in &remote_branches {
        let plain_name = match list_mode {
            BranchListMode::All => format!("remotes/{}", plain_branch_display_name(branch)),
            _ => plain_branch_display_name(branch),
        };
        let canonical_name = branch
            .remote
            .as_deref()
            .map(|remote| remote_tracking_refname(remote, &branch.name))
            .unwrap_or_else(|| branch.name.clone());
        entries.push(BranchListEntry {
            current: false,
            checked_out_worktree: false,
            commit: branch.commit.to_string(),
            display_name: match list_mode {
                BranchListMode::All => plain_name.clone().red().to_string(),
                _ => format_branch_name(branch),
            },
            plain_name,
            name: canonical_name,
            symref_target: None,
        });
    }

    // Git `branch -a`/`-r` insert `[<remotes>/]<remote>/HEAD -> <remote>/<branch>`
    // for each cached remote HEAD symref AND `[<remotes>/]<remote>/HEAD` for direct
    // (detached) remote HEAD refs (`DEFER-UR-06`), regardless of whether
    // `remote.<name>.url` is configured (`RBT-06`).
    if matches!(list_mode, BranchListMode::Remote | BranchListMode::All)
        && forked_matchers.is_empty()
    {
        let _ = ConfigKv::all_remote_configs()
            .await
            .map_err(|e| branch_config_read_error("remote configuration", e))?;
        let backend = crate::storage::runtime::detect_current_repo_backend()
            .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
        let remote_heads = match backend {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?;
                Head::list_all_remote_heads_result_with_store(&*store)
                    .await
                    .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db = get_db_conn_instance().await;
                Head::list_all_remote_heads_result_with_conn(&db)
                    .await
                    .map_err(|e| BranchError::StorageQueryFailed(e.to_string()))?
            }
        };
        for (remote_name, remote_head) in remote_heads {
            match remote_head {
                Head::Branch(target) => {
                    if !list_patterns.is_empty() {
                        let remote_head_short = format!("{remote_name}/HEAD");
                        if !matches_any_branch_pattern(
                            &remote_head_short,
                            &list_patterns,
                            args.ignore_case,
                        ) {
                            continue;
                        }
                    }
                    let target_ref = remote_tracking_refname(&remote_name, &target);
                    let Some(target_branch) = remote_branches.iter().find(|branch| {
                        branch.remote.as_deref() == Some(remote_name.as_str())
                            && remote_tracking_refname(&remote_name, &branch.name) == target_ref
                    }) else {
                        // Target was filtered out (--contains/--points-at/…) or is missing.
                        continue;
                    };
                    let short_target = remote_tracking_short_name(&target);
                    let plain_name =
                        remote_head_symlink_plain_name(list_mode, &remote_name, &short_target);
                    entries.push(BranchListEntry {
                        current: false,
                        checked_out_worktree: false,
                        commit: target_branch.commit.to_string(),
                        display_name: plain_name.clone().red().to_string(),
                        plain_name,
                        name: format!("refs/remotes/{remote_name}/HEAD"),
                        symref_target: Some(target_ref),
                    });
                }
                Head::Detached(oid) => {
                    if !list_patterns.is_empty() {
                        let remote_head_short = format!("{remote_name}/HEAD");
                        if !matches_any_branch_pattern(
                            &remote_head_short,
                            &list_patterns,
                            args.ignore_case,
                        ) {
                            continue;
                        }
                    }
                    if let Some(points_at) = points_at
                        && oid != points_at
                    {
                        continue;
                    }
                    let mut synthetic = vec![Branch {
                        name: "HEAD".to_string(),
                        commit: oid,
                        remote: Some(remote_name.clone()),
                    }];
                    filter_branches_result(&mut synthetic, &contains_set, &no_contains_set)?;
                    if let Some(set) = &merged_set {
                        synthetic.retain(|branch| set.contains(&branch.commit));
                    }
                    if let Some(set) = &no_merged_set {
                        synthetic.retain(|branch| !set.contains(&branch.commit));
                    }
                    if synthetic.is_empty() {
                        continue;
                    }
                    let plain_name = match list_mode {
                        BranchListMode::All => format!("remotes/{remote_name}/HEAD"),
                        _ => format!("{remote_name}/HEAD"),
                    };
                    entries.push(BranchListEntry {
                        current: false,
                        checked_out_worktree: false,
                        commit: oid.to_string(),
                        display_name: plain_name.clone().red().to_string(),
                        plain_name,
                        name: format!("refs/remotes/{remote_name}/HEAD"),
                        symref_target: None,
                    });
                }
            }
        }
    }

    let show_unborn_head = local_branches_empty
        && detached_head.is_none()
        && !has_commit_filters
        && matches!(list_mode, BranchListMode::Local | BranchListMode::All)
        && head_name.is_some();

    // `--sort` / `branch.sort` / the default refname order are applied here
    // (human and JSON share the same sequence). The renderer must not
    // re-promote the current branch. Unless `--no-sort` was passed, the
    // Git-compatible `branch.sort` config default (strict local→global→system
    // cascade) acts as the lowest-priority sort key, followed by CLI `--sort`
    // keys in order (later keys have higher priority; earlier keys break ties;
    // final fallback is ascending `refname`). The config is resolved here —
    // after `has_commit_filters` and `show_unborn_head` — so a configured
    // sort, unlike `--sort`, neither implies `--list` nor suppresses the
    // unborn-HEAD line (Git behavior).
    let config_sort = if !effective_no_sort {
        configured_branch_sort().await?
    } else {
        None
    };
    let mut sort_specs: Vec<(&str, bool)> = Vec::new();
    if let Some(cfg_key) = config_sort.as_deref() {
        sort_specs.push((cfg_key, true));
    }
    for key in cli_sort_keys {
        sort_specs.push((key, false));
    }
    let sorted = if sort_specs.is_empty() {
        sort_entries_default_refname(&mut entries, args.ignore_case);
        true
    } else {
        sort_branch_entries_multi(&mut entries, &sort_specs, args.ignore_case).await?;
        true
    };

    Ok(BranchOutput::List {
        branches: entries,
        head_name,
        detached_head,
        show_unborn_head,
        ignore_case: args.ignore_case,
        sorted,
    })
}

/// Top-level dispatcher: pick the right `*_impl` for the parsed args.
///
/// Functional scope:
/// - Honours the clap `action` group: at most one of create/delete/rename/
///   set-upstream/show-current is taken; the default falls through to
///   listing.
///
/// Boundary conditions:
/// - Returns [`BranchError::NotInRepo`] if the CWD is outside a `.libra`
///   repository.
async fn run_branch(args: &BranchArgs) -> Result<BranchOutput, BranchError> {
    require_repo().map_err(|_| BranchError::NotInRepo)?;

    // Shared with `branch_is_read_only_query` so census and dispatch agree.
    let mode = resolve_branch_mode(args).await;
    if args.dry_run && args.delete_merged.is_empty() {
        return Err(BranchError::DelegatedCli(
            CliError::fatal("--dry-run requires --delete-merged")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        ));
    }
    if args.git_compat && !matches!(mode, BranchMode::Rename) {
        return Err(BranchError::GitCompatUnsupported(
            "--git-compat is only supported with 'branch -m' on the current 'main' branch"
                .to_string(),
        ));
    }
    match mode {
        BranchMode::Diff | BranchMode::Reset => {
            // Subcommands are handled in `execute_safe` before `run_branch`.
            unreachable!("branch subcommands must not reach run_branch");
        }
        BranchMode::SetUpstream {
            branch,
            upstream,
            idempotent: _,
        } => {
            if args.commit_hash.is_some() || !args.list_patterns.is_empty() {
                return Err(BranchError::TooManyUpstreamArgs);
            }
            let branch = match branch {
                Some(name) => interpret_upstream_target_branch_name(&name).await?,
                None => match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(_) => return Err(detached_head_branch_error()),
                },
            };
            match set_upstream_impl(&branch, &upstream).await? {
                SetUpstreamOutcome::Written { local } => Ok(BranchOutput::SetUpstream {
                    branch,
                    upstream,
                    local,
                }),
                SetUpstreamOutcome::Unchanged => Ok(BranchOutput::SetUpstreamUnchanged { branch }),
            }
        }
        BranchMode::Create => {
            if !args.list_patterns.is_empty() {
                return Err(BranchError::CreateTooManyArgs);
            }
            let new_branch = args
                .new_branch
                .clone()
                .expect("Create mode requires new_branch");
            create_branch_with_optional_track(new_branch, args).await
        }
        BranchMode::DeleteForce => {
            let Some(branch_to_delete) = args.delete.clone() else {
                return Err(BranchError::RenameMissingName);
            };
            let resolved = interpret_delete_branch_name(&branch_to_delete, args.remotes).await?;
            if args.remotes {
                delete_remote_branch_impl(resolved, true).await
            } else {
                delete_branch_impl(resolved, true).await
            }
        }
        BranchMode::DeleteSafe => {
            let Some(branch_to_delete) = args.delete_safe.clone() else {
                return Err(BranchError::RenameMissingName);
            };
            let resolved = interpret_delete_branch_name(&branch_to_delete, args.remotes).await?;
            if args.remotes {
                delete_remote_branch_impl(resolved, false).await
            } else {
                delete_branch_impl(resolved, false).await
            }
        }
        BranchMode::DeleteMerged { dry_run } => delete_merged_branches_impl(args, dry_run).await,
        BranchMode::ShowCurrent => {
            let head = Head::current().await;
            let output = match head {
                Head::Branch(name) => BranchOutput::ShowCurrent {
                    name: Some(name),
                    detached: false,
                    commit: Head::current_commit_result()
                        .await
                        .map_err(map_head_commit_store_error)?
                        .map(|hash| hash.to_string()),
                },
                Head::Detached(hash) => BranchOutput::ShowCurrent {
                    name: None,
                    detached: true,
                    commit: Some(hash.to_string()),
                },
            };
            Ok(output)
        }
        BranchMode::UnsetUpstream => {
            let branch = match args.unset_upstream.as_deref() {
                Some("") | None => match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(_) => return Err(detached_head_branch_error()),
                },
                Some(raw) => interpret_upstream_target_branch_name(raw).await?,
            };
            unset_upstream_impl(&branch).await?;
            Ok(BranchOutput::UnsetUpstream { branch })
        }
        BranchMode::EditDescription => {
            let branch = match args.edit_description.as_deref() {
                Some("") | None => match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(_) => return Err(detached_head_branch_error()),
                },
                Some(raw) => interpret_upstream_target_branch_name(raw).await?,
            };
            let set = edit_description_impl(&branch).await?;
            Ok(BranchOutput::EditDescription { branch, set })
        }
        BranchMode::Rename => {
            let rename_args = args.collected_rename_args();
            rename_branch_impl(&rename_args, args.is_force_rename(), args.git_compat).await
        }
        BranchMode::Copy => copy_branch_impl(&args.collected_copy_args(), false).await,
        BranchMode::CopyForce => copy_branch_impl(&args.collected_copy_args(), true).await,
        BranchMode::List => collect_branch_output(args).await,
    }
}

/// Strip ANSI CSI SGR escape sequences (`\x1b[...m`) so display-width
/// calculations align colorized branch entries cleanly in `--column` mode.
fn strip_ansi_sgr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Lay out branch list entries (each already prefixed with the current-branch
/// marker) in dense column-major order to fit `width`, matching
/// `git branch --column`. Width is measured on ANSI-stripped text so colorized
/// entries align identically to plain ones.
fn format_branch_columns(entries: &[String], width: usize) -> String {
    use unicode_width::UnicodeWidthStr;

    if entries.is_empty() {
        return String::new();
    }
    // Git's `--column=column` uses one padding space after the widest rendered
    // entry (display width, so CJK/combining names and ANSI colors align) and
    // packs as many slots per line as fit in `COLUMNS`.
    let widths: Vec<usize> = entries
        .iter()
        .map(|entry| UnicodeWidthStr::width(strip_ansi_sgr(entry).as_str()))
        .collect();
    let max_len = widths.iter().copied().max().unwrap_or(0);
    let col_width = max_len + 1;
    let cols = std::cmp::max(1, width / col_width).min(entries.len());
    let rows = entries.len().div_ceil(cols);
    let mut out = String::new();
    for r in 0..rows {
        let mut line = String::new();
        for c in 0..cols {
            let idx = c * rows + r;
            if idx >= entries.len() {
                continue;
            }
            let entry = &entries[idx];
            line.push_str(entry);
            let is_last_on_row = (c + 1 == cols) || (c + 1) * rows + r >= entries.len();
            if !is_last_on_row {
                let pad = col_width.saturating_sub(widths[idx]);
                line.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Parse explicit CLI `--abbrev` / `--no-abbrev` flags (I677-01 / ADR-I677-02).
///
/// Returns `Ok(None)` when neither CLI flag was provided so the caller can
/// fall back to `core.abbrev` and then the default 7-character width.
fn parse_cli_branch_abbrev(args: &BranchArgs) -> Result<Option<BranchVerboseAbbrev>, BranchError> {
    if args.no_abbrev {
        return Ok(Some(BranchVerboseAbbrev::Full));
    }
    let Some(raw) = args.abbrev.as_deref() else {
        return Ok(None);
    };
    if raw == BARE_ABBREV_SENTINEL {
        return Ok(Some(BranchVerboseAbbrev::Width(
            crate::utils::text::SHORT_HASH_LEN,
        )));
    }
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BranchError::InvalidAbbrevValue(raw.to_string()));
    }
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| BranchError::InvalidAbbrevValue(raw.to_string()))?;
    if parsed == 0 {
        Ok(Some(BranchVerboseAbbrev::Full))
    } else {
        Ok(Some(BranchVerboseAbbrev::Width(parsed)))
    }
}

/// Resolve the effective human `-v`/`-vv` OID display width: explicit CLI
/// `--abbrev`/`--no-abbrev` wins over `core.abbrev` (strict cascade), which in
/// turn defaults to `SHORT_HASH_LEN` (7). Invalid or unreadable config values
/// fail closed before any stdout is emitted.
async fn resolve_branch_verbose_abbrev(
    cli_abbrev: Option<BranchVerboseAbbrev>,
) -> Result<BranchVerboseAbbrev, BranchError> {
    if let Some(abbrev) = cli_abbrev {
        return Ok(abbrev);
    }
    let configured = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.abbrev",
    )
    .await
    .map_err(|error| BranchError::AbbrevConfigRead {
        detail: format!("{error:#}"),
    })?;
    let Some(raw) = configured else {
        return Ok(BranchVerboseAbbrev::Width(
            crate::utils::text::SHORT_HASH_LEN,
        ));
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return Ok(BranchVerboseAbbrev::Full);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(BranchVerboseAbbrev::Width(
            crate::utils::text::SHORT_HASH_LEN,
        ));
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let parsed = trimmed
            .parse::<usize>()
            .map_err(|_| BranchError::InvalidAbbrevConfig { value: raw.clone() })?;
        if parsed == 0 {
            return Ok(BranchVerboseAbbrev::Full);
        }
        return Ok(BranchVerboseAbbrev::Width(parsed));
    }
    Err(BranchError::InvalidAbbrevConfig { value: raw })
}

fn format_branch_oid(commit_hash: &str, abbrev: BranchVerboseAbbrev) -> &str {
    match abbrev {
        BranchVerboseAbbrev::Full => commit_hash,
        BranchVerboseAbbrev::Width(width) => {
            let len = width.min(commit_hash.len());
            commit_hash.get(..len).unwrap_or(commit_hash)
        }
    }
}

/// Build the `-v`/`-vv` suffix for a branch's tip commit. The OID is formatted
/// according to `abbrev` (default 7, overridden by `--abbrev`/`--no-abbrev`/
/// `core.abbrev`); the subject is best-effort and omitted if the commit object
/// cannot be loaded. At `-v` (`verbose == 1`), ahead/behind counts are shown
/// as `[ahead N]` / `[behind M]` / `[ahead N, behind M]` when non-zero; at
/// `-vv` (`verbose >= 2`), the upstream-tracking segment
/// `[<upstream>: ahead N, behind M]` is always included for tracked branches.
async fn branch_verbose_suffix(
    branch_name: &str,
    commit_hash: &str,
    verbose: u8,
    abbrev: BranchVerboseAbbrev,
    upstream_color: Option<&str>,
) -> String {
    let short = format_branch_oid(commit_hash, abbrev);
    let subject = crate::internal::object_format::parse_repo_oid(commit_hash)
        .ok()
        .and_then(|hash| load_object::<Commit>(&hash).ok())
        .map(|commit| {
            crate::common_utils::parse_commit_msg(&commit.message)
                .0
                .lines()
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default();
    let upstream = if verbose >= 2 {
        branch_upstream_segment(branch_name, commit_hash, true, upstream_color).await
    } else if verbose == 1 && !branch_name.is_empty() {
        branch_upstream_segment(branch_name, commit_hash, false, None).await
    } else {
        None
    };
    // Assemble `<sha> [<upstream>] <subject>`, omitting empty parts and keeping
    // single-space separation.
    let mut parts = vec![short.to_string()];
    if let Some(segment) = upstream {
        parts.push(segment);
    }
    if !subject.is_empty() {
        parts.push(subject);
    }
    format!(" {}", parts.join(" "))
}

/// Resolve the upstream-tracking segment for a local branch.
/// - `include_upstream_name == true` (`-vv`): returns `[<upstream>: ahead N, behind M]`
///   or `[<upstream>]` for any branch with a configured upstream, styling
///   `<upstream>` with `upstream_color` (and `GIT_COLOR_RESET`) when active.
/// - `include_upstream_name == false` (`-v`): returns `[ahead N]` / `[behind M]` /
///   `[ahead N, behind M]` only when the branch is ahead or behind its upstream
///   (matching `git branch -v`).
async fn branch_upstream_segment(
    branch_name: &str,
    branch_commit: &str,
    include_upstream_name: bool,
    upstream_color: Option<&str>,
) -> Option<String> {
    let remote = ConfigKv::get(&format!("branch.{branch_name}.remote"))
        .await
        .ok()
        .flatten()
        .map(|e| e.value)?;
    let merge = ConfigKv::get(&format!("branch.{branch_name}.merge"))
        .await
        .ok()
        .flatten()
        .map(|e| e.value)?;
    let merge_short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
    let upstream_display = format_upstream_ref(&remote, merge_short);
    let remote_ref = if remote == "." {
        format!("refs/heads/{merge_short}")
    } else {
        format!("refs/remotes/{remote}/{merge_short}")
    };

    let counts = match (
        get_target_commit(&remote_ref).await,
        crate::internal::object_format::parse_repo_oid(branch_commit),
    ) {
        (Ok(upstream_commit), Ok(local)) => {
            match super::status::upstream_ahead_behind(&local, &upstream_commit) {
                Ok(counts) => Some(counts),
                Err(reason) => {
                    crate::utils::error::emit_warning(format!(
                        "cannot count commits ahead/behind '{upstream_display}': {reason}"
                    ));
                    None
                }
            }
        }
        _ => None,
    };
    if !include_upstream_name {
        return match counts {
            Some((ahead, behind)) if ahead > 0 && behind > 0 => {
                Some(format!("[ahead {ahead}, behind {behind}]"))
            }
            Some((ahead, _)) if ahead > 0 => Some(format!("[ahead {ahead}]")),
            Some((_, behind)) if behind > 0 => Some(format!("[behind {behind}]")),
            _ => None,
        };
    }
    let formatted_upstream = match upstream_color {
        Some(color) => format!("{color}{upstream_display}{GIT_COLOR_RESET}"),
        None => upstream_display,
    };
    let segment = match counts {
        Some((ahead, behind)) if ahead > 0 && behind > 0 => {
            format!("[{formatted_upstream}: ahead {ahead}, behind {behind}]")
        }
        Some((ahead, _)) if ahead > 0 => format!("[{formatted_upstream}: ahead {ahead}]"),
        Some((_, behind)) if behind > 0 => format!("[{formatted_upstream}: behind {behind}]"),
        _ => format!("[{formatted_upstream}]"),
    };
    Some(segment)
}

/// Render [`BranchOutput`] for the chosen output mode.
///
/// Functional scope:
/// - JSON mode emits via `emit_json_data`; quiet mode prints nothing.
/// - Human mode formats the list with a `*` prefix on the current branch,
///   keeps default refname order (current branch is not promoted), prints a
///   Git-style detached HEAD row when relevant, and shows an unborn HEAD
///   label as appropriate. `-v`/`-vv` pad the name column to the longest
///   displayed name. `--column` lays the list out in columns instead of one
///   branch per line.
async fn render_branch_output(
    result: &BranchOutput,
    output: &OutputConfig,
    column: Option<&str>,
    verbose: u8,
    format: Option<&str>,
    omit_empty: bool,
    verbose_abbrev: BranchVerboseAbbrev,
) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("branch", result, output);
    }
    if output.quiet {
        return Ok(());
    }

    match result {
        BranchOutput::Reset {
            name,
            old_commit,
            new_commit,
            ..
        } => {
            println!(
                "Reset branch '{name}' (was {}, now {})",
                crate::utils::text::short_display_hash(old_commit),
                crate::utils::text::short_display_hash(new_commit)
            );
        }
        BranchOutput::List {
            branches,
            head_name,
            detached_head,
            show_unborn_head,
            ignore_case,
            sorted: presorted,
        } => {
            // Order the entries (shared by `--format` and the default listing).
            // `--sort` / `branch.sort` / the default refname pass already ordered
            // them; a leftover unsorted payload still uses refname, not
            // current-first.
            let mut sorted = branches.clone();
            if !*presorted {
                sort_entries_default_refname(&mut sorted, *ignore_case);
            }

            let color_enabled = resolve_branch_color_enabled(output).await?;

            let detached_label = match detached_head.as_deref() {
                Some(oid) => Some(detached_head_label(oid).await),
                None => None,
            };

            // `--format`: render each branch via the for-each-ref atom engine,
            // replacing the default `* name` listing, `-v`, and `--column`. A
            // remote entry's `plain_name` carries the `<remote>/<branch>` form
            // (so `plain_name != name`); a local entry's matches its `name`.
            // When HEAD is detached (and not suppressed by `-r`/patterns),
            // prepend Git's detached HEAD pseudo-entry first (BR-21 / BR-23).
            if let Some(fmt) = format {
                let mut refs: Vec<(String, String, Option<String>)> =
                    Vec::with_capacity(sorted.len() + usize::from(detached_label.is_some()));
                if let (Some(oid), Some(label)) = (detached_head.as_ref(), detached_label.as_ref())
                {
                    refs.push((label.clone(), oid.clone(), None));
                }
                for b in &sorted {
                    let refname = if b.name.starts_with("refs/") {
                        b.name.clone()
                    } else {
                        format!("refs/heads/{}", b.name)
                    };
                    refs.push((refname, b.commit.clone(), b.symref_target.clone()));
                }
                let lines = super::for_each_ref::render_ref_format_lines_with_symrefs(
                    &refs,
                    fmt,
                    color_enabled,
                    detached_label.as_deref(),
                )
                .await?;
                for line in lines {
                    if !omit_empty || !line.is_empty() {
                        println!("{line}");
                    }
                }
                return Ok(());
            }

            // Validate and load `color.branch.*` slots fail-closed even when
            // coloring is disabled (matches Git's config validation behavior).
            let branch_colors = load_branch_list_colors(color_enabled).await?;

            if *show_unborn_head && let Some(head_name) = head_name {
                if let Some(colors) = &branch_colors {
                    println!("* {}{head_name}{GIT_COLOR_RESET}", colors.current);
                } else {
                    println!("* {head_name}");
                }
            }
            if branches.is_empty() && detached_label.is_none() {
                return Ok(());
            }

            // `execute_safe` already rejects an enabled `--column` combined with
            // `-v`/`--verbose`; the `verbose == 0` guard here is defensive for
            // callers that bypass that validation (e.g. internal renderers).
            let column_enabled = match column {
                Some(mode) => super::tag::resolve_column_enabled(mode)? && verbose == 0,
                None => false,
            };
            if column_enabled {
                // Entries (current branch marked `* `, other worktrees `+ `) laid out in columns.
                let mut entries: Vec<String> = Vec::new();
                if let Some(label) = detached_label.as_ref() {
                    if let Some(colors) = &branch_colors {
                        entries.push(format!("* {}{label}{GIT_COLOR_RESET}", colors.current));
                    } else {
                        entries.push(format!("* {label}"));
                    }
                }
                entries.extend(sorted.iter().map(|branch| {
                    let prefix = if branch.current {
                        "* "
                    } else if branch.checked_out_worktree {
                        "+ "
                    } else {
                        "  "
                    };
                    if let Some(colors) = &branch_colors {
                        if is_remote_head_symlink(branch)
                            && let Some((head_part, arrow_target)) =
                                branch.plain_name.split_once(" -> ")
                        {
                            format!(
                                "{prefix}{}{head_part}{GIT_COLOR_RESET} -> {arrow_target}",
                                colors.remote
                            )
                        } else if let Some(sym_target) = &branch.symref_target {
                            let arrow_target = super::symbolic_ref::shorten_ref_name(sym_target);
                            let slot = slot_for_branch_entry(colors, branch);
                            format!(
                                "{prefix}{slot}{}{GIT_COLOR_RESET} -> {arrow_target}",
                                branch.plain_name
                            )
                        } else {
                            let slot = slot_for_branch_entry(colors, branch);
                            format!("{prefix}{slot}{}{GIT_COLOR_RESET}", branch.plain_name)
                        }
                    } else if !is_remote_head_symlink(branch)
                        && let Some(sym_target) = &branch.symref_target
                    {
                        let arrow_target = super::symbolic_ref::shorten_ref_name(sym_target);
                        format!("{prefix}{} -> {arrow_target}", branch.plain_name)
                    } else {
                        format!("{prefix}{}", branch.plain_name)
                    }
                }));
                let width = super::tag::column_layout_width();
                print!("{}", format_branch_columns(&entries, width));
            } else {
                let name_width = if verbose >= 1 {
                    list_name_column_width(detached_label.as_deref(), &sorted)
                } else {
                    0
                };
                if let Some(label) = detached_label.as_ref() {
                    let name = format_list_name_column(label, name_width, verbose >= 1);
                    let suffix = if verbose >= 1 {
                        if let Some(oid) = detached_head.as_ref() {
                            branch_verbose_suffix("", oid, verbose, verbose_abbrev, None).await
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    if let Some(colors) = &branch_colors {
                        println!("* {}{name}{GIT_COLOR_RESET}{suffix}", colors.current);
                    } else {
                        println!("* {name}{suffix}");
                    }
                }
                for branch in sorted {
                    let prefix = if branch.current {
                        "* "
                    } else if branch.checked_out_worktree {
                        "+ "
                    } else {
                        "  "
                    };
                    // Remote HEAD symlinks never carry `-v`/`-vv` tip metadata
                    // (matches `git branch -a -v`: `remotes/origin/HEAD -> …`).
                    if is_remote_head_symlink(&branch)
                        && let Some((head_part, arrow_target)) =
                            branch.plain_name.split_once(" -> ")
                    {
                        let name = format_list_name_column(head_part, name_width, verbose >= 1);
                        if let Some(colors) = &branch_colors {
                            println!(
                                "{prefix}{}{name}{GIT_COLOR_RESET} -> {arrow_target}",
                                colors.remote
                            );
                        } else {
                            println!("{prefix}{name} -> {arrow_target}");
                        }
                        continue;
                    }
                    // Non-verbose local symbolic branch (`refs/heads/<sym> -> <target>`):
                    // matches `git branch` (`  ref-to-branch -> branch-one`); under
                    // `-v`/`-vv`, Git drops `-> ...` and prints commit OID + subject.
                    if verbose == 0
                        && let Some(sym_target) = &branch.symref_target
                    {
                        let arrow_target = super::symbolic_ref::shorten_ref_name(sym_target);
                        if let Some(colors) = &branch_colors {
                            let slot = slot_for_branch_entry(colors, &branch);
                            println!(
                                "{prefix}{slot}{}{GIT_COLOR_RESET} -> {arrow_target}",
                                branch.plain_name
                            );
                        } else {
                            println!("{prefix}{} -> {arrow_target}", branch.plain_name);
                        }
                        continue;
                    }
                    let suffix = if verbose >= 1 {
                        branch_verbose_suffix(
                            &branch.name,
                            &branch.commit,
                            verbose,
                            verbose_abbrev,
                            branch_colors.as_ref().map(|c| c.upstream.as_str()),
                        )
                        .await
                    } else {
                        String::new()
                    };
                    let name =
                        format_list_name_column(&branch.plain_name, name_width, verbose >= 1);
                    if let Some(colors) = &branch_colors {
                        let slot = slot_for_branch_entry(colors, &branch);
                        println!("{prefix}{slot}{name}{GIT_COLOR_RESET}{suffix}");
                    } else {
                        println!("{prefix}{name}{suffix}");
                    }
                }
            }
        }
        BranchOutput::Create { name, commit } => {
            println!("Created branch '{name}' at {}", short_display_hash(commit));
        }
        BranchOutput::Delete {
            name,
            commit,
            force: _,
            remote,
            symbolic_target,
        } => {
            if let Some(sym_target) = symbolic_target {
                println!("Deleted branch {name} (was {sym_target}).");
            } else if *remote {
                println!(
                    "Deleted remote-tracking branch {name} (was {}).",
                    short_display_hash(commit)
                );
            } else {
                println!(
                    "Deleted branch {name} (was {}).",
                    short_display_hash(commit)
                );
            }
        }
        BranchOutput::Rename { old_name, new_name } => {
            println!("Renamed branch '{old_name}' to '{new_name}'");
        }
        BranchOutput::Copy { old_name, new_name } => {
            println!("Copied branch '{old_name}' to '{new_name}'");
        }
        BranchOutput::SetUpstream {
            branch,
            upstream,
            local,
        } => {
            if *local {
                println!("branch '{branch}' set up to track '{upstream}'.");
            } else {
                println!("Branch '{branch}' set up to track remote branch '{upstream}'");
            }
        }
        BranchOutput::SetUpstreamUnchanged { .. } => {}
        BranchOutput::UnsetUpstream { branch } => {
            println!("Branch '{branch}' no longer tracks an upstream branch");
        }
        BranchOutput::EditDescription { branch, set } => {
            if *set {
                println!("Updated description for branch '{branch}'");
            } else {
                println!("Removed description for branch '{branch}'");
            }
        }
        BranchOutput::ShowCurrent {
            name,
            detached,
            commit: _,
        } => {
            // Git `branch --show-current` stays silent (empty stdout, exit 0) on
            // detached HEAD; JSON output still receives `detached: true` above.
            if !*detached && let Some(name) = name {
                println!("{name}");
            }
        }
        BranchOutput::DeleteMerged {
            dry_run,
            deleted,
            skipped_by_config,
        } => {
            for skipped in skipped_by_config {
                eprintln!("Skipping '{skipped}' (branch.{skipped}.deleteMerged is false)");
            }
            for entry in deleted {
                let verb = if *dry_run { "Would delete" } else { "Deleted" };
                println!(
                    "{verb} branch {} (was {}).",
                    entry.name,
                    short_display_hash(&entry.commit)
                );
            }
        }
    }

    Ok(())
}

/// Public helper for callers (clone, fetch) that need to wire up an upstream.
/// Prints any error to stderr but does not propagate the failure.
pub async fn set_upstream(branch: &str, upstream: &str) {
    if let Err(err) = set_upstream_safe(branch, upstream).await {
        err.print_stderr();
    }
}

/// Structured variant of [`set_upstream`] using the default output config.
pub async fn set_upstream_safe(branch: &str, upstream: &str) -> CliResult<()> {
    set_upstream_safe_with_output(branch, upstream, &OutputConfig::default()).await
}

/// Structured variant that respects the provided [`OutputConfig`]
/// (used by `clone`/`fetch` so quiet mode is honoured).
pub async fn set_upstream_safe_with_output(
    branch: &str,
    upstream: &str,
    output: &OutputConfig,
) -> CliResult<()> {
    match set_upstream_impl(branch, upstream)
        .await
        .map_err(CliError::from)?
    {
        SetUpstreamOutcome::Written { local } => {
            if local {
                info_println!(output, "branch '{branch}' set up to track '{upstream}'.");
            } else {
                info_println!(
                    output,
                    "Branch '{branch}' set up to track remote branch '{upstream}'"
                );
            }
        }
        SetUpstreamOutcome::Unchanged => {}
    }
    Ok(())
}

/// Public helper for callers that need to create a branch programmatically
/// (clone, etc.). Suppresses errors to stderr.
pub async fn create_branch(new_branch: String, branch_or_commit: Option<String>) {
    if let Err(err) = create_branch_safe(new_branch, branch_or_commit).await {
        err.print_stderr();
    }
}

/// Structured variant of [`create_branch`].
///
/// Functional scope:
/// - Calls `create_branch_impl` and discards the [`BranchOutput`]; just
///   returns success/failure.
pub async fn create_branch_safe(
    new_branch: String,
    branch_or_commit: Option<String>,
) -> CliResult<()> {
    create_branch_impl(new_branch, branch_or_commit, false, false, false)
        .await
        .map(|_| ())
        .map_err(CliError::from)?;
    Ok(())
}

pub async fn reset_branch_safe(
    new_branch: String,
    branch_or_commit: Option<String>,
) -> CliResult<()> {
    create_branch_impl(new_branch, branch_or_commit, false, true, false)
        .await
        .map(|_| ())
        .map_err(CliError::from)?;
    Ok(())
}

/// Render a branch's display label for the human-mode listing.
///
/// Functional scope:
/// - Strips the `refs/remotes/` prefix when present.
/// - Falls back to `<remote>/<short>` when `branch.remote` is set, else the
///   bare name.
/// - Colors the result red to distinguish remote branches in the list.
///
/// See: tests::test_format_branch_name_with_full_remote_ref in
/// src/command/branch.rs:1062;
/// tests::test_format_branch_name_with_short_remote_ref in
/// src/command/branch.rs:1076.
fn format_branch_name(branch: &Branch) -> String {
    plain_branch_display_name(branch).red().to_string()
}

/// The human-readable branch label without color (remote refs have their
/// `refs/remotes/` prefix stripped, or are shown as `<remote>/<name>`). Used for
/// the colorless `--column` layout so width calculation is accurate.
fn plain_branch_display_name(branch: &Branch) -> String {
    if let Some(stripped) = branch.name.strip_prefix("refs/remotes/") {
        stripped.to_string()
    } else {
        branch
            .remote
            .as_ref()
            .map(|remote| format!("{remote}/{}", branch.name))
            .unwrap_or_else(|| branch.name.clone())
    }
}

/// List branches with the given mode and commit filters, rendering directly to stdout.
///
/// This is a convenience wrapper around the structured `run_branch` path,
/// kept for backward compatibility with callers that need a simple
/// "print branches" operation.
pub async fn list_branches(
    list_mode: BranchListMode,
    commits_contains: &[String],
    commits_no_contains: &[String],
) -> CliResult<()> {
    let args = BranchArgs {
        subcommand: None,
        no_column: false,
        new_branch: None,
        commit_hash: None,
        list_patterns: vec![],
        force: false,
        create_reflog: false,
        no_sort: false,
        list: true,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: matches!(list_mode, BranchListMode::Remote),
        all: matches!(list_mode, BranchListMode::All),
        contains: commits_contains.to_vec(),
        no_contains: commits_no_contains.to_vec(),
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        format: None,
        column: None,
        verbose: 0,
        ..Default::default()
    };
    let result = collect_branch_output(&args).await.map_err(CliError::from)?;
    render_branch_output(
        &result,
        &OutputConfig::default(),
        args.column.as_deref(),
        args.verbose,
        args.format.as_deref(),
        args.omit_empty,
        BranchVerboseAbbrev::Width(crate::utils::text::SHORT_HASH_LEN),
    )
    .await
}

/// Filter given branches by whether they contain or don't contain certain commits.
///
/// Internal test helper — not part of the stable public API.
#[doc(hidden)]
pub fn filter_branches(
    branches: &mut Vec<Branch>,
    contains_set: &HashSet<ObjectHash>,
    no_contains_set: &HashSet<ObjectHash>,
) -> CliResult<()> {
    filter_branches_result(branches, contains_set, no_contains_set).map_err(CliError::from)
}

fn filter_branches_result(
    branches: &mut Vec<Branch>,
    contains_set: &HashSet<ObjectHash>,
    no_contains_set: &HashSet<ObjectHash>,
) -> Result<(), BranchError> {
    // Filter branches, propagating errors.
    // `retain` doesn't support fallible predicates, so we capture the first
    // error and short-circuit the remaining iterations.
    let mut error: Option<BranchError> = None;
    branches.retain(|branch| {
        if error.is_some() {
            return false;
        }
        let contains_ok = contains_set.is_empty()
            || match commit_contains(branch, contains_set) {
                Ok(v) => v,
                Err(e) => {
                    error = Some(e);
                    return false;
                }
            };
        let no_contains_ok = no_contains_set.is_empty()
            || match commit_contains(branch, no_contains_set) {
                Ok(v) => !v,
                Err(e) => {
                    error = Some(e);
                    return false;
                }
            };
        contains_ok && no_contains_ok
    });
    if let Some(e) = error {
        return Err(e);
    }
    Ok(())
}

/// Resolve commit references to ObjectHash set.
async fn resolve_commits(commits: &[String]) -> Result<HashSet<ObjectHash>, BranchError> {
    let mut set = HashSet::new();
    for commit in commits {
        let target_commit = get_target_commit(commit)
            .await
            .map_err(|_| BranchError::InvalidCommit(commit.clone()))?;
        set.insert(target_commit);
    }
    Ok(set)
}

/// Sort branch list entries in place by `--sort` key. Supports `refname`,
/// `version:refname` / `v:refname` (numeric-aware), `committerdate` /
/// `creatordate` / `authordate` (the tip commit's date), `objectsize` (the tip
/// object's byte size), and `objectname` (the tip commit's object id), with a
/// leading `-` reversing. Unknown keys are a usage error.
/// Read the Git-compatible `branch.sort` default through the strict
/// local → global → system cascade (P1-05d). Empty values are rejected by the
/// caller via [`sort_branch_entries`]'s key validation.
const GIT_COLOR_RESET: &str = "\x1b[m";
const DEFAULT_BRANCH_COLOR_CURRENT: &str = "\x1b[32m";
const DEFAULT_BRANCH_COLOR_LOCAL: &str = "";
const DEFAULT_BRANCH_COLOR_REMOTE: &str = "\x1b[31m";
const DEFAULT_BRANCH_COLOR_WORKTREE: &str = "\x1b[36m";
const DEFAULT_BRANCH_COLOR_UPSTREAM: &str = "\x1b[34m";
const DEFAULT_BRANCH_COLOR_PLAIN: &str = "";

struct BranchListColors {
    current: String,
    local: String,
    remote: String,
    worktree: String,
    upstream: String,
    plain: String,
}

fn slot_for_branch_entry<'a>(colors: &'a BranchListColors, branch: &BranchListEntry) -> &'a str {
    if branch.current {
        &colors.current
    } else if branch.checked_out_worktree {
        &colors.worktree
    } else if is_remote_list_entry(branch) {
        &colors.remote
    } else if branch.name.starts_with("refs/") && !branch.name.starts_with("refs/heads/") {
        &colors.plain
    } else {
        &colors.local
    }
}

async fn read_branch_color_when(
    key: &str,
) -> CliResult<Option<crate::utils::git_color::GitColorWhen>> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config '{key}': {error:#}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    crate::utils::git_color::parse_git_color_when(&raw)
        .map(Some)
        .ok_or_else(|| {
            CliError::fatal(format!("bad boolean config value '{raw}' for '{key}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })
}

fn should_color_branch_with_tty(
    output: &OutputConfig,
    color_explicit: bool,
    is_tty: bool,
    color_branch: Option<crate::utils::git_color::GitColorWhen>,
    color_ui: Option<crate::utils::git_color::GitColorWhen>,
) -> bool {
    use crate::utils::{git_color::GitColorWhen, output::ColorChoice};
    if output.is_json() || output.quiet {
        return false;
    }
    if color_explicit {
        return match output.color {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => is_tty,
        };
    }
    match output.color {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => match color_branch.or(color_ui) {
            Some(GitColorWhen::Always) => true,
            Some(GitColorWhen::Never) => false,
            Some(GitColorWhen::Auto) | None => is_tty,
        },
    }
}

async fn resolve_branch_color_enabled(output: &OutputConfig) -> CliResult<bool> {
    use std::io::IsTerminal;
    let color_branch = read_branch_color_when("color.branch").await?;
    let color_ui = read_branch_color_when("color.ui").await?;
    let color_explicit = crate::utils::output::explicit_color_active();
    Ok(should_color_branch_with_tty(
        output,
        color_explicit,
        std::io::stdout().is_terminal(),
        color_branch,
        color_ui,
    ))
}

async fn resolve_branch_color_slot(key: &str, default_ansi: &str) -> CliResult<String> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config '{key}': {error:#}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    match raw {
        Some(spec) => super::for_each_ref::color_spec_to_ansi(spec.trim()).map_err(|err| {
            CliError::fatal(format!(
                "invalid color value '{}' for '{key}': {}",
                spec.trim(),
                err.message()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
        }),
        None => Ok(default_ansi.to_string()),
    }
}

async fn load_branch_list_colors(color_enabled: bool) -> CliResult<Option<BranchListColors>> {
    let slots = BranchListColors {
        current: resolve_branch_color_slot("color.branch.current", DEFAULT_BRANCH_COLOR_CURRENT)
            .await?,
        local: resolve_branch_color_slot("color.branch.local", DEFAULT_BRANCH_COLOR_LOCAL).await?,
        remote: resolve_branch_color_slot("color.branch.remote", DEFAULT_BRANCH_COLOR_REMOTE)
            .await?,
        worktree: resolve_branch_color_slot("color.branch.worktree", DEFAULT_BRANCH_COLOR_WORKTREE)
            .await?,
        upstream: resolve_branch_color_slot("color.branch.upstream", DEFAULT_BRANCH_COLOR_UPSTREAM)
            .await?,
        plain: resolve_branch_color_slot("color.branch.plain", DEFAULT_BRANCH_COLOR_PLAIN).await?,
    };
    if !color_enabled {
        return Ok(None);
    }
    Ok(Some(slots))
}

async fn configured_branch_sort() -> Result<Option<String>, BranchError> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "branch.sort",
    )
    .await
    .map(|value| value.map(|v| v.trim().to_string()))
    .map_err(|error| BranchError::SortConfigRead {
        key: "branch.sort",
        detail: format!("{error:#}"),
    })
}

fn is_remote_list_entry(entry: &BranchListEntry) -> bool {
    entry.name.starts_with("refs/remotes/")
}

/// `refs/remotes/<remote>/HEAD` list rows render as `<…>/HEAD -> <remote>/<branch>`.
fn is_remote_head_symlink(entry: &BranchListEntry) -> bool {
    entry.name.ends_with("/HEAD") && entry.plain_name.contains(" -> ")
}

/// Full remote-tracking ref for a short or already-qualified branch name.
fn remote_tracking_refname(remote: &str, branch_name: &str) -> String {
    if branch_name.starts_with("refs/remotes/") {
        return branch_name.to_string();
    }
    let short = branch_name
        .strip_prefix("refs/heads/")
        .unwrap_or(branch_name);
    format!("refs/remotes/{remote}/{short}")
}

fn remote_tracking_short_name(branch_name: &str) -> String {
    branch_name
        .strip_prefix("refs/heads/")
        .or_else(|| {
            branch_name
                .strip_prefix("refs/remotes/")
                .and_then(|rest| rest.split_once('/').map(|(_, name)| name))
        })
        .unwrap_or(branch_name)
        .to_string()
}

/// Human label for a remote HEAD symlink (`-a` keeps the `remotes/` prefix).
fn remote_head_symlink_plain_name(
    list_mode: BranchListMode,
    remote: &str,
    short_target: &str,
) -> String {
    let arrow = format!("{remote}/HEAD -> {remote}/{short_target}");
    match list_mode {
        BranchListMode::All => format!("remotes/{arrow}"),
        BranchListMode::Remote => arrow,
        BranchListMode::Local => arrow,
    }
}

fn sort_entries_default_refname(entries: &mut [BranchListEntry], ignore_case: bool) {
    entries.sort_by(
        |a, b| match (is_remote_list_entry(a), is_remote_list_entry(b)) {
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            _ => {
                if ignore_case {
                    a.plain_name
                        .to_lowercase()
                        .cmp(&b.plain_name.to_lowercase())
                        .then_with(|| a.plain_name.cmp(&b.plain_name))
                } else {
                    a.plain_name.cmp(&b.plain_name)
                }
            }
        },
    );
}

fn list_name_column_width(detached_label: Option<&str>, branches: &[BranchListEntry]) -> usize {
    branches
        .iter()
        .map(|branch| {
            let col_name = if is_remote_head_symlink(branch) {
                branch
                    .plain_name
                    .split_once(" -> ")
                    .map(|(head_part, _)| head_part)
                    .unwrap_or(&branch.plain_name)
            } else {
                branch.plain_name.as_str()
            };
            col_name.chars().count()
        })
        .chain(detached_label.map(|label| label.chars().count()))
        .max()
        .unwrap_or(0)
}

fn format_list_name_column(name: &str, width: usize, pad: bool) -> String {
    if pad && width > name.chars().count() {
        format!("{name:<width$}")
    } else {
        name.to_string()
    }
}

/// Format the target label from a HEAD navigation reflog message
/// (`moving from <from> to <to>`). Preserves tag/ref names (e.g. `fromtag`)
/// while abbreviating raw OIDs and falling back to the abbreviated OID for
/// `HEAD`, `@`, or revision expressions containing `^`/`~`/`@{`.
fn format_detached_target_label(raw_to: &str, nav_new_oid: &str) -> String {
    let trimmed = raw_to.trim();
    if trimmed.is_empty()
        || trimmed == "HEAD"
        || trimmed == "@"
        || trimmed.contains('^')
        || trimmed.contains('~')
        || trimmed.contains("@{")
    {
        return short_display_hash(nav_new_oid).to_string();
    }
    if trimmed.len() >= 4
        && trimmed.len() <= nav_new_oid.len()
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        && nav_new_oid.starts_with(&trimmed.to_ascii_lowercase())
    {
        return short_display_hash(nav_new_oid).to_string();
    }
    trimmed
        .strip_prefix("refs/tags/")
        .unwrap_or(trimmed)
        .to_string()
}

/// Build Git's `(HEAD detached at <label>)` or `(HEAD detached from <label>)`
/// label for a detached HEAD at `oid` by inspecting the newest switch/checkout
/// entry in the current worktree's HEAD reflog (BR-21 / #701, RBT-05 / #675).
async fn detached_head_label(oid: &str) -> String {
    let nav = match crate::storage::runtime::detect_current_repo_backend() {
        Ok(crate::storage::StorageBackendKind::Redb) => {
            match crate::storage::runtime::open_current_git_store_read_only().await {
                Ok(store) => crate::internal::reflog::Reflog::find_latest_navigation_with_store(
                    store.as_ref(),
                )
                .await
                .ok()
                .flatten(),
                Err(_) => None,
            }
        }
        Ok(crate::storage::StorageBackendKind::Sqlite) => {
            let db = get_db_conn_instance().await;
            crate::internal::reflog::Reflog::find_latest_navigation(&db)
                .await
                .ok()
                .flatten()
        }
        Err(_) => None,
    };
    if let Some(entry) = nav {
        let label = entry
            .message
            .strip_prefix("moving from ")
            .and_then(|rest| rest.rsplit_once(" to "))
            .map(|(_, to)| format_detached_target_label(to, &entry.new_oid))
            .unwrap_or_else(|| short_display_hash(&entry.new_oid).to_string());
        if entry.new_oid == oid {
            format!("(HEAD detached at {label})")
        } else {
            format!("(HEAD detached from {label})")
        }
    } else {
        format!("(HEAD detached at {})", short_display_hash(oid))
    }
}

#[derive(Debug, Clone)]
enum BranchSortField {
    Refname,
    VersionRefname,
    CommitterDate,
    AuthorDate,
    ObjectType,
    TagHeaderType,
    ObjectSize,
    ObjectName,
    AheadBehind(ObjectHash),
}

#[derive(Debug, Clone)]
struct ParsedBranchSortKey {
    field: BranchSortField,
    reverse: bool,
}

async fn parse_branch_sort_key(
    raw: &str,
    from_config: bool,
) -> Result<ParsedBranchSortKey, BranchError> {
    let (base, reverse) = match raw.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (raw, false),
    };
    let field = if base == "ahead-behind" || base.starts_with("ahead-behind:") {
        let committish = base.strip_prefix("ahead-behind:").unwrap_or("");
        if committish.is_empty() {
            return Err(BranchError::DelegatedCli(
                super::for_each_ref::ahead_behind_format_error(),
            ));
        }
        let base_oid = super::for_each_ref::resolve_ahead_behind_base_commit(committish)
            .await
            .map_err(BranchError::DelegatedCli)?;
        BranchSortField::AheadBehind(base_oid)
    } else {
        match base {
            "refname" => BranchSortField::Refname,
            "version:refname" | "v:refname" => BranchSortField::VersionRefname,
            "committerdate" | "creatordate" => BranchSortField::CommitterDate,
            "authordate" => BranchSortField::AuthorDate,
            "objecttype" => BranchSortField::ObjectType,
            "type" => BranchSortField::TagHeaderType,
            "objectsize" => BranchSortField::ObjectSize,
            "objectname" => BranchSortField::ObjectName,
            _ => {
                return Err(if from_config {
                    BranchError::InvalidSortConfig {
                        key: "branch.sort",
                        value: raw.to_string(),
                    }
                } else {
                    BranchError::InvalidSortKey(base.to_string())
                });
            }
        }
    };
    Ok(ParsedBranchSortKey { field, reverse })
}

fn entry_full_refname(entry: &BranchListEntry) -> std::borrow::Cow<'_, str> {
    if entry.name.starts_with("refs/") {
        std::borrow::Cow::Borrowed(entry.name.as_str())
    } else {
        std::borrow::Cow::Owned(format!("refs/heads/{}", entry.name))
    }
}

fn cmp_branch_refnames(
    a: &BranchListEntry,
    b: &BranchListEntry,
    ignore_case: bool,
) -> std::cmp::Ordering {
    let ra = entry_full_refname(a);
    let rb = entry_full_refname(b);
    if ignore_case {
        ra.to_lowercase()
            .cmp(&rb.to_lowercase())
            .then_with(|| ra.as_ref().cmp(rb.as_ref()))
    } else {
        ra.as_ref().cmp(rb.as_ref())
    }
}

fn cmp_branch_version_refnames(
    a: &BranchListEntry,
    b: &BranchListEntry,
    ignore_case: bool,
) -> std::cmp::Ordering {
    let ra = entry_full_refname(a);
    let rb = entry_full_refname(b);
    if ignore_case {
        crate::utils::util::version_refname_cmp(&ra.to_lowercase(), &rb.to_lowercase())
            .then_with(|| crate::utils::util::version_refname_cmp(ra.as_ref(), rb.as_ref()))
    } else {
        crate::utils::util::version_refname_cmp(ra.as_ref(), rb.as_ref())
    }
}

fn object_type_label(
    object_type: git_internal::internal::object::types::ObjectType,
) -> &'static str {
    use git_internal::internal::object::types::ObjectType;
    match object_type {
        ObjectType::Commit => "commit",
        ObjectType::Tree => "tree",
        ObjectType::Blob => "blob",
        ObjectType::Tag => "tag",
        _ => "commit",
    }
}

async fn sort_branch_entries_multi(
    entries: &mut [BranchListEntry],
    specs: &[(&str, bool)],
    ignore_case: bool,
) -> Result<(), BranchError> {
    let mut parsed_keys = Vec::with_capacity(specs.len());
    for &(raw, from_config) in specs {
        parsed_keys.push(parse_branch_sort_key(raw, from_config).await?);
    }

    let need_committer_date = parsed_keys
        .iter()
        .any(|k| matches!(k.field, BranchSortField::CommitterDate));
    let need_author_date = parsed_keys
        .iter()
        .any(|k| matches!(k.field, BranchSortField::AuthorDate));
    let need_object_type = parsed_keys
        .iter()
        .any(|k| matches!(k.field, BranchSortField::ObjectType));
    let need_tag_header_type = parsed_keys
        .iter()
        .any(|k| matches!(k.field, BranchSortField::TagHeaderType));
    let need_object_size = parsed_keys
        .iter()
        .any(|k| matches!(k.field, BranchSortField::ObjectSize));
    let ahead_behind_bases: Vec<ObjectHash> = parsed_keys
        .iter()
        .filter_map(|k| match k.field {
            BranchSortField::AheadBehind(base_oid) => Some(base_oid),
            _ => None,
        })
        .collect();

    let mut committer_timestamps: HashMap<String, i64> = HashMap::new();
    let mut author_timestamps: HashMap<String, i64> = HashMap::new();
    if need_committer_date || need_author_date {
        for entry in entries.iter() {
            if committer_timestamps.contains_key(&entry.commit) {
                continue;
            }
            let (committer_ts, author_ts) =
                crate::internal::object_format::parse_repo_oid(&entry.commit)
                    .ok()
                    .and_then(|hash| load_object::<Commit>(&hash).ok())
                    .map(|commit| {
                        (
                            commit.committer.timestamp as i64,
                            commit.author.timestamp as i64,
                        )
                    })
                    .unwrap_or((0, 0));
            committer_timestamps.insert(entry.commit.clone(), committer_ts);
            author_timestamps.insert(entry.commit.clone(), author_ts);
        }
    }

    let mut object_types: HashMap<String, &'static str> = HashMap::new();
    if need_object_type {
        for entry in entries.iter() {
            if object_types.contains_key(&entry.commit) {
                continue;
            }
            let ty = crate::internal::object_format::parse_repo_oid(&entry.commit)
                .ok()
                .and_then(|hash| {
                    crate::utils::util::objects_storage()
                        .ok()?
                        .get_object_type(&hash)
                        .ok()
                })
                .map(object_type_label)
                .unwrap_or("commit");
            object_types.insert(entry.commit.clone(), ty);
        }
    }

    let mut tag_header_types: HashMap<String, &'static str> = HashMap::new();
    if need_tag_header_type {
        for entry in entries.iter() {
            if tag_header_types.contains_key(&entry.commit) {
                continue;
            }
            let hash = crate::internal::object_format::parse_repo_oid(&entry.commit).map_err(
                |source| {
                    BranchError::DelegatedCli(
                        CliError::fatal(format!(
                            "ref '{}' has an invalid object id '{}': {source}",
                            entry.name, entry.commit
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt),
                    )
                },
            )?;
            let storage = crate::utils::util::objects_storage().map_err(|source| {
                BranchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to open object storage while sorting ref '{}': {source}",
                        entry.name
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                )
            })?;
            let obj_type = storage.get_object_type(&hash).map_err(|source| {
                BranchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to read object type for {hash} (ref '{}'): {source}",
                        entry.name
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                )
            })?;
            let ty = if obj_type == git_internal::internal::object::types::ObjectType::Tag {
                let tag = load_object::<git_internal::internal::object::tag::Tag>(&hash).map_err(
                    |source| {
                        BranchError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to read tag object {hash} for ref '{}': {source}",
                                entry.name
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        )
                    },
                )?;
                object_type_label(tag.object_type)
            } else {
                ""
            };
            tag_header_types.insert(entry.commit.clone(), ty);
        }
    }

    let mut object_sizes: HashMap<String, i64> = HashMap::new();
    if need_object_size {
        for entry in entries.iter() {
            if object_sizes.contains_key(&entry.commit) {
                continue;
            }
            let size = crate::internal::object_format::parse_repo_oid(&entry.commit)
                .ok()
                .and_then(|hash| crate::utils::util::objects_storage().ok()?.get(&hash).ok())
                .map(|data| data.len() as i64)
                .unwrap_or(0);
            object_sizes.insert(entry.commit.clone(), size);
        }
    }

    let mut ahead_behind_counts: HashMap<(ObjectHash, String), (usize, usize)> = HashMap::new();
    if !ahead_behind_bases.is_empty() {
        for base_oid in &ahead_behind_bases {
            for entry in entries.iter() {
                let cache_key = (*base_oid, entry.commit.clone());
                if ahead_behind_counts.contains_key(&cache_key) {
                    continue;
                }
                let counts = match crate::internal::object_format::parse_repo_oid(&entry.commit) {
                    Ok(branch_oid) => super::status::upstream_ahead_behind(&branch_oid, base_oid)
                        .map_err(|reason| {
                        BranchError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to compute ahead-behind for '{}': {reason}",
                                entry.name
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        )
                    })?,
                    Err(_) => (0, 0),
                };
                ahead_behind_counts.insert(cache_key, counts);
            }
        }
    }

    // Git evaluates sort keys from LAST to FIRST: the last `--sort` key has
    // highest priority, earlier keys break ties, and the final fallback is
    // ascending refname (never reversed by an explicit `-key`).
    entries.sort_by(|a, b| {
        for key in parsed_keys.iter().rev() {
            let mut ord = match &key.field {
                BranchSortField::Refname => cmp_branch_refnames(a, b, ignore_case),
                BranchSortField::VersionRefname => cmp_branch_version_refnames(a, b, ignore_case),
                BranchSortField::CommitterDate => {
                    let ta = committer_timestamps.get(&a.commit).copied().unwrap_or(0);
                    let tb = committer_timestamps.get(&b.commit).copied().unwrap_or(0);
                    ta.cmp(&tb)
                }
                BranchSortField::AuthorDate => {
                    let ta = author_timestamps.get(&a.commit).copied().unwrap_or(0);
                    let tb = author_timestamps.get(&b.commit).copied().unwrap_or(0);
                    ta.cmp(&tb)
                }
                BranchSortField::ObjectType => {
                    let ta = object_types.get(&a.commit).copied().unwrap_or("commit");
                    let tb = object_types.get(&b.commit).copied().unwrap_or("commit");
                    ta.cmp(tb)
                }
                BranchSortField::TagHeaderType => {
                    let ta = tag_header_types.get(&a.commit).copied().unwrap_or("");
                    let tb = tag_header_types.get(&b.commit).copied().unwrap_or("");
                    ta.cmp(tb)
                }
                BranchSortField::ObjectSize => {
                    let sa = object_sizes.get(&a.commit).copied().unwrap_or(0);
                    let sb = object_sizes.get(&b.commit).copied().unwrap_or(0);
                    sa.cmp(&sb)
                }
                BranchSortField::ObjectName => a.commit.cmp(&b.commit),
                BranchSortField::AheadBehind(base_oid) => {
                    let ka = ahead_behind_counts
                        .get(&(*base_oid, a.commit.clone()))
                        .copied()
                        .unwrap_or((0, 0));
                    let kb = ahead_behind_counts
                        .get(&(*base_oid, b.commit.clone()))
                        .copied()
                        .unwrap_or((0, 0));
                    ka.cmp(&kb)
                }
            };
            if key.reverse {
                ord = ord.reverse();
            }
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        cmp_branch_refnames(a, b, ignore_case)
    });
    Ok(())
}

/// Matcher for `libra branch --forked <pattern>` (BR-17 / #696).
enum ForkedMatcher {
    /// Exact full upstream ref resolved from a literal branch name
    /// (e.g. `refs/remotes/origin/one` or `refs/heads/local-base`).
    ExactRef(String),
    /// Wildcard pattern containing `*`, `?`, or `[`.
    Glob {
        pattern: String,
        /// True when the pattern targets full `refs/...` names (e.g.
        /// `refs/remotes/origin/*`, `refs/heads/*`, `remotes/origin/*`, `heads/*`).
        match_full_ref: bool,
    },
}

impl ForkedMatcher {
    fn matches(&self, upstream_full: &str, upstream_short: &str, ignore_case: bool) -> bool {
        match self {
            Self::ExactRef(target) => {
                if ignore_case {
                    upstream_full.to_lowercase() == target.to_lowercase()
                } else {
                    upstream_full == target
                }
            }
            Self::Glob {
                pattern,
                match_full_ref,
            } => {
                let candidate = if *match_full_ref {
                    upstream_full
                } else {
                    upstream_short
                };
                matches_any_branch_pattern(candidate, &[pattern.as_str()], ignore_case)
            }
        }
    }
}

fn is_forked_glob_pattern(spec: &str) -> bool {
    spec.contains('*') || spec.contains('?') || spec.contains('[')
}

async fn resolve_existing_remote_tracking_ref(
    short: &str,
    full_candidate: Option<&str>,
) -> Result<Option<String>, BranchError> {
    let mut remotes = ConfigKv::all_remote_configs()
        .await
        .map_err(|e| branch_config_read_error("remote configuration", e))?;
    // Prefer longer remote names first so remotes containing `/` match cleanly.
    remotes.sort_by_key(|a| std::cmp::Reverse(a.name.len()));
    for remote in remotes {
        let prefix = format!("{}/", remote.name);
        if let Some(branch) = short.strip_prefix(&prefix)
            && !branch.is_empty()
            && remote_tracking_exists(&remote.name, branch).await?
        {
            return Ok(Some(format!("refs/remotes/{}/{branch}", remote.name)));
        }
    }
    if let Some(full) = full_candidate
        && Branch::find_branch_result(full, None)
            .await
            .map_err(map_branch_store_error)?
            .is_some()
    {
        return Ok(Some(full.to_string()));
    }
    Ok(None)
}

async fn resolve_forked_literal_branch(raw: &str) -> Result<String, BranchError> {
    if raw.is_empty() {
        return Err(BranchError::InvalidForkedPattern(raw.to_string()));
    }
    if raw == "HEAD" || raw == "@" {
        if let Head::Branch(name) = Head::current().await
            && local_branch_exists(&name).await?
        {
            return Ok(format!("refs/heads/{name}"));
        }
        return Err(BranchError::InvalidForkedPattern(raw.to_string()));
    }
    if let Some(local) = raw.strip_prefix("refs/heads/") {
        if !local.is_empty() && local_branch_exists(local).await? {
            return Ok(raw.to_string());
        }
        return Err(BranchError::InvalidForkedPattern(raw.to_string()));
    }
    if let Some(rest) = raw.strip_prefix("refs/remotes/") {
        if let Some(full) = resolve_existing_remote_tracking_ref(rest, Some(raw)).await? {
            return Ok(full);
        }
        return Err(BranchError::InvalidForkedPattern(raw.to_string()));
    }
    if local_branch_exists(raw).await? {
        return Ok(format!("refs/heads/{raw}"));
    }
    if let Some(full) = resolve_existing_remote_tracking_ref(raw, None).await? {
        return Ok(full);
    }
    if let Some(local) = raw.strip_prefix("heads/")
        && !local.is_empty()
        && local_branch_exists(local).await?
    {
        return Ok(format!("refs/heads/{local}"));
    }
    if let Some(rest) = raw.strip_prefix("remotes/") {
        let full_candidate = format!("refs/{raw}");
        if let Some(full) =
            resolve_existing_remote_tracking_ref(rest, Some(&full_candidate)).await?
        {
            return Ok(full);
        }
    }
    Err(BranchError::InvalidForkedPattern(raw.to_string()))
}

async fn resolve_forked_matchers(patterns: &[String]) -> Result<Vec<ForkedMatcher>, BranchError> {
    let mut matchers = Vec::with_capacity(patterns.len());
    for raw in patterns {
        if is_forked_glob_pattern(raw) {
            if raw.starts_with("refs/") {
                matchers.push(ForkedMatcher::Glob {
                    pattern: raw.clone(),
                    match_full_ref: true,
                });
            } else if raw.starts_with("remotes/") || raw.starts_with("heads/") {
                matchers.push(ForkedMatcher::Glob {
                    pattern: format!("refs/{raw}"),
                    match_full_ref: true,
                });
            } else {
                matchers.push(ForkedMatcher::Glob {
                    pattern: raw.clone(),
                    match_full_ref: false,
                });
            }
        } else {
            let resolved = resolve_forked_literal_branch(raw).await?;
            matchers.push(ForkedMatcher::ExactRef(resolved));
        }
    }
    Ok(matchers)
}

async fn filter_branches_by_forked(
    branches: Vec<Branch>,
    matchers: &[ForkedMatcher],
    ignore_case: bool,
) -> Result<Vec<Branch>, BranchError> {
    let mut kept = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(cfg) = ConfigKv::branch_config(&branch.name).await.map_err(|e| {
            branch_config_read_error(
                format!("branch '{}' upstream configuration", branch.name),
                e,
            )
        })?
        else {
            continue;
        };
        if cfg.remote.is_empty() || cfg.merge.is_empty() {
            continue;
        }
        let (upstream_full, upstream_short) = if cfg.remote == "." {
            (format!("refs/heads/{}", cfg.merge), cfg.merge.clone())
        } else {
            (
                format!("refs/remotes/{}/{}", cfg.remote, cfg.merge),
                format!("{}/{}", cfg.remote, cfg.merge),
            )
        };
        if matchers
            .iter()
            .any(|matcher| matcher.matches(&upstream_full, &upstream_short, ignore_case))
        {
            kept.push(branch);
        }
    }
    Ok(kept)
}

async fn resolve_delete_merged_literal_branch(raw: &str) -> Result<String, BranchError> {
    if let Ok(resolved) = resolve_forked_literal_branch(raw).await {
        return Ok(resolved);
    }
    if let Some(head_branch) = remote_head_branch(raw).await?
        && remote_tracking_exists(raw, &head_branch).await?
    {
        return Ok(format!("refs/remotes/{raw}/{head_branch}"));
    }
    Err(BranchError::InvalidForkedPattern(raw.to_string()))
}

async fn resolve_delete_merged_matchers(
    patterns: &[String],
) -> Result<Vec<ForkedMatcher>, BranchError> {
    let mut matchers = Vec::with_capacity(patterns.len());
    for raw in patterns {
        if is_forked_glob_pattern(raw) {
            if raw.starts_with("refs/") {
                matchers.push(ForkedMatcher::Glob {
                    pattern: raw.clone(),
                    match_full_ref: true,
                });
            } else if raw.starts_with("remotes/") || raw.starts_with("heads/") {
                matchers.push(ForkedMatcher::Glob {
                    pattern: format!("refs/{raw}"),
                    match_full_ref: true,
                });
            } else {
                matchers.push(ForkedMatcher::Glob {
                    pattern: raw.clone(),
                    match_full_ref: false,
                });
            }
        } else {
            let resolved = resolve_delete_merged_literal_branch(raw).await?;
            matchers.push(ForkedMatcher::ExactRef(resolved));
        }
    }
    Ok(matchers)
}

fn refspec_wildcard_capture(pattern: &str, name: &str) -> Option<String> {
    let (prefix, suffix) = pattern.split_once('*')?;
    let rest = name.strip_prefix(prefix)?;
    let captured = rest.strip_suffix(suffix)?;
    Some(captured.to_string())
}

fn refspec_negative_matches(pattern: &str, refname: &str) -> bool {
    if pattern.contains('*') {
        refspec_wildcard_capture(pattern, refname).is_some()
    } else {
        refname == pattern || refname == format!("refs/heads/{pattern}")
    }
}

fn normalize_branch_ref_for_spec(raw: &str) -> String {
    if raw.starts_with("refs/") {
        raw.to_string()
    } else {
        format!("refs/heads/{raw}")
    }
}

/// Map `source_ref` (full `refs/...`) through a sequence of fetch refspecs
/// (`+src:dst` / `src:dst` / `^exclude`), returning the first matching local
/// destination ref.
fn map_ref_through_fetch_refspecs(refspecs: &[String], source_ref: &str) -> Option<String> {
    let negatives: Vec<&str> = refspecs
        .iter()
        .filter_map(|spec| spec.trim().strip_prefix('^'))
        .filter(|pat| !pat.is_empty())
        .collect();
    if negatives
        .iter()
        .any(|pat| refspec_negative_matches(pat, source_ref))
    {
        return None;
    }
    for raw in refspecs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('^') {
            continue;
        }
        let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let Some((src, dst)) = body.split_once(':') else {
            continue;
        };
        if src.is_empty() || dst.is_empty() {
            continue;
        }
        let mapped = if src.contains('*') && dst.contains('*') {
            refspec_wildcard_capture(src, source_ref)
                .map(|captured| dst.replacen('*', &captured, 1))
        } else if src == source_ref {
            Some(dst.to_string())
        } else {
            None
        };
        if let Some(dst_ref) = mapped {
            if negatives
                .iter()
                .any(|pat| refspec_negative_matches(pat, &dst_ref))
            {
                continue;
            }
            return Some(dst_ref);
        }
    }
    None
}

/// Compute remote-side ref(s) that pushing local `refs/heads/<branch>` to
/// `remote` would update according to `remote.<remote>.push` (or the default
/// same-name ref when no push refspecs are configured).
fn map_branch_through_push_refspecs(push_specs: &[String], branch_name: &str) -> Vec<String> {
    let full_src = format!("refs/heads/{branch_name}");
    if push_specs.is_empty() {
        return vec![full_src];
    }
    let negatives: Vec<&str> = push_specs
        .iter()
        .filter_map(|spec| spec.trim().strip_prefix('^'))
        .filter(|pat| !pat.is_empty())
        .collect();
    if negatives
        .iter()
        .any(|pat| refspec_negative_matches(pat, &full_src))
    {
        return Vec::new();
    }
    let mut results = Vec::new();
    for raw in push_specs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('^') {
            continue;
        }
        let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let (src, dst) = match body.split_once(':') {
            Some((s, d)) => (s, d),
            None => (body, body),
        };
        if src.is_empty() || dst.is_empty() {
            continue;
        }
        let mapped = if src.contains('*') {
            refspec_wildcard_capture(src, &full_src).map(|captured| {
                if dst.contains('*') {
                    dst.replacen('*', &captured, 1)
                } else {
                    dst.to_string()
                }
            })
        } else {
            let src_full = normalize_branch_ref_for_spec(src);
            if src_full == full_src {
                Some(normalize_branch_ref_for_spec(dst))
            } else {
                None
            }
        };
        if let Some(dst_raw) = mapped {
            let dst_full = normalize_branch_ref_for_spec(&dst_raw);
            if !negatives
                .iter()
                .any(|pat| refspec_negative_matches(pat, &dst_full))
            {
                results.push(dst_full);
            }
        }
    }
    results
}

async fn read_remote_refspecs(remote: &str, key: &str) -> Result<Vec<String>, BranchError> {
    let prefix = format!("remote.{remote}.");
    let entries = ConfigKv::get_var_all_case_insensitive(&prefix, key)
        .await
        .map_err(|e| branch_config_read_error(format!("remote.{remote}.{key}"), e))?;
    Ok(entries
        .into_iter()
        .map(|entry| entry.value)
        .filter(|val| !val.trim().is_empty())
        .collect())
}

struct ResolvedBranchUpstream {
    remote: String,
    merge_full: String,
    upstream_full: String,
    upstream_short: String,
    upstream_commit: ObjectHash,
    local_upstream_name: Option<String>,
    fetch_specs: Vec<String>,
}

async fn resolve_upstream_for_delete_merged(
    branch_name: &str,
) -> Result<Option<ResolvedBranchUpstream>, BranchError> {
    let remote = ConfigKv::get(&format!("branch.{branch_name}.remote"))
        .await
        .map_err(|e| branch_config_read_error(format!("branch.{branch_name}.remote"), e))?
        .map(|entry| entry.value);
    let merge = ConfigKv::get(&format!("branch.{branch_name}.merge"))
        .await
        .map_err(|e| branch_config_read_error(format!("branch.{branch_name}.merge"), e))?
        .map(|entry| entry.value);
    let (Some(remote), Some(merge_raw)) = (remote, merge) else {
        return Ok(None);
    };
    if remote.is_empty() || merge_raw.is_empty() {
        return Ok(None);
    }
    let merge_full = normalize_branch_ref_for_spec(&merge_raw);
    if remote == "." {
        let local_name = merge_full
            .strip_prefix("refs/heads/")
            .unwrap_or(&merge_full)
            .to_string();
        let Some(target) = Branch::find_branch_result(&local_name, None)
            .await
            .map_err(map_branch_store_error)?
        else {
            return Ok(None);
        };
        return Ok(Some(ResolvedBranchUpstream {
            remote,
            merge_full: format!("refs/heads/{local_name}"),
            upstream_full: format!("refs/heads/{local_name}"),
            upstream_short: local_name.clone(),
            upstream_commit: target.commit,
            local_upstream_name: Some(local_name),
            fetch_specs: Vec::new(),
        }));
    }

    let mut fetch_specs = read_remote_refspecs(&remote, "fetch").await?;
    if fetch_specs.is_empty() {
        fetch_specs.push(format!("+refs/heads/*:refs/remotes/{remote}/*"));
    }
    let Some(upstream_full) = map_ref_through_fetch_refspecs(&fetch_specs, &merge_full) else {
        return Ok(None);
    };
    let target_branch =
        if let Some(rest) = upstream_full.strip_prefix(&format!("refs/remotes/{remote}/")) {
            match Branch::find_branch_result(&upstream_full, Some(&remote))
                .await
                .map_err(map_branch_store_error)?
            {
                Some(found) => Some(found),
                None => Branch::find_branch_result(rest, Some(&remote))
                    .await
                    .map_err(map_branch_store_error)?,
            }
        } else {
            Branch::find_branch_result(&upstream_full, None)
                .await
                .map_err(map_branch_store_error)?
        };
    let Some(target) = target_branch else {
        return Ok(None);
    };
    let upstream_short = upstream_full
        .strip_prefix("refs/remotes/")
        .unwrap_or(&upstream_full)
        .to_string();
    Ok(Some(ResolvedBranchUpstream {
        remote,
        merge_full,
        upstream_full,
        upstream_short,
        upstream_commit: target.commit,
        local_upstream_name: None,
        fetch_specs,
    }))
}

async fn read_branch_delete_merged_flag(branch_name: &str) -> Result<bool, BranchError> {
    let key = format!("branch.{branch_name}.deleteMerged");
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        &key,
    )
    .await
    .map_err(|e| {
        BranchError::DelegatedCli(
            CliError::fatal(format!("failed to read config '{key}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let Some(val) = raw else {
        return Ok(true);
    };
    crate::internal::config::parse_git_config_bool(&val).ok_or_else(|| {
        BranchError::DelegatedCli(
            CliError::fatal(format!("bad boolean config value '{val}' for '{key}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        )
    })
}

/// Delete local branches whose configured upstream matches `--delete-merged <pattern>`
/// and whose tip is reachable from that upstream (Git 2.56 `branch --delete-merged`,
/// `CFP-03` / `TC-0180` / `t/t3200-branch.sh#188`).
async fn delete_merged_branches_impl(
    args: &BranchArgs,
    dry_run: bool,
) -> Result<BranchOutput, BranchError> {
    let matchers = resolve_delete_merged_matchers(&args.delete_merged).await?;
    let branch_patterns = args.positional_list_patterns();
    let current_branch = match Head::current().await {
        Head::Branch(name) => Some(name),
        Head::Detached(_) => None,
    };

    let mut local_branches: Vec<Branch> = Branch::list_branches_result(None)
        .await
        .map_err(map_branch_store_error)?
        .into_iter()
        .filter(|b| !b.name.starts_with("refs/"))
        .collect();
    local_branches.sort_by(|a, b| a.name.cmp(&b.name));

    // Pre-resolve every local branch's upstream once so both candidate selection
    // and local-upstream protection use the same snapshot.
    let mut upstreams: HashMap<String, ResolvedBranchUpstream> = HashMap::new();
    for branch in &local_branches {
        if let Some(up) = resolve_upstream_for_delete_merged(&branch.name).await? {
            upstreams.insert(branch.name.clone(), up);
        }
    }

    let mut reachable_cache: HashMap<ObjectHash, HashSet<ObjectHash>> = HashMap::new();
    let mut push_specs_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut initial_candidates: Vec<(String, ObjectHash)> = Vec::new();
    let mut skipped_by_config: Vec<String> = Vec::new();

    for branch in &local_branches {
        if !branch_patterns.is_empty()
            && !matches_any_branch_pattern(&branch.name, &branch_patterns, args.ignore_case)
        {
            continue;
        }
        let Some(upstream) = upstreams.get(&branch.name) else {
            continue;
        };
        if !matchers.iter().any(|matcher| {
            matcher.matches(
                &upstream.upstream_full,
                &upstream.upstream_short,
                args.ignore_case,
            )
        }) {
            continue;
        }
        if branch::is_ai_managed_branch(&branch.name) {
            continue;
        }
        if current_branch.as_deref() == Some(branch.name.as_str()) {
            continue;
        }
        if checked_out_elsewhere_or_refuse(&branch.name)
            .await?
            .is_some()
        {
            continue;
        }

        // Skip branches where pushing to `branch.<name>.remote` would update
        // the branch's own upstream ref (determined from `remote.<r>.push` and
        // `remote.<r>.fetch`).
        if upstream.remote != "." {
            if !push_specs_cache.contains_key(&upstream.remote) {
                let specs = read_remote_refspecs(&upstream.remote, "push").await?;
                push_specs_cache.insert(upstream.remote.clone(), specs);
            }
            let push_specs = push_specs_cache
                .get(&upstream.remote)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let pushed_targets = map_branch_through_push_refspecs(push_specs, &branch.name);
            let would_update_upstream = pushed_targets.iter().any(|pushed_ref| {
                pushed_ref == &upstream.merge_full
                    || map_ref_through_fetch_refspecs(&upstream.fetch_specs, pushed_ref).as_deref()
                        == Some(upstream.upstream_full.as_str())
            });
            if would_update_upstream {
                continue;
            }
        }

        // Check if branch tip is reachable from its upstream tip.
        let is_merged = if branch.commit == upstream.upstream_commit {
            true
        } else {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                reachable_cache.entry(upstream.upstream_commit)
            {
                let reachable = get_reachable_commits(upstream.upstream_commit.to_string(), None)
                    .await
                    .map_err(BranchError::DelegatedCli)?;
                entry.insert(reachable.into_iter().map(|c| c.id).collect());
            }
            reachable_cache
                .get(&upstream.upstream_commit)
                .is_some_and(|set| set.contains(&branch.commit))
        };
        if !is_merged {
            continue;
        }

        if !read_branch_delete_merged_flag(&branch.name).await? {
            skipped_by_config.push(branch.name.clone());
            continue;
        }

        initial_candidates.push((branch.name.clone(), branch.commit));
    }

    // Pass 2: a branch is not deleted if it is the local upstream of any branch
    // not in `initial_candidates`. If such a spared local-upstream branch has
    // its own local upstream deleted by this operation, clear its upstream.
    let candidate_names: HashSet<String> = initial_candidates
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let mut protected_local_upstreams: HashSet<String> = HashSet::new();
    for branch in &local_branches {
        if candidate_names.contains(&branch.name) {
            continue;
        }
        if let Some(upstream) = upstreams.get(&branch.name)
            && let Some(local_up) = &upstream.local_upstream_name
        {
            protected_local_upstreams.insert(local_up.clone());
        }
    }

    let to_delete: Vec<(String, ObjectHash)> = initial_candidates
        .iter()
        .filter(|(name, _)| !protected_local_upstreams.contains(name))
        .cloned()
        .collect();
    let deleted_names: HashSet<String> = to_delete.iter().map(|(name, _)| name.clone()).collect();

    let spared_to_clear_upstream: Vec<String> = initial_candidates
        .iter()
        .filter(|(name, _)| protected_local_upstreams.contains(name))
        .filter(|(name, _)| {
            upstreams
                .get(name)
                .and_then(|up| up.local_upstream_name.as_deref())
                .is_some_and(|local_up| deleted_names.contains(local_up))
        })
        .map(|(name, _)| name.clone())
        .collect();

    if !dry_run {
        for (name, _) in &to_delete {
            Branch::delete_branch_result(name, None)
                .await
                .map_err(map_branch_store_error)?;
            for suffix in ["remote", "merge", "deleteMerged", "description"] {
                let key = format!("branch.{name}.{suffix}");
                ConfigKv::unset_all(&key)
                    .await
                    .map_err(|e| branch_config_write_error(&key, e))?;
            }
        }
        for spared in &spared_to_clear_upstream {
            for suffix in ["remote", "merge"] {
                let key = format!("branch.{spared}.{suffix}");
                ConfigKv::unset_all(&key)
                    .await
                    .map_err(|e| branch_config_write_error(&key, e))?;
            }
        }
    }

    let deleted = to_delete
        .into_iter()
        .map(|(name, commit)| BranchDeleteMergedEntry {
            name,
            commit: commit.to_string(),
        })
        .collect();

    Ok(BranchOutput::DeleteMerged {
        dry_run,
        deleted,
        skipped_by_config,
    })
}

/// For `--merged`/`--no-merged`: resolve each target spec and return the union
/// of commits reachable from them. A branch is "merged into" at least one
/// target iff its tip is in this union. Returns `None` when `specs` is empty.
async fn resolve_reachable_for_merge(
    specs: &[String],
) -> Result<Option<HashSet<ObjectHash>>, BranchError> {
    if specs.is_empty() {
        return Ok(None);
    }
    let mut reachable_union = HashSet::new();
    for spec in specs {
        let target = get_target_commit(spec)
            .await
            .map_err(|_| BranchError::InvalidCommit(spec.clone()))?;
        let reachable = get_reachable_commits(target.to_string(), None)
            .await
            .map_err(BranchError::DelegatedCli)?;
        reachable_union.extend(reachable.into_iter().map(|c| c.id));
    }
    Ok(Some(reachable_union))
}

/// check if a branch contains at least one of the commits
///
/// NOTE: returns `false` if `commits` is empty
fn commit_contains(
    branch: &Branch,
    target_commits: &HashSet<ObjectHash>,
) -> Result<bool, BranchError> {
    // do BFS to find out whether `branch` contains `target_commit` or not
    let mut q = VecDeque::new();
    let mut visited = HashSet::new();

    q.push_back(branch.commit);
    visited.insert(branch.commit);

    while let Some(current_commit) = q.pop_front() {
        // found target commit
        if target_commits.contains(&current_commit) {
            return Ok(true);
        }

        // enqueue all parent commits of `current_commit`
        let current_commit_object: Commit =
            load_object(&current_commit).map_err(|error| BranchError::CommitLoadFailed {
                commit: current_commit.to_string(),
                detail: error.to_string(),
            })?;
        for parent_commit in current_commit_object.parent_commit_ids {
            if !visited.contains(&parent_commit) {
                visited.insert(parent_commit);
                q.push_back(parent_commit);
            }
        }
    }

    // contains no commits
    Ok(false)
}

pub fn is_valid_git_branch_name(name: &str) -> bool {
    // Validate branch name
    // Not contain spaces, control characters or special characters
    if name.contains(&[' ', '\t', '\\', ':', '"', '?', '*', '['][..])
        || name.chars().any(|c| c.is_ascii_control())
    {
        return false;
    }

    // Not start or end with a slash ('/'), or end with a dot ('.')
    // Not contain consecutive slashes ('//') or dots ('..')
    if name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("//")
        || name.contains("..")
    {
        return false;
    }

    // Not be reserved names like 'HEAD' or contain '@{'
    if name == "HEAD" || name.contains("@{") {
        return false;
    }

    // Not be empty or just a dot ('.')
    if name.trim().is_empty() || name.trim() == "." {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use clap::Parser;
    use git_internal::hash::ObjectHash;
    use sea_orm::Database;
    use serial_test::serial;

    use super::{
        Branch, BranchArgs, BranchError, BranchListEntry, BranchListMode, BranchMode,
        BranchVerboseAbbrev, ResolvedUpstream, branch_mode_structural, clean_branch_description,
        commit_contains, format_branch_name, format_list_name_column, format_upstream_ref,
        is_remote_head_symlink, list_name_column_width, load_remote_branches_with_conn,
        map_head_commit_store_error, parse_cli_branch_abbrev, remote_head_symlink_plain_name,
        resolve_branch_mode, resolve_upstream_spec, set_upstream_impl, set_upstream_is_idempotent,
        sort_entries_default_refname,
    };
    use crate::utils::{
        error::{CliError, StableErrorCode},
        test,
    };

    #[tokio::test]
    #[serial(cwd)]
    async fn branch_mode_classification_table() {
        // Structural table: every action field / subcommand variant maps to a
        // single BranchMode shared with run_branch (ADR-BRL-01).
        let cases: &[(&[&str], BranchMode, bool)] = &[
            (&["branch"], BranchMode::List, true),
            (&["branch", "-l"], BranchMode::List, true),
            (&["branch", "-r"], BranchMode::List, true),
            (&["branch", "-a"], BranchMode::List, true),
            (&["branch", "-v"], BranchMode::List, true),
            (&["branch", "--show-current"], BranchMode::ShowCurrent, true),
            (&["branch", "--contains", "HEAD"], BranchMode::List, true),
            (&["branch", "--no-contains", "HEAD"], BranchMode::List, true),
            (&["branch", "--merged", "HEAD"], BranchMode::List, true),
            (&["branch", "--no-merged", "HEAD"], BranchMode::List, true),
            (&["branch", "--points-at", "HEAD"], BranchMode::List, true),
            (&["branch", "--sort=-committerdate"], BranchMode::List, true),
            (&["branch", "--format=%(refname)"], BranchMode::List, true),
            (&["branch", "--column=always"], BranchMode::List, true),
            (&["branch", "--no-column"], BranchMode::List, true),
            (&["branch", "--ignore-case"], BranchMode::List, true),
            (&["branch", "feature"], BranchMode::Create, false),
            (&["branch", "--list", "feat/*"], BranchMode::List, true),
            (
                &["branch", "--list", "feat/*", "fix/*", "docs/*"],
                BranchMode::List,
                true,
            ),
            (&["branch", "-l", "-a", "*main"], BranchMode::List, true),
            (&["branch", "-l", "-r", "origin/*"], BranchMode::List, true),
            (&["branch", "-d", "feature"], BranchMode::DeleteSafe, false),
            (&["branch", "-D", "feature"], BranchMode::DeleteForce, false),
            (
                &["branch", "-r", "-d", "origin/feature"],
                BranchMode::DeleteSafe,
                false,
            ),
            (
                &["branch", "-r", "-D", "origin/feature"],
                BranchMode::DeleteForce,
                false,
            ),
            (&["branch", "-m", "old", "new"], BranchMode::Rename, false),
            (&["branch", "-c", "old", "new"], BranchMode::Copy, false),
            (
                &["branch", "-C", "old", "new"],
                BranchMode::CopyForce,
                false,
            ),
            (
                &["branch", "-u", "origin/main"],
                BranchMode::SetUpstream {
                    branch: None,
                    upstream: "origin/main".to_string(),
                    idempotent: false,
                },
                false,
            ),
            (
                &["branch", "-u", "origin/main", "other"],
                BranchMode::SetUpstream {
                    branch: Some("other".to_string()),
                    upstream: "origin/main".to_string(),
                    idempotent: false,
                },
                false,
            ),
            (
                &["branch", "--unset-upstream"],
                BranchMode::UnsetUpstream,
                false,
            ),
            (
                &["branch", "--edit-description"],
                BranchMode::EditDescription,
                false,
            ),
            (&["branch", "diff", "main"], BranchMode::Diff, false),
            (
                &["branch", "reset", "feature", "main"],
                BranchMode::Reset,
                false,
            ),
        ];

        for (argv, expected_mode, expected_ro) in cases {
            let args = BranchArgs::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {:?}: {e}", argv);
            });
            let mode = branch_mode_structural(&args);
            assert_eq!(mode, *expected_mode, "mode for {argv:?}");
            assert_eq!(
                mode.is_read_only(),
                *expected_ro,
                "is_read_only for {argv:?}"
            );
        }

        // Idempotent `-u` target-branch resolution (same source as run_branch):
        // HEAD already tracking origin/main must not make `-u origin/main other`
        // read-only.
        let repo = tempfile::tempdir().expect("temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = test::ChangeDirGuard::new(repo.path());

        crate::command::commit::execute(crate::command::commit::CommitArgs {
            message: Some("base".to_string()),
            allow_empty: true,
            disable_pre: true,
            no_verify: true,
            ..Default::default()
        })
        .await;

        let current = match crate::internal::head::Head::current().await {
            crate::internal::head::Head::Branch(name) => name,
            crate::internal::head::Head::Detached(_) => panic!("expected a named branch"),
        };

        crate::internal::config::ConfigKv::set(
            &format!("branch.{current}.remote"),
            "origin",
            false,
        )
        .await
        .expect("set remote");
        crate::internal::config::ConfigKv::set(&format!("branch.{current}.merge"), "main", false)
            .await
            .expect("set merge");

        let other_args =
            BranchArgs::try_parse_from(["branch", "-u", "origin/main", "other"]).unwrap();
        let other_mode = resolve_branch_mode(&other_args).await;
        assert!(
            !other_mode.is_read_only(),
            "other-branch -u must remain RepoMutation even when HEAD matches: {other_mode:?}"
        );
        assert!(
            !set_upstream_is_idempotent(&other_args).await,
            "other branch must not inherit HEAD idempotency"
        );

        let same_args = BranchArgs::try_parse_from(["branch", "-u", "origin/main"]).unwrap();
        let same_mode = resolve_branch_mode(&same_args).await;
        assert!(
            same_mode.is_read_only(),
            "current-branch matching upstream is read-only: {same_mode:?}"
        );
        assert!(set_upstream_is_idempotent(&same_args).await);
    }

    #[test]
    fn clean_branch_description_uses_stripspace_semantics() {
        // Lines whose FIRST char is `#` are dropped; surrounding blanks removed.
        assert_eq!(
            clean_branch_description("my feature\n# a comment\n"),
            "my feature"
        );
        // A comment-only / blank buffer collapses to empty (which unsets the key).
        assert_eq!(
            clean_branch_description("# Please edit\n#   branch\n\n  \n"),
            ""
        );
        // An INDENTED `#` line is content (only a first-char `#` is a comment)
        // and its leading indentation is preserved; trailing whitespace per line
        // is trimmed; runs of blank lines collapse to one; leading/trailing
        // blanks are dropped.
        assert_eq!(
            clean_branch_description(
                "\n\n  keep me   \n  # indented heading\n\n\nlast\t\n# real comment\n\n"
            ),
            "  keep me\n  # indented heading\n\nlast"
        );
    }

    #[test]
    #[serial_test::serial(cwd)]
    fn edit_description_flag_parses_optional_branch() {
        // Bare flag defaults to "" (the current branch).
        let args = BranchArgs::try_parse_from(["branch", "--edit-description"]).unwrap();
        assert_eq!(args.edit_description.as_deref(), Some(""));
        // An explicit branch name is captured.
        let args = BranchArgs::try_parse_from(["branch", "--edit-description", "feature"]).unwrap();
        assert_eq!(args.edit_description.as_deref(), Some("feature"));
        // Absent when not requested.
        let args = BranchArgs::try_parse_from(["branch"]).unwrap();
        assert_eq!(args.edit_description, None);
    }

    #[test]
    fn set_upstream_flag_parses_optional_target_branch() {
        let args = BranchArgs::try_parse_from(["branch", "-u", "main", "alpha"]).unwrap();
        assert_eq!(args.set_upstream_to.as_deref(), Some("main"));
        assert_eq!(args.new_branch.as_deref(), Some("alpha"));
        assert_eq!(args.commit_hash, None);

        let args = BranchArgs::try_parse_from(["branch", "--set-upstream-to=main"]).unwrap();
        assert_eq!(args.set_upstream_to.as_deref(), Some("main"));
        assert_eq!(args.new_branch, None);

        let args = BranchArgs::try_parse_from(["branch", "-u", "main", "alpha", "extra"]).unwrap();
        assert_eq!(args.set_upstream_to.as_deref(), Some("main"));
        assert_eq!(args.new_branch.as_deref(), Some("alpha"));
        assert_eq!(args.commit_hash.as_deref(), Some("extra"));
    }

    #[test]
    fn track_flag_parses_optional_equals_mode() {
        let args = BranchArgs::try_parse_from(["branch", "--track", "t1", "main"]).unwrap();
        assert_eq!(args.track, Some(super::BranchTrackMode::Direct));
        assert_eq!(args.new_branch.as_deref(), Some("t1"));
        assert_eq!(args.commit_hash.as_deref(), Some("main"));

        let args = BranchArgs::try_parse_from(["branch", "-t", "t2", "main"]).unwrap();
        assert_eq!(args.track, Some(super::BranchTrackMode::Direct));
        assert_eq!(args.new_branch.as_deref(), Some("t2"));

        let args = BranchArgs::try_parse_from(["branch", "--track=inherit", "t3", "t1"]).unwrap();
        assert_eq!(args.track, Some(super::BranchTrackMode::Inherit));
        assert_eq!(args.new_branch.as_deref(), Some("t3"));
        assert_eq!(args.commit_hash.as_deref(), Some("t1"));

        let args = BranchArgs::try_parse_from(["branch", "--no-track", "t4", "main"]).unwrap();
        assert!(args.no_track);
        assert_eq!(args.track, None);
        assert_eq!(args.new_branch.as_deref(), Some("t4"));
    }

    #[test]
    fn format_upstream_ref_omits_dot_remote() {
        assert_eq!(format_upstream_ref(".", "main"), "main");
        assert_eq!(format_upstream_ref("origin", "main"), "origin/main");
    }

    #[tokio::test]
    #[serial(cwd)]
    async fn resolve_upstream_spec_prefers_remote_then_local() {
        let repo = tempfile::tempdir().expect("temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = test::ChangeDirGuard::new(repo.path());

        crate::command::commit::execute(crate::command::commit::CommitArgs {
            message: Some("base".to_string()),
            allow_empty: true,
            disable_pre: true,
            no_verify: true,
            ..Default::default()
        })
        .await;

        let head = crate::internal::head::Head::current_commit()
            .await
            .expect("HEAD commit");
        crate::internal::branch::Branch::update_branch("alpha", &head.to_string(), None)
            .await
            .expect("create alpha");
        crate::internal::config::ConfigKv::set(
            "remote.origin.url",
            "https://example.invalid/repo.git",
            false,
        )
        .await
        .expect("configure origin");
        crate::internal::branch::Branch::update_branch(
            "refs/remotes/origin/main",
            &head.to_string(),
            Some("origin"),
        )
        .await
        .expect("create origin/main");

        assert_eq!(
            resolve_upstream_spec("origin/main").await.expect("remote"),
            ResolvedUpstream::Remote {
                remote: "origin".to_string(),
                merge: "main".to_string(),
            }
        );
        assert_eq!(
            resolve_upstream_spec("alpha").await.expect("local"),
            ResolvedUpstream::Local {
                name: "alpha".to_string(),
            }
        );
        assert_eq!(
            resolve_upstream_spec("refs/heads/alpha")
                .await
                .expect("refs/heads local"),
            ResolvedUpstream::Local {
                name: "alpha".to_string(),
            }
        );
        let missing = resolve_upstream_spec("nosuch").await.expect_err("missing");
        assert!(matches!(missing, BranchError::UpstreamMissing(_)));
        let missing_ref = resolve_upstream_spec("refs/heads/nosuch")
            .await
            .expect_err("missing refs/heads");
        assert!(matches!(missing_ref, BranchError::UpstreamMissing(_)));
    }

    #[tokio::test]
    #[serial(cwd)]
    async fn set_upstream_impl_warns_on_self_upstream() {
        let repo = tempfile::tempdir().expect("temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = test::ChangeDirGuard::new(repo.path());

        crate::command::commit::execute(crate::command::commit::CommitArgs {
            message: Some("base".to_string()),
            allow_empty: true,
            disable_pre: true,
            no_verify: true,
            ..Default::default()
        })
        .await;

        let current = match crate::internal::head::Head::current().await {
            crate::internal::head::Head::Branch(name) => name,
            crate::internal::head::Head::Detached(_) => panic!("expected a named branch"),
        };
        let outcome = set_upstream_impl(&current, &current)
            .await
            .expect("self-upstream is a warning, not an error");
        assert!(matches!(outcome, super::SetUpstreamOutcome::Unchanged));
        let qualified = format!("refs/heads/{current}");
        let qualified_outcome = set_upstream_impl(&current, &qualified)
            .await
            .expect("refs/heads self-upstream is a warning, not an error");
        assert!(matches!(
            qualified_outcome,
            super::SetUpstreamOutcome::Unchanged
        ));
        assert!(
            crate::internal::config::ConfigKv::get(&format!("branch.{current}.remote"))
                .await
                .expect("read")
                .is_none(),
            "self-upstream must not write branch.*.remote"
        );
    }

    struct ColorOverrideReset;

    impl Drop for ColorOverrideReset {
        fn drop(&mut self) {
            colored::control::unset_override();
        }
    }

    fn any_hash() -> ObjectHash {
        crate::internal::object_format::parse_repo_oid(&ObjectHash::zero_str(
            git_internal::hash::get_hash_kind(),
        ))
        .unwrap()
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`BranchError`]. These strings are used directly as
    /// the `CliError` message via `From<BranchError> for CliError` and
    /// surface in both human and `--json` envelopes.
    ///
    /// Source-chained / wrapper variants (ConfigReadFailed,
    /// ConfigWriteFailed, StorageQueryFailed, StoredReferenceCorrupt,
    /// CreateFailed, RefUpdateFailed, DeleteFailed, CommitLoadFailed, DelegatedCli) wrap upstream error
    /// messages and are intentionally skipped — their content is owned
    /// by the wrapped type.
    #[test]
    fn branch_error_display_pins_static_message_variants() {
        assert_eq!(BranchError::NotInRepo.to_string(), "not a libra repository");
        assert_eq!(
            BranchError::InvalidName("@bad name".to_string()).to_string(),
            "'@bad name' is not a valid branch name",
        );
        assert_eq!(
            BranchError::AlreadyExists("feature".to_string()).to_string(),
            "a branch named 'feature' already exists",
        );
        assert_eq!(
            BranchError::NotFound {
                name: "topic/x".to_string(),
                similar: vec![],
            }
            .to_string(),
            "branch 'topic/x' not found",
        );
        assert_eq!(
            BranchError::DeleteNotFound {
                name: "topic/x".to_string(),
                similar: vec![],
            }
            .to_string(),
            "branch 'topic/x' not found",
        );
        assert_eq!(
            BranchError::DeleteCurrent("main".to_string()).to_string(),
            "Cannot delete the branch 'main' which you are currently on",
        );
        assert_eq!(
            BranchError::NotFullyMerged("feature".to_string()).to_string(),
            "the branch 'feature' is not fully merged",
        );
        assert_eq!(
            BranchError::Locked("intent".to_string()).to_string(),
            "the 'intent' branch is locked and cannot be modified",
        );
        assert_eq!(BranchError::DetachedHead.to_string(), "HEAD is detached");
        assert_eq!(
            BranchError::InvalidCommit("deadbeef".to_string()).to_string(),
            "not a valid object name: 'deadbeef'",
        );
        assert_eq!(
            BranchError::UpstreamMissing("nosuch".to_string()).to_string(),
            "the requested upstream branch 'nosuch' does not exist",
        );
        assert_eq!(
            BranchError::UpstreamTargetMissing("nosuchbranch".to_string()).to_string(),
            "branch 'nosuchbranch' does not exist",
        );
        assert_eq!(
            BranchError::TooManyUpstreamArgs.to_string(),
            "too many arguments to set new upstream",
        );
        assert_eq!(
            BranchError::TrackStartNotBranch("abc1234".to_string()).to_string(),
            "cannot set up tracking information; starting point 'abc1234' is not a branch",
        );
        assert_eq!(
            BranchError::RenameTooManyArgs.to_string(),
            "too many arguments for a rename operation",
        );
        assert_eq!(
            BranchError::CopyTooManyArgs.to_string(),
            "too many arguments for a copy operation",
        );
        assert_eq!(
            CliError::from(BranchError::RenameTooManyArgs).exit_code(),
            128
        );
        assert_eq!(
            CliError::from(BranchError::CopyTooManyArgs).exit_code(),
            128
        );
    }

    #[test]
    fn branch_ref_update_failed_display_includes_branch_and_cause() {
        assert_eq!(
            BranchError::RefUpdateFailed {
                branch: "topic".to_string(),
                detail: "could not write branch reflog: database is read-only".to_string(),
            }
            .to_string(),
            "failed to update branch 'topic': could not write branch reflog: database is read-only"
        );
    }

    #[test]
    fn delete_refusal_errors_override_exit_to_one() {
        let not_merged = CliError::from(BranchError::NotFullyMerged("feat".to_string()));
        assert_eq!(not_merged.exit_code(), 1);
        assert_eq!(not_merged.stable_code(), StableErrorCode::RepoStateInvalid);

        let current = CliError::from(BranchError::DeleteCurrent("main".to_string()));
        assert_eq!(current.exit_code(), 1);
        assert_eq!(current.stable_code(), StableErrorCode::RepoStateInvalid);

        let missing = CliError::from(BranchError::DeleteNotFound {
            name: "ghost".to_string(),
            similar: vec![],
        });
        assert_eq!(missing.exit_code(), 1);
        assert_eq!(missing.stable_code(), StableErrorCode::CliInvalidTarget);

        let other_missing = CliError::from(BranchError::NotFound {
            name: "ghost".to_string(),
            similar: vec![],
        });
        assert_eq!(other_missing.exit_code(), 129);
    }

    #[test]
    #[serial(cwd, env)]
    fn commit_contains_surfaces_typed_commit_load_failure() {
        let repo = tempfile::tempdir().expect("temp repo");
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(test::setup_with_new_libra_in(repo.path()));
        let _guard = test::ChangeDirGuard::new(repo.path());

        let corrupt_commit = any_hash();
        let branch = Branch {
            name: "corrupt".to_string(),
            commit: corrupt_commit,
            remote: None,
        };
        let mut targets = HashSet::new();
        let repo_kind = git_internal::hash::get_hash_kind();
        targets.insert(
            crate::internal::object_format::parse_hex_for_kind(
                repo_kind,
                &"1".repeat(repo_kind.hex_len()),
            )
            .unwrap(),
        );

        let error = commit_contains(&branch, &targets)
            .expect_err("corrupt branch commit should fail traversal");
        let BranchError::CommitLoadFailed { commit, .. } = &error else {
            panic!("expected CommitLoadFailed, got: {error:?}");
        };
        assert_eq!(commit, &corrupt_commit.to_string());
        assert_eq!(
            CliError::from(error).stable_code(),
            StableErrorCode::RepoCorrupt
        );
    }

    #[test]
    #[serial(cwd, env)]
    fn test_format_branch_name_with_full_remote_ref() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(false);
        let branch = Branch {
            name: "refs/remotes/origin/main".to_string(),
            commit: any_hash(),
            remote: Some("origin".to_string()),
        };

        assert_eq!(format_branch_name(&branch), "origin/main");
    }

    #[test]
    #[serial(cwd, env)]
    fn test_format_branch_name_with_short_remote_ref() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(false);
        let branch = Branch {
            name: "main".to_string(),
            commit: any_hash(),
            remote: Some("origin".to_string()),
        };

        assert_eq!(format_branch_name(&branch), "origin/main");
    }

    #[tokio::test]
    async fn test_load_remote_branches_with_conn_surfaces_config_read_failure() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.clone().close().await.unwrap();

        let error = load_remote_branches_with_conn(&db).await.unwrap_err();
        match error {
            BranchError::ConfigReadFailed(detail) => {
                assert!(detail.contains("failed to read remote configuration"));
            }
            other => panic!("expected config read failure, got {other:?}"),
        }
    }

    #[test]
    fn test_head_commit_query_error_maps_to_io_read_failed() {
        let cli_error = CliError::from(map_head_commit_store_error(
            crate::internal::branch::BranchStoreError::Query("database is locked".into()),
        ));
        assert_eq!(cli_error.stable_code(), StableErrorCode::IoReadFailed);
    }

    fn list_entry(name: &str, plain: &str) -> BranchListEntry {
        BranchListEntry {
            name: name.to_string(),
            current: false,
            checked_out_worktree: false,
            commit: any_hash().to_string(),
            display_name: plain.to_string(),
            plain_name: plain.to_string(),
            symref_target: None,
        }
    }

    #[test]
    fn default_list_order_locals_then_remotes_by_plain_name() {
        let mut entries = vec![
            list_entry("zeta", "zeta"),
            list_entry("refs/remotes/origin/main", "remotes/origin/main"),
            list_entry("main", "main"),
            list_entry("refs/remotes/origin/dev", "remotes/origin/dev"),
            list_entry(
                "refs/remotes/origin/HEAD",
                "remotes/origin/HEAD -> origin/main",
            ),
            list_entry("alpha", "alpha"),
        ];
        sort_entries_default_refname(&mut entries, false);
        let names: Vec<&str> = entries
            .iter()
            .map(|entry| entry.plain_name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "alpha",
                "main",
                "zeta",
                "remotes/origin/HEAD -> origin/main",
                "remotes/origin/dev",
                "remotes/origin/main"
            ]
        );
    }

    #[test]
    fn remote_head_symlink_plain_name_matches_git() {
        assert_eq!(
            remote_head_symlink_plain_name(BranchListMode::All, "origin", "main"),
            "remotes/origin/HEAD -> origin/main"
        );
        assert_eq!(
            remote_head_symlink_plain_name(BranchListMode::Remote, "origin", "main"),
            "origin/HEAD -> origin/main"
        );
    }

    #[test]
    fn is_remote_head_symlink_detects_arrow_rows() {
        let head = list_entry(
            "refs/remotes/origin/HEAD",
            "remotes/origin/HEAD -> origin/main",
        );
        let ordinary = list_entry("refs/remotes/origin/main", "remotes/origin/main");
        assert!(is_remote_head_symlink(&head));
        assert!(!is_remote_head_symlink(&ordinary));
    }

    #[test]
    fn list_name_column_width_includes_detached_and_remote_labels() {
        let entries = vec![
            list_entry("main", "main"),
            list_entry("refs/remotes/origin/main", "remotes/origin/main"),
        ];
        let detached = "(HEAD detached at abcdef0)";
        assert_eq!(
            list_name_column_width(Some(detached), &entries),
            detached.chars().count()
        );
        assert_eq!(
            list_name_column_width(Some("x"), &entries),
            "remotes/origin/main".chars().count()
        );
        assert_eq!(
            list_name_column_width(Some(detached), &[]),
            detached.chars().count()
        );
        assert_eq!(
            format_list_name_column("main", 20, true),
            format!("{:<20}", "main")
        );
        assert_eq!(format_list_name_column("main", 20, false), "main");
    }

    #[test]
    fn force_rename_flag_matrix_675() {
        let cases: &[(&[&str], &[&str], bool)] = &[
            (&["branch", "-M", "new"], &["new"], true),
            (&["branch", "-M", "old", "new"], &["old", "new"], true),
            (
                &["branch", "--move-force", "old", "new"],
                &["old", "new"],
                true,
            ),
            (&["branch", "-m", "-f", "old", "new"], &["old", "new"], true),
            (&["branch", "-f", "-m", "old", "new"], &["old", "new"], true),
            (
                &["branch", "--move", "--force", "old", "new"],
                &["old", "new"],
                true,
            ),
            (&["branch", "-m", "-f", "new"], &["new"], true),
            (&["branch", "-m", "old", "new"], &["old", "new"], false),
            (&["branch", "-m", "new"], &["new"], false),
        ];

        for (argv, expected_names, expected_force) in cases {
            let parsed = BranchArgs::try_parse_from(*argv)
                .unwrap_or_else(|err| panic!("failed to parse {argv:?}: {err}"));
            assert_eq!(
                branch_mode_structural(&parsed),
                BranchMode::Rename,
                "mode for {argv:?}"
            );
            assert_eq!(
                parsed.is_force_rename(),
                *expected_force,
                "force for {argv:?}"
            );
            let collected = parsed.collected_rename_args();
            let actual_refs: Vec<&str> = collected.iter().map(String::as_str).collect();
            assert_eq!(
                actual_refs.as_slice(),
                *expected_names,
                "names for {argv:?}"
            );
        }
    }

    #[test]
    fn branch_abbrev_cli_flag_matrix_677() {
        let bare = BranchArgs::try_parse_from(["branch", "-v", "--list", "--abbrev", "t"])
            .expect("parse bare --abbrev");
        assert_eq!(branch_mode_structural(&bare), BranchMode::List);
        assert_eq!(bare.new_branch.as_deref(), Some("t"));
        assert_eq!(
            parse_cli_branch_abbrev(&bare).expect("bare abbrev"),
            Some(BranchVerboseAbbrev::Width(
                crate::utils::text::SHORT_HASH_LEN
            ))
        );

        let zero = BranchArgs::try_parse_from(["branch", "-v", "--list", "--abbrev=0", "t"])
            .expect("parse --abbrev=0");
        assert_eq!(
            parse_cli_branch_abbrev(&zero).expect("--abbrev=0"),
            Some(BranchVerboseAbbrev::Full)
        );

        let no_abbrev = BranchArgs::try_parse_from(["branch", "-v", "--list", "--no-abbrev", "t"])
            .expect("parse --no-abbrev");
        assert_eq!(
            parse_cli_branch_abbrev(&no_abbrev).expect("--no-abbrev"),
            Some(BranchVerboseAbbrev::Full)
        );

        let override_back = BranchArgs::try_parse_from([
            "branch",
            "-v",
            "--list",
            "--no-abbrev",
            "--abbrev=36",
            "t",
        ])
        .expect("parse override --no-abbrev --abbrev=36");
        assert_eq!(
            parse_cli_branch_abbrev(&override_back).expect("last wins"),
            Some(BranchVerboseAbbrev::Width(36))
        );

        let bad = BranchArgs::try_parse_from(["branch", "-v", "--list", "--abbrev=zz", "t"])
            .expect("parse --abbrev=zz");
        assert!(matches!(
            parse_cli_branch_abbrev(&bad),
            Err(BranchError::InvalidAbbrevValue(_))
        ));
    }

    #[tokio::test]
    async fn redb_rename_rollback_helpers_collect_and_surface_errors() {
        use super::{attach_rollback_errors, restore_branch_config, restore_branch_metadata};
        use crate::{
            internal::db::schema::DatabaseRole,
            storage::{
                ConfigEntry, ConfigStore, LegacyConfigEntry, MetadataCasOutcome,
                MetadataEntryRecord, MetadataStore, SchemaVersionReceipt, StorageBackendError,
                StorageBackendKind, StorageResult,
            },
        };

        fn io_err(context: &'static str) -> StorageBackendError {
            StorageBackendError::Io {
                context,
                kind: std::io::ErrorKind::Other,
                raw_os_error: None,
            }
        }

        #[derive(Debug)]
        struct FailingMetadataStore;

        #[async_trait::async_trait]
        impl MetadataStore for FailingMetadataStore {
            async fn get_metadata(
                &self,
                _scope: &str,
                _target: &str,
                _key: &str,
            ) -> StorageResult<Option<MetadataEntryRecord>> {
                Ok(None)
            }
            async fn set_metadata(
                &self,
                _scope: &str,
                _target: &str,
                _key: &str,
                _value: &str,
                _value_type: &str,
            ) -> StorageResult<Option<String>> {
                Err(io_err("injected set_metadata failure"))
            }
            async fn cas_metadata(
                &self,
                _scope: &str,
                _target: &str,
                _key: &str,
                _expected: Option<&str>,
                _new_value: Option<(&str, &str)>,
            ) -> StorageResult<MetadataCasOutcome> {
                Err(io_err("injected cas_metadata failure"))
            }
            async fn cas_metadata_typed(
                &self,
                _scope: &str,
                _target: &str,
                _key: &str,
                _expected: Option<(&str, &str)>,
                _new_value: Option<(&str, &str)>,
            ) -> StorageResult<MetadataCasOutcome> {
                Err(io_err("injected cas_metadata_typed failure"))
            }
            async fn unset_metadata(
                &self,
                _scope: &str,
                _target: &str,
                _key: &str,
            ) -> StorageResult<bool> {
                Ok(false)
            }
            async fn list_metadata(
                &self,
                _scope: &str,
                _target: &str,
                _key_prefix: Option<&str>,
            ) -> StorageResult<Vec<MetadataEntryRecord>> {
                Ok(Vec::new())
            }
            async fn list_metadata_scope(
                &self,
                _scope: &str,
            ) -> StorageResult<Vec<MetadataEntryRecord>> {
                Ok(Vec::new())
            }
            async fn delete_metadata_target(
                &self,
                _scope: &str,
                _target: &str,
            ) -> StorageResult<u64> {
                Err(io_err("injected delete_metadata_target failure"))
            }
            async fn rename_metadata_target(
                &self,
                _scope: &str,
                _old_target: &str,
                _new_target: &str,
            ) -> StorageResult<()> {
                Ok(())
            }
            async fn copy_metadata_target(
                &self,
                _scope: &str,
                _from_target: &str,
                _to_target: &str,
            ) -> StorageResult<()> {
                Ok(())
            }
        }

        #[derive(Debug)]
        struct FailingConfigStore {
            fail_list: bool,
        }

        #[async_trait::async_trait]
        impl ConfigStore for FailingConfigStore {
            fn role(&self) -> DatabaseRole {
                DatabaseRole::Repository
            }
            fn backend(&self) -> StorageBackendKind {
                StorageBackendKind::Redb
            }
            async fn get(&self, _key: &str) -> StorageResult<Option<ConfigEntry>> {
                Ok(None)
            }
            async fn get_all(&self, _key: &str) -> StorageResult<Vec<ConfigEntry>> {
                Ok(Vec::new())
            }
            async fn get_by_prefix(&self, _prefix: &str) -> StorageResult<Vec<ConfigEntry>> {
                Ok(Vec::new())
            }
            async fn list_all(&self) -> StorageResult<Vec<ConfigEntry>> {
                if self.fail_list {
                    return Err(io_err("injected list_all failure"));
                }
                Ok(vec![ConfigEntry {
                    key: "branch.old.remote".into(),
                    value: "origin".into(),
                    encrypted: false,
                }])
            }
            async fn set(&self, _key: &str, _value: &str, _encrypted: bool) -> StorageResult<()> {
                Ok(())
            }
            async fn apply_batch(
                &self,
                _ops: &[crate::storage::ConfigBatchOp],
            ) -> StorageResult<Vec<crate::storage::ConfigBatchAppliedOp>> {
                Ok(Vec::new())
            }
            async fn add(&self, _key: &str, _value: &str, _encrypted: bool) -> StorageResult<()> {
                Err(io_err("injected add failure"))
            }
            async fn unset(&self, _key: &str) -> StorageResult<usize> {
                Ok(0)
            }
            async fn unset_all(&self, _key: &str) -> StorageResult<usize> {
                Err(io_err("injected unset_all failure"))
            }
            async fn cas_plaintext_values(
                &self,
                _key: &str,
                _expected: &[String],
                _new_values: &[String],
            ) -> StorageResult<bool> {
                Err(io_err("injected cas_plaintext_values failure"))
            }
            async fn remove_section(&self, _section: &str) -> StorageResult<usize> {
                Ok(0)
            }
            async fn rename_section(
                &self,
                _old_section: &str,
                _new_section: &str,
            ) -> StorageResult<usize> {
                Ok(0)
            }
            async fn list_legacy_entries(&self) -> StorageResult<Vec<LegacyConfigEntry>> {
                Ok(Vec::new())
            }
            async fn insert_legacy_entry(&self, _entry: &LegacyConfigEntry) -> StorageResult<()> {
                Ok(())
            }
            async fn list_schema_receipts(&self) -> StorageResult<Vec<SchemaVersionReceipt>> {
                Ok(Vec::new())
            }
            async fn record_schema_receipt(
                &self,
                _receipt: &SchemaVersionReceipt,
            ) -> StorageResult<()> {
                Ok(())
            }
        }

        let old_meta = vec![crate::internal::metadata::MetadataEntry {
            scope: "branch".into(),
            target: "old".into(),
            key: "protect".into(),
            value: "true".into(),
            value_type: "text".into(),
        }];
        let meta_err = restore_branch_metadata(&FailingMetadataStore, "old", "new", &old_meta, &[])
            .await
            .expect_err("metadata rollback failure must not be swallowed");
        assert!(meta_err.contains("clear metadata 'old'"), "{meta_err}");
        assert!(meta_err.contains("clear metadata 'new'"), "{meta_err}");
        assert!(
            meta_err.contains("restore metadata 'old.protect'"),
            "{meta_err}"
        );

        let cfg_list_err = restore_branch_config(
            &FailingConfigStore { fail_list: true },
            "branch.old.",
            "branch.new.",
            &[("branch.old.remote".into(), "origin".into())],
            &[],
        )
        .await
        .expect_err("config list_all rollback failure must not be swallowed");
        assert!(
            cfg_list_err.contains("list config for rollback"),
            "{cfg_list_err}"
        );
        assert!(
            cfg_list_err.contains("restore config 'branch.old.remote'"),
            "{cfg_list_err}"
        );

        let cfg_write_err = restore_branch_config(
            &FailingConfigStore { fail_list: false },
            "branch.old.",
            "branch.new.",
            &[("branch.old.remote".into(), "origin".into())],
            &[],
        )
        .await
        .expect_err("config unset/add rollback failure must not be swallowed");
        assert!(
            cfg_write_err.contains("clear config 'branch.old.remote'"),
            "{cfg_write_err}"
        );
        assert!(
            cfg_write_err.contains("restore config 'branch.old.remote'"),
            "{cfg_write_err}"
        );

        let wrapped_cfg = attach_rollback_errors(
            BranchError::ConfigWriteFailed {
                key: "branch.new.remote".into(),
                detail: "disk full".into(),
            },
            "new",
            vec![cfg_write_err.clone(), meta_err.clone()],
        );
        assert!(
            matches!(wrapped_cfg, BranchError::ConfigWriteFailed { .. }),
            "ConfigWriteFailed variant must be preserved"
        );
        let msg = wrapped_cfg.to_string();
        assert!(msg.contains("disk full"), "{msg}");
        assert!(msg.contains("; rollback failed: "), "{msg}");
        assert!(msg.contains("clear config 'branch.old.remote'"), "{msg}");
        assert!(msg.contains("restore metadata 'old.protect'"), "{msg}");

        let wrapped_ref = attach_rollback_errors(
            BranchError::RefUpdateFailed {
                branch: "new".into(),
                detail: "atomic rename I/O failure".into(),
            },
            "ignored-branch",
            vec![cfg_write_err.clone(), meta_err.clone()],
        );
        match &wrapped_ref {
            BranchError::RefUpdateFailed { branch, detail } => {
                assert_eq!(branch, "new");
                assert!(detail.contains("atomic rename I/O failure"), "{detail}");
                assert!(detail.contains("; rollback failed: "), "{detail}");
                assert!(
                    detail.contains("clear config 'branch.old.remote'"),
                    "{detail}"
                );
                assert!(
                    detail.contains("restore metadata 'old.protect'"),
                    "{detail}"
                );
            }
            other => panic!("expected RefUpdateFailed, got {other:?}"),
        }

        let wrapped_outcome = attach_rollback_errors(
            BranchError::AlreadyExists("new".into()),
            "new",
            vec![meta_err],
        );
        let outcome_msg = wrapped_outcome.to_string();
        assert!(outcome_msg.contains("already exists"), "{outcome_msg}");
        assert!(outcome_msg.contains("; rollback failed: "), "{outcome_msg}");

        let untouched =
            attach_rollback_errors(BranchError::AlreadyExists("new".into()), "new", Vec::new());
        assert!(matches!(untouched, BranchError::AlreadyExists(_)));
    }

    #[test]
    fn parse_short_ignore_case_repeated_merged_and_forked() {
        let short_i = BranchArgs::try_parse_from(["branch", "-i", "--list", "a*"])
            .expect("parse -i --list a*");
        assert!(short_i.ignore_case);
        assert!(short_i.list);
        assert_eq!(short_i.positional_list_patterns(), vec!["a*"]);
        assert_eq!(branch_mode_structural(&short_i), BranchMode::List);

        let repeated_merged = BranchArgs::try_parse_from([
            "branch",
            "--merged",
            "tipA",
            "--merged",
            "tipB",
            "--no-merged",
            "other1",
            "--no-merged",
            "other2",
        ])
        .expect("parse repeated --merged / --no-merged");
        assert_eq!(
            repeated_merged.merged,
            Some(vec!["tipA".to_string(), "tipB".to_string()])
        );
        assert_eq!(
            repeated_merged.no_merged,
            Some(vec!["other1".to_string(), "other2".to_string()])
        );
        assert_eq!(branch_mode_structural(&repeated_merged), BranchMode::List);

        let bare_merged = BranchArgs::try_parse_from(["branch", "--merged", "--no-merged"])
            .expect("parse bare --merged --no-merged");
        assert_eq!(bare_merged.merged, Some(vec!["HEAD".to_string()]));
        assert_eq!(bare_merged.no_merged, Some(vec!["HEAD".to_string()]));

        let forked = BranchArgs::try_parse_from([
            "branch",
            "--forked",
            "local-base",
            "--forked",
            "other/*",
            "local-*",
            "--no-merged",
            "origin/one",
            "--format=%(refname:short)",
        ])
        .expect("parse repeated --forked with positional and filters");
        assert_eq!(
            forked.forked,
            vec!["local-base".to_string(), "other/*".to_string()]
        );
        assert_eq!(forked.positional_list_patterns(), vec!["local-*"]);
        assert_eq!(forked.no_merged, Some(vec!["origin/one".to_string()]));
        assert_eq!(forked.format.as_deref(), Some("%(refname:short)"));
        assert_eq!(branch_mode_structural(&forked), BranchMode::List);

        let forked_missing = BranchArgs::try_parse_from(["branch", "--forked"]);
        assert!(
            forked_missing.is_err(),
            "--forked requires a branch or pattern argument"
        );
    }

    #[test]
    fn invalid_forked_pattern_error_maps_to_exit_128() {
        let cli_err = CliError::from(BranchError::InvalidForkedPattern("nope".to_string()));
        assert_eq!(cli_err.exit_code(), 128);
        assert_eq!(cli_err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(
            cli_err.message().contains("not a valid branch or pattern"),
            "unexpected message: {}",
            cli_err.message()
        );
    }

    #[test]
    fn parse_repeated_sort_and_no_sort_precedence() {
        let bare = BranchArgs::try_parse_from(["branch"]).expect("parse bare branch");
        assert!(!bare.effective_no_sort());
        assert!(bare.effective_cli_sort_keys().is_empty());
        assert!(!bare.implies_list_mode());

        // Ensure `--no-sort` (Count action in `query` group) does NOT conflict
        // with `action` group when absent.
        let del = BranchArgs::try_parse_from(["branch", "-d", "feat"]).expect("parse -d feat");
        assert_eq!(del.delete_safe.as_deref(), Some("feat"));

        let repeated = BranchArgs::try_parse_from([
            "branch",
            "--sort=-refname",
            "--sort=-committerdate",
            "--format=%(refname:short)",
        ])
        .expect("parse repeated --sort");
        assert!(!repeated.effective_no_sort());
        assert_eq!(
            repeated.effective_cli_sort_keys(),
            vec!["-refname", "-committerdate"]
        );
        assert!(repeated.implies_list_mode());

        let reset_then_sort = BranchArgs::try_parse_from([
            "branch",
            "--sort=-refname",
            "--no-sort",
            "--sort=committerdate",
        ])
        .expect("parse --sort --no-sort --sort");
        assert!(reset_then_sort.effective_no_sort());
        assert_eq!(
            reset_then_sort.effective_cli_sort_keys(),
            vec!["committerdate"]
        );

        let reset_only = BranchArgs::try_parse_from(["branch", "--sort=-refname", "--no-sort"])
            .expect("parse --sort --no-sort");
        assert!(reset_only.effective_no_sort());
        assert!(reset_only.effective_cli_sort_keys().is_empty());

        let no_sort_then_objecttype =
            BranchArgs::try_parse_from(["branch", "--no-sort", "--sort=objecttype"])
                .expect("parse --no-sort --sort=objecttype");
        assert!(no_sort_then_objecttype.effective_no_sort());
        assert_eq!(
            no_sort_then_objecttype.effective_cli_sort_keys(),
            vec!["objecttype"]
        );

        let double_reset = BranchArgs::try_parse_from([
            "branch",
            "--no-sort",
            "--sort=refname",
            "--no-sort",
            "--sort=objecttype",
        ])
        .expect("parse repeated --no-sort with --sort");
        assert!(double_reset.effective_no_sort());
        assert_eq!(double_reset.effective_cli_sort_keys(), vec!["objecttype"]);

        let double_no_sort = BranchArgs::try_parse_from(["branch", "--no-sort", "--no-sort"])
            .expect("parse --no-sort --no-sort");
        assert!(double_no_sort.effective_no_sort());
        assert!(double_no_sort.effective_cli_sort_keys().is_empty());
    }
}
