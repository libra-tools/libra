//! Show branches and their commits in a visual ancestor matrix.

use std::{
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    io::IsTerminal,
};

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use serde::Serialize;

use crate::{
    command::{load_object, rev_list_input::wildmatch, show_ref::list_raw_tag_refs_for_show_ref},
    internal::{
        branch::{Branch, BranchStoreError},
        config::{LocalIdentityTarget, read_cascaded_config_value_strict},
        db::get_db_conn_instance,
        head::Head,
        log::date_parser::parse_date,
        merge_base::{MergeBaseError, octopus_merge_bases, reduce_heads},
        object_format::parse_repo_oid,
        reflog::Reflog,
        shallow::ShallowSet,
    },
    storage::{StorageBackendKind, runtime},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        git_color::{GitColorWhen, parse_git_color_when},
        output::{ColorChoice, OutputConfig, emit_json_data, explicit_color_active},
        pager::Pager,
        text::{relative_date, short_display_hash},
        util,
    },
};

/// Git's hard limit on simultaneous branch columns (`show-branch.c` `MAX_REVS`).
const MAX_SHOW_BRANCH_REVS: usize = 29;
/// Safety cap on explored commits per `show-branch` invocation.
const MAX_EXPLORED_COMMITS: usize = 50_000;
/// Extra common-ancestor lookahead depth after all active frontier paths reach
/// the common intersection, ensuring parent timestamps never leave marks stale.
const COMMON_LOOKAHEAD_MARGIN: usize = 64;
/// ANSI color sequence table cycling identically to Git `show-branch.c`.
const BRANCH_COLORS: [&str; 12] = [
    "\x1b[31m",
    "\x1b[32m",
    "\x1b[33m",
    "\x1b[34m",
    "\x1b[35m",
    "\x1b[36m",
    "\x1b[1;31m",
    "\x1b[1;32m",
    "\x1b[1;33m",
    "\x1b[1;34m",
    "\x1b[1;35m",
    "\x1b[1;36m",
];
const ANSI_RESET: &str = "\x1b[m";

/// `--help` examples shown in `libra show-branch --help` output.
pub const SHOW_BRANCH_EXAMPLES: &str = "\
EXAMPLES:
    libra show-branch                          Show all local branches and their commits
    libra show-branch -a                       Include both local and remote-tracking branches
    libra show-branch --list                   Show only branch summary lines without commits
    libra show-branch --more=3 main topic      Show 3 extra commits past the common ancestor
    libra show-branch --topics main t1 t2      Hide commits reachable only from main
    libra show-branch --merge-base main topic  Print common merge base commit ID(s)
    libra show-branch -g5 main                 Show the 5 most recent reflog entries for main";

/// Show branches and their commits.
#[derive(Parser, Debug, Default, Clone)]
#[command(after_help = SHOW_BRANCH_EXAMPLES)]
pub struct ShowBranchArgs {
    /// Show both remote-tracking branches and local branches.
    #[clap(short = 'a', long = "all", overrides_with = "remotes")]
    pub all: bool,

    /// Show only remote-tracking branches.
    #[clap(short = 'r', long = "remotes", overrides_with = "all")]
    pub remotes: bool,

    /// Display only the branch summary legend without commits (equivalent to --more=-1).
    #[clap(long = "list")]
    pub list: bool,

    /// Show commits in topological order (default: no parents shown before children).
    #[clap(long = "topo-order", overrides_with = "date_order")]
    pub topo_order: bool,

    /// Sort commits by committer timestamp while respecting topological constraints.
    #[clap(long = "date-order", overrides_with = "topo_order")]
    pub date_order: bool,

    /// Show merge commits even when reachable from only one branch tip.
    #[clap(long = "sparse")]
    pub sparse: bool,

    /// Show N additional commits past the common ancestor (bare --more implies 1).
    #[clap(
        long = "more",
        value_name = "N",
        num_args = 0..=1,
        default_missing_value = "1",
        require_equals = true,
        allow_hyphen_values = true,
        overrides_with = "no_more"
    )]
    pub more: Option<String>,

    /// Reset --more back to 0 additional commits past the common ancestor.
    #[clap(long = "no-more", overrides_with = "more")]
    pub no_more: bool,

    /// Omit commit naming prefixes (such as [main^]) on commit lines.
    #[clap(long = "no-name", overrides_with = "name")]
    pub no_name: bool,

    /// Show commit naming prefixes on commit lines (default).
    #[clap(long = "name", overrides_with = "no_name")]
    pub name: bool,

    /// Name each commit using its abbreviated object ID instead of relative ref syntax.
    #[clap(long = "sha1-name")]
    pub sha1_name: bool,

    /// Include the current branch or detached HEAD if not already listed.
    #[clap(long = "current")]
    pub current: bool,

    /// Print possible common merge bases for the specified revisions and exit.
    #[clap(long = "merge-base", overrides_with_all = ["independent", "list"])]
    pub merge_base: bool,

    /// Print tips that are not reachable from any other specified revision and exit.
    #[clap(long = "independent", overrides_with_all = ["merge_base", "list"])]
    pub independent: bool,

    /// Show N most recent reflog entries for a ref (optionally starting at BASE).
    #[clap(
        short = 'g',
        long = "reflog",
        value_name = "N[,BASE]",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub reflog: Option<String>,

    /// Show only commits not exclusively on the first branch.
    #[clap(long = "topics")]
    pub topics: bool,

    /// Branch names, revisions, or glob patterns to display.
    #[clap(value_name = "REV")]
    pub revs: Vec<String>,
}

#[derive(Debug, Clone)]
struct BranchTip {
    display_name: String,
    full_ref: Option<String>,
    commit_id: ObjectHash,
    is_current: bool,
    legend_text: String,
}

#[derive(Debug, Clone)]
struct GraphNode {
    commit: Commit,
    parents: Vec<ObjectHash>,
    marks: u32,
}

#[derive(Debug, Clone)]
struct MatrixCommitRow {
    id: ObjectHash,
    marks: u32,
    is_merge: bool,
    name_label: Option<String>,
    subject: String,
}

#[derive(Debug, Serialize)]
struct ShowBranchJsonOutput {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    oids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    branches: Vec<ShowBranchJsonRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    commits: Vec<ShowBranchJsonCommit>,
}

#[derive(Debug, Serialize)]
struct ShowBranchJsonRef {
    name: String,
    commit: String,
    current: bool,
    legend: String,
}

#[derive(Debug, Serialize)]
struct ShowBranchJsonCommit {
    commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    subject: String,
    columns: String,
}

pub async fn execute(args: ShowBranchArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point returning structured [`CliError`] for unified exit/error handling.
pub async fn execute_safe(args: ShowBranchArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let extra = resolve_more_count(&args)?;
    let is_list = args.list || extra < 0;
    let show_names = !args.no_name || args.name;
    let _prefer_topo_order = args.topo_order || !args.date_order;

    let tips = if let Some(reflog_spec) = args.reflog.as_deref() {
        collect_reflog_tips(&args, reflog_spec).await?
    } else {
        collect_branch_tips(&args).await?
    };

    if tips.len() > MAX_SHOW_BRANCH_REVS {
        return Err(CliError::fatal(format!(
            "cannot handle more than {MAX_SHOW_BRANCH_REVS} revs (got {})",
            tips.len()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.merge_base {
        return run_merge_base_mode(&tips, output);
    }
    if args.independent {
        return run_independent_mode(&tips, output);
    }

    if tips.is_empty() {
        if output.is_json() {
            let empty = ShowBranchJsonOutput {
                oids: Vec::new(),
                branches: Vec::new(),
                commits: Vec::new(),
            };
            return emit_json_data("show-branch", &empty, output);
        }
        if !output.quiet {
            eprintln!("No revs to be shown.");
        }
        return Ok(());
    }

    let use_color = resolve_show_branch_color(output).await?;
    let rows = if is_list {
        Vec::new()
    } else if tips.len() == 1 {
        collect_single_tip_rows(&tips[0], extra.max(0) as usize, args.sha1_name, show_names)?
    } else {
        let shallow = ShallowSet::load().map_err(|err| {
            CliError::fatal(format!("failed to load shallow boundary state: {err}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        collect_matrix_rows(&tips, &args, extra.max(0) as usize, show_names, &shallow)?
    };

    if output.is_json() {
        let json = ShowBranchJsonOutput {
            oids: Vec::new(),
            branches: tips
                .iter()
                .map(|t| ShowBranchJsonRef {
                    name: t.display_name.clone(),
                    commit: t.commit_id.to_string(),
                    current: t.is_current,
                    legend: t.legend_text.clone(),
                })
                .collect(),
            commits: rows
                .iter()
                .map(|r| ShowBranchJsonCommit {
                    commit: r.id.to_string(),
                    name: r.name_label.clone(),
                    subject: r.subject.clone(),
                    columns: format_columns_plain(r, &tips),
                })
                .collect(),
        };
        return emit_json_data("show-branch", &json, output);
    }

    if output.quiet {
        return Ok(());
    }

    let mut pager = Pager::with_config(output)?;

    if is_list {
        for tip in &tips {
            let prefix = if tip.is_current { "* " } else { "  " };
            pager.write_line(&format!(
                "{prefix}[{}] {}",
                tip.display_name, tip.legend_text
            ))?;
        }
        pager.finish()?;
        return Ok(());
    }

    if tips.len() == 1 {
        for row in &rows {
            if let Some(label) = &row.name_label {
                pager.write_line(&format!("[{label}] {}", row.subject))?;
            } else {
                pager.write_line(&row.subject)?;
            }
        }
        pager.finish()?;
        return Ok(());
    }

    for (idx, tip) in tips.iter().enumerate() {
        let indent = " ".repeat(idx);
        let sign = if tip.is_current { '*' } else { '!' };
        let styled_sign = style_column_char(sign, idx, use_color);
        pager.write_line(&format!(
            "{indent}{styled_sign} [{}] {}",
            tip.display_name, tip.legend_text
        ))?;
    }

    pager.write_line(&"-".repeat(tips.len()))?;
    for row in &rows {
        let cols = format_columns(row, &tips, use_color);
        if let Some(label) = &row.name_label {
            pager.write_line(&format!("{cols} [{label}] {}", row.subject))?;
        } else {
            pager.write_line(&format!("{cols} {}", row.subject))?;
        }
    }

    pager.finish()?;
    Ok(())
}

fn resolve_more_count(args: &ShowBranchArgs) -> CliResult<i64> {
    if args.list {
        return Ok(-1);
    }
    if args.no_more {
        return Ok(0);
    }
    let Some(raw) = args.more.as_deref() else {
        return Ok(0);
    };
    raw.trim().parse::<i64>().map_err(|_| {
        CliError::command_usage(format!("invalid --more value: '{raw}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

fn map_commit_base_err(err: util::CommitBaseError) -> CliError {
    match err {
        util::CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        util::CommitBaseError::HeadUnborn => CliError::fatal("HEAD does not point to a commit")
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(128),
        util::CommitBaseError::InvalidReference(msg) => CliError::fatal(msg)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(128),
        util::CommitBaseError::ReadFailure(msg) => CliError::fatal(msg)
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128),
        util::CommitBaseError::CorruptReference(msg) => CliError::fatal(msg)
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128),
    }
}

fn map_branch_store_err(err: BranchStoreError) -> CliError {
    CliError::fatal(format!("failed to read branches: {err}"))
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn map_merge_base_err(err: MergeBaseError) -> CliError {
    CliError::fatal(format!("failed to compute merge base: {err}"))
        .with_stable_code(StableErrorCode::RepoCorrupt)
}

fn load_commit_checked(id: &ObjectHash) -> CliResult<Commit> {
    load_object::<Commit>(id).map_err(|err| {
        CliError::fatal(format!("failed to load commit {id}: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })
}

fn commit_subject(commit: &Commit) -> String {
    let (msg, _) = crate::common_utils::parse_commit_msg(&commit.message);
    msg.trim_start_matches(&['\r', '\n'][..])
        .lines()
        .next()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string()
}

fn run_merge_base_mode(tips: &[BranchTip], output: &OutputConfig) -> CliResult<()> {
    let ids: Vec<ObjectHash> = tips.iter().map(|t| t.commit_id).collect();
    let bases = if ids.is_empty() {
        Vec::new()
    } else {
        octopus_merge_bases(&ids).map_err(map_merge_base_err)?
    };
    if output.is_json() {
        let json = ShowBranchJsonOutput {
            oids: bases.iter().map(ToString::to_string).collect(),
            branches: Vec::new(),
            commits: Vec::new(),
        };
        emit_json_data("show-branch", &json, output)?;
        if bases.is_empty() {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }
    if bases.is_empty() {
        return Err(CliError::silent_exit(1));
    }
    if !output.quiet {
        let mut pager = Pager::with_config(output)?;
        for oid in &bases {
            pager.write_line(&oid.to_string())?;
        }
        pager.finish()?;
    }
    Ok(())
}

fn run_independent_mode(tips: &[BranchTip], output: &OutputConfig) -> CliResult<()> {
    let ids: Vec<ObjectHash> = tips.iter().map(|t| t.commit_id).collect();
    let independent = if ids.is_empty() {
        Vec::new()
    } else {
        reduce_heads(&ids).map_err(map_merge_base_err)?
    };
    if output.is_json() {
        let json = ShowBranchJsonOutput {
            oids: independent.iter().map(ToString::to_string).collect(),
            branches: Vec::new(),
            commits: Vec::new(),
        };
        return emit_json_data("show-branch", &json, output);
    }
    if !output.quiet {
        let mut pager = Pager::with_config(output)?;
        for oid in &independent {
            pager.write_line(&oid.to_string())?;
        }
        pager.finish()?;
    }
    Ok(())
}

fn parse_reflog_arg(
    raw: &str,
    revs: &[String],
) -> CliResult<(usize, Option<String>, Option<String>)> {
    if raw.is_empty() {
        if revs.len() > 1 {
            return Err(CliError::fatal("--reflog option needs one branch name")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        return Ok((4, None, revs.first().cloned()));
    }

    if let Some((count_str, base_str)) = raw.split_once(',') {
        if revs.len() > 1 {
            return Err(CliError::fatal("--reflog option needs one branch name")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        let count = count_str.trim().parse::<usize>().map_err(|_| {
            CliError::command_usage(format!("invalid --reflog count: '{count_str}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let base = if base_str.trim().is_empty() {
            None
        } else {
            Some(base_str.trim().to_string())
        };
        return Ok((count, base, revs.first().cloned()));
    }

    if let Ok(count) = raw.trim().parse::<usize>() {
        if revs.len() > 1 {
            return Err(CliError::fatal("--reflog option needs one branch name")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        return Ok((count, None, revs.first().cloned()));
    }

    if revs.is_empty() {
        return Ok((4, None, Some(raw.to_string())));
    }

    Err(
        CliError::command_usage(format!("invalid --reflog argument: '{raw}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments),
    )
}

const MAX_REFLOG_SCAN_ENTRIES: usize = 10_000;

async fn read_reflog_entries(
    ref_name: &str,
    limit: usize,
) -> CliResult<Vec<crate::internal::model::reflog::Model>> {
    match runtime::detect_current_repo_backend().map_err(|err| {
        CliError::fatal(format!("failed to detect repository backend: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let store = runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| {
                    CliError::fatal(format!("failed to open reflog store: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            Reflog::find_recent_with_store(&*store, ref_name, limit)
                .await
                .map_err(|err| {
                    CliError::fatal(format!("failed to read reflog for '{ref_name}': {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })
        }
        StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            Reflog::find_recent(&db, ref_name, limit)
                .await
                .map_err(|err| {
                    CliError::fatal(format!("failed to read reflog for '{ref_name}': {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })
        }
    }
}

async fn resolve_canonical_reflog_name(target: Option<&str>) -> CliResult<(String, String)> {
    let head = Head::current().await;
    let raw = match target {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => match &head {
            Head::Branch(name) => return Ok((name.clone(), format!("refs/heads/{name}"))),
            Head::Detached(_) => return Ok(("HEAD".to_string(), "HEAD".to_string())),
        },
    };

    if raw == "HEAD" {
        return Ok(("HEAD".to_string(), "HEAD".to_string()));
    }
    if let Some(short) = raw.strip_prefix("refs/heads/") {
        return Ok((short.to_string(), raw));
    }
    if let Some(short) = raw.strip_prefix("refs/remotes/") {
        return Ok((short.to_string(), raw));
    }
    if raw.starts_with("refs/") {
        return Ok((raw.clone(), raw));
    }

    let local_branches = Branch::list_branches_result(None)
        .await
        .map_err(map_branch_store_err)?;
    if local_branches.iter().any(|b| b.name == raw) {
        return Ok((raw.clone(), format!("refs/heads/{raw}")));
    }

    let remote_branches = Branch::list_all_remote_branches_result()
        .await
        .map_err(map_branch_store_err)?;
    for rb in remote_branches {
        if let Some(remote) = rb.remote {
            let full_remote = format!("{remote}/{}", rb.name);
            if full_remote == raw {
                return Ok((raw, format!("refs/remotes/{full_remote}")));
            }
        }
    }

    Ok((raw.clone(), format!("refs/heads/{raw}")))
}

async fn collect_reflog_tips(
    args: &ShowBranchArgs,
    reflog_spec: &str,
) -> CliResult<Vec<BranchTip>> {
    if args.all || args.remotes {
        return Err(CliError::command_usage(
            "-g/--reflog cannot be combined with -a/--all or -r/--remotes",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let (count, base_spec, target_arg) = parse_reflog_arg(reflog_spec, &args.revs)?;
    let (short_name, canonical_ref) = resolve_canonical_reflog_name(target_arg.as_deref()).await?;

    let take_cap = if count == 0 {
        MAX_SHOW_BRANCH_REVS
    } else {
        count.min(MAX_SHOW_BRANCH_REVS)
    };

    enum ReflogBaseFilter {
        Index(usize),
        Date(i64),
    }

    let base_filter = match base_spec {
        None => ReflogBaseFilter::Index(0),
        Some(base_raw) => {
            if let Ok(idx) = base_raw.parse::<usize>() {
                if idx > MAX_REFLOG_SCAN_ENTRIES {
                    return Err(CliError::command_usage(format!(
                        "reflog base index '@{{{idx}}}' exceeds maximum scan limit ({MAX_REFLOG_SCAN_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
                }
                ReflogBaseFilter::Index(idx)
            } else {
                let cutoff = parse_date(&base_raw).map_err(|err| {
                    CliError::command_usage(format!("invalid reflog base '{base_raw}': {err}"))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
                ReflogBaseFilter::Date(cutoff)
            }
        }
    };

    let fetch_limit = match base_filter {
        ReflogBaseFilter::Index(idx) => idx.saturating_add(take_cap),
        ReflogBaseFilter::Date(_) => MAX_REFLOG_SCAN_ENTRIES,
    };

    let entries = read_reflog_entries(&canonical_ref, fetch_limit).await?;
    if entries.is_empty() {
        return Err(
            CliError::fatal(format!("no reflog entries found for '{short_name}'"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(128),
        );
    }

    let start_idx = match base_filter {
        ReflogBaseFilter::Index(idx) => idx,
        ReflogBaseFilter::Date(cutoff) => entries
            .iter()
            .position(|e| e.timestamp <= cutoff)
            .unwrap_or(entries.len()),
    };

    let wanted = if count == 0 {
        entries.len().saturating_sub(start_idx)
    } else {
        count
    };
    let take_count = wanted.min(MAX_SHOW_BRANCH_REVS);

    let slice = entries.iter().enumerate().skip(start_idx).take(take_count);

    let mut tips = Vec::new();
    for (idx, entry) in slice {
        let oid = parse_repo_oid(&entry.new_oid).map_err(|err| {
            CliError::fatal(format!(
                "corrupt reflog entry '{short_name}@{{{idx}}}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let rel = relative_date(entry.timestamp);
        let legend = format!("({rel}) {}: {}", entry.action, entry.message);
        tips.push(BranchTip {
            display_name: format!("{short_name}@{{{idx}}}"),
            full_ref: None,
            commit_id: oid,
            is_current: false,
            legend_text: legend,
        });
    }

    Ok(tips)
}

async fn collect_branch_tips(args: &ShowBranchArgs) -> CliResult<Vec<BranchTip>> {
    let head = Head::current().await;
    let current_branch = match &head {
        Head::Branch(name) => Some(name.clone()),
        Head::Detached(_) => None,
    };
    let head_commit = Head::current_commit_result()
        .await
        .map_err(map_branch_store_err)?;

    let local_branches = Branch::list_branches_result(None)
        .await
        .map_err(map_branch_store_err)?;
    let remote_branches = Branch::list_all_remote_branches_result()
        .await
        .map_err(map_branch_store_err)?;

    let mut tips: Vec<BranchTip> = Vec::new();

    if !args.revs.is_empty() {
        for rev in &args.revs {
            if is_glob_pattern(rev) {
                let mut matched = expand_glob_refs(
                    rev,
                    &local_branches,
                    &remote_branches,
                    &current_branch,
                    args,
                )
                .await?;
                if !matched.is_empty() {
                    tips.append(&mut matched);
                    continue;
                }
            }
            let tip = resolve_explicit_rev(rev, &current_branch).await?;
            tips.push(tip);
        }
    } else if args.remotes {
        let mut sorted = remote_branches;
        sorted.sort_by_key(remote_branch_name);
        for rb in sorted {
            let name = remote_branch_name(&rb);
            let commit = load_commit_checked(&rb.commit)?;
            tips.push(BranchTip {
                full_ref: Some(format!("refs/remotes/{name}")),
                display_name: name,
                commit_id: rb.commit,
                is_current: false,
                legend_text: commit_subject(&commit),
            });
        }
    } else {
        let mut sorted_locals: Vec<_> = local_branches.iter().collect();
        sorted_locals.sort_by(|a, b| a.name.cmp(&b.name));
        for lb in sorted_locals {
            let is_cur = current_branch.as_deref() == Some(lb.name.as_str());
            let commit = load_commit_checked(&lb.commit)?;
            tips.push(BranchTip {
                full_ref: Some(format!("refs/heads/{}", lb.name)),
                display_name: lb.name.clone(),
                commit_id: lb.commit,
                is_current: is_cur,
                legend_text: commit_subject(&commit),
            });
        }
        if args.all {
            let mut remotes = remote_branches;
            remotes.sort_by_key(remote_branch_name);
            for rb in remotes {
                let name = remote_branch_name(&rb);
                let commit = load_commit_checked(&rb.commit)?;
                tips.push(BranchTip {
                    full_ref: Some(format!("refs/remotes/{name}")),
                    display_name: name,
                    commit_id: rb.commit,
                    is_current: false,
                    legend_text: commit_subject(&commit),
                });
            }
        }
        if current_branch.is_none()
            && let Some(detached_oid) = head_commit
            && (tips.is_empty() || args.current)
        {
            let commit = load_commit_checked(&detached_oid)?;
            tips.push(BranchTip {
                display_name: "HEAD".to_string(),
                full_ref: Some("HEAD".to_string()),
                commit_id: detached_oid,
                is_current: true,
                legend_text: commit_subject(&commit),
            });
        }
    }

    if args.current && !args.revs.is_empty() {
        append_current_if_missing(
            &mut tips,
            &head,
            &current_branch,
            head_commit,
            &local_branches,
        )?;
    }

    Ok(tips)
}

fn append_current_if_missing(
    tips: &mut Vec<BranchTip>,
    _head: &Head,
    current_branch: &Option<String>,
    head_commit: Option<ObjectHash>,
    locals: &[Branch],
) -> CliResult<()> {
    let Some(oid) = head_commit else {
        return Ok(());
    };
    if let Some(cur_name) = current_branch {
        let target_ref = format!("refs/heads/{cur_name}");
        let already = tips.iter().any(|t| {
            t.full_ref.as_deref() == Some(target_ref.as_str()) || t.display_name == *cur_name
        });
        if !already && let Some(branch) = locals.iter().find(|b| b.name == *cur_name) {
            let commit = load_commit_checked(&branch.commit)?;
            tips.push(BranchTip {
                display_name: branch.name.clone(),
                full_ref: Some(target_ref),
                commit_id: branch.commit,
                is_current: true,
                legend_text: commit_subject(&commit),
            });
        }
    } else if !tips.iter().any(|t| t.full_ref.as_deref() == Some("HEAD")) {
        let commit = load_commit_checked(&oid)?;
        tips.push(BranchTip {
            display_name: "HEAD".to_string(),
            full_ref: Some("HEAD".to_string()),
            commit_id: oid,
            is_current: true,
            legend_text: commit_subject(&commit),
        });
    }
    Ok(())
}

fn remote_branch_name(b: &Branch) -> String {
    match &b.remote {
        Some(remote) => format!("{remote}/{}", b.name),
        None => b.name.clone(),
    }
}

fn is_glob_pattern(spec: &str) -> bool {
    spec.contains('*') || spec.contains('?') || spec.contains('[') || spec.ends_with('/')
}

async fn expand_glob_refs(
    pattern: &str,
    local_branches: &[Branch],
    remote_branches: &[Branch],
    current_branch: &Option<String>,
    args: &ShowBranchArgs,
) -> CliResult<Vec<BranchTip>> {
    let pat = if pattern.ends_with('/') {
        format!("{pattern}*")
    } else {
        pattern.to_string()
    };

    let mut matched = Vec::new();

    if !args.remotes {
        let mut locals: Vec<_> = local_branches.iter().collect();
        locals.sort_by(|a, b| a.name.cmp(&b.name));
        for lb in locals {
            let full = format!("refs/heads/{}", lb.name);
            let short_heads = format!("heads/{}", lb.name);
            if wildmatch(&pat, &lb.name) || wildmatch(&pat, &full) || wildmatch(&pat, &short_heads)
            {
                let commit = load_commit_checked(&lb.commit)?;
                matched.push(BranchTip {
                    is_current: current_branch.as_deref() == Some(lb.name.as_str()),
                    display_name: lb.name.clone(),
                    full_ref: Some(full),
                    commit_id: lb.commit,
                    legend_text: commit_subject(&commit),
                });
            }
        }
    }

    if args.all || args.remotes || pat.starts_with("refs/remotes/") || pat.starts_with("remotes/") {
        let mut remotes: Vec<_> = remote_branches.iter().collect();
        remotes.sort_by_key(|a| remote_branch_name(a));
        for rb in remotes {
            let name = remote_branch_name(rb);
            let full = format!("refs/remotes/{name}");
            let short_rem = format!("remotes/{name}");
            if wildmatch(&pat, &name) || wildmatch(&pat, &full) || wildmatch(&pat, &short_rem) {
                let commit = load_commit_checked(&rb.commit)?;
                matched.push(BranchTip {
                    display_name: name,
                    full_ref: Some(full),
                    commit_id: rb.commit,
                    is_current: false,
                    legend_text: commit_subject(&commit),
                });
            }
        }
    }

    if pat.starts_with("refs/tags/") || pat.starts_with("tags/") {
        let mut tags = list_raw_tag_refs_for_show_ref().await?;
        tags.sort_by(|a, b| a.0.cmp(&b.0));
        for (tag_name, _) in tags {
            let full = format!("refs/tags/{tag_name}");
            let short_tag = format!("tags/{tag_name}");
            if wildmatch(&pat, &full) || wildmatch(&pat, &short_tag) {
                let oid = util::get_commit_base_typed(&full)
                    .await
                    .map_err(map_commit_base_err)?;
                let commit = load_commit_checked(&oid)?;
                matched.push(BranchTip {
                    display_name: short_tag,
                    full_ref: Some(full),
                    commit_id: oid,
                    is_current: false,
                    legend_text: commit_subject(&commit),
                });
            }
        }
    }

    Ok(matched)
}

async fn resolve_explicit_rev(rev: &str, current_branch: &Option<String>) -> CliResult<BranchTip> {
    let oid = util::get_commit_base_typed(rev)
        .await
        .map_err(map_commit_base_err)?;
    let commit = load_commit_checked(&oid)?;

    let display_name = if let Some(short) = rev.strip_prefix("refs/heads/") {
        short.to_string()
    } else if let Some(short) = rev.strip_prefix("refs/remotes/") {
        short.to_string()
    } else if let Some(short) = rev.strip_prefix("refs/tags/") {
        format!("tags/{short}")
    } else {
        rev.to_string()
    };

    let full_ref = if rev == "HEAD" {
        Some("HEAD".to_string())
    } else if rev.starts_with("refs/") {
        Some(rev.to_string())
    } else if current_branch.as_deref() == Some(rev) {
        Some(format!("refs/heads/{rev}"))
    } else {
        None
    };

    let is_current = match current_branch {
        Some(cur) => rev == cur || rev == format!("refs/heads/{cur}") || rev == "HEAD",
        None => rev == "HEAD",
    };

    Ok(BranchTip {
        display_name,
        full_ref,
        commit_id: oid,
        is_current,
        legend_text: commit_subject(&commit),
    })
}

fn collect_single_tip_rows(
    tip: &BranchTip,
    more: usize,
    sha1_name: bool,
    show_names: bool,
) -> CliResult<Vec<MatrixCommitRow>> {
    collect_single_tip_rows_with_limit(tip, more, sha1_name, show_names, MAX_EXPLORED_COMMITS)
}

fn collect_single_tip_rows_with_limit(
    tip: &BranchTip,
    more: usize,
    sha1_name: bool,
    show_names: bool,
    max_explored: usize,
) -> CliResult<Vec<MatrixCommitRow>> {
    let mut rows = Vec::new();
    let mut cur_oid = Some(tip.commit_id);
    let mut current_name = tip.display_name.clone();
    let shallow = ShallowSet::load().map_err(|err| {
        CliError::fatal(format!("failed to load shallow boundary state: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    for step in 0..=more {
        let Some(oid) = cur_oid else {
            break;
        };
        if rows.len() >= max_explored {
            return Err(CliError::fatal(format!(
                "commit graph exploration exceeded {max_explored} commits"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        let commit = load_commit_checked(&oid)?;
        let label = if !show_names {
            None
        } else if sha1_name {
            Some(short_display_hash(&oid.to_string()).to_string())
        } else {
            Some(current_name.clone())
        };
        rows.push(MatrixCommitRow {
            id: oid,
            marks: 1,
            is_merge: commit.parent_commit_ids.len() > 1,
            name_label: label,
            subject: commit_subject(&commit),
        });
        if step == more {
            break;
        }
        let parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
        cur_oid = parents.first().copied();
        current_name = extend_commit_name(&current_name, 0);
    }

    Ok(rows)
}

fn collect_matrix_rows(
    tips: &[BranchTip],
    args: &ShowBranchArgs,
    more: usize,
    show_names: bool,
    shallow: &ShallowSet,
) -> CliResult<Vec<MatrixCommitRow>> {
    let graph = explore_reachable_subgraph(tips, more, shallow)?;
    let ordered_ids = if args.date_order {
        order_date_priority(&graph)
    } else {
        order_topo_lifo(tips, &graph)
    };
    let names = assign_commit_names(tips, &graph, &ordered_ids);

    let all_mask = (1_u32 << tips.len()) - 1;
    let mut rows = Vec::new();
    let mut common_seen = 0usize;

    for oid in ordered_ids {
        let Some(node) = graph.get(&oid) else {
            continue;
        };
        let is_merge = node.commit.parent_commit_ids.len() > 1;
        let marks = node.marks;
        let is_common = marks == all_mask;

        if !args.sparse && is_merge && marks.count_ones() <= 1 {
            continue;
        }
        if args.topics && marks == 1 {
            continue;
        }

        let name_label = if !show_names {
            None
        } else if args.sha1_name {
            Some(short_display_hash(&oid.to_string()).to_string())
        } else {
            names.get(&oid).cloned()
        };

        rows.push(MatrixCommitRow {
            id: oid,
            marks,
            is_merge,
            name_label,
            subject: commit_subject(&node.commit),
        });

        if is_common {
            common_seen += 1;
            if common_seen > more {
                break;
            }
        }
    }

    Ok(rows)
}

fn explore_reachable_subgraph(
    tips: &[BranchTip],
    more: usize,
    shallow: &ShallowSet,
) -> CliResult<HashMap<ObjectHash, GraphNode>> {
    let all_mask = (1_u32 << tips.len()) - 1;
    let mut nodes: HashMap<ObjectHash, GraphNode> = HashMap::new();
    let mut heap: BinaryHeap<(usize, ObjectHash)> = BinaryHeap::new();
    let mut queued: HashSet<ObjectHash> = HashSet::new();

    for (idx, tip) in tips.iter().enumerate() {
        let bit = 1_u32 << idx;
        if let Some(existing) = nodes.get_mut(&tip.commit_id) {
            existing.marks |= bit;
        } else {
            let commit = load_commit_checked(&tip.commit_id)?;
            let parents = shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                .to_vec();
            let ts = commit.committer.timestamp;
            nodes.insert(
                tip.commit_id,
                GraphNode {
                    commit,
                    parents,
                    marks: bit,
                },
            );
            if queued.insert(tip.commit_id) {
                heap.push((ts, tip.commit_id));
            }
        }
    }

    let mut non_common_active = count_non_common(&heap, &nodes, all_mask);
    let mut common_steps_after_frontier = 0usize;
    let required_common = more
        .saturating_add(1)
        .saturating_add(COMMON_LOOKAHEAD_MARGIN);

    while let Some((_, oid)) = heap.pop() {
        queued.remove(&oid);
        let Some((parents, marks)) = nodes.get(&oid).map(|n| (n.parents.clone(), n.marks)) else {
            continue;
        };
        if marks != all_mask {
            non_common_active = non_common_active.saturating_sub(1);
        } else if non_common_active == 0 {
            common_steps_after_frontier += 1;
            if common_steps_after_frontier > required_common {
                break;
            }
        }

        for parent_id in parents {
            let prev_marks = nodes.get(&parent_id).map(|n| n.marks);
            let needs_push = match prev_marks {
                None => {
                    if nodes.len() >= MAX_EXPLORED_COMMITS {
                        return Err(CliError::fatal(format!(
                            "commit graph exploration exceeded {MAX_EXPLORED_COMMITS} commits"
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                    }
                    let commit = load_commit_checked(&parent_id)?;
                    let p_parents = shallow
                        .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                        .to_vec();
                    nodes.insert(
                        parent_id,
                        GraphNode {
                            commit,
                            parents: p_parents,
                            marks,
                        },
                    );
                    true
                }
                Some(old) => {
                    let combined = old | marks;
                    if combined != old {
                        if let Some(p_node) = nodes.get_mut(&parent_id) {
                            p_node.marks = combined;
                        }
                        if old != all_mask && combined == all_mask && queued.contains(&parent_id) {
                            non_common_active = non_common_active.saturating_sub(1);
                        }
                        true
                    } else {
                        false
                    }
                }
            };

            if needs_push
                && let Some(p_node) = nodes.get(&parent_id)
                && queued.insert(parent_id)
            {
                if p_node.marks != all_mask && prev_marks.is_none() {
                    non_common_active += 1;
                } else if p_node.marks != all_mask && prev_marks.is_some() {
                    // Already counted if it stayed non-common and unqueued -> add back.
                    non_common_active += 1;
                }
                heap.push((p_node.commit.committer.timestamp, parent_id));
            }
        }
    }

    Ok(nodes)
}

fn count_non_common(
    heap: &BinaryHeap<(usize, ObjectHash)>,
    nodes: &HashMap<ObjectHash, GraphNode>,
    all_mask: u32,
) -> usize {
    heap.iter()
        .filter(|(_, oid)| nodes.get(oid).is_some_and(|n| n.marks != all_mask))
        .count()
}

fn order_date_priority(graph: &HashMap<ObjectHash, GraphNode>) -> Vec<ObjectHash> {
    let mut in_degree: HashMap<ObjectHash, usize> = HashMap::with_capacity(graph.len());
    for oid in graph.keys() {
        in_degree.insert(*oid, 0);
    }
    for node in graph.values() {
        for p in &node.parents {
            if let Some(deg) = in_degree.get_mut(p) {
                *deg += 1;
            }
        }
    }

    let mut ready: BinaryHeap<(usize, ObjectHash)> = BinaryHeap::new();
    for (oid, &deg) in &in_degree {
        if deg == 0
            && let Some(node) = graph.get(oid)
        {
            ready.push((node.commit.committer.timestamp, *oid));
        }
    }

    let mut out = Vec::with_capacity(graph.len());
    while let Some((_, oid)) = ready.pop() {
        out.push(oid);
        if let Some(node) = graph.get(&oid) {
            for p in &node.parents {
                if let Some(deg) = in_degree.get_mut(p) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0
                        && let Some(p_node) = graph.get(p)
                    {
                        ready.push((p_node.commit.committer.timestamp, *p));
                    }
                }
            }
        }
    }
    out
}

fn order_topo_lifo(tips: &[BranchTip], graph: &HashMap<ObjectHash, GraphNode>) -> Vec<ObjectHash> {
    let mut in_degree: HashMap<ObjectHash, usize> = HashMap::with_capacity(graph.len());
    for oid in graph.keys() {
        in_degree.insert(*oid, 0);
    }
    for node in graph.values() {
        for p in &node.parents {
            if let Some(deg) = in_degree.get_mut(p) {
                *deg += 1;
            }
        }
    }

    // Seed stack from tips in reverse so earlier branches / later zero-indegree
    // tips match Git's `--topo-order` stack traversal.
    let mut stack: Vec<ObjectHash> = Vec::new();
    let mut seen_zero: HashSet<ObjectHash> = HashSet::new();

    // Sort all initially zero-indegree roots by timestamp ascending, pushing onto
    // LIFO stack so highest-timestamp tip pops first; push parents in reverse
    // order so first-parent sits on top of the stack.
    let mut initial_zeros: Vec<(usize, ObjectHash)> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .filter_map(|(&oid, _)| graph.get(&oid).map(|n| (n.commit.committer.timestamp, oid)))
        .collect();
    initial_zeros.sort_unstable();
    let _ = tips;
    for (_, oid) in initial_zeros {
        if seen_zero.insert(oid) {
            stack.push(oid);
        }
    }

    let mut out = Vec::with_capacity(graph.len());
    while let Some(oid) = stack.pop() {
        out.push(oid);
        if let Some(node) = graph.get(&oid) {
            for p in node.parents.iter().rev() {
                if let Some(deg) = in_degree.get_mut(p) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 && seen_zero.insert(*p) {
                        stack.push(*p);
                    }
                }
            }
        }
    }
    out
}

fn assign_commit_names(
    tips: &[BranchTip],
    graph: &HashMap<ObjectHash, GraphNode>,
    ordered_ids: &[ObjectHash],
) -> HashMap<ObjectHash, String> {
    let mut names: HashMap<ObjectHash, String> = HashMap::with_capacity(graph.len());
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();

    for oid in ordered_ids {
        let Some(tip) = tips.iter().find(|tip| tip.commit_id == *oid) else {
            continue;
        };
        if graph.contains_key(&tip.commit_id) && !names.contains_key(&tip.commit_id) {
            names.insert(tip.commit_id, tip.display_name.clone());
            queue.push_back(tip.commit_id);
        }
    }

    while let Some(oid) = queue.pop_front() {
        let Some(cur_name) = names.get(&oid).cloned() else {
            continue;
        };
        let Some(node) = graph.get(&oid) else {
            continue;
        };
        for (p_idx, parent_id) in node.parents.iter().enumerate() {
            if graph.contains_key(parent_id) && !names.contains_key(parent_id) {
                names.insert(*parent_id, extend_commit_name(&cur_name, p_idx));
                queue.push_back(*parent_id);
            }
        }
    }

    names
}

fn extend_commit_name(current: &str, parent_idx: usize) -> String {
    if parent_idx > 0 {
        return format!("{current}^{}", parent_idx + 1);
    }

    if let Some((prefix, suffix)) = current.rsplit_once('~')
        && !suffix.contains('^')
        && let Ok(n) = suffix.parse::<usize>()
    {
        return format!("{prefix}~{}", n + 1);
    }
    if let Some(prefix) = current.strip_suffix('^') {
        return format!("{prefix}~2");
    }
    format!("{current}^")
}

fn style_column_char(ch: char, col_idx: usize, use_color: bool) -> String {
    if !use_color || ch == ' ' {
        return ch.to_string();
    }
    let color = BRANCH_COLORS[col_idx % BRANCH_COLORS.len()];
    format!("{color}{ch}{ANSI_RESET}")
}

fn format_columns(row: &MatrixCommitRow, tips: &[BranchTip], use_color: bool) -> String {
    let mut out = String::new();
    for (idx, tip) in tips.iter().enumerate() {
        let bit = 1_u32 << idx;
        let ch = if (row.marks & bit) == 0 {
            ' '
        } else if row.is_merge {
            '-'
        } else if tip.is_current {
            '*'
        } else {
            '+'
        };
        out.push_str(&style_column_char(ch, idx, use_color));
    }
    out
}

fn format_columns_plain(row: &MatrixCommitRow, tips: &[BranchTip]) -> String {
    format_columns(row, tips, false)
}

async fn read_color_when(key: &str) -> CliResult<Option<GitColorWhen>> {
    let raw = read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read config '{key}': {err:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    Ok(raw.as_deref().and_then(parse_git_color_when))
}

async fn resolve_show_branch_color(output: &OutputConfig) -> CliResult<bool> {
    if output.is_json() || output.quiet {
        return Ok(false);
    }
    let is_tty = std::io::stdout().is_terminal();
    if explicit_color_active() {
        return Ok(match output.color {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => is_tty,
        });
    }
    match output.color {
        ColorChoice::Always => return Ok(true),
        ColorChoice::Never => return Ok(false),
        ColorChoice::Auto => {}
    }

    let color_sb = read_color_when("color.showbranch").await?;
    let color_ui = read_color_when("color.ui").await?;
    let effective = color_sb.or(color_ui).unwrap_or(GitColorWhen::Auto);
    Ok(match effective {
        GitColorWhen::Always => true,
        GitColorWhen::Never => false,
        GitColorWhen::Auto => is_tty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_naming_follows_git_caret_and_tilde_rules() {
        assert_eq!(extend_commit_name("main", 0), "main^");
        assert_eq!(extend_commit_name("main^", 0), "main~2");
        assert_eq!(extend_commit_name("main~2", 0), "main~3");
        assert_eq!(extend_commit_name("main^", 1), "main^^2");
        assert_eq!(extend_commit_name("main^^2", 0), "main^^2^");
        assert_eq!(extend_commit_name("main~2", 1), "main~2^2");
    }

    #[test]
    fn parse_reflog_arg_handles_counts_bases_and_shorthand_branch() {
        assert_eq!(parse_reflog_arg("", &[]).unwrap(), (4, None, None));
        assert_eq!(
            parse_reflog_arg("3", &["main".into()]).unwrap(),
            (3, None, Some("main".into()))
        );
        assert_eq!(
            parse_reflog_arg("5,1hour", &[]).unwrap(),
            (5, Some("1hour".into()), None)
        );
        assert_eq!(
            parse_reflog_arg("topic", &[]).unwrap(),
            (4, None, Some("topic".into()))
        );
        assert!(parse_reflog_arg("2", &["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn column_formatting_applies_color_cycling_and_merge_dashes() {
        let oid = ObjectHash::from_bytes(&[1; 20]).unwrap();
        let tips = vec![
            BranchTip {
                display_name: "main".into(),
                full_ref: None,
                commit_id: oid,
                is_current: true,
                legend_text: "m".into(),
            },
            BranchTip {
                display_name: "topic".into(),
                full_ref: None,
                commit_id: oid,
                is_current: false,
                legend_text: "t".into(),
            },
        ];
        let regular = MatrixCommitRow {
            id: oid,
            marks: 0b11,
            is_merge: false,
            name_label: Some("main".into()),
            subject: "msg".into(),
        };
        assert_eq!(format_columns(&regular, &tips, false), "*+");
        assert_eq!(
            format_columns(&regular, &tips, true),
            "\x1b[31m*\x1b[m\x1b[32m+\x1b[m"
        );

        let merge = MatrixCommitRow {
            id: oid,
            marks: 0b01,
            is_merge: true,
            name_label: Some("main^".into()),
            subject: "merge".into(),
        };
        assert_eq!(format_columns(&merge, &tips, false), "- ");
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn single_tip_rows_enforce_exploration_limit() {
        use git_internal::internal::object::signature::{Signature, SignatureType};

        let tmp = tempfile::tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(tmp.path()).await;
        let _cwd = crate::utils::test::ChangeDirGuard::new(tmp.path());
        let storage = util::resolve_configured_objects_storage().expect("object storage");
        let author_sig = Signature {
            signature_type: SignatureType::Author,
            name: "Show Branch".to_string(),
            email: "sb@example.com".to_string(),
            timestamp: 100,
            timezone: "+0000".to_string(),
        };
        let committer_sig = Signature {
            signature_type: SignatureType::Committer,
            ..author_sig.clone()
        };
        let tree = ObjectHash::from_bytes(&[0u8; 20]).unwrap();
        let mut parent: Option<ObjectHash> = None;
        for i in 0..5 {
            let parents = parent.into_iter().collect::<Vec<_>>();
            let c = Commit::new(
                author_sig.clone(),
                committer_sig.clone(),
                tree,
                parents,
                &format!("c{i}\n"),
            );
            libra_core::internal::object_io::save_object_to_storage(&storage, &c, &c.id)
                .expect("save commit");
            parent = Some(c.id);
        }
        let tip = BranchTip {
            display_name: "main".to_string(),
            full_ref: Some("refs/heads/main".to_string()),
            commit_id: parent.expect("tip commit"),
            is_current: true,
            legend_text: "c4".to_string(),
        };
        let err = collect_single_tip_rows_with_limit(&tip, 10, false, true, 3)
            .expect_err("single-tip walk must fail closed past max_explored");
        assert!(
            err.to_string()
                .contains("commit graph exploration exceeded 3 commits"),
            "unexpected err: {err}"
        );
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
    }
}
