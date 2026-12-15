//! Read-only Git reference and revision completion provider (CP-07 / CP-08).
//!
//! Strictly read-only across both SQLite (`reference`, `symbolic_reference`, `notes`,
//! `reflog`) and Redb (`RedbGitStore`). Never runs migrations, takes write locks,
//! invokes hooks, or accesses network endpoints.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

use crate::internal::{
    branch::is_ai_managed_branch,
    completion::context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, escape_sql_like, finalize_candidates, maybe_apply_test_delay,
        sqlite_has_table,
    },
    db::schema::DatabaseRole,
};
#[cfg(feature = "storage-redb")]
use crate::storage::RedbCompletionRefsQuery;

/// Reference classes and context rules accepted by a specific CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefCompletionMode {
    /// Local branches only (`refs/heads/*`, short names).
    LocalBranchesOnly,
    /// `switch <branch>` context-sensitive target (`-t`, `-d`, `-c`/`-C`, `--orphan`, default DWIM).
    SwitchTarget,
    /// `branch -d` / `branch -D` (local branches, or remote-tracking branches when `-r` is set).
    BranchDelete,
    /// `branch -u` / `--set-upstream-to` (remote-tracking branches + local branches, no tags).
    BranchUpstream,
    /// `branch` positional #1 (`new_branch`): creation destination by default; existing branch
    /// only when `-u` or list/filter flags are active.
    BranchPositional1,
    /// `branch -m/-M/-c/-C` (`arg_index == 0`: existing local branch; `arg_index >= 1`: empty creation name).
    BranchRenameOrCopy,
    /// `branch --forked` (local branches, remote-tracking branches, `HEAD`, `@`).
    BranchForked,
    /// `branch` list patterns (`list_patterns`), filtered by `-r` / `-a`.
    BranchListPatterns,
    /// Tags only (short tag names under `refs/tags/`).
    TagsOnly,
    /// `tag` positional `args`: creation mode (`arg_index == 0` empty, `arg_index >= 1` commit-ish);
    /// delete/verify/list mode -> existing tags only.
    TagPositionals,
    /// Remote-tracking branches only (`<remote>/<branch>`).
    RemoteTrackingOnly,
    /// Any commit-ish / tree-ish / object ref (local branches, tags, remote-tracking, `HEAD`, `@`).
    AnyCommitish,
    /// Any commit-ish plus range/exclusion syntax (`A..B`, `A...B`, `^A`).
    AnyCommitishOrRange,
    /// Any commit-ish plus `FETCH_HEAD` when present (`merge`).
    AnyCommitishWithFetchHead,
    /// Any commit-ish plus `AUTO_MERGE` and `MERGE_AUTOSTASH` when present (`diff`, `cat-file`, `rev-parse`).
    AnyCommitishWithAutoMerge,
    /// Any commit-ish plus `AUTO_MERGE`, `MERGE_AUTOSTASH`, and range syntax (`rev-parse`, `diff`).
    AnyCommitishWithAutoMergeOrRange,
    /// `checkout <branch>` (any commit-ish + `-`).
    CheckoutTarget,
    /// `rebase` positional #1 (`upstream`: local branch if `--root`, else any commit-ish).
    RebaseUpstream,
    /// `rebase` positional #2 (`branch`: local branches + unique DWIM remote short names).
    RebaseBranch,
    /// `format-patch --base` (`"auto"` + any commit-ish).
    FormatPatchBase,
    /// Full canonical refnames (`HEAD`, `refs/heads/...`, `refs/tags/...`, `refs/remotes/...`).
    FullRefsOnly,
    /// `for-each-ref` patterns (full refnames, narrowed by `--heads` / `--tags` / `--remotes`).
    ForEachRefPattern,
    /// `symbolic-ref <name>` (`HEAD`, `refs/remotes/<r>/HEAD`, existing symbolic refs).
    SymbolicRefName,
    /// `symbolic-ref <name> <target>` (full refnames scoped to positional #0).
    SymbolicRefTarget,
    /// `reflog` / `reflog show/exists/expire` (`HEAD`, local branches, remote-tracking, full `refs/...`; no short tags).
    ReflogTarget,
    /// `reflog delete` selectors (`<ref>@{<n>}`).
    ReflogDeleteSelector,
    /// Notes references (`refs/notes/<name>` and short `<name>`).
    NotesRef,
}

/// Collected local repository references (read-only snapshot bounded for completion).
#[derive(Debug, Default)]
pub(crate) struct RepoRefsSnapshot {
    pub local_branches: Vec<String>,
    pub tags: Vec<String>,
    /// Pairs of `(remote, short_branch)` representing `refs/remotes/<remote>/<short_branch>`.
    pub remote_branches: Vec<(String, String)>,
    /// Remotes that have a `refs/remotes/<remote>/HEAD` row.
    pub remote_heads: Vec<String>,
    /// Custom full `refs/...` stored in `reference` (e.g. `refs/replace/...`, `refs/libra/...`).
    pub custom_refs: Vec<String>,
    /// Existing symbolic ref names from `symbolic_reference`.
    pub symbolic_refs: Vec<String>,
    /// Whether `HEAD` exists for the active worktree scope.
    pub has_head: bool,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for reference-valued args.
pub fn complete_refs(
    ctx: &CompletionContext,
    mode: RefCompletionMode,
    arg_index: usize,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };

    match mode {
        RefCompletionMode::NotesRef => complete_notes_refs(ctx, &repo, prefix),
        RefCompletionMode::ReflogDeleteSelector => complete_reflog_delete(ctx, &repo, prefix),
        RefCompletionMode::BranchPositional1 => complete_branch_pos1(ctx, &repo, prefix),
        RefCompletionMode::BranchRenameOrCopy => {
            let sub = ctx.subcommand();
            let prior_rename_vals = ["rename", "rename_force", "copy", "copy_force"]
                .iter()
                .map(|id| sub.option_values.get(*id).map_or(0, Vec::len))
                .sum::<usize>();
            if arg_index > 0 || prior_rename_vals > 0 {
                // Position 1 (`<new>`) is always a creation destination.
                return Vec::new();
            }
            complete_local_branches_fast(ctx, &repo, prefix, false)
        }
        RefCompletionMode::TagPositionals => {
            complete_tag_positionals(ctx, &repo, arg_index, prefix)
        }
        RefCompletionMode::SwitchTarget => complete_switch_target(ctx, &repo, prefix),
        RefCompletionMode::LocalBranchesOnly => {
            complete_local_branches_fast(ctx, &repo, prefix, false)
        }
        RefCompletionMode::BranchDelete => {
            if ctx.subcommand().has_arg("remotes") {
                complete_remote_tracking_fast(ctx, &repo, prefix)
            } else {
                complete_local_branches_fast(ctx, &repo, prefix, false)
            }
        }
        RefCompletionMode::BranchUpstream => complete_branch_upstream(ctx, &repo, prefix),
        RefCompletionMode::BranchForked => complete_branch_forked(ctx, &repo, prefix),
        RefCompletionMode::BranchListPatterns => complete_branch_list_patterns(ctx, &repo, prefix),
        RefCompletionMode::TagsOnly => complete_tags_fast(ctx, &repo, prefix),
        RefCompletionMode::RemoteTrackingOnly => complete_remote_tracking_fast(ctx, &repo, prefix),
        RefCompletionMode::RebaseUpstream => {
            if ctx.subcommand().has_arg("root") {
                complete_local_branches_fast(ctx, &repo, prefix, true)
            } else {
                complete_commitish(ctx, &repo, prefix, CommitishFlags::BASIC)
            }
        }
        RefCompletionMode::RebaseBranch => complete_switch_default(ctx, &repo, prefix, false),
        RefCompletionMode::AnyCommitish => {
            complete_commitish(ctx, &repo, prefix, CommitishFlags::BASIC)
        }
        RefCompletionMode::AnyCommitishOrRange => {
            complete_commitish_with_range(ctx, &repo, prefix, CommitishFlags::BASIC)
        }
        RefCompletionMode::AnyCommitishWithFetchHead => {
            complete_commitish(ctx, &repo, prefix, CommitishFlags::WITH_FETCH_HEAD)
        }
        RefCompletionMode::AnyCommitishWithAutoMerge => {
            complete_commitish(ctx, &repo, prefix, CommitishFlags::WITH_AUTO_MERGE)
        }
        RefCompletionMode::AnyCommitishWithAutoMergeOrRange => {
            complete_commitish_with_range(ctx, &repo, prefix, CommitishFlags::WITH_AUTO_MERGE)
        }
        RefCompletionMode::CheckoutTarget => {
            complete_commitish(ctx, &repo, prefix, CommitishFlags::WITH_DASH)
        }
        RefCompletionMode::FormatPatchBase => {
            let mut cands = complete_commitish(ctx, &repo, prefix, CommitishFlags::BASIC);
            if "auto".starts_with(prefix) {
                cands.push(candidate_with_help("auto", Some("automatic base commit")));
            }
            finalize_candidates(cands, prefix, false)
        }
        RefCompletionMode::FullRefsOnly => {
            complete_full_refs(ctx, &repo, prefix, FullRefScope::All)
        }
        RefCompletionMode::ForEachRefPattern => {
            let sub = ctx.subcommand();
            let heads = sub.has_arg("heads");
            let tags = sub.has_arg("tags");
            let remotes = sub.has_arg("remotes");
            let scope = if heads || tags || remotes {
                FullRefScope::Filtered {
                    heads,
                    tags,
                    remotes,
                }
            } else {
                FullRefScope::All
            };
            complete_full_refs(ctx, &repo, prefix, scope)
        }
        RefCompletionMode::SymbolicRefName => complete_symbolic_ref_name(ctx, &repo, prefix),
        RefCompletionMode::SymbolicRefTarget => complete_symbolic_ref_target(ctx, &repo, prefix),
        RefCompletionMode::ReflogTarget => complete_reflog_target(ctx, &repo, prefix),
    }
}

#[derive(Debug, Clone, Copy)]
struct CommitishFlags {
    fetch_head: bool,
    auto_merge: bool,
    prev_dash: bool,
}

impl CommitishFlags {
    const BASIC: Self = Self {
        fetch_head: false,
        auto_merge: false,
        prev_dash: false,
    };
    const WITH_FETCH_HEAD: Self = Self {
        fetch_head: true,
        auto_merge: false,
        prev_dash: false,
    };
    const WITH_AUTO_MERGE: Self = Self {
        fetch_head: false,
        auto_merge: true,
        prev_dash: false,
    };
    const WITH_DASH: Self = Self {
        fetch_head: false,
        auto_merge: false,
        prev_dash: true,
    };
}

#[derive(Debug, Clone, Copy)]
enum FullRefScope {
    All,
    Filtered {
        heads: bool,
        tags: bool,
        remotes: bool,
    },
}

fn complete_switch_target(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let sub = ctx.subcommand();
    if sub.has_arg("orphan") {
        // `switch --orphan <new>` rejects a positional start-point.
        return Vec::new();
    }
    if sub.has_arg("track") {
        return complete_remote_tracking_fast(ctx, repo, prefix);
    }
    if sub.has_arg("create") || sub.has_arg("force_create") {
        // Positional after `-c <new>` / `-C <new>` is the `<start-point>` commit-ish.
        return complete_commitish(ctx, repo, prefix, CommitishFlags::BASIC);
    }
    if sub.has_arg("detach") {
        return complete_commitish(ctx, repo, prefix, CommitishFlags::WITH_DASH);
    }
    complete_switch_default(ctx, repo, prefix, true)
}

fn complete_switch_default(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    include_dash: bool,
) -> Vec<CompletionCandidate> {
    let allow_guess = !ctx.subcommand().has_arg("no_guess");
    // Fast bounded path when only local branches are needed (or when 10k+ branches exist).
    let Some(mut candidates) = query_local_branches_candidates(ctx, repo, prefix, true) else {
        return Vec::new();
    };

    if allow_guess
        && !prefix.starts_with("refs/")
        && !ctx.is_expired()
        && let Some(dwim) = query_unique_dwim_remote_branches(ctx, repo, prefix)
    {
        let existing_locals: HashSet<String> = candidates
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect();
        for (short, remote) in dwim {
            if !existing_locals.contains(&short) && !is_ai_managed_branch(&short) {
                candidates.push(candidate_with_help(
                    short,
                    Some(&format!("remote branch on {remote}")),
                ));
            }
        }
    }

    if include_dash && "-".starts_with(prefix) && !prefix.is_empty() {
        candidates.push(candidate_with_help("-", Some("previous checkout target")));
    }

    finalize_candidates(candidates, prefix, false)
}

fn complete_branch_pos1(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let sub = ctx.subcommand();
    if sub.has_arg("set_upstream_to") {
        // `branch -u <upstream> <existing-local-branch>`
        return complete_local_branches_fast(ctx, repo, prefix, false);
    }
    let is_list_mode = sub.has_arg("list")
        || sub.has_arg("all")
        || sub.has_arg("remotes")
        || sub.has_arg("contains")
        || sub.has_arg("no_contains")
        || sub.has_arg("merged")
        || sub.has_arg("no_merged")
        || sub.has_arg("points_at")
        || sub.has_arg("forked");
    if is_list_mode {
        return complete_branch_list_patterns(ctx, repo, prefix);
    }
    // Default `branch <new_branch> [<start_point>]`: positional #1 is a creation destination.
    Vec::new()
}

fn complete_branch_list_patterns(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let sub = ctx.subcommand();
    if sub.has_arg("remotes") && !sub.has_arg("all") {
        return complete_remote_tracking_fast(ctx, repo, prefix);
    }
    let mut cands = query_local_branches_candidates(ctx, repo, prefix, false).unwrap_or_default();
    if sub.has_arg("all") {
        cands.extend(query_remote_tracking_candidates(ctx, repo, prefix).unwrap_or_default());
    }
    finalize_candidates(cands, prefix, false)
}

fn complete_branch_upstream(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(snap) = load_refs_snapshot(ctx, repo, Some(prefix)) else {
        return Vec::new();
    };
    let local_set: HashSet<&str> = snap.local_branches.iter().map(String::as_str).collect();
    let remote_qualified_set: HashSet<String> = snap
        .remote_branches
        .iter()
        .map(|(r, b)| format!("{r}/{b}"))
        .collect();

    let mut out = Vec::new();
    let want_full = prefix.starts_with("refs/");
    for (remote, branch) in &snap.remote_branches {
        let qual = format!("{remote}/{branch}");
        let full = format!("refs/remotes/{remote}/{branch}");
        if want_full {
            if full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("remote-tracking branch")));
            }
        } else if local_set.contains(qual.as_str()) {
            if qual.starts_with(prefix) || full.starts_with(prefix) {
                out.push(candidate_with_help(
                    full,
                    Some("remote-tracking branch (disambiguated)"),
                ));
            }
        } else if qual.starts_with(prefix) {
            out.push(candidate_with_help(qual, Some("remote-tracking branch")));
        }
    }
    for branch in &snap.local_branches {
        let full = format!("refs/heads/{branch}");
        if want_full {
            if full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("local branch")));
            }
        } else if remote_qualified_set.contains(branch.as_str()) {
            if branch.starts_with(prefix) || full.starts_with(prefix) {
                out.push(candidate_with_help(
                    full,
                    Some("local branch (disambiguated)"),
                ));
            }
        } else if branch.starts_with(prefix) {
            out.push(candidate_with_help(branch.clone(), Some("local branch")));
        }
    }
    for remote in &snap.remote_heads {
        if !want_full && remote.starts_with(prefix) {
            out.push(candidate_with_help(
                remote.clone(),
                Some("remote default branch"),
            ));
        }
    }
    dedup_sort_cap(out, false)
}

fn complete_branch_forked(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let mut cands = complete_branch_upstream(ctx, repo, prefix);
    if "HEAD".starts_with(prefix) {
        cands.push(candidate_with_help("HEAD", Some("current HEAD")));
    }
    if "@".starts_with(prefix) && !prefix.is_empty() {
        cands.push(candidate_with_help("@", Some("alias for HEAD")));
    }
    dedup_sort_cap(cands, false)
}

fn complete_tag_positionals(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    arg_index: usize,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let sub = ctx.subcommand();
    let is_existing_tag_mode = sub.has_arg("delete")
        || sub.has_arg("verify")
        || sub.has_arg("list")
        || sub.has_arg("points_at")
        || sub.has_arg("contains")
        || sub.has_arg("no_contains")
        || sub.has_arg("merged")
        || sub.has_arg("no_merged");
    if is_existing_tag_mode {
        return complete_tags_fast(ctx, repo, prefix);
    }
    // Creation mode: `libra tag <new_tag_name> [<commit>]`
    // (`clap_complete` resets `arg_index` to 0 per `Append` occurrence, so also
    // check prior positional arguments parsed before the cursor).
    let effective_pos = arg_index.max(sub.positionals_before_cursor.len());
    if effective_pos == 0 {
        return Vec::new();
    }
    complete_commitish(ctx, repo, prefix, CommitishFlags::BASIC)
}

fn complete_local_branches_fast(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    exclude_ai: bool,
) -> Vec<CompletionCandidate> {
    let Some(cands) = query_local_branches_candidates(ctx, repo, prefix, exclude_ai) else {
        return Vec::new();
    };
    finalize_candidates(cands, prefix, false)
}

fn complete_tags_fast(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(cands) = query_tags_candidates(ctx, repo, prefix) else {
        return Vec::new();
    };
    finalize_candidates(cands, prefix, false)
}

fn complete_remote_tracking_fast(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(cands) = query_remote_tracking_candidates(ctx, repo, prefix) else {
        return Vec::new();
    };
    finalize_candidates(cands, prefix, false)
}

fn complete_commitish_with_range(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    flags: CommitishFlags,
) -> Vec<CompletionCandidate> {
    if let Some((lhs, rhs)) = prefix.rsplit_once("...") {
        let sep_prefix = format!("{lhs}...");
        return complete_commitish(ctx, repo, rhs, flags)
            .into_iter()
            .map(|c| c.add_prefix(sep_prefix.as_str()))
            .collect();
    }
    if let Some((lhs, rhs)) = prefix.rsplit_once("..") {
        let sep_prefix = format!("{lhs}..");
        return complete_commitish(ctx, repo, rhs, flags)
            .into_iter()
            .map(|c| c.add_prefix(sep_prefix.as_str()))
            .collect();
    }
    if let Some(rest) = prefix.strip_prefix('^') {
        return complete_commitish(ctx, repo, rest, flags)
            .into_iter()
            .map(|c| c.add_prefix("^"))
            .collect();
    }
    complete_commitish(ctx, repo, prefix, flags)
}

fn complete_commitish(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    flags: CommitishFlags,
) -> Vec<CompletionCandidate> {
    let Some(snap) = load_refs_snapshot(ctx, repo, Some(prefix)) else {
        return Vec::new();
    };

    let local_set: HashSet<&str> = snap.local_branches.iter().map(String::as_str).collect();
    let tag_set: HashSet<&str> = snap.tags.iter().map(String::as_str).collect();
    let remote_qual_set: HashSet<String> = snap
        .remote_branches
        .iter()
        .map(|(r, b)| format!("{r}/{b}"))
        .collect();

    let want_full = prefix.starts_with("refs/");
    let want_heads_short = prefix.starts_with("heads/");
    let want_tags_short = prefix.starts_with("tags/");
    let want_remotes_short = prefix.starts_with("remotes/");

    let mut out = Vec::new();

    // Local branches
    for name in &snap.local_branches {
        let full = format!("refs/heads/{name}");
        let ambiguous = tag_set.contains(name.as_str()) || remote_qual_set.contains(name.as_str());
        if want_full {
            if full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("branch")));
            }
        } else if want_heads_short {
            let short_ns = format!("heads/{name}");
            if short_ns.starts_with(prefix) {
                out.push(candidate_with_help(short_ns, Some("branch")));
            }
        } else if ambiguous {
            if name.starts_with(prefix) || full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("branch (disambiguated)")));
            }
        } else if name.starts_with(prefix) {
            out.push(candidate_with_help(name.clone(), Some("branch")));
        }
    }

    // Tags
    for tag in &snap.tags {
        let full = format!("refs/tags/{tag}");
        let ambiguous = local_set.contains(tag.as_str()) || remote_qual_set.contains(tag.as_str());
        if want_full {
            if full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("tag")));
            }
        } else if want_tags_short {
            let short_ns = format!("tags/{tag}");
            if short_ns.starts_with(prefix) {
                out.push(candidate_with_help(short_ns, Some("tag")));
            }
        } else if ambiguous {
            if tag.starts_with(prefix) || full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("tag (disambiguated)")));
            }
        } else if tag.starts_with(prefix) {
            out.push(candidate_with_help(tag.clone(), Some("tag")));
        }
    }

    // Remote-tracking branches
    for (remote, branch) in &snap.remote_branches {
        let qual = format!("{remote}/{branch}");
        let full = format!("refs/remotes/{remote}/{branch}");
        let ambiguous = local_set.contains(qual.as_str()) || tag_set.contains(qual.as_str());
        if want_full {
            if full.starts_with(prefix) {
                out.push(candidate_with_help(full, Some("remote branch")));
            }
        } else if want_remotes_short {
            let short_ns = format!("remotes/{remote}/{branch}");
            if short_ns.starts_with(prefix) {
                out.push(candidate_with_help(short_ns, Some("remote branch")));
            }
        } else if ambiguous {
            if qual.starts_with(prefix) || full.starts_with(prefix) {
                out.push(candidate_with_help(
                    full,
                    Some("remote branch (disambiguated)"),
                ));
            }
        } else if qual.starts_with(prefix) {
            out.push(candidate_with_help(qual, Some("remote branch")));
        }
    }

    // Special refs accepted by the consuming handler
    if !want_full && !want_heads_short && !want_tags_short && !want_remotes_short {
        if snap.has_head && "HEAD".starts_with(prefix) {
            out.push(candidate_with_help("HEAD", Some("current HEAD")));
        }
        if snap.has_head && "@".starts_with(prefix) && !prefix.is_empty() {
            out.push(candidate_with_help("@", Some("alias for HEAD")));
        }
        if flags.fetch_head
            && repo.worktree_gitdir.join("FETCH_HEAD").is_file()
            && "FETCH_HEAD".starts_with(prefix)
        {
            out.push(candidate_with_help("FETCH_HEAD", Some("last fetched ref")));
        }
        if flags.auto_merge {
            if repo.worktree_gitdir.join("merge-state.json").is_file()
                && "AUTO_MERGE".starts_with(prefix)
            {
                out.push(candidate_with_help(
                    "AUTO_MERGE",
                    Some("in-progress merge tree"),
                ));
            }
            if repo.worktree_gitdir.join("merge-autostash.json").is_file()
                && "MERGE_AUTOSTASH".starts_with(prefix)
            {
                out.push(candidate_with_help(
                    "MERGE_AUTOSTASH",
                    Some("merge autostash commit"),
                ));
            }
        }
        if flags.prev_dash && "-".starts_with(prefix) && !prefix.is_empty() {
            out.push(candidate_with_help("-", Some("previous checkout target")));
        }
    }

    dedup_sort_cap(out, false)
}

fn complete_full_refs(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    scope: FullRefScope,
) -> Vec<CompletionCandidate> {
    let hint = if prefix.starts_with("refs/heads/")
        || prefix.starts_with("refs/tags/")
        || prefix.starts_with("refs/remotes/")
    {
        Some(prefix)
    } else {
        None
    };
    let Some(snap) = load_refs_snapshot(ctx, repo, hint) else {
        return Vec::new();
    };
    let (include_heads, include_tags, include_remotes, include_head_and_custom) = match scope {
        FullRefScope::All => (true, true, true, true),
        FullRefScope::Filtered {
            heads,
            tags,
            remotes,
        } => (heads, tags, remotes, false),
    };

    let mut out = Vec::new();
    if include_head_and_custom && snap.has_head {
        out.push(candidate_with_help("HEAD", Some("current HEAD")));
    }
    if include_heads {
        for b in &snap.local_branches {
            out.push(candidate_with_help(
                format!("refs/heads/{b}"),
                Some("branch"),
            ));
        }
    }
    if include_tags {
        for t in &snap.tags {
            out.push(candidate_with_help(format!("refs/tags/{t}"), Some("tag")));
        }
    }
    if include_remotes {
        for (r, b) in &snap.remote_branches {
            out.push(candidate_with_help(
                format!("refs/remotes/{r}/{b}"),
                Some("remote branch"),
            ));
        }
        for r in &snap.remote_heads {
            out.push(candidate_with_help(
                format!("refs/remotes/{r}/HEAD"),
                Some("remote HEAD"),
            ));
        }
    }
    if include_head_and_custom {
        for custom in &snap.custom_refs {
            out.push(candidate_with_help(custom.clone(), Some("ref")));
        }
    }

    finalize_candidates(out, prefix, false)
}

fn complete_symbolic_ref_name(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(snap) = load_refs_snapshot(ctx, repo, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if snap.has_head {
        out.push(candidate_with_help("HEAD", Some("symbolic HEAD")));
    }
    for r in &snap.remote_heads {
        out.push(candidate_with_help(
            format!("refs/remotes/{r}/HEAD"),
            Some("remote symbolic HEAD"),
        ));
    }
    for sym in &snap.symbolic_refs {
        out.push(candidate_with_help(sym.clone(), Some("symbolic ref")));
    }
    finalize_candidates(out, prefix, false)
}

fn complete_symbolic_ref_target(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let target_name = ctx.subcommand().positional(0).unwrap_or("");
    let Some(snap) = load_refs_snapshot(ctx, repo, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if target_name == "HEAD" {
        for b in &snap.local_branches {
            out.push(candidate_with_help(
                format!("refs/heads/{b}"),
                Some("branch"),
            ));
        }
    } else if let Some(rest) = target_name.strip_prefix("refs/remotes/")
        && let Some(remote_name) = rest.strip_suffix("/HEAD")
    {
        for (r, b) in &snap.remote_branches {
            if r == remote_name {
                out.push(candidate_with_help(
                    format!("refs/remotes/{r}/{b}"),
                    Some("remote branch"),
                ));
            }
        }
    } else {
        for b in &snap.local_branches {
            out.push(candidate_with_help(
                format!("refs/heads/{b}"),
                Some("branch"),
            ));
        }
        for (r, b) in &snap.remote_branches {
            out.push(candidate_with_help(
                format!("refs/remotes/{r}/{b}"),
                Some("remote branch"),
            ));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_reflog_target(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(snap) = load_refs_snapshot(ctx, repo, Some(prefix)) else {
        return Vec::new();
    };
    let want_full = prefix.starts_with("refs/");
    let mut out = Vec::new();
    if snap.has_head && !want_full {
        out.push(candidate_with_help("HEAD", Some("HEAD reflog")));
    }
    for b in &snap.local_branches {
        let val = if want_full {
            format!("refs/heads/{b}")
        } else {
            b.clone()
        };
        out.push(candidate_with_help(val, Some("branch reflog")));
    }
    for (r, b) in &snap.remote_branches {
        let val = if want_full {
            format!("refs/remotes/{r}/{b}")
        } else {
            format!("{r}/{b}")
        };
        out.push(candidate_with_help(val, Some("remote branch reflog")));
    }
    if want_full {
        for custom in &snap.custom_refs {
            out.push(candidate_with_help(custom.clone(), Some("reflog")));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_reflog_delete(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    // If the user has already typed `<ref>@{...`, enumerate reflog entry indices for that ref.
    let (target_ref_display, query_ref_name) = if let Some((lhs, _)) = prefix.split_once("@{") {
        let display = if lhs.is_empty() { "HEAD" } else { lhs };
        let canonical = normalize_reflog_query_name(display);
        (display.to_string(), canonical)
    } else {
        // Default to HEAD@{n} plus matching ref names with `@{0}` hints.
        ("HEAD".to_string(), "HEAD".to_string())
    };

    let worktree_id = repo.worktree_id.clone();
    let entries: Vec<(usize, String)> = ctx
        .block_on_bounded(async move {
            match &repo.backend {
                RepoStorageBackend::Sqlite { db_path } => {
                    let conn = ctx
                        .open_sqlite_readonly_checked(db_path, DatabaseRole::Repository)
                        .await?;
                    if !sqlite_has_table(&conn, "reflog").await {
                        let _ = conn.close().await;
                        return Some(Vec::new());
                    }
                    let rows = if query_ref_name == "HEAD" {
                        if let Some(wt) = worktree_id.as_deref() {
                            conn.query_all_raw(Statement::from_sql_and_values(
                                conn.get_database_backend(),
                                "SELECT action, message FROM reflog WHERE ref_name = ? AND worktree_id = ? ORDER BY timestamp DESC, id DESC LIMIT ?",
                                [query_ref_name.clone().into(), wt.into(), (MAX_CANDIDATES as i64).into()],
                            ))
                            .await
                            .ok()?
                        } else {
                            conn.query_all_raw(Statement::from_sql_and_values(
                                conn.get_database_backend(),
                                "SELECT action, message FROM reflog WHERE ref_name = ? AND worktree_id IS NULL ORDER BY timestamp DESC, id DESC LIMIT ?",
                                [query_ref_name.clone().into(), (MAX_CANDIDATES as i64).into()],
                            ))
                            .await
                            .ok()?
                        }
                    } else {
                        conn.query_all_raw(Statement::from_sql_and_values(
                            conn.get_database_backend(),
                            "SELECT action, message FROM reflog WHERE ref_name = ? AND worktree_id IS NULL ORDER BY timestamp DESC, id DESC LIMIT ?",
                            [query_ref_name.clone().into(), (MAX_CANDIDATES as i64).into()],
                        ))
                        .await
                        .ok()?
                    };
                    let mut out = Vec::with_capacity(rows.len());
                    for (idx, row) in rows.into_iter().enumerate() {
                        let action: String = row.try_get_by_index(0).unwrap_or_default();
                        out.push((idx, action));
                    }
                    let _ = conn.close().await;
                    Some(out)
                }
                #[cfg(feature = "storage-redb")]
                RepoStorageBackend::Redb { .. } => {
                    let store = ctx.open_redb_git_store(repo)?;
                    let wt_filter = if query_ref_name == "HEAD" {
                        worktree_id.as_deref()
                    } else {
                        None
                    };
                    let rows = store
                        .list_reflog(&query_ref_name, wt_filter, Some(MAX_CANDIDATES))
                        .await
                        .ok()?;
                    let mut out = Vec::with_capacity(rows.len().min(MAX_CANDIDATES));
                    for (idx, entry) in rows.into_iter().take(MAX_CANDIDATES).enumerate() {
                        out.push((idx, entry.action));
                    }
                    Some(out)
                }
            }
        })
        .flatten()
        .unwrap_or_default();

    let cands: Vec<CompletionCandidate> = entries
        .into_iter()
        .map(|(idx, action)| {
            let selector = format!("{target_ref_display}@{{{idx}}}");
            let help = if action.is_empty() {
                None
            } else {
                Some(action)
            };
            candidate_with_help(selector, help.as_deref())
        })
        .collect();

    finalize_candidates(cands, prefix, true)
}

fn normalize_reflog_query_name(name: &str) -> String {
    if name == "HEAD" || name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

fn complete_notes_refs(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let want_full = prefix.starts_with("refs/");
    let prefix_owned = prefix.to_string();
    let refs: Vec<String> = match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                if !sqlite_has_table(&conn, "notes").await {
                    let _ = conn.close().await;
                    return Some(Vec::new());
                }
                let limit = (MAX_CANDIDATES as i64).into();
                let rows = if want_full {
                    let like_pat = format!("{}%", escape_sql_like(&prefix_owned));
                    let char_len = prefix_owned.chars().count() as i64;
                    conn.query_all_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        "SELECT DISTINCT notes_ref FROM notes \
                         WHERE notes_ref LIKE ? ESCAPE '\\' AND substr(notes_ref, 1, ?) = ? \
                         ORDER BY notes_ref ASC LIMIT ?",
                        [like_pat.into(), char_len.into(), prefix_owned.into(), limit],
                    ))
                    .await
                    .ok()?
                } else if prefix_owned.is_empty() {
                    conn.query_all_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        "SELECT DISTINCT CASE WHEN substr(notes_ref, 1, 11) = 'refs/notes/' \
                                              THEN substr(notes_ref, 12) \
                                              ELSE notes_ref END AS short_ref \
                         FROM notes \
                         ORDER BY short_ref ASC LIMIT ?",
                        [limit],
                    ))
                    .await
                    .ok()?
                } else {
                    let full_pfx = format!("refs/notes/{prefix_owned}");
                    let like_full = format!("{}%", escape_sql_like(&full_pfx));
                    let like_short = format!("{}%", escape_sql_like(&prefix_owned));
                    let full_len = full_pfx.chars().count() as i64;
                    let short_len = prefix_owned.chars().count() as i64;
                    conn.query_all_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        "SELECT DISTINCT CASE WHEN substr(notes_ref, 1, 11) = 'refs/notes/' \
                                              THEN substr(notes_ref, 12) \
                                              ELSE notes_ref END AS short_ref \
                         FROM notes \
                         WHERE (notes_ref LIKE ? ESCAPE '\\' AND substr(notes_ref, 1, ?) = ?) \
                            OR (substr(notes_ref, 1, 11) <> 'refs/notes/' AND notes_ref LIKE ? ESCAPE '\\' AND substr(notes_ref, 1, ?) = ?) \
                         ORDER BY short_ref ASC LIMIT ?",
                        [
                            like_full.into(),
                            full_len.into(),
                            full_pfx.into(),
                            like_short.into(),
                            short_len.into(),
                            prefix_owned.into(),
                            limit,
                        ],
                    ))
                    .await
                    .ok()?
                };
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    if let Ok(r) = row.try_get_by_index::<String>(0) {
                        out.push(r);
                    }
                }
                let _ = conn.close().await;
                Some(out)
            })
            .flatten()
            .unwrap_or_default()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let Some(store) = ctx.open_redb_git_store_concrete(repo) else {
                return Vec::new();
            };
            let deadline = ctx.effective_provider_deadline();
            store
                .list_distinct_notes_refs_bounded_sync(&prefix_owned, MAX_CANDIDATES, deadline)
                .ok()
                .flatten()
                .unwrap_or_default()
        }
    };

    let mut cands = Vec::with_capacity(refs.len());
    for cand in refs {
        cands.push(candidate_with_help(cand, Some("notes ref")));
    }
    finalize_candidates(cands, prefix, false)
}

/// Fast bounded local-branch query used by `switch` and local-branch-only consumers.
///
/// On SQLite, pushes literal-prefix filtering (`LIKE ? ESCAPE '\'` + exact `substr` check)
/// and `LIMIT 508` directly into SQL; on Redb, performs a bounded B-tree range scan with
/// cooperative deadline checks so repositories with 10,000+ branches complete well inside
/// the 100 ms provider budget without materializing the full ref table.
fn query_local_branches_candidates(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    exclude_ai: bool,
) -> Option<Vec<CompletionCandidate>> {
    let want_full = prefix.starts_with("refs/heads/");
    let branch_prefix = prefix.strip_prefix("refs/heads/").unwrap_or(prefix);
    let branch_prefix_owned = branch_prefix.to_string();

    let names: Vec<String> = match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let names = query_sqlite_local_branches(&conn, &branch_prefix_owned).await?;
                let _ = conn.close().await;
                Some(names)
            })
            .flatten()?
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_git_store_concrete(repo)?;
            let deadline = ctx.effective_provider_deadline();
            store
                .list_local_branches_prefix_bounded_sync(
                    &branch_prefix_owned,
                    MAX_CANDIDATES + 8,
                    deadline,
                )
                .ok()??
        }
    };

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if exclude_ai && is_ai_managed_branch(&name) {
            continue;
        }
        let val = if want_full {
            format!("refs/heads/{name}")
        } else {
            name
        };
        out.push(candidate_with_help(val, Some("branch")));
    }
    Some(out)
}

async fn query_sqlite_local_branches(
    conn: &DatabaseConnection,
    branch_prefix: &str,
) -> Option<Vec<String>> {
    if !sqlite_has_table(conn, "reference").await {
        return Some(Vec::new());
    }
    let limit = (MAX_CANDIDATES + 8) as i64;
    let rows = if branch_prefix.is_empty() {
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT name FROM reference \
             WHERE kind = 'Branch' AND remote IS NULL AND worktree_id IS NULL \
               AND name IS NOT NULL AND substr(name, 1, 5) <> 'refs/' \
             ORDER BY name ASC LIMIT ?",
            [limit.into()],
        ))
        .await
        .ok()?
    } else {
        let like_pat = format!("{}%", escape_sql_like(branch_prefix));
        let char_len = branch_prefix.chars().count() as i64;
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT name FROM reference \
             WHERE kind = 'Branch' AND remote IS NULL AND worktree_id IS NULL \
               AND name IS NOT NULL AND substr(name, 1, 5) <> 'refs/' \
               AND name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ? \
             ORDER BY name ASC LIMIT ?",
            [
                like_pat.into(),
                char_len.into(),
                branch_prefix.into(),
                limit.into(),
            ],
        ))
        .await
        .ok()?
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Ok(name) = row.try_get_by_index::<String>(0) {
            out.push(name);
        }
    }
    Some(out)
}

fn query_tags_candidates(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Option<Vec<CompletionCandidate>> {
    let want_full = prefix.starts_with("refs/tags/");
    let tag_prefix = prefix
        .strip_prefix("refs/tags/")
        .unwrap_or(prefix)
        .to_string();

    let tags: Vec<String> = match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let tags = query_sqlite_tags(&conn, &tag_prefix).await?;
                let _ = conn.close().await;
                Some(tags)
            })
            .flatten()?
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_git_store_concrete(repo)?;
            let deadline = ctx.effective_provider_deadline();
            store
                .list_tags_prefix_bounded_sync(&tag_prefix, MAX_CANDIDATES + 8, deadline)
                .ok()??
        }
    };

    Some(
        tags.into_iter()
            .map(|t| {
                let val = if want_full {
                    format!("refs/tags/{t}")
                } else {
                    t
                };
                candidate_with_help(val, Some("tag"))
            })
            .collect(),
    )
}

async fn query_sqlite_tags(conn: &DatabaseConnection, tag_prefix: &str) -> Option<Vec<String>> {
    if !sqlite_has_table(conn, "reference").await {
        return Some(Vec::new());
    }
    let limit = (MAX_CANDIDATES + 8) as i64;
    let rows = if tag_prefix.is_empty() {
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT DISTINCT CASE WHEN substr(name, 1, 10) = 'refs/tags/' THEN substr(name, 11) ELSE name END AS short_name \
             FROM reference \
             WHERE kind = 'Tag' AND remote IS NULL AND worktree_id IS NULL \
               AND name IS NOT NULL \
             ORDER BY short_name ASC LIMIT ?",
            [limit.into()],
        ))
        .await
        .ok()?
    } else {
        let full_prefix = format!("refs/tags/{tag_prefix}");
        let like_full = format!("{}%", escape_sql_like(&full_prefix));
        let like_short = format!("{}%", escape_sql_like(tag_prefix));
        let full_len = full_prefix.chars().count() as i64;
        let short_len = tag_prefix.chars().count() as i64;
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT DISTINCT CASE WHEN substr(name, 1, 10) = 'refs/tags/' THEN substr(name, 11) ELSE name END AS short_name \
             FROM reference \
             WHERE kind = 'Tag' AND remote IS NULL AND worktree_id IS NULL \
               AND name IS NOT NULL \
               AND ((name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ?) \
                 OR (substr(name, 1, 10) <> 'refs/tags/' AND name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ?)) \
             ORDER BY short_name ASC LIMIT ?",
            [
                like_full.into(),
                full_len.into(),
                full_prefix.into(),
                like_short.into(),
                short_len.into(),
                tag_prefix.into(),
                limit.into(),
            ],
        ))
        .await
        .ok()?
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Ok(short) = row.try_get_by_index::<String>(0) {
            out.push(short);
        }
    }
    Some(out)
}

fn query_remote_tracking_candidates(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Option<Vec<CompletionCandidate>> {
    let want_full = prefix.starts_with("refs/remotes/");
    let inner_prefix = prefix
        .strip_prefix("refs/remotes/")
        .unwrap_or(prefix)
        .to_string();

    let pairs: Vec<(String, String)> = match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let pairs = query_sqlite_remote_branches(&conn, &inner_prefix).await?;
                let _ = conn.close().await;
                Some(pairs)
            })
            .flatten()?
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_git_store_concrete(repo)?;
            let deadline = ctx.effective_provider_deadline();
            store
                .list_remote_branches_qualified_bounded_sync(
                    &inner_prefix,
                    MAX_CANDIDATES + 8,
                    deadline,
                )
                .ok()??
        }
    };

    Some(
        pairs
            .into_iter()
            .map(|(remote, short)| {
                let val = if want_full {
                    format!("refs/remotes/{remote}/{short}")
                } else {
                    format!("{remote}/{short}")
                };
                candidate_with_help(val, Some("remote branch"))
            })
            .collect(),
    )
}

async fn query_sqlite_remote_branches(
    conn: &DatabaseConnection,
    qual_prefix: &str,
) -> Option<Vec<(String, String)>> {
    if !sqlite_has_table(conn, "reference").await {
        return Some(Vec::new());
    }
    let limit = (MAX_CANDIDATES + 8) as i64;
    let rows = if qual_prefix.is_empty() {
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT remote, name FROM reference \
             WHERE kind = 'Branch' AND remote IS NOT NULL AND worktree_id IS NULL \
               AND name IS NOT NULL \
             ORDER BY remote ASC, name ASC LIMIT ?",
            [limit.into()],
        ))
        .await
        .ok()?
    } else if let Some((rem, branch_pfx)) = qual_prefix.split_once('/') {
        let like_short = format!("{}%", escape_sql_like(branch_pfx));
        let full_pfx = format!("refs/remotes/{rem}/{branch_pfx}");
        let like_full = format!("{}%", escape_sql_like(&full_pfx));
        let short_len = branch_pfx.chars().count() as i64;
        let full_len = full_pfx.chars().count() as i64;
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT remote, name FROM reference \
             WHERE kind = 'Branch' AND remote = ? AND worktree_id IS NULL \
               AND name IS NOT NULL \
               AND ((name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ?) \
                 OR (name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ?)) \
             ORDER BY name ASC LIMIT ?",
            [
                rem.into(),
                like_short.into(),
                short_len.into(),
                branch_pfx.into(),
                like_full.into(),
                full_len.into(),
                full_pfx.into(),
                limit.into(),
            ],
        ))
        .await
        .ok()?
    } else {
        let like_rem = format!("{}%", escape_sql_like(qual_prefix));
        let rem_len = qual_prefix.chars().count() as i64;
        conn.query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT remote, name FROM reference \
             WHERE kind = 'Branch' AND remote IS NOT NULL AND worktree_id IS NULL \
               AND name IS NOT NULL \
               AND remote LIKE ? ESCAPE '\\' AND substr(remote, 1, ?) = ? \
             ORDER BY remote ASC, name ASC LIMIT ?",
            [
                like_rem.into(),
                rem_len.into(),
                qual_prefix.into(),
                limit.into(),
            ],
        ))
        .await
        .ok()?
    };

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let (Ok(remote), Ok(raw_name)) = (
            row.try_get_by_index::<String>(0),
            row.try_get_by_index::<String>(1),
        ) {
            let short = normalize_remote_branch_short(&remote, &raw_name);
            out.push((remote, short));
        }
    }
    Some(out)
}

fn query_unique_dwim_remote_branches(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Option<Vec<(String, String)>> {
    let prefix_owned = prefix.to_string();
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let pairs: Vec<(String, String)> = ctx
                .block_on_bounded(async move {
                    let conn = ctx
                        .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                        .await?;
                    if !sqlite_has_table(&conn, "reference").await {
                        let _ = conn.close().await;
                        return Some(Vec::new());
                    }
                    let limit = ((MAX_CANDIDATES * 2) + 16) as i64;
                    let rows = if prefix_owned.is_empty() {
                        conn.query_all_raw(Statement::from_sql_and_values(
                            conn.get_database_backend(),
                            "SELECT remote, name FROM reference \
                             WHERE kind = 'Branch' AND remote IS NOT NULL AND worktree_id IS NULL \
                               AND name IS NOT NULL \
                             ORDER BY name ASC, remote ASC LIMIT ?",
                            [limit.into()],
                        ))
                        .await
                        .ok()?
                    } else {
                        let like_short = format!("{}%", escape_sql_like(&prefix_owned));
                        let len = prefix_owned.chars().count() as i64;
                        conn.query_all_raw(Statement::from_sql_and_values(
                            conn.get_database_backend(),
                            "SELECT remote, name FROM reference \
                             WHERE kind = 'Branch' AND remote IS NOT NULL AND worktree_id IS NULL \
                               AND name IS NOT NULL \
                               AND name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ? \
                             ORDER BY name ASC, remote ASC LIMIT ?",
                            [
                                like_short.into(),
                                len.into(),
                                prefix_owned.clone().into(),
                                limit.into(),
                            ],
                        ))
                        .await
                        .ok()?
                    };
                    let mut out = Vec::with_capacity(rows.len());
                    for row in rows {
                        if let (Ok(remote), Ok(raw_name)) = (
                            row.try_get_by_index::<String>(0),
                            row.try_get_by_index::<String>(1),
                        ) {
                            let short = normalize_remote_branch_short(&remote, &raw_name);
                            out.push((remote, short));
                        }
                    }
                    let _ = conn.close().await;
                    Some(out)
                })
                .flatten()?;

            let mut counts: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (remote, short) in pairs {
                counts.entry(short).or_default().push(remote);
            }
            let mut unique = Vec::new();
            for (short, remotes) in counts {
                if remotes.len() == 1
                    && let Some(remote) = remotes.into_iter().next()
                {
                    unique.push((short, remote));
                }
            }
            Some(unique)
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_git_store_concrete(repo)?;
            let deadline = ctx.effective_provider_deadline();
            store
                .list_unique_dwim_remote_branches_bounded_sync(
                    &prefix_owned,
                    MAX_CANDIDATES,
                    deadline,
                )
                .ok()?
        }
    }
}

fn split_snapshot_prefix_hint(
    prefix_hint: Option<&str>,
) -> (Option<&str>, Option<&str>, Option<&str>) {
    match prefix_hint {
        Some(p) if p.starts_with("refs/heads/") => (
            Some(p.strip_prefix("refs/heads/").unwrap_or("")),
            None,
            None,
        ),
        Some(p) if p.starts_with("refs/tags/") => {
            (None, Some(p.strip_prefix("refs/tags/").unwrap_or("")), None)
        }
        Some(p) if p.starts_with("refs/remotes/") => (
            None,
            None,
            Some(p.strip_prefix("refs/remotes/").unwrap_or("")),
        ),
        Some(p) if p.starts_with("heads/") => {
            (Some(p.strip_prefix("heads/").unwrap_or("")), None, None)
        }
        Some(p) if p.starts_with("tags/") => {
            (None, Some(p.strip_prefix("tags/").unwrap_or("")), None)
        }
        Some(p) if p.starts_with("remotes/") => {
            (None, None, Some(p.strip_prefix("remotes/").unwrap_or("")))
        }
        Some(p) if !p.is_empty() && !p.starts_with("refs/") => (Some(p), Some(p), Some(p)),
        _ => (Some(""), Some(""), Some("")),
    }
}

/// Load a bounded snapshot of local branches, tags, remote-tracking refs, remote HEADs,
/// custom refs, and symbolic refs (strictly read-only across SQLite and Redb).
///
/// When `prefix_hint` is `Some(p)` and non-empty, both SQLite (SQL prefix predicates) and
/// Redb (bounded B-tree range scans with cooperative deadline checks) push prefix matching
/// down to storage so 10,000+ ref repositories stay fast and match refs beyond the first 500
/// unfiltered rows.
pub(crate) fn load_refs_snapshot(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix_hint: Option<&str>,
) -> Option<RepoRefsSnapshot> {
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let hint = prefix_hint.map(str::to_string);
            let worktree_id = repo.worktree_id.clone();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let snap =
                    load_sqlite_refs_snapshot(&conn, worktree_id.as_deref(), hint.as_deref())
                        .await?;
                let _ = conn.close().await;
                Some(snap)
            })
            .flatten()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_git_store_concrete(repo)?;
            let deadline = ctx.effective_provider_deadline();
            let (branch_prefix, tag_prefix, remote_prefix) =
                split_snapshot_prefix_hint(prefix_hint);
            let custom_prefix = prefix_hint.filter(|p| p.starts_with("refs/"));
            let symbolic_prefix = prefix_hint.filter(|p| !p.is_empty());
            let query = RedbCompletionRefsQuery {
                worktree_id: repo.worktree_id.as_deref(),
                branch_prefix,
                tag_prefix,
                remote_prefix,
                custom_prefix,
                symbolic_prefix,
                ref_limit: MAX_CANDIDATES + 8,
                aux_limit: MAX_CANDIDATES,
            };
            let raw = store
                .load_completion_refs_snapshot_bounded_sync(&query, deadline)
                .ok()??;
            Some(RepoRefsSnapshot {
                local_branches: raw.local_branches,
                tags: raw.tags,
                remote_branches: raw.remote_branches,
                remote_heads: raw.remote_heads,
                custom_refs: raw.custom_refs,
                symbolic_refs: raw.symbolic_refs,
                has_head: raw.has_head,
            })
        }
    }
}

async fn load_sqlite_refs_snapshot(
    conn: &DatabaseConnection,
    worktree_id: Option<&str>,
    prefix_hint: Option<&str>,
) -> Option<RepoRefsSnapshot> {
    if !sqlite_has_table(conn, "reference").await {
        return Some(RepoRefsSnapshot::default());
    }
    let mut snap = RepoRefsSnapshot::default();

    // Check HEAD existence for active worktree scope.
    let head_row = if let Some(wt) = worktree_id {
        conn.query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 FROM reference WHERE kind = 'Head' AND remote IS NULL AND worktree_id = ? LIMIT 1",
            [wt.into()],
        ))
        .await
        .ok()
        .flatten()
    } else {
        conn.query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 FROM reference WHERE kind = 'Head' AND remote IS NULL AND worktree_id IS NULL LIMIT 1",
            [],
        ))
        .await
        .ok()
        .flatten()
    };
    snap.has_head = head_row.is_some();

    let (branch_pfx, tag_pfx, remote_pfx) = split_snapshot_prefix_hint(prefix_hint);

    if let Some(pfx) = branch_pfx {
        snap.local_branches = query_sqlite_local_branches(conn, pfx).await?;
    }
    if let Some(pfx) = tag_pfx {
        snap.tags = query_sqlite_tags(conn, pfx).await?;
    }
    if let Some(pfx) = remote_pfx {
        snap.remote_branches = query_sqlite_remote_branches(conn, pfx).await?;
    }

    // Remote HEADs
    if let Ok(rows) = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT remote FROM reference WHERE kind = 'Head' AND remote IS NOT NULL AND worktree_id IS NULL ORDER BY remote ASC LIMIT ?",
            [(MAX_CANDIDATES as i64).into()],
        ))
        .await
    {
        for row in rows {
            if let Ok(r) = row.try_get_by_index::<String>(0) {
                snap.remote_heads.push(r);
            }
        }
    }

    // Custom full `refs/...`
    if let Ok(rows) = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT name FROM reference WHERE kind = 'Branch' AND remote IS NULL AND worktree_id IS NULL AND substr(name, 1, 5) = 'refs/' ORDER BY name ASC LIMIT ?",
            [(MAX_CANDIDATES as i64).into()],
        ))
        .await
    {
        for row in rows {
            if let Ok(name) = row.try_get_by_index::<String>(0) {
                snap.custom_refs.push(name);
            }
        }
    }

    // Symbolic references (optional newer table)
    if sqlite_has_table(conn, "symbolic_reference").await {
        let sym_rows = if let Some(wt) = worktree_id {
            conn.query_all_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "SELECT DISTINCT name FROM symbolic_reference WHERE worktree_id IS NULL OR worktree_id = ? ORDER BY name ASC LIMIT ?",
                [wt.into(), (MAX_CANDIDATES as i64).into()],
            ))
            .await
        } else {
            conn.query_all_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "SELECT DISTINCT name FROM symbolic_reference WHERE worktree_id IS NULL ORDER BY name ASC LIMIT ?",
                [(MAX_CANDIDATES as i64).into()],
            ))
            .await
        };
        if let Ok(rows) = sym_rows {
            for row in rows {
                if let Ok(name) = row.try_get_by_index::<String>(0) {
                    snap.symbolic_refs.push(name);
                }
            }
        }
    }

    Some(snap)
}

/// Normalize a stored remote-tracking branch name (canonical short name or legacy
/// `refs/remotes/<remote>/<short>`) into its short branch component.
pub(crate) fn normalize_remote_branch_short(remote: &str, raw_name: &str) -> String {
    let legacy_prefix = format!("refs/remotes/{remote}/");
    raw_name
        .strip_prefix(&legacy_prefix)
        .unwrap_or(raw_name)
        .to_string()
}

/// Load cached remote-tracking branch short names for a specific `remote` (used by `remotes.rs`
/// for local-only refspec suggestions without contacting any network endpoint).
pub(crate) fn load_remote_tracking_branches_for_remote(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    remote: &str,
    prefix: &str,
) -> Vec<String> {
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let remote_owned = remote.to_string();
            let prefix_owned = prefix.to_string();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let qual_pfx = format!("{remote_owned}/{prefix_owned}");
                let pairs = query_sqlite_remote_branches(&conn, &qual_pfx).await?;
                let _ = conn.close().await;
                let set: BTreeSet<String> = pairs.into_iter().map(|(_, b)| b).collect();
                Some(set.into_iter().collect())
            })
            .flatten()
            .unwrap_or_default()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let Some(store) = ctx.open_redb_git_store_concrete(repo) else {
                return Vec::new();
            };
            let deadline = ctx.effective_provider_deadline();
            store
                .list_remote_branches_for_remote_bounded_sync(
                    remote,
                    prefix,
                    MAX_CANDIDATES + 8,
                    deadline,
                )
                .ok()
                .flatten()
                .unwrap_or_default()
        }
    }
}

/// Load local branch and tag short names for local push refspec sources (no network contact).
pub(crate) fn load_local_branches_and_tags(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> (Vec<String>, Vec<String>) {
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let prefix_owned = prefix.to_string();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let branches = query_sqlite_local_branches(&conn, &prefix_owned)
                    .await
                    .unwrap_or_default();
                let tags = query_sqlite_tags(&conn, &prefix_owned)
                    .await
                    .unwrap_or_default();
                let _ = conn.close().await;
                Some((branches, tags))
            })
            .flatten()
            .unwrap_or_default()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let Some(store) = ctx.open_redb_git_store_concrete(repo) else {
                return (Vec::new(), Vec::new());
            };
            let deadline = ctx.effective_provider_deadline();
            store
                .list_local_branches_and_tags_bounded_sync(prefix, MAX_CANDIDATES + 8, deadline)
                .ok()
                .flatten()
                .unwrap_or_default()
        }
    }
}

fn dedup_sort_cap(
    mut cands: Vec<CompletionCandidate>,
    preserve_order: bool,
) -> Vec<CompletionCandidate> {
    if !preserve_order {
        cands.sort_by(|a, b| a.get_value().cmp(b.get_value()));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(cands.len().min(MAX_CANDIDATES));
    for cand in cands {
        if seen.insert(cand.get_value().to_os_string()) {
            out.push(cand);
            if out.len() >= MAX_CANDIDATES {
                break;
            }
        }
    }
    out
}
