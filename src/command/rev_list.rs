//! Implements `rev-list` to enumerate commits reachable from revisions.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        commit::Commit,
        tree::{Tree, TreeItemMode},
    },
};

use crate::{
    command::{
        load_object, log, replace,
        rev_list_input::{
            RevListInputItem, normalize_full_ref_glob, normalize_short_ref_glob, wildmatch,
        },
    },
    internal::{branch::Branch, config::ConfigKv, head::Head, tag},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path, util,
    },
};

#[path = "rev_list_cherry.rs"]
mod rev_list_cherry;
#[path = "rev_list_children.rs"]
mod rev_list_children;
#[path = "rev_list_filter.rs"]
mod rev_list_filter;
#[path = "rev_list_output.rs"]
mod rev_list_output;
#[path = "rev_list_spec.rs"]
mod rev_list_spec;

use rev_list_cherry::{RevListSelectedCommit, apply_cherry_filters, attach_cherry_metadata};
use rev_list_children::build_rev_list_children;
#[cfg(test)]
use rev_list_filter::{ParentCountFilter, parse_rev_list_count};
use rev_list_filter::{
    ResolvedRevListCounts, commit_matches_author, commit_matches_committer, commit_matches_message,
    commit_matches_parent_count, commit_matches_time_window, filter_commits_by_pathspecs,
    parent_count_filter, resolve_rev_list_counts, rev_list_author_filter,
    rev_list_committer_filter, rev_list_message_filter, rev_list_time_window,
    sort_rev_list_commits,
};
use rev_list_output::{
    REV_LIST_EXAMPLES, RevListEntry, RevListObject, RevListOutput, emit_human_rev_list,
};
#[cfg(test)]
use rev_list_output::{format_rev_list_object, format_rev_list_object_nul, indent_commit_message};
use rev_list_spec::{
    EvaluatedRevInput, RevisionTerm, classify_positional_specs, collect_date_priority_selection,
    parse_revision_term, resolve_revision_selection, single_positive_tip_spec,
};
#[cfg(test)]
use rev_list_spec::{RevProbeResult, classify_rev_list_items};

/// `--missing=<action>` (Git's rev-list missing-object policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MissingAction {
    /// Fail with `LBR-REPO-002` on the first missing object.
    Error,
    /// Skip missing objects.
    AllowAny,
    /// Skip missing objects and append `?<oid>` lines.
    Print,
    /// Skip missing objects reachable from a configured promisor remote's
    /// remote-tracking refs (`refs/remotes/<name>/*` where
    /// `remote.<name>.promisor=true`); fail with `LBR-REPO-002` for any
    /// unattributed missing object.
    AllowPromisor,
}

#[derive(Parser, Debug)]
#[command(after_help = REV_LIST_EXAMPLES)]
pub struct RevListArgs {
    /// Limit output to at most N commits (negative values mean unlimited; last wins)
    #[clap(
        short = 'n',
        long = "max-count",
        value_name = "N",
        allow_hyphen_values = true,
        action = clap::ArgAction::Append
    )]
    pub max_count: Vec<String>,

    /// Skip the first N commits before output or counting (negative values mean 0; last wins)
    #[clap(
        long,
        value_name = "N",
        allow_hyphen_values = true,
        action = clap::ArgAction::Append
    )]
    pub skip: Vec<String>,

    /// Output the selected commits in reverse order. Commit limiting
    /// (`--max-count`/`--skip`) is applied first, then the result is reversed.
    #[clap(long)]
    pub reverse: bool,

    /// Pretend as if all refs (branches, remote-tracking branches, and
    /// tags) and the current HEAD are listed on the command line at this
    /// position. Repeatable; respects preceding `--not` and `--exclude`.
    #[clap(long, action = clap::ArgAction::Count)]
    pub all: u8,

    /// Reverse the meaning of the `^` prefix (inclusion/exclusion polarity)
    /// for all following revision specifiers and ref pseudo-options until the
    /// next `--not`.
    #[clap(long = "not", action = clap::ArgAction::Count)]
    pub not: u8,

    /// Pretend as if all refs in `refs/heads` matching optional glob
    /// `<PATTERN>` are listed on the command line at this position.
    #[clap(
        long = "branches",
        value_name = "PATTERN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append
    )]
    pub branches: Vec<String>,

    /// Pretend as if all refs in `refs/tags` matching optional glob
    /// `<PATTERN>` are listed on the command line at this position.
    #[clap(
        long = "tags",
        value_name = "PATTERN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append
    )]
    pub tags: Vec<String>,

    /// Pretend as if all refs in `refs/remotes` matching optional glob
    /// `<PATTERN>` are listed on the command line at this position.
    #[clap(
        long = "remotes",
        value_name = "PATTERN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append
    )]
    pub remotes: Vec<String>,

    /// Pretend as if all refs matching shell glob `<GLOB_PATTERN>` (prefixed
    /// with `refs/` if omitted) are listed on the command line at this
    /// position.
    #[clap(
        long = "glob",
        value_name = "GLOB_PATTERN",
        action = clap::ArgAction::Append
    )]
    pub glob: Vec<String>,

    /// Do not include refs matching `<GLOB_PATTERN>` that the next `--all`,
    /// `--branches`, `--tags`, `--remotes`, or `--glob` would otherwise
    /// consider. Accumulates until consumed by the next ref pseudo-option.
    #[clap(
        long = "exclude",
        value_name = "GLOB_PATTERN",
        action = clap::ArgAction::Append
    )]
    pub exclude: Vec<String>,

    /// Show commits in committer-date order (newest first). This is Libra's
    /// default ordering, so the flag is accepted for Git compatibility and
    /// makes the ordering explicit. Libra does not additionally enforce Git's
    /// topo constraint, which is only observable under committer-date skew.
    #[clap(long)]
    pub date_order: bool,

    /// Print only the number of commits after filters
    #[clap(long)]
    pub count: bool,

    /// Print parent commit IDs after each commit
    #[clap(long, conflicts_with = "children")]
    pub parents: bool,

    /// Print child commit IDs after each commit
    #[clap(long)]
    pub children: bool,

    /// Prefix each output line with the commit timestamp
    #[clap(long)]
    pub timestamp: bool,

    /// Print each commit's raw header and 4-space-indented message, terminated
    /// by a NUL byte (human output only; JSON is unchanged).
    #[clap(long)]
    pub header: bool,

    /// Terminate human output records with NUL instead of newline, formatting
    /// object names as `\0path=<path>` and boundary commits as `\0boundary=yes`
    /// (`--count` and JSON are unchanged).
    #[clap(short = 'z')]
    pub nul_terminated: bool,

    /// Follow only the first parent of merge commits
    #[clap(long = "first-parent")]
    pub first_parent: bool,

    /// Also print the boundary commits at the frontier — the parents of a listed
    /// commit that are not themselves listed (excluded by a `^spec`/range start, or
    /// beyond a `--max-count`/`--skip` cut) — each prefixed with `-`. Normally placed
    /// after the listed commits; under `--reverse` the whole stream is reversed, so
    /// they lead. Boundary rows carry `--parents`/`--children`/`--timestamp` metadata.
    #[clap(long)]
    pub boundary: bool,

    /// Filter commits by author name or email
    #[clap(long, value_name = "PATTERN")]
    pub author: Option<String>,

    /// Filter commits by committer name or email
    #[clap(long, value_name = "PATTERN")]
    pub committer: Option<String>,

    /// Filter commits by message. The default dialect is POSIX basic regex
    /// (Git's default), so plain text matches literally.
    #[clap(long, value_name = "PATTERN")]
    pub grep: Vec<String>,

    /// Treat `--grep` as a literal fixed string (Git's `-F`/`--fixed-strings`).
    #[clap(
        short = 'F',
        long = "fixed-strings",
        overrides_with_all = ["grep_extended", "grep_basic", "grep_perl"]
    )]
    pub grep_fixed: bool,

    /// Use POSIX extended regular expressions for `--grep` (Git's
    /// `-E`/`--extended-regexp`).
    #[clap(
        short = 'E',
        long = "extended-regexp",
        overrides_with_all = ["grep_fixed", "grep_basic", "grep_perl"]
    )]
    pub grep_extended: bool,

    /// Use POSIX basic regular expressions for `--grep` (the default dialect;
    /// accepted for Git parity).
    #[clap(
        long = "basic-regexp",
        overrides_with_all = ["grep_fixed", "grep_extended", "grep_perl"]
    )]
    pub grep_basic: bool,

    /// Use Perl-compatible regular expressions for `--grep` (Git's
    /// `-P`/`--perl-regexp`; the engine lands in a later release).
    #[clap(
        short = 'P',
        long = "perl-regexp",
        overrides_with_all = ["grep_fixed", "grep_extended", "grep_basic"]
    )]
    pub grep_perl: bool,

    /// Match `--grep` case-insensitively (Git's `--regexp-ignore-case`).
    #[clap(short = 'i', long = "regexp-ignore-case")]
    pub grep_ignore_case: bool,

    /// Prefix symmetric-difference commits with '<' or '>'
    #[clap(long = "left-right")]
    pub left_right: bool,

    /// Show only the left side of a symmetric difference
    #[clap(long = "left-only", conflicts_with = "right_only")]
    pub left_only: bool,

    /// Show only the right side of a symmetric difference
    #[clap(long = "right-only", conflicts_with = "left_only")]
    pub right_only: bool,

    /// Omit patch-equivalent commits across symmetric-difference sides
    #[clap(long = "cherry-pick", conflicts_with = "cherry_mark")]
    pub cherry_pick: bool,

    /// Mark patch-equivalent commits with '=' and others with '+'
    #[clap(long = "cherry-mark", conflicts_with = "cherry_pick")]
    pub cherry_mark: bool,

    /// Show right-side commits and mark patch-equivalent commits
    #[clap(long = "cherry")]
    pub cherry: bool,

    /// Show commits more recent than DATE
    #[clap(long, visible_alias = "after", value_name = "DATE")]
    pub since: Option<String>,

    /// Show commits older than DATE
    #[clap(long, visible_alias = "before", value_name = "DATE")]
    pub until: Option<String>,

    /// Print only commits with at least two parents
    #[clap(long)]
    pub merges: bool,

    /// Omit commits with at least two parents
    #[clap(long = "no-merges")]
    pub no_merges: bool,

    /// Print only commits with at least N parents (negative values mean 0; last wins)
    #[clap(
        long = "min-parents",
        value_name = "N",
        allow_hyphen_values = true,
        action = clap::ArgAction::Append
    )]
    pub min_parents: Vec<String>,

    /// Print only commits with at most N parents (negative values mean unlimited; last wins)
    #[clap(
        long = "max-parents",
        value_name = "N",
        allow_hyphen_values = true,
        action = clap::ArgAction::Append
    )]
    pub max_parents: Vec<String>,

    /// Clear the lower parent-count bound
    #[clap(long = "no-min-parents")]
    pub no_min_parents: bool,

    /// Clear the upper parent-count bound
    #[clap(long = "no-max-parents")]
    pub no_max_parents: bool,

    /// Also list the tree and blob objects reachable from the printed commits
    /// (deduplicated), each as `<oid> <path>` after the commit lines.
    #[clap(long)]
    pub objects: bool,

    /// Print object names (paths) after each object ID under `--objects`
    /// (default; overrides `--no-object-names`, human output only).
    #[clap(
        long = "object-names",
        overrides_with_all = ["object_names", "no_object_names"],
        action = clap::ArgAction::SetTrue
    )]
    pub object_names: bool,

    /// Omit object names (paths) after each object ID under `--objects`
    /// (overrides `--object-names`, human output only; JSON output keeps paths).
    #[clap(
        long = "no-object-names",
        overrides_with_all = ["object_names", "no_object_names"],
        action = clap::ArgAction::SetTrue
    )]
    pub no_object_names: bool,

    /// How to handle `--objects` entries whose object is missing from the
    /// repository: `error` (default) fails, `allow-any` drops them, `print`
    /// drops them and appends `?<oid>` lines, and `allow-promisor` drops
    /// missing objects reachable from a configured promisor remote's tracking
    /// refs (`remote.<name>.promisor=true`) while failing on unattributed
    /// missing objects. None of these actions trigger on-demand promisor
    /// fetches.
    #[clap(
        long = "missing",
        require_equals = true,
        value_name = "action",
        value_enum,
        default_value = "error"
    )]
    pub missing: MissingAction,

    /// Like `--objects`, and additionally print the excluded boundary commits
    /// (the frontier) prefixed with `-` so a pack builder can treat them as
    /// edges. Implies `--objects`.
    #[clap(long = "objects-edge")]
    pub objects_edge: bool,

    /// Accepted as an alias of `--objects-edge`. Git's aggressive variant marks
    /// more edge commits to build thinner packs; Libra emits the same boundary
    /// frontier (a documented narrowing). Implies `--objects`.
    #[clap(long = "objects-edge-aggressive")]
    pub objects_edge_aggressive: bool,

    /// Revisions to include or exclude. Defaults to HEAD when omitted.
    #[clap(value_name = "SPEC")]
    pub specs: Vec<String>,

    /// Print only the named tips without walking their ancestors (Git's
    /// `--no-walk[=sorted|unsorted]`).
    #[clap(
        long = "no-walk",
        value_name = "ORDER",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "sorted"
    )]
    pub no_walk: Option<String>,

    /// Undo `--no-walk`, restoring the normal ancestor walk.
    #[clap(long = "do-walk", overrides_with = "no_walk")]
    pub do_walk: bool,

    /// Print the disk usage of the reachable objects instead of the commit list.
    /// Value is `human` (default) or `raw` bytes.
    #[clap(long = "disk-usage", value_name = "FORMAT", num_args = 0..=1, default_missing_value = "human", require_equals = true)]
    pub disk_usage: Option<String>,

    /// Paths to limit the commit list after an explicit `--` separator
    #[clap(last = true, value_name = "PATH")]
    pub pathspecs: Vec<String>,

    /// Ordered pre-`--` argv input stream captured by `src/cli.rs` via
    /// `scan_rev_list_inputs` (ADR-RL-06 / RL-06 / RL-07).
    #[clap(skip)]
    pub(crate) scanned_inputs: Option<Vec<RevListInputItem>>,
}

/// Total on-disk size of the selected objects: loose objects use their
/// compressed file size, packed objects their entry size in the pack (no
/// decompression needed).
async fn disk_usage_bytes(commit_ids: &[String], include_objects: bool) -> CliResult<u64> {
    let pack_sizes = pack_disk_sizes();
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    for id in commit_ids {
        let hash = crate::internal::object_format::parse_repo_oid(id)
            .map_err(|error| CliError::fatal(format!("bad object id '{id}': {error}")))?;
        if !seen.insert(hash) {
            continue;
        }
        if include_objects {
            let commit = load_object::<Commit>(&hash)
                .map_err(|error| CliError::fatal(format!("failed to load commit {id}: {error}")))?;
            collect_tree_ids(&commit.tree_id, &mut seen)?;
        }
    }
    Ok(seen
        .into_iter()
        .map(|hash| object_disk_size(&hash, &pack_sizes))
        .sum())
}

fn pack_disk_sizes() -> HashMap<ObjectHash, u64> {
    let mut sizes = HashMap::new();
    let pack_dir = path::objects().join("pack");
    let Ok(entries) = std::fs::read_dir(pack_dir) else {
        return sizes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("idx") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(index) = super::verify_pack_index_v2::parse_idx_v2(&bytes) else {
            continue;
        };
        let pack_path = path.with_extension("pack");
        let Ok(metadata) = std::fs::metadata(&pack_path) else {
            continue;
        };
        let Ok(entry_sizes) = super::verify_pack_decode::pack_entry_sizes(&index, metadata.len())
        else {
            continue;
        };
        sizes.extend(entry_sizes);
    }
    sizes
}

fn object_disk_size(hash: &ObjectHash, pack_sizes: &HashMap<ObjectHash, u64>) -> u64 {
    if let Some(size) = pack_sizes.get(hash) {
        return *size;
    }
    let text = hash.to_string();
    let (dir, rest) = text.split_at(2);
    std::fs::metadata(path::objects().join(dir).join(rest))
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn collect_tree_ids(tree_id: &ObjectHash, seen: &mut HashSet<ObjectHash>) -> CliResult<()> {
    if !seen.insert(*tree_id) {
        return Ok(());
    }
    let tree = load_object::<Tree>(tree_id)
        .map_err(|error| CliError::fatal(format!("failed to load tree {tree_id}: {error}")))?;
    for item in &tree.tree_items {
        if item.mode == TreeItemMode::Tree {
            collect_tree_ids(&item.id, seen)?;
        } else {
            seen.insert(item.id);
        }
    }
    Ok(())
}

/// Render bytes in Git's human form (`KiB`/`MiB`/…, one decimal).
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Validate `--disk-usage=<format>` before any revision resolution or walk (RL-19 / ADR-RL-03).
/// Accepts `human` (Git) and `raw` (retained for LG-23); rejects any other value
/// with Git's U-type diagnostic (`LBR-CLI-002`, exit 129).
pub(super) fn validate_disk_usage_format(format: &str) -> CliResult<()> {
    match format {
        "human" | "raw" => Ok(()),
        other => Err(CliError::fatal(format!(
            "invalid value for '--disk-usage=<format>': '{other}', the only allowed format is 'human'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)),
    }
}

/// Validate `-z` incompatible option combinations before any revision resolution
/// or walk (RL-04 / ADR-RL-04). Rejects combinations Git forbids with U-type
/// `LBR-CLI-002` and exit 129.
pub(super) fn validate_nul_terminated_combinations(args: &RevListArgs) -> CliResult<()> {
    if args.nul_terminated
        && (args.timestamp
            || args.header
            || args.disk_usage.is_some()
            || args.objects_edge
            || args.objects_edge_aggressive
            || args.left_right
            || args.cherry_mark
            || args.cherry)
    {
        return Err(CliError::fatal("-z option used with unsupported option")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129));
    }
    Ok(())
}

pub async fn execute(args: RevListArgs) -> Result<(), String> {
    execute_safe(args, &OutputConfig::default())
        .await
        .map_err(|err| err.render())
}

pub async fn execute_safe(args: RevListArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    // GC-RL-02 / RL-01: validate all count arguments before any commit walk or output.
    let counts = resolve_rev_list_counts(&args)?;
    // GC-RL-02 / RL-19: validate `--disk-usage=<format>` before any revision resolution or walk.
    if let Some(format) = args.disk_usage.as_deref() {
        validate_disk_usage_format(format)?;
    }
    // GC-RL-02 / RL-04: validate `-z` incompatible options before any walk.
    validate_nul_terminated_combinations(&args)?;
    if let Some(order) = args.no_walk.as_deref()
        && !matches!(order, "sorted" | "unsorted")
    {
        return Err(CliError::command_usage(format!(
            "invalid --no-walk order '{order}'; use 'sorted' or 'unsorted'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    // `--count --objects` adds the enumerated objects to a single total, which has
    // no meaning alongside the per-side / cherry-equivalence count buckets of
    // `--left-right` / `--cherry-mark` / `--cherry` (objects carry no side). Git
    // rejects this combination; so does Libra, rather than report an inflated
    // first bucket.
    let want_objects = args.objects || args.objects_edge || args.objects_edge_aggressive;
    if want_objects && args.count && (args.left_right || args.cherry_mark || args.cherry) {
        return Err(CliError::command_usage(
            "rev-list --count with object enumeration (--objects/--objects-edge) cannot be combined with --left-right, --cherry-mark, or --cherry",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("drop --objects, or count without the marked-count modes"));
    }

    let result = resolve_rev_list(&args, counts).await?;

    if let Some(format) = &args.disk_usage {
        let bytes = disk_usage_bytes(&result.commits, args.objects).await?;
        let rendered = match format.as_str() {
            "raw" => bytes.to_string(),
            "human" => human_bytes(bytes),
            other => {
                validate_disk_usage_format(other)?;
                human_bytes(bytes)
            }
        };
        if output.is_json() {
            emit_json_data("rev-list.disk-usage", &rendered, output)?;
        } else {
            println!("{rendered}");
        }
        return Ok(());
    }

    if output.is_json() {
        emit_json_data("rev-list", &result, output)
    } else {
        emit_human_rev_list(output, &result)
    }
}

/// Fallback input stream synthesizer used only when `execute_safe` is invoked
/// directly from Rust without going through `src/cli.rs` (where `scanned_inputs`
/// is always populated from the live argv).
fn synthesize_fallback_inputs(args: &RevListArgs) -> (Vec<RevListInputItem>, bool) {
    let mut items = Vec::new();
    for pat in &args.exclude {
        items.push(RevListInputItem::Exclude {
            pattern: pat.clone(),
            raw: format!("--exclude={pat}"),
        });
    }
    for _ in 0..args.all {
        items.push(RevListInputItem::All);
    }
    for pat in &args.branches {
        items.push(RevListInputItem::Branches {
            pattern: (!pat.is_empty()).then(|| pat.clone()),
            raw: if pat.is_empty() {
                "--branches".to_string()
            } else {
                format!("--branches={pat}")
            },
        });
    }
    for pat in &args.tags {
        items.push(RevListInputItem::Tags {
            pattern: (!pat.is_empty()).then(|| pat.clone()),
            raw: if pat.is_empty() {
                "--tags".to_string()
            } else {
                format!("--tags={pat}")
            },
        });
    }
    for pat in &args.remotes {
        items.push(RevListInputItem::Remotes {
            pattern: (!pat.is_empty()).then(|| pat.clone()),
            raw: if pat.is_empty() {
                "--remotes".to_string()
            } else {
                format!("--remotes={pat}")
            },
        });
    }
    for pat in &args.glob {
        items.push(RevListInputItem::Glob {
            pattern: pat.clone(),
            raw: format!("--glob={pat}"),
        });
    }
    for _ in 0..args.not {
        items.push(RevListInputItem::Not);
    }
    for spec in &args.specs {
        items.push(RevListInputItem::Spec(spec.clone()));
    }
    let saw_dash_dash = !args.pathspecs.is_empty();
    if saw_dash_dash {
        items.push(RevListInputItem::DashDash);
    }
    (items, saw_dash_dash)
}

async fn resolve_rev_list(
    args: &RevListArgs,
    counts: ResolvedRevListCounts,
) -> CliResult<RevListOutput> {
    // Reuse the BRL-03 load-count hook so eligible walker calls can assert
    // exact fixture load counts via `LIBRA_TEST_LOG_COMMITS_LOADED_PATH`.
    log::reset_log_debug_counters();
    let _log_debug_hooks = log::LogDebugHookGuard;

    // RL-05 / RL-06 / ADR-RL-06: use the ordered argv scan produced by `cli.rs`,
    // failing closed if the scanned positional count ever disagrees with clap's
    // parsed `args.specs`.
    let (argv_items, saw_dash_dash) = match &args.scanned_inputs {
        Some(scanned) => {
            let scanned_specs = scanned
                .iter()
                .filter(|item| matches!(item, RevListInputItem::Spec(_)))
                .count();
            if scanned_specs != args.specs.len() {
                return Err(CliError::fatal(format!(
                    "internal error: scanned rev-list positional count ({scanned_specs}) disagrees with parsed specs ({})",
                    args.specs.len()
                ))
                .with_stable_code(StableErrorCode::InternalInvariant));
            }
            let saw_dash_dash = scanned.last() == Some(&RevListInputItem::DashDash);
            (scanned.clone(), saw_dash_dash)
        }
        None => synthesize_fallback_inputs(args),
    };
    let (ordered_rev_items, implicit_paths) =
        classify_positional_specs(&argv_items, saw_dash_dash).await?;

    let mut effective_pathspecs = implicit_paths;
    effective_pathspecs.extend(args.pathspecs.iter().cloned());

    // Whitelist: only a bare single positive tip with options ⊆
    // {max_count/-n, skip, first_parent, date_order} uses the date-priority
    // walker. Everything else stays on the full collect + `sort_rev_list_commits`
    // path so filters cannot early-stop before matching `max_count` results.
    let no_walk = !args.do_walk && args.no_walk.is_some();
    let unsorted = !args.do_walk && args.no_walk.as_deref() == Some("unsorted");
    let plain_specs: Vec<String> = ordered_rev_items
        .iter()
        .filter_map(|item| match item {
            RevListInputItem::Spec(spec) => Some(spec.clone()),
            _ => None,
        })
        .collect();
    let selection = if let Some(tip) =
        date_priority_walker_tip(args, &plain_specs, effective_pathspecs.is_empty())
    {
        collect_date_priority_selection(&tip, args.first_parent, counts.skip, counts.max_count)
            .await?
    } else {
        let (evaluated_inputs, display_inputs) =
            evaluate_ordered_rev_list_inputs(&ordered_rev_items).await?;
        let mut selection = resolve_revision_selection(
            &evaluated_inputs,
            display_inputs,
            args.first_parent,
            no_walk,
        )
        .await?;
        if !unsorted {
            sort_rev_list_commits(&mut selection.commits);
        }
        selection
    };
    let commits = selection.commits;
    let children = build_rev_list_children(&commits);
    let commits = filter_commits_by_pathspecs(commits, &effective_pathspecs).await?;
    let commits = attach_cherry_metadata(commits, &selection.sides);
    let commits = apply_cherry_filters(commits, args)?;
    let time_window = rev_list_time_window(args)?;
    let author_filter = rev_list_author_filter(args);
    let committer_filter = rev_list_committer_filter(args);
    let message_filter = rev_list_message_filter(args).await?;
    let parent_filter = parent_count_filter(args, &counts);

    let mut commits = commits
        .into_iter()
        .filter(|selected| commit_matches_author(&selected.commit, author_filter.as_deref()))
        .filter(|selected| commit_matches_committer(&selected.commit, committer_filter.as_deref()))
        .filter(|selected| commit_matches_message(&selected.commit, message_filter.as_ref()))
        .filter(|selected| commit_matches_time_window(&selected.commit, time_window))
        .filter(|selected| commit_matches_parent_count(&selected.commit, parent_filter))
        .skip(counts.skip)
        .take(counts.max_count.unwrap_or(usize::MAX))
        .collect::<Vec<_>>();
    // `--boundary`: the frontier — the parents of a listed commit that are NOT
    // themselves listed (excluded by a `^spec`/range start, or beyond the
    // `--max-count`/`--skip` cut). Computed from the limited output set so limiting
    // yields the cut point (matching Git), honoring `--first-parent` for parent
    // rewriting, and formatted with the same metadata flags. Computed even under
    // `--count` because Git counts boundary commits in the total. Computed BEFORE the
    // `--reverse` flip so boundary child lists keep the un-reversed traversal order
    // (Git reverses only the output ROWS, not a boundary's child list).
    // `--objects-edge[-aggressive]` emits the excluded frontier commits with a
    // leading `-` (the pack-builder "edge" markers), which is exactly the
    // `--boundary` frontier — so compute it for those flags too.
    let want_objects = args.objects || args.objects_edge || args.objects_edge_aggressive;
    let want_edge = args.objects_edge || args.objects_edge_aggressive;
    let boundary = if args.boundary || want_edge {
        compute_boundary_entries(&commits, args)
    } else {
        Vec::new()
    };

    // `--objects`: enumerate the deduplicated tree + blob objects reachable from
    // the printed commits, in pre-order (root tree, then each subtree before its
    // contents) matching `git rev-list --objects`. Objects shared with excluded
    // commits are dropped and a `-- <pathspec>` limit prunes the walk.
    let object_storage = if want_objects {
        Some(ClientStorage::try_init(path::objects())?)
    } else {
        None
    };
    let mut objects = if let Some(storage) = object_storage.as_ref() {
        // Normalize pathspecs the same way the commit-level filter does
        // (`util::to_workdir_path`) so the object walk compares git-compatible
        // spellings (e.g. `./src`) against the workdir-relative tree paths.
        let normalized_pathspecs: Vec<String> = effective_pathspecs
            .iter()
            .map(|spec| {
                util::to_workdir_path(spec)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        collect_rev_list_objects(
            storage,
            &commits,
            &selection.excluded,
            &normalized_pathspecs,
        )?
    } else {
        Vec::new()
    };
    // `--missing`: probe the enumerated objects in one bounded batch. Storage
    // errors are reported (never treated as "missing"), matching
    // `exist_checked_many`'s contract. Probing existence does not read object
    // payloads and never triggers promisor lazy fetches.
    let mut missing_objects: Vec<String> = Vec::new();
    if let Some(storage) = object_storage.as_ref()
        && !objects.is_empty()
    {
        let hashes: Vec<_> = objects
            .iter()
            .filter_map(|object| crate::internal::object_format::parse_repo_oid(&object.oid).ok())
            .collect();
        let existence = storage.exist_checked_many(&hashes).map_err(|error| {
            CliError::fatal(format!("failed to probe rev-list objects: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let mut present = Vec::with_capacity(objects.len());
        for object in objects.drain(..) {
            let exists = crate::internal::object_format::parse_repo_oid(&object.oid)
                .ok()
                .and_then(|hash| existence.get(&hash).copied())
                .unwrap_or(true);
            if exists {
                present.push(object);
            } else {
                missing_objects.push(object.oid);
            }
        }
        objects = present;
        if !missing_objects.is_empty() {
            match args.missing {
                MissingAction::Error => {
                    return Err(CliError::fatal(format!(
                        "rev-list --objects: {} object(s) are missing from the repository (first: {})",
                        missing_objects.len(),
                        missing_objects[0]
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_hint("restore the missing objects or use --missing=allow-any/print"));
                }
                MissingAction::AllowPromisor => {
                    let unattributed =
                        unattributed_promisor_missing(storage, &missing_objects).await?;
                    if !unattributed.is_empty() {
                        return Err(CliError::fatal(format!(
                            "rev-list --objects: {} missing object(s) cannot be attributed to a promisor remote (first: {})",
                            unattributed.len(),
                            unattributed[0]
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_hint(
                            "restore the missing objects or use --missing=allow-any/print",
                        ));
                    }
                    missing_objects.clear();
                }
                MissingAction::AllowAny => {
                    missing_objects.clear();
                }
                MissingAction::Print => {}
            }
        }
    }

    // `--reverse` reverses the already-limited selection (Git applies commit
    // limiting first, then reverses for output). Order-independent `--count` is
    // unaffected; boundary row placement is handled in `human_lines`.
    if args.reverse {
        commits.reverse();
    }
    let count_fields = if args.count {
        let mut fields = rev_list_count_fields(&commits, args);
        // Git's `--count --boundary` includes the boundary commits, and
        // `--count --objects` counts the enumerated tree/blob objects too; both
        // carry no side, so they fall into the first (total / left) field. The
        // boundary frontier is counted ONLY when the user asked for `--boundary`,
        // not when it was computed solely as `--objects-edge` edge markers (Git
        // counts commits + objects for `--objects-edge`, not the edge commits).
        if let Some(first) = fields.first_mut() {
            if args.boundary {
                *first += boundary.len();
            }
            *first += objects.len();
        }
        fields
    } else {
        Vec::new()
    };
    let entries = if args.count
        || (!args.parents
            && !args.children
            && !args.timestamp
            && !args.left_right
            && !args.cherry_mark
            && !args.cherry)
    {
        None
    } else {
        Some(
            commits
                .iter()
                .map(|selected| RevListEntry {
                    commit: selected.commit.id.to_string(),
                    side: selected.side,
                    cherry_equivalent: (args.cherry_mark || args.cherry)
                        .then_some(selected.cherry_equivalent),
                    parents: if args.parents {
                        selected
                            .commit
                            .parent_commit_ids // SHALLOW-DISPLAY: --parents prints recorded ids
                            .iter()
                            .map(ToString::to_string)
                            .collect()
                    } else {
                        Vec::new()
                    },
                    children: if args.children {
                        children
                            .get(&selected.commit.id.to_string())
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    },
                    timestamp: args
                        .timestamp
                        .then_some(selected.commit.committer.timestamp),
                    boundary: false,
                })
                .collect(),
        )
    };
    let commits = commits
        .iter()
        .map(|selected| selected.commit.id.to_string())
        .collect::<Vec<_>>();
    let total = commits.len();

    Ok(RevListOutput {
        input: selection.input,
        inputs: selection.inputs,
        commits,
        boundary,
        objects,
        missing: missing_objects,
        entries,
        total,
        count_fields,
        count_only: args.count,
        objects_edge: args.objects_edge || args.objects_edge_aggressive,
        no_object_names: args.no_object_names,
        header: args.header,
        nul_terminated: args.nul_terminated,
        parents: args.parents,
        children: args.children,
        timestamp: args.timestamp,
        reverse: args.reverse,
        first_parent: args.first_parent,
        author: args.author.clone(),
        committer: args.committer.clone(),
        grep: args.grep.clone(),
        pathspecs: effective_pathspecs,
        left_right: args.left_right,
        left_only: args.left_only,
        right_only: args.right_only,
        cherry_pick: args.cherry_pick,
        cherry_mark: args.cherry_mark,
        cherry: args.cherry,
        since: args.since.clone(),
        until: args.until.clone(),
        merges: args.merges,
        no_merges: args.no_merges,
        min_parents: counts.min_parents,
        max_parents: counts.max_parents,
        no_min_parents: args.no_min_parents,
        no_max_parents: args.no_max_parents,
        max_count: counts.max_count,
        skip: counts.skip,
    })
}

/// Whitelist tip for the date-priority walker (ADR-BRL-02 / BRL-04).
///
/// Returns `Some(tip)` only when options ⊆ {`max_count`/`-n`, `skip`,
/// `first_parent`, `date_order`} and there is exactly one positive revision tip.
/// Fail-closed: every other `RevListArgs` field keeps the full
/// `sort_rev_list_commits` path so filter-then-limit cannot under-count.
fn date_priority_walker_tip(
    args: &RevListArgs,
    classified_revs: &[String],
    pathspecs_empty: bool,
) -> Option<String> {
    let disallowed = args.count
        || args.objects
        || args.objects_edge
        || args.objects_edge_aggressive
        || args.parents
        || args.children
        || args.timestamp
        || args.boundary
        || args.reverse
        || args.all > 0
        || args.not > 0
        || !args.branches.is_empty()
        || !args.tags.is_empty()
        || !args.remotes.is_empty()
        || !args.glob.is_empty()
        || !args.exclude.is_empty()
        || args.left_right
        || args.left_only
        || args.right_only
        || args.cherry_pick
        || args.cherry_mark
        || args.cherry
        || args.author.is_some()
        || args.committer.is_some()
        || !args.grep.is_empty()
        || args.since.is_some()
        || args.until.is_some()
        || args.merges
        || args.no_merges
        || !args.min_parents.is_empty()
        || !args.max_parents.is_empty()
        || args.no_min_parents
        || args.no_max_parents
        || (!args.do_walk && args.no_walk.is_some())
        || args.disk_usage.is_some()
        || !pathspecs_empty;
    if disallowed {
        return None;
    }
    // `date_order`, `first_parent`, `max_count`, and `skip` are the whitelist.
    single_positive_tip_spec(classified_revs, true)
}

/// Enumerate the tree and blob objects reachable from the printed commits for
/// `--objects`, deduplicated by object id across the whole walk and matching
/// `git rev-list --objects`:
///
/// - Objects reachable from EXCLUDED commits (the parents of a printed commit
///   that are not themselves printed — e.g. the `A` side of `A..B`, or a `^spec`)
///   are pre-marked "uninteresting": their tree closures are loaded into `seen`
///   WITHOUT being emitted, so a range walk emits only the objects new to the
///   included side. The excluded-side seed is tolerant of missing objects (a
///   shallow boundary cannot be walked) — it just pre-marks what it can.
/// - Each printed commit's root tree is then walked in pre-order (the tree
///   itself, then each entry in tree order, recursing into a subtree immediately
///   after emitting it). Gitlink (`TreeItemMode::Commit`) entries are skipped, as
///   Git does. A corrupt/missing tree on the INCLUDED side is a hard error
///   (`LBR-REPO-002`): an object-enumeration plumbing command must not silently
///   emit an incomplete closure.
/// - With a `-- <pathspec>` limit, the walk is pruned to the trees on the path to
///   a pathspec plus everything under a matched pathspec; blobs are emitted only
///   when their path is under a pathspec. The root tree is always emitted (Git
///   does the same), so a pathspec narrows the object set but keeps the root.
///
/// Paths are worktree-relative; a root tree has an empty path (rendered as
/// `<oid> ` with a trailing space).
/// Tracks object enumeration state across all printed commits. `emitted` is the
/// per-oid output-dedup set (each object printed at most once); `fully_walked`
/// records trees whose ENTIRE subtree has already been covered (emitted or marked
/// uninteresting) so traversal can be pruned. The two are kept separate because
/// under a `-- <pathspec>` limit the same tree object can be reached at one path
/// with a narrow scope and at another with a broader scope: deduping emission by
/// itself must NOT prune the second, broader traversal.
struct ObjectWalk {
    emitted: HashSet<ObjectHash>,
    fully_walked: HashSet<ObjectHash>,
    out: Vec<RevListObject>,
}

/// Load an object directly from local storage (honouring `refs/replace/*`),
/// never triggering on-demand promisor lazy fetches.
fn load_local_object<T: ObjectTrait>(
    storage: &ClientStorage,
    hash: &ObjectHash,
) -> Result<T, GitError> {
    let resolved = replace::resolve(*hash);
    let data = storage.get(&resolved)?;
    T::from_bytes(&data.to_vec(), resolved)
}

fn is_git_config_true(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

/// Return all missing OIDs from `missing_objects` (in original order) that are
/// NOT reachable from any remote-tracking ref (`refs/remotes/<name>/*`) of a
/// configured promisor remote (`remote.<name>.promisor=true`).
///
/// Strictly local: reads only commits and trees already in `storage`, never
/// invoking promisor lazy fetches.
async fn unattributed_promisor_missing(
    storage: &ClientStorage,
    missing_objects: &[String],
) -> CliResult<Vec<String>> {
    let entries = ConfigKv::list_all().await.map_err(|error| {
        CliError::fatal(format!("failed to read repository config: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut promisor_by_remote: HashMap<String, bool> = HashMap::new();
    for entry in entries {
        let lower = entry.key.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("remote.")
            && rest.ends_with(".promisor")
        {
            let remote_len = entry.key.len() - "remote.".len() - ".promisor".len();
            if remote_len > 0 {
                let remote_name =
                    entry.key["remote.".len().."remote.".len() + remote_len].to_string();
                promisor_by_remote.insert(remote_name, is_git_config_true(&entry.value));
            }
        }
    }
    let promisor_remotes: Vec<String> = promisor_by_remote
        .into_iter()
        .filter_map(|(name, enabled)| enabled.then_some(name))
        .collect();
    if promisor_remotes.is_empty() {
        return Ok(missing_objects.to_vec());
    }

    let mut unattributed: HashSet<ObjectHash> = missing_objects
        .iter()
        .filter_map(|oid| crate::internal::object_format::parse_repo_oid(oid).ok())
        .collect();
    if unattributed.is_empty() {
        return Ok(Vec::new());
    }

    let mut commit_queue: VecDeque<ObjectHash> = VecDeque::new();
    for remote in &promisor_remotes {
        let branches = Branch::list_branches_result(Some(remote))
            .await
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to list remote tracking branches for '{remote}': {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        for branch in branches {
            commit_queue.push_back(branch.commit);
        }
    }

    let shallow = crate::internal::shallow::ShallowSet::load().map_err(|error| {
        CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(error.hint())
    })?;
    let mut seen_commits: HashSet<ObjectHash> = HashSet::new();
    let mut seen_trees: HashSet<ObjectHash> = HashSet::new();
    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();

    while let Some(commit_id) = commit_queue.pop_front() {
        if !seen_commits.insert(commit_id) {
            continue;
        }
        unattributed.remove(&commit_id);
        if unattributed.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(commit) = load_local_object::<Commit>(storage, &commit_id) else {
            continue;
        };
        tree_queue.push_back(commit.tree_id);
        while let Some(tree_id) = tree_queue.pop_front() {
            if !seen_trees.insert(tree_id) {
                continue;
            }
            unattributed.remove(&tree_id);
            if unattributed.is_empty() {
                return Ok(Vec::new());
            }
            let Ok(tree) = load_local_object::<Tree>(storage, &tree_id) else {
                continue;
            };
            for item in &tree.tree_items {
                match item.mode {
                    TreeItemMode::Tree => {
                        unattributed.remove(&item.id);
                        if unattributed.is_empty() {
                            return Ok(Vec::new());
                        }
                        tree_queue.push_back(item.id);
                    }
                    TreeItemMode::Commit => {}
                    _ => {
                        unattributed.remove(&item.id);
                        if unattributed.is_empty() {
                            return Ok(Vec::new());
                        }
                    }
                }
            }
        }
        for &parent in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
            if !seen_commits.contains(&parent) {
                commit_queue.push_back(parent);
            }
        }
    }

    Ok(missing_objects
        .iter()
        .filter(|oid| {
            crate::internal::object_format::parse_repo_oid(oid)
                .map(|hash| unattributed.contains(&hash))
                .unwrap_or(true)
        })
        .cloned()
        .collect())
}

fn collect_rev_list_objects(
    storage: &ClientStorage,
    commits: &[RevListSelectedCommit],
    excluded_ids: &HashSet<String>,
    pathspecs: &[String],
) -> CliResult<Vec<RevListObject>> {
    let mut walk = ObjectWalk {
        emitted: HashSet::new(),
        fully_walked: HashSet::new(),
        out: Vec::new(),
    };

    // Pre-mark the uninteresting closure from the EXPLICITLY excluded commits
    // (`^spec` / range start / `...` merge base) — their full reachability
    // closure as computed by revision resolution. Each excluded commit's tree
    // closure is marked covered WITHOUT being emitted, so the interesting walk
    // emits only objects new to the included side. Commits merely omitted by
    // `--max-count`/`--skip`/filters are NOT here, so their objects are NOT
    // suppressed (matching Git).
    for id in excluded_ids {
        if let Ok(commit_id) = crate::internal::object_format::parse_repo_oid(id) {
            seed_uninteresting_objects(storage, commit_id, &mut walk);
        }
    }

    let fully_included = pathspecs.is_empty();
    for selected in commits {
        collect_tree_objects(
            storage,
            selected.commit.tree_id,
            String::new(),
            fully_included,
            pathspecs,
            &mut walk,
        )?;
    }
    Ok(walk.out)
}

/// Load an excluded commit and mark its entire tree closure as covered WITHOUT
/// emitting it, so the interesting walk skips objects shared with the excluded
/// side. Tolerant of missing objects (a shallow boundary): it pre-marks what it
/// can and gives up on what it cannot load.
fn seed_uninteresting_objects(
    storage: &ClientStorage,
    commit_id: ObjectHash,
    walk: &mut ObjectWalk,
) {
    let Ok(commit) = load_local_object::<Commit>(storage, &commit_id) else {
        return;
    };
    seed_uninteresting_tree(storage, commit.tree_id, walk);
}

fn seed_uninteresting_tree(storage: &ClientStorage, tree_id: ObjectHash, walk: &mut ObjectWalk) {
    if walk.fully_walked.contains(&tree_id) {
        return;
    }
    // Load BEFORE marking covered: a tree we cannot load must NOT be recorded as
    // uninteresting, otherwise the interesting walk would skip it (returning a
    // truncated listing) instead of raising the corruption error. Trees form a
    // DAG, so deferring the insert cannot cause infinite recursion.
    let Ok(tree) = load_local_object::<Tree>(storage, &tree_id) else {
        return;
    };
    walk.emitted.insert(tree_id);
    walk.fully_walked.insert(tree_id);
    for item in &tree.tree_items {
        match item.mode {
            TreeItemMode::Tree => seed_uninteresting_tree(storage, item.id, walk),
            TreeItemMode::Commit => {} // gitlink — not an object Libra stores
            _ => {
                walk.emitted.insert(item.id);
            }
        }
    }
}

fn collect_tree_objects(
    storage: &ClientStorage,
    tree_id: ObjectHash,
    prefix: String,
    fully_included: bool,
    pathspecs: &[String],
    walk: &mut ObjectWalk,
) -> CliResult<()> {
    // A fully-covered tree (whole subtree already emitted/uninteresting) needs no
    // re-traversal. A merely-`emitted` tree may still need re-walking at a
    // broader pathspec scope, so we do NOT prune on `emitted` alone.
    if walk.fully_walked.contains(&tree_id) {
        return Ok(());
    }
    if walk.emitted.insert(tree_id) {
        walk.out.push(RevListObject {
            oid: tree_id.to_string(),
            path: prefix.clone(),
        });
    }
    // A missing tree cannot be expanded; the caller's `--missing` probe decides
    // whether that is an error, a skipped row, or a `?<oid>` line. The tree
    // itself was already emitted above, so a missing subtree still shows up in
    // the probe. (A corrupt-but-present object also stops the descent; the
    // probe reports it as present, matching Git's "cannot read" behaviour.)
    // Read strictly locally so `--missing` never triggers promisor lazy fetches.
    let Ok(tree) = load_local_object::<Tree>(storage, &tree_id) else {
        return Ok(());
    };
    for item in &tree.tree_items {
        let path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        match item.mode {
            TreeItemMode::Tree => {
                // Descend into a subtree when it is fully included, sits under a
                // pathspec, or is an ancestor of one (so we reach matches below).
                if fully_included || pathspec_descend_tree(&path, pathspecs) {
                    let child_full = fully_included || pathspec_matches(&path, pathspecs);
                    collect_tree_objects(storage, item.id, path, child_full, pathspecs, walk)?;
                }
            }
            // Gitlink/submodule pointer: Git omits these from `--objects`, and the
            // commit object it names is not part of this tree's object closure.
            TreeItemMode::Commit => {}
            _ => {
                if (fully_included || pathspec_matches(&path, pathspecs))
                    && walk.emitted.insert(item.id)
                {
                    walk.out.push(RevListObject {
                        oid: item.id.to_string(),
                        path,
                    });
                }
            }
        }
    }
    // Only a fully-included pass guarantees the whole subtree was emitted; a
    // pathspec-narrowed pass may have skipped siblings, so it must not prune a
    // later broader visit to the same tree object.
    if fully_included {
        walk.fully_walked.insert(tree_id);
    }
    Ok(())
}

/// A path is "under" a pathspec when it equals, or is nested below, one of the
/// limit paths (a trailing `/` on the pathspec is ignored; `.`/`` match all).
fn pathspec_matches(path: &str, pathspecs: &[String]) -> bool {
    pathspecs.iter().any(|spec| {
        let spec = spec.trim_end_matches('/');
        spec.is_empty() || spec == "." || path == spec || path.starts_with(&format!("{spec}/"))
    })
}

/// A tree should be descended into when it is under a pathspec OR an ancestor of
/// one (i.e. some pathspec lives inside it), so the walk reaches matches below
/// while pruning unrelated sibling subtrees.
fn pathspec_descend_tree(path: &str, pathspecs: &[String]) -> bool {
    if path.is_empty() {
        return true; // the root tree is the ancestor of every pathspec
    }
    pathspecs.iter().any(|spec| {
        let spec = spec.trim_end_matches('/');
        spec.is_empty()
            || spec == "."
            || path == spec
            || path.starts_with(&format!("{spec}/"))
            || spec.starts_with(&format!("{path}/"))
    })
}

/// Compute the `--boundary` frontier from the FINAL output set: the parents of a
/// listed commit that are not themselves listed (because they were excluded by a
/// `^spec`/range start, or fall beyond the `--max-count`/`--skip` cut). This matches
/// Git's "parents of returned commits that are not themselves returned" rule, so
/// limiting yields the cut point rather than the original range start.
///
/// All parents (not just first) of a listed commit that are not listed count as
/// boundary commits — verified against `git rev-list --first-parent --boundary`,
/// which marks BOTH parents of a merge at the frontier (the un-walked second parent
/// becomes a boundary). The `--first-parent` effect on the boundary SET is already
/// captured by the smaller output set the walk produces, not by restricting parent
/// selection here. Returns boundary `RevListEntry` rows in committer-date-descending
/// order (id tiebreak), carrying `--parents`/`--children`/`--timestamp` metadata so
/// they format identically to listed commits. Parents that fail to load are skipped.
///
/// Two Git-faithfulness nuances on merges (verified against git 2.x):
/// - `--children`: a boundary's children are derived from the output set (the listed
///   commits naming it as a parent), iterated oldest-first to match Git's order.
/// - `--first-parent --parents`: Git prints NO parents for a boundary that was never
///   entered by the walk (an un-walked second parent); only first-parent boundaries
///   keep their parents.
fn compute_boundary_entries(
    output: &[RevListSelectedCommit],
    args: &RevListArgs,
) -> Vec<RevListEntry> {
    let output_ids: HashSet<String> = output
        .iter()
        .map(|selected| selected.commit.id.to_string())
        .collect();

    // Children for boundary commits must be derived from the OUTPUT set: a boundary
    // commit is by definition NOT in the selected set, so the traversal child map
    // (which only records edges whose parent is selected) would yield none. Here a
    // boundary commit's children are exactly the listed commits that name it as a
    // parent — matching `git rev-list --boundary --children`. The output is iterated
    // in REVERSE (oldest-first) so multi-child boundary lists match Git's ordering.
    let mut boundary_children: HashMap<String, Vec<String>> = HashMap::new();
    if args.children {
        for selected in output.iter().rev() {
            let child_id = selected.commit.id.to_string();
            for parent in &selected.commit.parent_commit_ids {
                // SHALLOW-DISPLAY: --boundary/--children edges among shown commits
                let pid = parent.to_string();
                if !output_ids.contains(&pid) {
                    boundary_children
                        .entry(pid)
                        .or_default()
                        .push(child_id.clone());
                }
            }
        }
    }

    // `--first-parent --parents`: Git rewrites away the parents of a boundary that was
    // never entered by the walk (an un-walked second parent of a merge), printing it
    // bare. Only boundaries reached AS the first parent of a listed commit keep their
    // parents. Without `--first-parent`, every boundary shows its real parents.
    let first_parent_boundary: HashSet<String> = if args.first_parent && args.parents {
        output
            .iter()
            .filter_map(|selected| selected.commit.parent_commit_ids.first()) // SHALLOW-DISPLAY
            .map(ToString::to_string)
            .filter(|pid| !output_ids.contains(pid))
            .collect()
    } else {
        HashSet::new()
    };

    let mut seen = HashSet::new();
    let mut boundary: Vec<Commit> = Vec::new();
    for selected in output {
        for parent in &selected.commit.parent_commit_ids {
            // SHALLOW-DISPLAY: --boundary lists recorded missing-side parents
            let pid = parent.to_string();
            if !output_ids.contains(&pid)
                && seen.insert(pid.clone())
                && let Ok(parent_commit) = load_object::<Commit>(parent)
            {
                boundary.push(parent_commit);
            }
        }
    }
    boundary.sort_by(|a, b| {
        b.committer
            .timestamp
            .cmp(&a.committer.timestamp)
            .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
    });
    boundary
        .into_iter()
        .map(|commit| RevListEntry {
            commit: commit.id.to_string(),
            side: None,
            cherry_equivalent: None,
            parents: if args.parents
                && (!args.first_parent || first_parent_boundary.contains(&commit.id.to_string()))
            {
                commit
                    .parent_commit_ids // SHALLOW-DISPLAY: boundary --parents metadata
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            } else {
                Vec::new()
            },
            children: if args.children {
                boundary_children
                    .get(&commit.id.to_string())
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
            timestamp: args.timestamp.then_some(commit.committer.timestamp),
            boundary: true,
        })
        .collect()
}

/// Snapshot of repository refs used by ordered ref-collection pseudo-options
/// (`--all`, `--branches`, `--tags`, `--remotes`, `--glob`) and `--exclude`
/// (ADR-RL-06 / RL-06 / RL-07).
struct RevListRefInventory {
    head: Option<String>,
    /// `(short_name, oid)` where `short_name` has `refs/heads/` stripped.
    branches: Vec<(String, String)>,
    /// `(short_name, oid)` where `short_name` has `refs/remotes/` stripped (e.g. `origin/main`).
    remotes: Vec<(String, String)>,
    /// `(short_name, oid)` where `short_name` has `refs/tags/` stripped.
    tags: Vec<(String, String)>,
    /// `(full_name, oid)` for all other refs under `refs/` (such as
    /// `refs/replace/*`, `refs/notes/*`, `refs/stash`, and custom `refs/*`).
    extra_refs: Vec<(String, String)>,
}

enum LooseRefTarget {
    Direct(ObjectHash),
    Symbolic(String),
}

fn current_storage_root() -> Option<std::path::PathBuf> {
    if let Some(pinned) = crate::internal::worktree_scope::WorktreeScope::request_scope() {
        return Some(pinned.storage.clone());
    }
    util::try_get_storage_path(None).ok()
}

const MAX_LOOSE_REF_DIR_DEPTH: usize = 128;
const MAX_LOOSE_REF_FILE_BYTES: u64 = 64 * 1024;
const MAX_LOOSE_REF_ENTRIES: usize = 100_000;
const MAX_LOOSE_REF_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_TAG_PEEL_DEPTH: usize = 1024;
const MAX_LOOSE_SYMREF_DEPTH: usize = 16;

#[derive(Debug, Default, Clone, Copy)]
struct RefInventoryNeeds {
    head: bool,
    branches: bool,
    tags: bool,
    remotes: bool,
    all_refs: bool,
}

impl RefInventoryNeeds {
    fn from_items(items: &[RevListInputItem]) -> Self {
        let mut needs = Self::default();
        for item in items {
            match item {
                RevListInputItem::All => {
                    needs.head = true;
                    needs.branches = true;
                    needs.tags = true;
                    needs.remotes = true;
                    needs.all_refs = true;
                }
                RevListInputItem::Glob { .. } => {
                    needs.branches = true;
                    needs.tags = true;
                    needs.remotes = true;
                    needs.all_refs = true;
                }
                RevListInputItem::Branches { .. } => {
                    needs.branches = true;
                }
                RevListInputItem::Tags { .. } => {
                    needs.tags = true;
                }
                RevListInputItem::Remotes { .. } => {
                    needs.remotes = true;
                }
                _ => {}
            }
        }
        needs
    }

    fn any(self) -> bool {
        self.head || self.branches || self.tags || self.remotes || self.all_refs
    }
}

fn is_skippable_loose_ref_err(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
        || crate::utils::beneath::is_beneath_reparse_or_escape_error(err)
}

fn loose_ref_io_error(context: &str, path_desc: &str, err: impl std::fmt::Display) -> CliError {
    CliError::fatal(format!("{context} '{path_desc}': {err}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn collect_loose_refs_under(
    refs_root: &std::fs::File,
    rel_dir: &std::path::Path,
    prefix: &str,
    depth: usize,
    visited_entries: &mut usize,
    total_bytes: &mut usize,
    out: &mut Vec<(String, LooseRefTarget)>,
) -> CliResult<()> {
    if depth > MAX_LOOSE_REF_DIR_DEPTH {
        return Err(loose_ref_io_error(
            "loose ref directory depth exceeds limit",
            prefix,
            format!("depth > {MAX_LOOSE_REF_DIR_DEPTH}"),
        ));
    }
    let dir_fd = match crate::utils::beneath::open_beneath(refs_root, rel_dir) {
        Ok(fd) => fd,
        Err(err) if is_skippable_loose_ref_err(&err) => return Ok(()),
        Err(err) => {
            return Err(loose_ref_io_error(
                "failed to open loose ref directory",
                prefix,
                err,
            ));
        }
    };
    let entries = crate::utils::beneath::read_dir_fd(dir_fd)
        .map_err(|err| loose_ref_io_error("failed to read loose ref directory", prefix, err))?;
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|err| {
            loose_ref_io_error("failed to iterate loose ref directory", prefix, err)
        })?;
        *visited_entries = visited_entries.saturating_add(1);
        if *visited_entries > MAX_LOOSE_REF_ENTRIES {
            return Err(loose_ref_io_error(
                "loose ref inventory exceeds entry limit",
                prefix,
                format!("more than {MAX_LOOSE_REF_ENTRIES} loose ref entries"),
            ));
        }
        *total_bytes = total_bytes.saturating_add(entry.name.len());
        if *total_bytes > MAX_LOOSE_REF_TOTAL_BYTES {
            return Err(loose_ref_io_error(
                "loose ref inventory exceeds memory limit",
                prefix,
                format!("exceeded {MAX_LOOSE_REF_TOTAL_BYTES} bytes"),
            ));
        }
        names.push(entry.name);
    }
    names.sort();

    for file_name in names {
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.ends_with(".lock") {
            continue;
        }
        let child_rel = if rel_dir.as_os_str().is_empty() {
            std::path::PathBuf::from(&file_name)
        } else {
            rel_dir.join(&file_name)
        };
        let full_ref = format!("{prefix}/{name}");
        let stat = match crate::utils::beneath::lstat_beneath(refs_root, &child_rel) {
            Ok(stat) => stat,
            Err(err) if is_skippable_loose_ref_err(&err) => continue,
            Err(err) => {
                return Err(loose_ref_io_error(
                    "failed to stat loose ref",
                    &full_ref,
                    err,
                ));
            }
        };
        if stat.is_symlink {
            continue;
        }
        if stat.is_dir {
            collect_loose_refs_under(
                refs_root,
                &child_rel,
                &full_ref,
                depth + 1,
                visited_entries,
                total_bytes,
                out,
            )?;
        } else if stat.is_file {
            let file =
                match crate::utils::beneath::open_file_beneath_nonblocking(refs_root, &child_rel) {
                    Ok(file) => file,
                    Err(err) if is_skippable_loose_ref_err(&err) => continue,
                    Err(err) => {
                        return Err(loose_ref_io_error(
                            "failed to open loose ref",
                            &full_ref,
                            err,
                        ));
                    }
                };
            let mut raw = Vec::new();
            std::io::Read::read_to_end(
                &mut std::io::Read::take(file, MAX_LOOSE_REF_FILE_BYTES + 1),
                &mut raw,
            )
            .map_err(|err| loose_ref_io_error("failed to read loose ref", &full_ref, err))?;
            if raw.len() as u64 > MAX_LOOSE_REF_FILE_BYTES {
                return Err(loose_ref_io_error(
                    "loose ref file exceeds size limit",
                    &full_ref,
                    format!("larger than {MAX_LOOSE_REF_FILE_BYTES} bytes"),
                ));
            }
            *total_bytes = total_bytes.saturating_add(full_ref.len().saturating_add(raw.len()));
            if *total_bytes > MAX_LOOSE_REF_TOTAL_BYTES {
                return Err(loose_ref_io_error(
                    "loose ref inventory exceeds memory limit",
                    &full_ref,
                    format!("exceeded {MAX_LOOSE_REF_TOTAL_BYTES} bytes"),
                ));
            }
            let Ok(content) = std::str::from_utf8(&raw) else {
                continue;
            };
            let trimmed = content.trim();
            if let Some(sym) = trimmed.strip_prefix("ref:") {
                let target_ref = sym.trim();
                if !target_ref.is_empty() {
                    out.push((full_ref, LooseRefTarget::Symbolic(target_ref.to_string())));
                }
            } else if let Ok(oid) = crate::internal::object_format::parse_repo_oid(trimmed) {
                out.push((full_ref, LooseRefTarget::Direct(oid)));
            }
        }
    }
    Ok(())
}

fn oid_peels_to_commit(
    storage: &ClientStorage,
    oid: ObjectHash,
    ref_name: &str,
) -> CliResult<bool> {
    let mut current = oid;
    let mut visited = HashSet::new();
    for _ in 0..MAX_TAG_PEEL_DEPTH {
        if !visited.insert(current) {
            return Err(CliError::fatal(format!(
                "tag cycle detected while peeling '{ref_name}' at {current}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        match storage.get_object_type(&current) {
            Ok(git_internal::internal::object::types::ObjectType::Commit) => return Ok(true),
            Ok(git_internal::internal::object::types::ObjectType::Tag) => {
                let tag_obj = load_object::<git_internal::internal::object::tag::Tag>(&current)
                    .map_err(|source| {
                        CliError::fatal(format!(
                            "failed to load tag object {current} while peeling '{ref_name}': {source}"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                current = tag_obj.object_hash;
            }
            Ok(_) => return Ok(false),
            Err(source) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect object {current} while peeling '{ref_name}': {source}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }
    Err(CliError::fatal(format!(
        "tag peel depth exceeded {MAX_TAG_PEEL_DEPTH} while peeling '{ref_name}'"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::RepoCorrupt))
}

fn normalize_stored_remote_short_name(remote: &str, name: &str) -> String {
    if let Some(short) = name.strip_prefix("refs/remotes/") {
        short.to_string()
    } else {
        format!("{remote}/{name}")
    }
}

async fn load_stored_remotes_and_namespace_refs(
    load_remotes: bool,
    load_namespace_refs: bool,
) -> CliResult<(Vec<(String, String)>, Vec<(String, ObjectHash)>)> {
    let mut remotes = Vec::new();
    let mut namespace_refs = Vec::new();
    if !load_remotes && !load_namespace_refs {
        return Ok((remotes, namespace_refs));
    }

    match crate::storage::runtime::detect_current_repo_backend().map_err(|source| {
        CliError::fatal(format!("failed to detect repository backend: {source}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            if load_remotes {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to open git store: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let records = store.list_refs(None).await.map_err(|source| {
                    CliError::fatal(format!("failed to list remote branches: {source}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                for rec in records {
                    if let crate::storage::RefKey::RemoteBranch { remote, name } = rec.key
                        && let crate::storage::RefTarget::Direct(commit_str) = rec.target
                    {
                        let commit = crate::internal::object_format::parse_repo_oid(&commit_str)
                            .map_err(|source| {
                                CliError::fatal(format!(
                                    "stored remote branch '{remote}/{name}' has invalid object id '{commit_str}': {source}"
                                ))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                            })?;
                        let short = normalize_stored_remote_short_name(&remote, &name);
                        remotes.push((short, commit.to_string()));
                    }
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

            use crate::internal::model::reference;

            let db = crate::internal::db::get_db_conn_instance().await;
            if load_remotes {
                let rows = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
                    .filter(reference::Column::Remote.is_not_null())
                    .all(&db)
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to list remote branches: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                for row in rows {
                    let Some(commit_str) = row.commit else {
                        continue;
                    };
                    let remote = row.remote.filter(|r| !r.is_empty()).ok_or_else(|| {
                        CliError::fatal("stored remote branch is missing its remote name")
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    let name = row.name.ok_or_else(|| {
                        CliError::fatal(format!(
                            "stored remote branch for '{remote}' is missing its ref name"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    let commit = crate::internal::object_format::parse_repo_oid(&commit_str)
                        .map_err(|source| {
                            CliError::fatal(format!(
                                "stored remote branch '{remote}/{name}' has invalid object id '{commit_str}': {source}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        })?;
                    let short = normalize_stored_remote_short_name(&remote, &name);
                    remotes.push((short, commit.to_string()));
                }
            }

            if load_namespace_refs {
                let ns_rows =
                    crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(&db)
                        .await
                        .map_err(|source| {
                            CliError::fatal(format!(
                                "failed to list namespace references: {source}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                        })?;
                for entry in ns_rows {
                    let full = entry.full_refname();
                    let oid = crate::internal::object_format::parse_repo_oid(&entry.target_oid)
                        .map_err(|source| {
                            CliError::fatal(format!(
                                "namespace reference '{full}' has invalid object id '{}': {source}",
                                entry.target_oid
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        })?;
                    namespace_refs.push((full, oid));
                }
            }
        }
    }

    Ok((remotes, namespace_refs))
}

fn route_loose_ref(
    full: String,
    oid_str: String,
    branches: &mut Vec<(String, String)>,
    remotes: &mut Vec<(String, String)>,
    tags: &mut Vec<(String, String)>,
    extra_refs: &mut Vec<(String, String)>,
) {
    if let Some(short) = full.strip_prefix("refs/heads/") {
        branches.push((short.to_string(), oid_str));
    } else if let Some(short) = full.strip_prefix("refs/remotes/") {
        remotes.push((short.to_string(), oid_str));
    } else if let Some(short) = full.strip_prefix("refs/tags/") {
        tags.push((short.to_string(), oid_str));
    } else {
        extra_refs.push((full, oid_str));
    }
}

impl RevListRefInventory {
    async fn load(needs: RefInventoryNeeds) -> CliResult<Self> {
        let head = if needs.head {
            Head::current_commit_result()
                .await
                .map_err(|source| {
                    CliError::fatal(format!("failed to resolve HEAD: {source}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .map(|oid| oid.to_string())
        } else {
            None
        };

        let mut branches: Vec<(String, String)> = if needs.branches {
            Branch::list_branches_result(None)
                .await
                .map_err(|source| {
                    CliError::fatal(format!("failed to list branches: {source}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .into_iter()
                .map(|branch| (branch.name, branch.commit.to_string()))
                .collect()
        } else {
            Vec::new()
        };

        let (mut remotes, db_extra_refs) =
            load_stored_remotes_and_namespace_refs(needs.remotes, needs.all_refs).await?;

        let mut tags: Vec<(String, String)> = if needs.tags {
            tag::list()
                .await
                .map_err(|source| {
                    CliError::fatal(format!("failed to list tags: {source}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .into_iter()
                .map(|t| {
                    let short = t
                        .name
                        .strip_prefix("refs/tags/")
                        .unwrap_or(&t.name)
                        .to_string();
                    let oid = match &t.object {
                        tag::TagObject::Commit(commit) => commit.id,
                        tag::TagObject::Tag(tag_obj) => tag_obj.id,
                        tag::TagObject::Tree(tree) => tree.id,
                        tag::TagObject::Blob(blob) => blob.id,
                    };
                    (short, oid.to_string())
                })
                .collect()
        } else {
            Vec::new()
        };

        // Enumerate requested namespaces under `<storage>/refs/` (and DB-stored
        // `namespace_reference` rows when `all_refs` is requested).
        let mut known_full: HashMap<String, String> = HashMap::new();
        for (short, oid) in &branches {
            known_full.insert(format!("refs/heads/{short}"), oid.clone());
        }
        for (short, oid) in &remotes {
            known_full.insert(format!("refs/remotes/{short}"), oid.clone());
        }
        for (short, oid) in &tags {
            known_full.insert(format!("refs/tags/{short}"), oid.clone());
        }

        let obj_storage = ClientStorage::try_init(path::objects()).ok();
        let mut extra_refs = Vec::new();
        for (full, oid) in db_extra_refs {
            if known_full.contains_key(&full) {
                continue;
            }
            if let Some(storage) = obj_storage.as_ref()
                && !oid_peels_to_commit(storage, oid, &full)?
            {
                continue;
            }
            let oid_str = oid.to_string();
            known_full.insert(full.clone(), oid_str.clone());
            extra_refs.push((full, oid_str));
        }

        if let Some(storage_root) = current_storage_root() {
            let refs_dir = storage_root.join("refs");
            let refs_root_opt = match std::fs::symlink_metadata(&refs_dir) {
                Ok(meta) if meta.file_type().is_symlink() => None,
                Ok(_) => match crate::utils::beneath::open_root(&refs_dir) {
                    Ok(root) => Some(root),
                    Err(err) if is_skippable_loose_ref_err(&err) => None,
                    Err(err) => {
                        return Err(loose_ref_io_error(
                            "failed to open loose refs directory",
                            "refs",
                            err,
                        ));
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(loose_ref_io_error(
                        "failed to stat loose refs directory",
                        "refs",
                        err,
                    ));
                }
            };

            if let Some(refs_root) = refs_root_opt {
                let mut loose_raw = Vec::new();
                let mut visited_entries: usize = 0;
                let mut total_bytes: usize = 0;
                if needs.all_refs {
                    collect_loose_refs_under(
                        &refs_root,
                        std::path::Path::new(""),
                        "refs",
                        0,
                        &mut visited_entries,
                        &mut total_bytes,
                        &mut loose_raw,
                    )?;
                } else {
                    if needs.branches {
                        collect_loose_refs_under(
                            &refs_root,
                            std::path::Path::new("heads"),
                            "refs/heads",
                            0,
                            &mut visited_entries,
                            &mut total_bytes,
                            &mut loose_raw,
                        )?;
                    }
                    if needs.remotes {
                        collect_loose_refs_under(
                            &refs_root,
                            std::path::Path::new("remotes"),
                            "refs/remotes",
                            0,
                            &mut visited_entries,
                            &mut total_bytes,
                            &mut loose_raw,
                        )?;
                    }
                    if needs.tags {
                        collect_loose_refs_under(
                            &refs_root,
                            std::path::Path::new("tags"),
                            "refs/tags",
                            0,
                            &mut visited_entries,
                            &mut total_bytes,
                            &mut loose_raw,
                        )?;
                    }
                }

                let mut loose_direct: BTreeMap<String, ObjectHash> = BTreeMap::new();
                let mut loose_sym: Vec<(String, String)> = Vec::new();
                for (full, target) in loose_raw {
                    match target {
                        LooseRefTarget::Direct(oid) => {
                            loose_direct.insert(full, oid);
                        }
                        LooseRefTarget::Symbolic(sym_target) => {
                            loose_sym.push((full, sym_target));
                        }
                    }
                }
                loose_sym.sort_by(|a, b| a.0.cmp(&b.0));

                for (full, oid) in &loose_direct {
                    if known_full.contains_key(full) {
                        continue;
                    }
                    if let Some(storage) = obj_storage.as_ref()
                        && !oid_peels_to_commit(storage, *oid, full)?
                    {
                        continue;
                    }
                    let oid_str = oid.to_string();
                    known_full.insert(full.clone(), oid_str.clone());
                    route_loose_ref(
                        full.clone(),
                        oid_str,
                        &mut branches,
                        &mut remotes,
                        &mut tags,
                        &mut extra_refs,
                    );
                }

                let sym_map: HashMap<String, String> = loose_sym.iter().cloned().collect();
                for (full, initial_target) in loose_sym {
                    if known_full.contains_key(&full) {
                        continue;
                    }
                    let mut current = initial_target;
                    let mut visited_syms = HashSet::new();
                    visited_syms.insert(full.clone());
                    let mut resolved_oid: Option<ObjectHash> = None;
                    for _ in 0..MAX_LOOSE_SYMREF_DEPTH {
                        if let Some(oid) = loose_direct.get(&current) {
                            resolved_oid = Some(*oid);
                            break;
                        }
                        if let Some(oid_str) = known_full.get(&current)
                            && let Ok(oid) = crate::internal::object_format::parse_repo_oid(oid_str)
                        {
                            resolved_oid = Some(oid);
                            break;
                        }
                        if !visited_syms.insert(current.clone()) {
                            break;
                        }
                        if let Some(next) = sym_map.get(&current) {
                            current = next.clone();
                        } else {
                            break;
                        }
                    }
                    if let Some(oid) = resolved_oid {
                        if let Some(storage) = obj_storage.as_ref()
                            && !oid_peels_to_commit(storage, oid, &full)?
                        {
                            continue;
                        }
                        let oid_str = oid.to_string();
                        known_full.insert(full.clone(), oid_str.clone());
                        route_loose_ref(
                            full,
                            oid_str,
                            &mut branches,
                            &mut remotes,
                            &mut tags,
                            &mut extra_refs,
                        );
                    }
                }
            }
        }

        branches.sort_by(|a, b| a.0.cmp(&b.0));
        branches.dedup_by(|a, b| a.0 == b.0);
        remotes.sort_by(|a, b| a.0.cmp(&b.0));
        remotes.dedup_by(|a, b| a.0 == b.0);
        tags.sort_by(|a, b| a.0.cmp(&b.0));
        tags.dedup_by(|a, b| a.0 == b.0);
        extra_refs.sort_by(|a, b| a.0.cmp(&b.0));
        extra_refs.dedup_by(|a, b| a.0 == b.0);

        Ok(Self {
            head,
            branches,
            remotes,
            tags,
            extra_refs,
        })
    }

    fn all_full_refs(&self) -> Vec<(String, String)> {
        let mut refs = Vec::new();
        if let Some(head_oid) = &self.head {
            refs.push(("HEAD".to_string(), head_oid.clone()));
        }
        refs.extend(self.refs_under_refs_namespace());
        refs
    }

    fn refs_under_refs_namespace(&self) -> Vec<(String, String)> {
        let mut refs = Vec::new();
        for (short, oid) in &self.branches {
            refs.push((format!("refs/heads/{short}"), oid.clone()));
        }
        for (short, oid) in &self.remotes {
            refs.push((format!("refs/remotes/{short}"), oid.clone()));
        }
        for (short, oid) in &self.tags {
            refs.push((format!("refs/tags/{short}"), oid.clone()));
        }
        for (full, oid) in &self.extra_refs {
            refs.push((full.clone(), oid.clone()));
        }
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        refs.dedup_by(|a, b| a.0 == b.0);
        refs
    }
}

fn ref_is_excluded(name: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pattern| wildmatch(pattern, name))
}

/// Evaluate ordered revision inputs (`--not`, `--exclude`, `--all`,
/// `--branches`, `--tags`, `--remotes`, `--glob`, and positional revision
/// specs) into polarity-resolved [`EvaluatedRevInput`] entries (ADR-RL-06).
async fn evaluate_ordered_rev_list_inputs(
    items: &[RevListInputItem],
) -> CliResult<(Vec<EvaluatedRevInput>, Vec<String>)> {
    let needs = RefInventoryNeeds::from_items(items);
    let inventory = if needs.any() {
        Some(RevListRefInventory::load(needs).await?)
    } else {
        None
    };

    let mut negated = false;
    let mut pending_excludes: Vec<String> = Vec::new();
    let mut evaluated: Vec<EvaluatedRevInput> = Vec::new();
    let mut display_inputs: Vec<String> = Vec::new();
    let mut saw_revision_source = false;

    for item in items {
        match item {
            RevListInputItem::Not => {
                negated = !negated;
            }
            RevListInputItem::Exclude { pattern, .. } => {
                pending_excludes.push(pattern.clone());
            }
            RevListInputItem::All => {
                saw_revision_source = true;
                if let Some(inv) = inventory.as_ref() {
                    for (full_name, oid) in inv.all_full_refs() {
                        if !ref_is_excluded(&full_name, &pending_excludes) {
                            display_inputs.push(if negated {
                                format!("^{oid}")
                            } else {
                                oid.clone()
                            });
                            evaluated.push(EvaluatedRevInput::Single { spec: oid, negated });
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevListInputItem::Branches { pattern, .. } => {
                saw_revision_source = true;
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.branches {
                        if wildmatch(&glob, short) && !ref_is_excluded(short, &pending_excludes) {
                            display_inputs.push(if negated {
                                format!("^{oid}")
                            } else {
                                oid.clone()
                            });
                            evaluated.push(EvaluatedRevInput::Single {
                                spec: oid.clone(),
                                negated,
                            });
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevListInputItem::Tags { pattern, .. } => {
                saw_revision_source = true;
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.tags {
                        if wildmatch(&glob, short) && !ref_is_excluded(short, &pending_excludes) {
                            display_inputs.push(if negated {
                                format!("^{oid}")
                            } else {
                                oid.clone()
                            });
                            evaluated.push(EvaluatedRevInput::Single {
                                spec: oid.clone(),
                                negated,
                            });
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevListInputItem::Remotes { pattern, .. } => {
                saw_revision_source = true;
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.remotes {
                        if wildmatch(&glob, short) && !ref_is_excluded(short, &pending_excludes) {
                            display_inputs.push(if negated {
                                format!("^{oid}")
                            } else {
                                oid.clone()
                            });
                            evaluated.push(EvaluatedRevInput::Single {
                                spec: oid.clone(),
                                negated,
                            });
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevListInputItem::Glob { pattern, .. } => {
                saw_revision_source = true;
                let glob = normalize_full_ref_glob(pattern);
                if let Some(inv) = inventory.as_ref() {
                    for (full_name, oid) in inv.refs_under_refs_namespace() {
                        if wildmatch(&glob, &full_name)
                            && !ref_is_excluded(&full_name, &pending_excludes)
                        {
                            display_inputs.push(if negated {
                                format!("^{oid}")
                            } else {
                                oid.clone()
                            });
                            evaluated.push(EvaluatedRevInput::Single { spec: oid, negated });
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevListInputItem::Spec(raw) => {
                saw_revision_source = true;
                display_inputs.push(raw.clone());
                match parse_revision_term(raw) {
                    RevisionTerm::Include(spec) => {
                        evaluated.push(EvaluatedRevInput::Single {
                            spec: spec.to_string(),
                            negated,
                        });
                    }
                    RevisionTerm::Exclude(spec) => {
                        evaluated.push(EvaluatedRevInput::Single {
                            spec: spec.to_string(),
                            negated: !negated,
                        });
                    }
                    RevisionTerm::Range { start, end } => {
                        evaluated.push(EvaluatedRevInput::Single {
                            spec: end.to_string(),
                            negated,
                        });
                        evaluated.push(EvaluatedRevInput::Single {
                            spec: start.to_string(),
                            negated: !negated,
                        });
                    }
                    RevisionTerm::Symmetric { left, right } => {
                        evaluated.push(EvaluatedRevInput::Symmetric {
                            left: left.to_string(),
                            right: right.to_string(),
                            negated,
                        });
                    }
                }
            }
            RevListInputItem::Opt { .. } | RevListInputItem::DashDash => {}
        }
    }

    if !saw_revision_source {
        display_inputs.push("HEAD".to_string());
        evaluated.push(EvaluatedRevInput::Single {
            spec: "HEAD".to_string(),
            negated,
        });
    }

    Ok((evaluated, display_inputs))
}

fn rev_list_count_fields(commits: &[RevListSelectedCommit], args: &RevListArgs) -> Vec<usize> {
    if args.left_right && (args.cherry_mark || args.cherry) {
        return vec![
            side_count(commits, rev_list_spec::RevListSide::Left, false),
            side_count(commits, rev_list_spec::RevListSide::Right, false),
            commits
                .iter()
                .filter(|selected| selected.cherry_equivalent)
                .count(),
        ];
    }

    if args.left_right {
        return vec![
            side_total(commits, rev_list_spec::RevListSide::Left),
            side_total(commits, rev_list_spec::RevListSide::Right),
        ];
    }

    if args.cherry_mark || args.cherry {
        return vec![
            commits
                .iter()
                .filter(|selected| !selected.cherry_equivalent)
                .count(),
            commits
                .iter()
                .filter(|selected| selected.cherry_equivalent)
                .count(),
        ];
    }

    vec![commits.len()]
}

fn side_total(commits: &[RevListSelectedCommit], side: rev_list_spec::RevListSide) -> usize {
    commits
        .iter()
        .filter(|selected| selected.side == Some(side))
        .count()
}

fn side_count(
    commits: &[RevListSelectedCommit],
    side: rev_list_spec::RevListSide,
    cherry_equivalent: bool,
) -> usize {
    commits
        .iter()
        .filter(|selected| {
            selected.side == Some(side) && selected.cherry_equivalent == cherry_equivalent
        })
        .count()
}

#[cfg(test)]
#[path = "rev_list_output_tests.rs"]
mod output_tests;
#[cfg(test)]
#[path = "rev_list_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "rev_list_write_tests.rs"]
mod write_tests;
