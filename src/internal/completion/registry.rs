//! Dynamic completion provider registry and command-tree coverage guard (CP-07..CP-19).
//!
//! Binds every eligible `(command_path, arg_id)` in the live compiled `clap::Command`
//! tree to its strictly read-only dynamic completion provider without duplicating CLI
//! parsing or modifying normal runtime command validation.

use std::{collections::HashSet, ffi::OsStr, sync::Arc};

use clap_complete::engine::{ArgValueCompleter, CompletionCandidate, ValueCompleter};

use crate::internal::completion::{
    context::CompletionContext,
    providers::{
        agents::{AgentCompletionMode, complete_agents},
        automation::complete_automation_rules,
        checkpoints::{CheckpointCompletionMode, complete_checkpoints},
        layers::{LayerCompletionMode, complete_layers},
        operations::{OperationCompletionMode, complete_operations},
        refs::{RefCompletionMode, complete_refs},
        remotes::{RemoteCompletionMode, complete_remotes},
        sessions::{SessionCompletionMode, complete_sessions},
        stash::complete_stash,
        workspaces::{WorkspaceCompletionMode, complete_workspaces},
        worktrees::{WorktreeCompletionMode, WorktreeFilter, complete_worktrees},
    },
    static_metadata::{
        SECRET_EXCLUDED_ARG_KEYS, StaticMetadataKey, UnknownRegistrationKey, find_command_by_path,
        mutate_arg_in_place, mutate_command_by_path,
    },
};

/// Dynamic provider dispatch kind attached to one `(command_path, arg_id)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicProvider {
    Refs(RefCompletionMode),
    Remotes(RemoteCompletionMode),
    Worktrees(WorktreeCompletionMode),
    Stash,
    Agents(AgentCompletionMode),
    Sessions(SessionCompletionMode),
    Checkpoints(CheckpointCompletionMode),
    Workspaces(WorkspaceCompletionMode),
    AutomationRule,
    Operations(OperationCompletionMode),
    Layers(LayerCompletionMode),
}

/// One dynamic provider registration bound to a command path and argument ID in the
/// live compiled `clap::Command` tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicRegistryEntry {
    pub command_path: &'static str,
    pub arg_id: &'static str,
    pub provider: DynamicProvider,
    /// Owning card ID in `docs/development/plan/plan-20260923.md`.
    pub owner_card: &'static str,
}

const fn entry(
    command_path: &'static str,
    arg_id: &'static str,
    provider: DynamicProvider,
    owner_card: &'static str,
) -> DynamicRegistryEntry {
    DynamicRegistryEntry {
        command_path,
        arg_id,
        provider,
        owner_card,
    }
}

const fn key(command_path: &'static str, arg_id: &'static str) -> StaticMetadataKey {
    StaticMetadataKey {
        command_path,
        arg_id: Some(arg_id),
    }
}

/// Pure creation-destination or non-local arguments that MUST NEVER receive existing-object
/// dynamic completers (guard invariant across CP-08..CP-19).
pub const DYNAMIC_EXCLUDED_ARG_KEYS: &[StaticMetadataKey] = &[
    // Branch / tag / ref creation destinations
    key("init", "initial_branch"),
    key("switch", "create"),
    key("switch", "force_create"),
    key("switch", "orphan"),
    key("checkout", "new_branch"),
    key("checkout", "force_new_branch"),
    key("checkout", "orphan_branch"),
    key("stash branch", "branch"),
    // Remote creation / unsupported / network-only args
    key("remote add", "name"),
    key("remote rename", "new"),
    key("clone", "origin"),
    key("clone", "remote_repo"),
    key("archive", "remote"),
    // Worktree creation / destination args
    key("worktree add", "name"),
    key("worktree add", "path"),
    #[cfg(not(all(unix, feature = "worktree-fuse")))]
    key("worktree add", "new_branch"),
    #[cfg(all(unix, feature = "worktree-fuse"))]
    key("worktree add", "create_branch"),
    key("worktree move", "path"),
    // Layer creation arg
    key("layer add", "name"),
    // Raw-OID-only args (do not accept refs)
    key("fsck", "object"),
    key("file obliterate", "oid"),
    // External provider session ID (not captured repo session)
    key("agent import", "session"),
    // Config rename destination
    key("config rename-section", "new"),
];

/// Complete table of dynamic completion registrations validated against the live
/// compiled `Cli::command()` tree.
pub fn registered_dynamic_entries() -> &'static [DynamicRegistryEntry] {
    static ENTRIES: &[DynamicRegistryEntry] = &[
        // ====================================================================
        // CP-07 / CP-08: References & revisions across all implemented consumers
        // ====================================================================
        entry(
            "switch",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::SwitchTarget),
            "CP-07",
        ),
        entry(
            "checkout",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::CheckoutTarget),
            "CP-08",
        ),
        entry(
            "branch",
            "new_branch",
            DynamicProvider::Refs(RefCompletionMode::BranchPositional1),
            "CP-08",
        ),
        entry(
            "branch",
            "commit_hash",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch",
            "list_patterns",
            DynamicProvider::Refs(RefCompletionMode::BranchListPatterns),
            "CP-08",
        ),
        entry(
            "branch",
            "delete",
            DynamicProvider::Refs(RefCompletionMode::BranchDelete),
            "CP-08",
        ),
        entry(
            "branch",
            "delete_safe",
            DynamicProvider::Refs(RefCompletionMode::BranchDelete),
            "CP-08",
        ),
        entry(
            "branch",
            "rename",
            DynamicProvider::Refs(RefCompletionMode::BranchRenameOrCopy),
            "CP-08",
        ),
        entry(
            "branch",
            "rename_force",
            DynamicProvider::Refs(RefCompletionMode::BranchRenameOrCopy),
            "CP-08",
        ),
        entry(
            "branch",
            "copy",
            DynamicProvider::Refs(RefCompletionMode::BranchRenameOrCopy),
            "CP-08",
        ),
        entry(
            "branch",
            "copy_force",
            DynamicProvider::Refs(RefCompletionMode::BranchRenameOrCopy),
            "CP-08",
        ),
        entry(
            "branch",
            "set_upstream_to",
            DynamicProvider::Refs(RefCompletionMode::BranchUpstream),
            "CP-08",
        ),
        entry(
            "branch",
            "unset_upstream",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "branch",
            "edit_description",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "branch",
            "forked",
            DynamicProvider::Refs(RefCompletionMode::BranchForked),
            "CP-08",
        ),
        entry(
            "branch",
            "contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch",
            "no_contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch",
            "merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch",
            "no_merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch",
            "points_at",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch reset",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "branch reset",
            "target",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch diff",
            "base",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "branch diff",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "tag",
            "args",
            DynamicProvider::Refs(RefCompletionMode::TagPositionals),
            "CP-08",
        ),
        entry(
            "tag",
            "points_at",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "tag",
            "contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "tag",
            "no_contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "tag",
            "merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "tag",
            "no_merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "merge",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithFetchHead),
            "CP-08",
        ),
        entry(
            "rebase",
            "upstream",
            DynamicProvider::Refs(RefCompletionMode::RebaseUpstream),
            "CP-08",
        ),
        entry(
            "rebase",
            "onto",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "rebase",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::RebaseBranch),
            "CP-08",
        ),
        entry(
            "reset",
            "target",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "cherry-pick",
            "commits",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "revert",
            "commit",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "commit",
            "fixup",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "commit",
            "squash",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "commit",
            "reuse_message",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "commit",
            "reedit_message",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "log",
            "pathspec",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "log",
            "ranges",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "log",
            "decorate_refs",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "log",
            "decorate_refs_exclude",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "log",
            "tags",
            DynamicProvider::Refs(RefCompletionMode::TagsOnly),
            "CP-08",
        ),
        entry(
            "log",
            "notes",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "log",
            "show_notes",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "shortlog",
            "revisions",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "show",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "show",
            "notes",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "show",
            "show_notes",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "show-ref",
            "pattern",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "show-ref",
            "exclude_existing",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "patterns",
            DynamicProvider::Refs(RefCompletionMode::ForEachRefPattern),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "exclude",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "start_after",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "points_at",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "no_contains",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "for-each-ref",
            "no_merged",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "diff",
            "old",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithAutoMerge),
            "CP-08",
        ),
        entry(
            "diff",
            "new",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithAutoMerge),
            "CP-08",
        ),
        entry(
            "diff-tree",
            "tree_a",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "diff-tree",
            "tree_b",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "diff-index",
            "tree",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "blame",
            "positionals",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "blame",
            "ignore_rev",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "describe",
            "commit",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "describe",
            "match_patterns",
            DynamicProvider::Refs(RefCompletionMode::TagsOnly),
            "CP-08",
        ),
        entry(
            "describe",
            "exclude",
            DynamicProvider::Refs(RefCompletionMode::TagsOnly),
            "CP-08",
        ),
        entry(
            "rev-parse",
            "spec",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithAutoMergeOrRange),
            "CP-08",
        ),
        entry(
            "rev-parse",
            "default",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithAutoMerge),
            "CP-08",
        ),
        entry(
            "rev-list",
            "specs",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "rev-list",
            "ancestry_path",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "rev-list",
            "branches",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "rev-list",
            "tags",
            DynamicProvider::Refs(RefCompletionMode::TagsOnly),
            "CP-08",
        ),
        entry(
            "rev-list",
            "remotes",
            DynamicProvider::Refs(RefCompletionMode::RemoteTrackingOnly),
            "CP-08",
        ),
        entry(
            "rev-list",
            "glob",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "rev-list",
            "exclude",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "ls-tree",
            "treeish",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "ls-files",
            "with_tree",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "check-attr",
            "source",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "grep",
            "tree",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "cat-file",
            "objects",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishWithAutoMerge),
            "CP-08",
        ),
        entry(
            "archive",
            "treeish",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "format-patch",
            "revisions",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "format-patch",
            "interdiff",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "format-patch",
            "base",
            DynamicProvider::Refs(RefCompletionMode::FormatPatchBase),
            "CP-08",
        ),
        entry(
            "format-patch",
            "notes",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "merge-base",
            "commits",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "reflog",
            "ref_name",
            DynamicProvider::Refs(RefCompletionMode::ReflogTarget),
            "CP-08",
        ),
        entry(
            "reflog show",
            "ref_name",
            DynamicProvider::Refs(RefCompletionMode::ReflogTarget),
            "CP-08",
        ),
        entry(
            "reflog exists",
            "ref_name",
            DynamicProvider::Refs(RefCompletionMode::ReflogTarget),
            "CP-08",
        ),
        entry(
            "reflog expire",
            "refs",
            DynamicProvider::Refs(RefCompletionMode::ReflogTarget),
            "CP-08",
        ),
        entry(
            "reflog delete",
            "selectors",
            DynamicProvider::Refs(RefCompletionMode::ReflogDeleteSelector),
            "CP-08",
        ),
        entry(
            "update-ref",
            "ref_name",
            DynamicProvider::Refs(RefCompletionMode::FullRefsOnly),
            "CP-08",
        ),
        entry(
            "update-ref",
            "value",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "update-ref",
            "old_value",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "symbolic-ref",
            "name",
            DynamicProvider::Refs(RefCompletionMode::SymbolicRefName),
            "CP-08",
        ),
        entry(
            "symbolic-ref",
            "target",
            DynamicProvider::Refs(RefCompletionMode::SymbolicRefTarget),
            "CP-08",
        ),
        entry(
            "notes",
            "ref_",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "notes add",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes append",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes edit",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes list",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes show",
            "object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes copy",
            "from_object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes copy",
            "to_object",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes remove",
            "objects",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "notes merge",
            "other_ref",
            DynamicProvider::Refs(RefCompletionMode::NotesRef),
            "CP-08",
        ),
        entry(
            "replace",
            "args",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect start",
            "bad",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect start",
            "good",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect start",
            "good_opt",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect bad",
            "rev",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect good",
            "rev",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect skip",
            "rev",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bisect reset",
            "rev",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "restore",
            "source",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "bundle create",
            "revs",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "fast-export",
            "revs",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitishOrRange),
            "CP-08",
        ),
        entry(
            "commit-tree",
            "tree",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "commit-tree",
            "parents",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "read-tree",
            "tree_ish",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "fetch",
            "negotiation_tip",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        // Libra-only revision/metadata/deps/hydrate/review ref consumers
        entry(
            "revision find",
            "ref",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "revision number",
            "commitish",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "revision number",
            "ref",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "revision index",
            "ref",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "metadata get",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "metadata set",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "metadata unset",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "metadata list",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        ),
        entry(
            "metadata get",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "metadata set",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "metadata unset",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "metadata list",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "deps add",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "deps rm",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "deps list",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "deps tree",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "deps why",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "hydrate",
            "revision",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        entry(
            "review",
            "since",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        ),
        // ====================================================================
        // CP-09: Configured remotes & local refspec contexts
        // ====================================================================
        entry(
            "push",
            "repository",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "push",
            "refspecs",
            DynamicProvider::Remotes(RemoteCompletionMode::PushRefspec),
            "CP-09",
        ),
        entry(
            "push",
            "force_with_lease",
            DynamicProvider::Remotes(RemoteCompletionMode::PushForceWithLease),
            "CP-09",
        ),
        entry(
            "fetch",
            "repository",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "fetch",
            "refspecs",
            DynamicProvider::Remotes(RemoteCompletionMode::FetchRefspec),
            "CP-09",
        ),
        entry(
            "fetch",
            "refmap",
            DynamicProvider::Remotes(RemoteCompletionMode::FetchRefmap),
            "CP-09",
        ),
        entry(
            "pull",
            "repository",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "pull",
            "refspec",
            DynamicProvider::Remotes(RemoteCompletionMode::PullRefspec),
            "CP-09",
        ),
        entry(
            "ls-remote",
            "repository",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "ls-remote",
            "patterns",
            DynamicProvider::Remotes(RemoteCompletionMode::LsRemotePattern),
            "CP-09",
        ),
        entry(
            "remote remove",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote rename",
            "old",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote show",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote get-url",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote set-url",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote prune",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote set-branches",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote set-branches",
            "branches",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteBranchForNamedRemote),
            "CP-09",
        ),
        entry(
            "remote set-head",
            "name",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "remote set-head",
            "branch",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteBranchForNamedRemote),
            "CP-09",
        ),
        entry(
            "remote update",
            "groups",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteUpdateTarget),
            "CP-09",
        ),
        entry(
            "open",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "agent push",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "config generate-ssh-key",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        entry(
            "mega2 traces fetch",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        #[cfg(feature = "fastcdc")]
        entry(
            "media probe",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        #[cfg(feature = "fastcdc")]
        entry(
            "media fetch",
            "remote",
            DynamicProvider::Remotes(RemoteCompletionMode::RemoteName),
            "CP-09",
        ),
        // ====================================================================
        // CP-10: Registered worktree selectors & worktree add target refs
        // ====================================================================
        entry(
            "worktree add",
            "target",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-10",
        ),
        #[cfg(all(unix, feature = "worktree-fuse"))]
        entry(
            "worktree add",
            "branch",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-10",
        ),
        #[cfg(all(unix, feature = "worktree-fuse"))]
        entry(
            "worktree add",
            "from",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-10",
        ),
        entry(
            "worktree lock",
            "name",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingName(
                WorktreeFilter::LinkedUnlocked,
            )),
            "CP-10",
        ),
        entry(
            "worktree lock",
            "path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::LinkedUnlocked,
            )),
            "CP-10",
        ),
        entry(
            "worktree unlock",
            "name",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingName(
                WorktreeFilter::LinkedLocked,
            )),
            "CP-10",
        ),
        entry(
            "worktree unlock",
            "path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::LinkedLocked,
            )),
            "CP-10",
        ),
        entry(
            "worktree move",
            "name",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingName(
                WorktreeFilter::LinkedActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree move",
            "from_path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::LinkedActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree remove",
            "name",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingName(
                WorktreeFilter::LinkedActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree remove",
            "path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::LinkedActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree repair",
            "name",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingName(
                WorktreeFilter::AllActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree repair",
            "path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::AllActive,
            )),
            "CP-10",
        ),
        entry(
            "worktree doctor",
            "adopt_info_to",
            DynamicProvider::Worktrees(WorktreeCompletionMode::ExistingPath(
                WorktreeFilter::LinkedActive,
            )),
            "CP-10",
        ),
        #[cfg(unix)]
        entry(
            "worktree umount",
            "path",
            DynamicProvider::Worktrees(WorktreeCompletionMode::FuseMountPath),
            "CP-10",
        ),
        // ====================================================================
        // CP-11: Stash selectors
        // ====================================================================
        entry("stash pop", "stash", DynamicProvider::Stash, "CP-11"),
        entry("stash apply", "stash", DynamicProvider::Stash, "CP-11"),
        entry("stash drop", "stash", DynamicProvider::Stash, "CP-11"),
        entry("stash show", "stash", DynamicProvider::Stash, "CP-11"),
        entry("stash branch", "stash", DynamicProvider::Stash, "CP-11"),
        // ====================================================================
        // CP-12: Contextual agent-name selectors
        // ====================================================================
        entry(
            "agent enable",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::EnableSupported),
            "CP-12",
        ),
        entry(
            "agent add",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::EnableSupported),
            "CP-12",
        ),
        entry(
            "agent disable",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::DisableInstalled),
            "CP-12",
        ),
        entry(
            "agent remove",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::DisableInstalled),
            "CP-12",
        ),
        entry(
            "agent import",
            "agent",
            DynamicProvider::Agents(AgentCompletionMode::Importable),
            "CP-12",
        ),
        entry(
            "agent session list",
            "agent",
            DynamicProvider::Agents(AgentCompletionMode::ObservedSessions),
            "CP-12",
        ),
        entry(
            "agent skill search",
            "provider",
            DynamicProvider::Agents(AgentCompletionMode::SkillSearchProvider),
            "CP-12",
        ),
        entry(
            "agent skill list",
            "provider",
            DynamicProvider::Agents(AgentCompletionMode::SkillSearchProvider),
            "CP-12",
        ),
        entry(
            "agent skill registry",
            "provider",
            DynamicProvider::Agents(AgentCompletionMode::SkillRegistryProvider),
            "CP-12",
        ),
        entry(
            "review",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::LaunchableReview),
            "CP-12",
        ),
        entry(
            "investigate start",
            "agents",
            DynamicProvider::Agents(AgentCompletionMode::LaunchableInvestigate),
            "CP-12",
        ),
        entry(
            "agent rpc trust",
            "slug",
            DynamicProvider::Agents(AgentCompletionMode::RpcTrustSlug),
            "CP-12",
        ),
        entry(
            "agent rpc untrust",
            "slug",
            DynamicProvider::Agents(AgentCompletionMode::RpcTrustSlug),
            "CP-12",
        ),
        entry(
            "agent rpc invoke",
            "slug",
            DynamicProvider::Agents(AgentCompletionMode::RpcInvokeSlug),
            "CP-12",
        ),
        // ====================================================================
        // CP-13: Session selectors
        // ====================================================================
        entry(
            "agent session show",
            "session_id",
            DynamicProvider::Sessions(SessionCompletionMode::AllCaptured),
            "CP-13",
        ),
        entry(
            "agent session stop",
            "session_id",
            DynamicProvider::Sessions(SessionCompletionMode::Stoppable),
            "CP-13",
        ),
        entry(
            "agent session resume",
            "session_id",
            DynamicProvider::Sessions(SessionCompletionMode::Resumable),
            "CP-13",
        ),
        entry(
            "agent session derive-tool-calls",
            "session_id",
            DynamicProvider::Sessions(SessionCompletionMode::DeriveToolCalls),
            "CP-13",
        ),
        entry(
            "agent graph",
            "session",
            DynamicProvider::Sessions(SessionCompletionMode::GraphTarget),
            "CP-13",
        ),
        entry(
            "agent checkpoint list",
            "session",
            DynamicProvider::Sessions(SessionCompletionMode::AllCaptured),
            "CP-13",
        ),
        entry(
            "agent skill search",
            "session",
            DynamicProvider::Sessions(SessionCompletionMode::AllCaptured),
            "CP-13",
        ),
        entry(
            "agent skill list",
            "session",
            DynamicProvider::Sessions(SessionCompletionMode::AllCaptured),
            "CP-13",
        ),
        entry(
            "worktree doctor",
            "adopt_capture_session",
            DynamicProvider::Sessions(SessionCompletionMode::LegacyAdoption),
            "CP-13",
        ),
        // ====================================================================
        // CP-14: Checkpoint selectors
        // ====================================================================
        entry(
            "agent checkpoint show",
            "checkpoint_id",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::AllVisible),
            "CP-14",
        ),
        entry(
            "agent checkpoint export",
            "checkpoint_id",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::AllVisible),
            "CP-14",
        ),
        entry(
            "agent checkpoint rewind",
            "checkpoint_id",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::Rewindable),
            "CP-14",
        ),
        entry(
            "agent doctor",
            "codex_legacy_after",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::AllVisible),
            "CP-14",
        ),
        entry(
            "review",
            "checkpoint",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::AllVisible),
            "CP-14",
        ),
        entry(
            "investigate start",
            "checkpoint",
            DynamicProvider::Checkpoints(CheckpointCompletionMode::AllVisible),
            "CP-14",
        ),
        // ====================================================================
        // CP-15: Workspace selectors
        // ====================================================================
        entry(
            "agent workspace show",
            "workspace_id",
            DynamicProvider::Workspaces(WorkspaceCompletionMode::OrdinaryRepoScoped),
            "CP-15",
        ),
        entry(
            "worktree doctor",
            "workspace_id",
            DynamicProvider::Workspaces(WorkspaceCompletionMode::DoctorDiagnostic),
            "CP-15",
        ),
        // ====================================================================
        // CP-16: Automation rule names
        // ====================================================================
        entry(
            "automation run",
            "rule",
            DynamicProvider::AutomationRule,
            "CP-16",
        ),
        // ====================================================================
        // CP-17: Operation references
        // ====================================================================
        entry(
            "op show",
            "op_ref",
            DynamicProvider::Operations(OperationCompletionMode::Show),
            "CP-17",
        ),
        entry(
            "op restore",
            "op_ref",
            DynamicProvider::Operations(OperationCompletionMode::Restore),
            "CP-17",
        ),
        entry(
            "op undo",
            "op_ref",
            DynamicProvider::Operations(OperationCompletionMode::Undo),
            "CP-17",
        ),
        entry(
            "op redo",
            "op_ref",
            DynamicProvider::Operations(OperationCompletionMode::Redo),
            "CP-17",
        ),
        entry(
            "op revert",
            "op_ref",
            DynamicProvider::Operations(OperationCompletionMode::Revert),
            "CP-17",
        ),
        entry(
            "op revert",
            "parent",
            DynamicProvider::Operations(OperationCompletionMode::RevertParent),
            "CP-17",
        ),
        // ====================================================================
        // CP-18: Existing layer names
        // ====================================================================
        entry(
            "layer enable",
            "name",
            DynamicProvider::Layers(LayerCompletionMode::Enable),
            "CP-18",
        ),
        entry(
            "layer disable",
            "name",
            DynamicProvider::Layers(LayerCompletionMode::Disable),
            "CP-18",
        ),
        entry(
            "layer remove",
            "name",
            DynamicProvider::Layers(LayerCompletionMode::Remove),
            "CP-18",
        ),
        entry(
            "layer unapply",
            "layer",
            DynamicProvider::Layers(LayerCompletionMode::Unapply),
            "CP-18",
        ),
    ];
    ENTRIES
}

struct ContextualCompleter {
    provider: DynamicProvider,
    ctx: Arc<CompletionContext>,
}

impl ValueCompleter for ContextualCompleter {
    fn complete(&self, current: &OsStr) -> Vec<CompletionCandidate> {
        self.complete_at(0, current)
    }

    fn complete_at(&self, arg_index: usize, current: &OsStr) -> Vec<CompletionCandidate> {
        match self.provider {
            DynamicProvider::Refs(mode) => complete_refs(&self.ctx, mode, arg_index, current),
            DynamicProvider::Remotes(mode) => complete_remotes(&self.ctx, mode, current),
            DynamicProvider::Worktrees(mode) => complete_worktrees(&self.ctx, mode, current),
            DynamicProvider::Stash => complete_stash(&self.ctx, current),
            DynamicProvider::Agents(mode) => complete_agents(&self.ctx, mode, current),
            DynamicProvider::Sessions(mode) => complete_sessions(&self.ctx, mode, current),
            DynamicProvider::Checkpoints(mode) => complete_checkpoints(&self.ctx, mode, current),
            DynamicProvider::Workspaces(mode) => complete_workspaces(&self.ctx, mode, current),
            DynamicProvider::AutomationRule => complete_automation_rules(&self.ctx, current),
            DynamicProvider::Operations(mode) => complete_operations(&self.ctx, mode, current),
            DynamicProvider::Layers(mode) => complete_layers(&self.ctx, mode, current),
        }
    }
}

/// Validate every dynamic registration against the live compiled `clap::Command` tree.
///
/// Fails closed if any entry names an unknown command path, unknown argument ID,
/// non-value flag, duplicate key, secret argument, or creation-only argument.
pub fn validate_dynamic_registrations(
    root: &clap::Command,
    entries: &[DynamicRegistryEntry],
) -> Result<(), Vec<UnknownRegistrationKey>> {
    let mut errors = Vec::new();
    let mut seen = HashSet::new();

    for entry in entries {
        let pair = (entry.command_path, entry.arg_id);
        if !seen.insert(pair) {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: "duplicate dynamic completion registration".to_string(),
            });
            continue;
        }

        let Some(cmd) = find_command_by_path(root, entry.command_path) else {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: format!("unknown command path '{}'", entry.command_path),
            });
            continue;
        };

        let Some(arg) = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == entry.arg_id)
        else {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: format!(
                    "unknown argument id '{}' on command '{}'",
                    entry.arg_id, entry.command_path
                ),
            });
            continue;
        };

        if !arg.get_action().takes_values() {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: "boolean/non-value flag must not attach dynamic completer".to_string(),
            });
        }

        let meta_key = StaticMetadataKey {
            command_path: entry.command_path,
            arg_id: Some(entry.arg_id),
        };
        if SECRET_EXCLUDED_ARG_KEYS.contains(&meta_key) {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: "secret argument must not attach dynamic completer".to_string(),
            });
        }
        if DYNAMIC_EXCLUDED_ARG_KEYS.contains(&meta_key) {
            errors.push(UnknownRegistrationKey {
                command_path: entry.command_path.to_string(),
                arg_id: Some(entry.arg_id.to_string()),
                reason: "creation-only or excluded argument must not attach dynamic completer"
                    .to_string(),
            });
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Validate and attach every registered dynamic [`ArgValueCompleter`] to `cmd` using
/// shared request context `ctx`, leaving the original `Cli::command()` untouched.
pub fn apply_dynamic_completers(
    mut cmd: clap::Command,
    ctx: Arc<CompletionContext>,
) -> Result<clap::Command, Vec<UnknownRegistrationKey>> {
    let entries = registered_dynamic_entries();
    validate_dynamic_registrations(&cmd, entries)?;

    for reg in entries {
        let segments: Vec<&str> = reg.command_path.split_whitespace().collect();
        let completer = ArgValueCompleter::new(ContextualCompleter {
            provider: reg.provider,
            ctx: Arc::clone(&ctx),
        });
        cmd = mutate_command_by_path(cmd, &segments, |sub| {
            mutate_arg_in_place(sub, reg.arg_id, |arg| arg.add(completer.clone()))
        });
    }

    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_dynamic_registrations_matches_live_cli_tree() {
        let root = crate::cli::build_cli_command();
        validate_dynamic_registrations(&root, registered_dynamic_entries())
            .expect("every registered dynamic (command_path, arg_id) must exist in live CLI tree");
    }

    #[test]
    fn validate_dynamic_registrations_rejects_stale_secret_and_creation_keys() {
        let root = crate::cli::build_cli_command();

        let unknown_cmd = [entry(
            "agent session delete",
            "session_id",
            DynamicProvider::Sessions(SessionCompletionMode::AllCaptured),
            "CP-13",
        )];
        assert!(validate_dynamic_registrations(&root, &unknown_cmd).is_err());

        let unknown_arg = [entry(
            "switch",
            "nonexistent_arg",
            DynamicProvider::Refs(RefCompletionMode::SwitchTarget),
            "CP-07",
        )];
        assert!(validate_dynamic_registrations(&root, &unknown_arg).is_err());

        let secret = [entry(
            "mega2 browser",
            "token",
            DynamicProvider::Refs(RefCompletionMode::AnyCommitish),
            "CP-08",
        )];
        assert!(validate_dynamic_registrations(&root, &secret).is_err());

        let creation = [entry(
            "switch",
            "create",
            DynamicProvider::Refs(RefCompletionMode::LocalBranchesOnly),
            "CP-08",
        )];
        assert!(validate_dynamic_registrations(&root, &creation).is_err());

        let layer_create = [entry(
            "layer add",
            "name",
            DynamicProvider::Layers(LayerCompletionMode::Enable),
            "CP-18",
        )];
        assert!(validate_dynamic_registrations(&root, &layer_create).is_err());
    }

    #[test]
    fn apply_dynamic_completers_preserves_clap_invariants() {
        let ctx = Arc::new(CompletionContext::empty());
        let prepared = apply_dynamic_completers(crate::cli::build_cli_command(), ctx)
            .expect("apply dynamic completers");
        prepared.clone().debug_assert();

        // Excluded keys must exist in the compiled CLI and carry zero dynamic completers.
        for excluded in DYNAMIC_EXCLUDED_ARG_KEYS {
            let arg_id = excluded.arg_id.expect("excluded key has arg_id");
            let sub = find_command_by_path(&prepared, excluded.command_path).unwrap_or_else(|| {
                panic!(
                    "excluded command `{}` must exist in live CLI",
                    excluded.command_path
                )
            });
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .unwrap_or_else(|| {
                    panic!(
                        "excluded arg `{arg_id}` must exist on `{}`",
                        excluded.command_path
                    )
                });
            assert!(
                arg.get::<ArgValueCompleter>().is_none(),
                "excluded arg `{arg_id}` on `{}` must not attach ArgValueCompleter",
                excluded.command_path
            );
        }
    }
}
