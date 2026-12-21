//! Compare two commit ranges (e.g., two versions of a rebase branch).

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    io::IsTerminal,
    path::{Path, PathBuf},
    rc::Rc,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};
use serde::Serialize;
use similar::{ChangeTag, TextDiff};

use crate::{
    command::{
        diff::{self, DiffAlgorithm, DiffArgs, DiffFileStat, options::load_diff_color_palette},
        load_object,
        merge::{MergeTreeEntry, merge_input_is_binary},
        merge_tree::VirtualMergedTree,
        rename_detect::{
            BlobEvidence, BlobKind, BlobRef, ContentOutcome, RenameContentSource,
            RenameDetectConfig, RenameSnapshot, SkipReason, match_pairs,
        },
    },
    internal::{
        config::{LocalIdentityTarget, read_cascaded_config_value_strict},
        notes::{DEFAULT_NOTES_REF, NotesError, normalize_notes_ref, show as show_note},
        shallow::ShallowSet,
    },
    utils::{
        client_storage::{ClientStorage, ObjectReadFailure},
        error::{CliError, CliResult, StableErrorCode},
        git_color::{GitColorWhen, parse_git_color, parse_git_color_when},
        output::{ColorChoice, OutputConfig, emit_json_data, explicit_color_active},
        pager::Pager,
        text::short_display_hash,
        util,
    },
};

/// Hard cap on commits compared per side in `range-diff` to bound the $O(N^3)$
/// bipartite matching matrix memory and runtime.
const MAX_COMMITS_PER_SIDE: usize = 256;
/// Maximum in-range candidate nodes discovered prior to full exclusion settlement.
const MAX_INCLUDED_WALK_COMMITS: usize = MAX_COMMITS_PER_SIDE * 4;
/// Hard cap on distinct commits loaded during a single side's bounded range walk.
const MAX_RANGE_TRAVERSAL_COMMITS: usize = 32_768;
/// Extra excluded-only pops retained after all interesting tips settle (matches Git's clock-skew slop).
const CLOCK_SKEW_SLOP: usize = 5;
/// Maximum pre-diff changed-blob load cost inspected per commit (32 MiB).
const MAX_COMMIT_DIFF_BLOB_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum normalized patch bytes retained per commit (8 MiB).
const MAX_PATCH_BYTES_PER_COMMIT: usize = 8 * 1024 * 1024;
/// Maximum aggregate normalized patch bytes retained across both ranges (64 MiB).
const MAX_TOTAL_PATCH_BYTES: usize = 64 * 1024 * 1024;
/// Maximum changed subtree entries inspected by pre-diff blob budget walk.
const MAX_COMMIT_DIFF_TREE_ENTRIES: usize = 100_000;
/// Maximum tree nesting depth allowed during pre-diff blob budget walk.
const MAX_COMMIT_DIFF_TREE_DEPTH: usize = 256;
/// Maximum number of parent commits merged during `--remerge-diff`.
pub(crate) const MAX_REMERGE_PARENTS: usize = 64;
/// Maximum byte size of a single commit or tree metadata object loaded by `range-diff`.
pub(crate) const MAX_RANGE_DIFF_METADATA_OBJECT_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum cumulative byte size of parent commits loaded for a `--remerge-diff` merge commit.
pub(crate) const MAX_REMERGE_PARENT_COMMIT_BYTES: u64 = 32 * 1024 * 1024;
/// ANSI reset sequence matching Git output.
const ANSI_RESET: &str = "\x1b[m";
/// Sentinel stored by clap when bare `--abbrev` is passed without `=<n>`.
const BARE_ABBREV_SENTINEL: &str = "\0";

/// `--help` examples shown in `libra range-diff --help` output.
pub const RANGE_DIFF_EXAMPLES: &str = "\
EXAMPLES:
    libra range-diff main...topic-v2            Compare topic branches sharing a base
    libra range-diff main..v1 main..v2          Compare two explicit commit ranges
    libra range-diff base v1 v2                 Compare base..v1 against base..v2
    libra range-diff --creation-factor=80 v1...v2
                                                Prefer pairing divergent commits over delete+add
    libra range-diff --abbrev=10 v1...v2        Show ten-character object IDs
    libra range-diff --stat v1...v2             Show normalized-patch diffstat only
    libra range-diff --left-only v1...v2        Omit commits unique to the right range
    libra range-diff --no-dual-color v1...v2    Render outer diff colors without dim/bold inner lines";

/// Compare two versions of a commit series (such as rebased branches).
#[derive(Parser, Debug, Default, Clone)]
#[command(after_help = RANGE_DIFF_EXAMPLES)]
pub struct RangeDiffArgs {
    /// Weight of creation/deletion cost relative to diff size as a percentage (default: 60).
    #[clap(long = "creation-factor", value_name = "PERCENT", default_value_t = 60)]
    pub creation_factor: u32,

    /// Abbreviate object IDs to at least <n> hex characters (default 7; 0 shows full IDs).
    #[clap(
        long = "abbrev",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = BARE_ABBREV_SENTINEL,
        value_name = "n",
        overrides_with = "no_abbrev"
    )]
    pub abbrev: Option<String>,

    /// Show full object IDs (equivalent to --abbrev=0).
    #[clap(long = "no-abbrev", overrides_with = "abbrev")]
    pub no_abbrev: bool,

    /// Highlight both outer and inner diff changes with dual colors (default).
    #[clap(long = "dual-color", overrides_with = "no_dual_color")]
    pub dual_color: bool,

    /// Use simple single-layer diff colors instead of dual-color highlighting.
    #[clap(long = "no-dual-color", overrides_with = "dual_color")]
    pub no_dual_color: bool,

    /// Only show commits and differences belonging to the first range.
    #[clap(long = "left-only")]
    pub left_only: bool,

    /// Only show commits and differences belonging to the second range.
    #[clap(long = "right-only")]
    pub right_only: bool,

    /// Include commit notes when comparing patches (optional REF defaults to refs/notes/commits).
    #[clap(
        long = "notes",
        value_name = "REF",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true,
        overrides_with = "no_notes"
    )]
    pub notes: Option<String>,

    /// Do not include commit notes when comparing patches.
    #[clap(long = "no-notes", overrides_with = "notes")]
    pub no_notes: bool,

    /// Control how merge commits in the compared ranges are processed (off, first-parent, remerge).
    #[clap(long = "diff-merges", value_name = "STYLE")]
    pub diff_merges: Option<String>,

    /// Shorthand for --diff-merges=remerge: diff merges against their remerged parent tree.
    #[clap(long = "remerge-diff")]
    pub remerge_diff: bool,

    /// Suppress diff-of-diffs output and print only commit correspondence lines.
    #[clap(short = 's', long = "no-patch", overrides_with = "stat")]
    pub no_patch: bool,

    /// Show a diffstat of the two normalized patches instead of the patch body.
    #[clap(long = "stat", overrides_with = "no_patch")]
    pub stat: bool,

    /// Revisions or ranges to compare (`<rev1>...<rev2>`, `<range1> <range2>`, or `<base> <rev1> <rev2>`).
    #[clap(value_name = "REV", required = true)]
    pub revisions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeDiffAbbrev {
    Default,
    Width(usize),
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffMergeStyle {
    Off,
    FirstParent,
    Remerge,
}

#[derive(Debug, Clone)]
struct CommitRangeSpec {
    include: ObjectHash,
    exclude: ObjectHash,
}

#[derive(Debug, Clone)]
struct CollectedCommit {
    id: ObjectHash,
    subject: String,
    scored_lines: usize,
    normalized_text: String,
}

#[derive(Debug, Clone, Copy)]
struct PatchByteBudget {
    per_commit_limit: usize,
    total_limit: usize,
    total_used: usize,
}

impl Default for PatchByteBudget {
    fn default() -> Self {
        Self {
            per_commit_limit: MAX_PATCH_BYTES_PER_COMMIT,
            total_limit: MAX_TOTAL_PATCH_BYTES,
            total_used: 0,
        }
    }
}

struct PatchBuilder<'a> {
    budget: &'a mut PatchByteBudget,
    commit_bytes: usize,
    scored_lines: usize,
    text: String,
}

impl<'a> PatchBuilder<'a> {
    fn new(budget: &'a mut PatchByteBudget) -> Self {
        Self {
            budget,
            commit_bytes: 0,
            scored_lines: 0,
            text: String::new(),
        }
    }

    fn push_line(&mut self, line: &str) -> CliResult<()> {
        let added = line.len().saturating_add(1);
        if self.commit_bytes.saturating_add(added) > self.budget.per_commit_limit {
            return Err(CliError::fatal(format!(
                "range-diff normalized patch exceeds maximum per-commit limit of {} bytes",
                self.budget.per_commit_limit
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
        if self.budget.total_used.saturating_add(added) > self.budget.total_limit {
            return Err(CliError::fatal(format!(
                "range-diff normalized patches exceed maximum aggregate limit of {} bytes",
                self.budget.total_limit
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
        self.commit_bytes += added;
        self.budget.total_used += added;
        if is_scored_range_diff_line(line) {
            self.scored_lines += 1;
        }
        self.text.push_str(line);
        self.text.push('\n');
        Ok(())
    }

    fn finish(self) -> (usize, String) {
        (self.scored_lines, self.text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorrespondenceKind {
    Equal,
    Modified,
    Deleted,
    Added,
}

impl CorrespondenceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Equal => "equal",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Added => "added",
        }
    }

    fn marker(self) -> char {
        match self {
            Self::Equal => '=',
            Self::Modified => '!',
            Self::Deleted => '<',
            Self::Added => '>',
        }
    }
}

#[derive(Debug, Clone)]
struct RangeDiffEntry {
    kind: CorrespondenceKind,
    left_index: Option<usize>,
    left_id: Option<ObjectHash>,
    right_index: Option<usize>,
    right_id: Option<ObjectHash>,
    subject: String,
    diff_lines: Vec<DiffOfDiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffOfDiffLine {
    HunkHeader(Option<String>),
    Context(String),
    Delete(String),
    Insert(String),
}

#[derive(Debug, Serialize)]
struct RangeDiffJsonOutput {
    creation_factor: u32,
    entries: Vec<RangeDiffJsonEntry>,
}

#[derive(Debug, Serialize)]
struct RangeDiffJsonEntry {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    left_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right_commit: Option<String>,
    subject: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    patch_diff: Vec<String>,
}

#[derive(Debug, Clone)]
struct RangeDiffColors {
    old: String,
    new: String,
    frag: String,
    commit: String,
}

pub async fn execute(args: RangeDiffArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point returning structured [`CliError`] for unified exit/error handling.
pub async fn execute_safe(args: RangeDiffArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let abbrev = parse_range_diff_abbrev(&args)?;

    let diff_merge_style = parse_diff_merge_style(&args)?;
    let (left_spec, right_spec) = resolve_range_specs(&args.revisions).await?;
    let notes_ref = resolve_notes_ref(&args)?;
    let dual_color = args.dual_color || !args.no_dual_color;

    let shallow = ShallowSet::load().map_err(|err| {
        CliError::fatal(format!("failed to load shallow boundary state: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    let left_commits = collect_range_commits(&left_spec, &shallow, diff_merge_style)?;
    let right_commits = collect_range_commits(&right_spec, &shallow, diff_merge_style)?;

    let mut patch_budget = PatchByteBudget::default();
    let mut left_collected = Vec::with_capacity(left_commits.len());
    for commit in left_commits {
        left_collected.push(
            normalize_commit_patch(
                &commit,
                notes_ref.as_deref(),
                diff_merge_style,
                &mut patch_budget,
            )
            .await?,
        );
    }
    let mut right_collected = Vec::with_capacity(right_commits.len());
    for commit in right_commits {
        right_collected.push(
            normalize_commit_patch(
                &commit,
                notes_ref.as_deref(),
                diff_merge_style,
                &mut patch_budget,
            )
            .await?,
        );
    }

    let entries = match_commit_series(
        &left_collected,
        &right_collected,
        args.creation_factor,
        args.left_only,
        args.right_only,
        args.no_patch && !args.stat,
    );

    if output.is_json() {
        let json = build_json_output(args.creation_factor, &entries);
        return emit_json_data("range-diff", &json, output);
    }

    if output.quiet {
        return Ok(());
    }

    let use_color = resolve_range_diff_color(output).await?;
    let colors = if use_color {
        Some(load_range_diff_colors().await)
    } else {
        None
    };

    let all_oids: Vec<ObjectHash> = left_collected
        .iter()
        .chain(right_collected.iter())
        .map(|c| c.id)
        .collect();
    let short_len = compute_oid_display_len(&all_oids, abbrev);
    let idx_width = left_collected
        .len()
        .max(right_collected.len())
        .max(1)
        .to_string()
        .len();

    let mut pager = Pager::with_config(output)?;
    for entry in &entries {
        let header = format_entry_header(entry, idx_width, short_len, colors.as_ref());
        pager.write_line(&header)?;
        if args.stat {
            let insertions = entry
                .diff_lines
                .iter()
                .filter(|line| matches!(line, DiffOfDiffLine::Insert(_)))
                .count();
            let deletions = entry
                .diff_lines
                .iter()
                .filter(|line| matches!(line, DiffOfDiffLine::Delete(_)))
                .count();
            let stat = diff::render::format_range_diff_stat_output(insertions, deletions);
            for line in stat.lines() {
                pager.write_line(&format!("    {line}"))?;
            }
        } else {
            for line in &entry.diff_lines {
                let formatted = format_diff_of_diff_line(line, colors.as_ref(), dual_color);
                pager.write_line(&formatted)?;
            }
        }
    }
    pager.finish()?;

    Ok(())
}

fn parse_range_diff_abbrev(args: &RangeDiffArgs) -> CliResult<RangeDiffAbbrev> {
    if args.no_abbrev {
        return Ok(RangeDiffAbbrev::Full);
    }
    let Some(raw) = args.abbrev.as_deref() else {
        return Ok(RangeDiffAbbrev::Default);
    };
    if raw == BARE_ABBREV_SENTINEL {
        return Ok(RangeDiffAbbrev::Default);
    }
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CliError::command_usage(
            "option `abbrev' expects a numerical value",
        ));
    }
    let parsed = raw.parse::<usize>().map_err(|_| {
        CliError::command_usage("option `abbrev' expects a numerical value")
    })?;
    if parsed == 0 {
        Ok(RangeDiffAbbrev::Full)
    } else {
        Ok(RangeDiffAbbrev::Width(parsed))
    }
}

fn parse_diff_merge_style(args: &RangeDiffArgs) -> CliResult<DiffMergeStyle> {
    if args.remerge_diff {
        if let Some(style) = &args.diff_merges
            && !matches!(style.as_str(), "remerge" | "r")
        {
            return Err(CliError::command_usage(format!(
                "--remerge-diff conflicts with --diff-merges={style}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return Ok(DiffMergeStyle::Remerge);
    }

    let Some(raw) = args.diff_merges.as_deref() else {
        return Ok(DiffMergeStyle::Off);
    };
    match raw {
        "off" | "none" => Ok(DiffMergeStyle::Off),
        "first-parent" | "1" | "m" => Ok(DiffMergeStyle::FirstParent),
        "remerge" | "r" => Ok(DiffMergeStyle::Remerge),
        other => Err(CliError::command_usage(format!(
            "unknown value for --diff-merges: '{other}' (expected off, first-parent, or remerge)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

fn resolve_notes_ref(args: &RangeDiffArgs) -> CliResult<Option<String>> {
    if args.no_notes {
        return Ok(None);
    }
    let Some(raw) = args.notes.as_deref() else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(Some(DEFAULT_NOTES_REF.to_string()));
    }
    normalize_notes_ref(raw).map(Some).map_err(|err| {
        CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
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

async fn resolve_commit_oid(spec: &str) -> CliResult<ObjectHash> {
    let trimmed = if spec.is_empty() { "HEAD" } else { spec };
    util::get_commit_base_typed(trimmed)
        .await
        .map_err(map_commit_base_err)
}

async fn resolve_range_specs(revs: &[String]) -> CliResult<(CommitRangeSpec, CommitRangeSpec)> {
    match revs.len() {
        1 => {
            let spec = &revs[0];
            let Some((left_raw, right_raw)) = spec.split_once("...") else {
                return Err(CliError::command_usage(format!(
                    "expected symmetric range '<rev1>...<rev2>', got '{spec}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            };
            if right_raw.contains("...") {
                return Err(CliError::command_usage(format!(
                    "invalid symmetric range '{spec}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            let left = resolve_commit_oid(left_raw).await?;
            let right = resolve_commit_oid(right_raw).await?;
            Ok((
                CommitRangeSpec {
                    include: left,
                    exclude: right,
                },
                CommitRangeSpec {
                    include: right,
                    exclude: left,
                },
            ))
        }
        2 => {
            let left = parse_two_dot_range(&revs[0]).await?;
            let right = parse_two_dot_range(&revs[1]).await?;
            Ok((left, right))
        }
        3 => {
            let base = resolve_commit_oid(&revs[0]).await?;
            let rev1 = resolve_commit_oid(&revs[1]).await?;
            let rev2 = resolve_commit_oid(&revs[2]).await?;
            Ok((
                CommitRangeSpec {
                    include: rev1,
                    exclude: base,
                },
                CommitRangeSpec {
                    include: rev2,
                    exclude: base,
                },
            ))
        }
        _ => Err(CliError::command_usage(
            "range-diff requires 1 symmetric range, 2 commit ranges, or 3 revisions (<base> <rev1> <rev2>)",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

async fn parse_two_dot_range(raw: &str) -> CliResult<CommitRangeSpec> {
    if raw.contains("...") {
        return Err(CliError::command_usage(format!(
            "cannot use symmetric range '...' in two-range form: '{raw}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let Some((old_raw, new_raw)) = raw.split_once("..") else {
        return Err(CliError::fatal(format!(
            "need two commit ranges, got non-range revision '{raw}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    };
    let exclude = resolve_commit_oid(old_raw).await?;
    let include = resolve_commit_oid(new_raw).await?;
    Ok(CommitRangeSpec { include, exclude })
}

fn load_commit_checked(id: &ObjectHash) -> CliResult<Commit> {
    load_object::<Commit>(id).map_err(|err| {
        CliError::fatal(format!("failed to load commit {id}: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })
}

#[derive(Clone, Copy)]
struct RangeWalkBudget {
    commits_per_side: usize,
    included_walk: usize,
    total_traversal: usize,
}

impl Default for RangeWalkBudget {
    fn default() -> Self {
        Self {
            commits_per_side: MAX_COMMITS_PER_SIDE,
            included_walk: MAX_INCLUDED_WALK_COMMITS,
            total_traversal: MAX_RANGE_TRAVERSAL_COMMITS,
        }
    }
}

fn range_limit_error(max_commits: usize) -> CliError {
    CliError::fatal(format!(
        "range contains more than {max_commits} commits; narrow the commit range"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_exit_code(128)
}

fn traversal_limit_error(max_traversal: usize) -> CliError {
    CliError::fatal(format!(
        "range traversal exceeded {max_traversal} commits; narrow the commit range"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_exit_code(128)
}

fn is_kept_commit(commit: &Commit, style: DiffMergeStyle) -> bool {
    style != DiffMergeStyle::Off || commit.parent_commit_ids.len() <= 1
}

struct RangeWalkState<'a, F> {
    shallow: &'a ShallowSet,
    style: DiffMergeStyle,
    budget: RangeWalkBudget,
    load_commit: F,
    commit_cache: HashMap<ObjectHash, Commit>,
    excluded: HashSet<ObjectHash>,
    nodes: HashMap<ObjectHash, Commit>,
    kept_in_nodes: usize,
    heap: BinaryHeap<(usize, ObjectHash)>,
    in_heap_interesting: HashSet<ObjectHash>,
    in_heap_excluded: HashSet<ObjectHash>,
    expanded_excluded: HashSet<ObjectHash>,
    expanded_interesting: HashSet<ObjectHash>,
}

impl<'a, F> RangeWalkState<'a, F>
where
    F: FnMut(&ObjectHash) -> CliResult<Commit>,
{
    fn load_cached(&mut self, oid: &ObjectHash) -> CliResult<Commit> {
        if let Some(cached) = self.commit_cache.get(oid) {
            return Ok(cached.clone());
        }
        if self.commit_cache.len() >= self.budget.total_traversal {
            return Err(traversal_limit_error(self.budget.total_traversal));
        }
        let commit = (self.load_commit)(oid)?;
        self.commit_cache.insert(*oid, commit.clone());
        Ok(commit)
    }

    fn enqueue_excluded(&mut self, oid: ObjectHash) -> CliResult<()> {
        if !self.expanded_excluded.contains(&oid) && self.in_heap_excluded.insert(oid) {
            let commit = self.load_cached(&oid)?;
            self.heap.push((commit.committer.timestamp, oid));
        }
        Ok(())
    }

    fn mark_excluded(&mut self, start: ObjectHash) -> CliResult<bool> {
        let mut work = VecDeque::new();
        let mut touched_interesting = false;

        let was_new = self.excluded.insert(start);
        if self.in_heap_interesting.remove(&start) {
            touched_interesting = true;
        }
        if let Some(removed) = self.nodes.remove(&start) {
            if is_kept_commit(&removed, self.style) {
                self.kept_in_nodes = self.kept_in_nodes.saturating_sub(1);
            }
            touched_interesting = true;
            work.push_back(removed);
        } else if was_new {
            self.enqueue_excluded(start)?;
        }

        while let Some(commit) = work.pop_front() {
            for &parent in self
                .shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
            {
                let parent_new = self.excluded.insert(parent);
                if self.in_heap_interesting.remove(&parent) {
                    touched_interesting = true;
                }
                if let Some(removed_parent) = self.nodes.remove(&parent) {
                    if is_kept_commit(&removed_parent, self.style) {
                        self.kept_in_nodes = self.kept_in_nodes.saturating_sub(1);
                    }
                    touched_interesting = true;
                    work.push_back(removed_parent);
                } else if parent_new {
                    self.enqueue_excluded(parent)?;
                }
            }
        }

        Ok(touched_interesting)
    }
}

/// Collect commits in `spec` (`exclude..include`) in chronological (oldest-first)
/// topological order, enforcing bounded traversal and [`MAX_COMMITS_PER_SIDE`].
fn collect_range_commits(
    spec: &CommitRangeSpec,
    shallow: &ShallowSet,
    style: DiffMergeStyle,
) -> CliResult<Vec<Commit>> {
    collect_range_commits_with_loader(
        spec.exclude,
        spec.include,
        shallow,
        style,
        RangeWalkBudget::default(),
        load_commit_checked,
    )
}

fn collect_range_commits_with_loader<F>(
    exclude: ObjectHash,
    include: ObjectHash,
    shallow: &ShallowSet,
    style: DiffMergeStyle,
    budget: RangeWalkBudget,
    load_commit: F,
) -> CliResult<Vec<Commit>>
where
    F: FnMut(&ObjectHash) -> CliResult<Commit>,
{
    if exclude == include {
        return Ok(Vec::new());
    }

    let mut state = RangeWalkState {
        shallow,
        style,
        budget,
        load_commit,
        commit_cache: HashMap::new(),
        excluded: HashSet::from([exclude]),
        nodes: HashMap::new(),
        kept_in_nodes: 0,
        heap: BinaryHeap::new(),
        in_heap_interesting: HashSet::new(),
        in_heap_excluded: HashSet::new(),
        expanded_excluded: HashSet::new(),
        expanded_interesting: HashSet::new(),
    };

    let exc_commit = state.load_cached(&exclude)?;
    let inc_commit = state.load_cached(&include)?;
    state.in_heap_excluded.insert(exclude);
    state.heap.push((exc_commit.committer.timestamp, exclude));
    state.in_heap_interesting.insert(include);
    state.heap.push((inc_commit.committer.timestamp, include));

    let mut slop = CLOCK_SKEW_SLOP;
    while !state.heap.is_empty() {
        if state.in_heap_interesting.is_empty() && slop == 0 {
            break;
        }
        let Some((_, oid)) = state.heap.pop() else {
            break;
        };
        if state.excluded.contains(&oid) {
            state.in_heap_excluded.remove(&oid);
            state.in_heap_interesting.remove(&oid);
            if !state.expanded_excluded.insert(oid) {
                continue;
            }
            let commit = state.load_cached(&oid)?;
            let parents: Vec<ObjectHash> = state
                .shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                .to_vec();
            let mut touched = false;
            for parent in parents {
                touched |= state.mark_excluded(parent)?;
            }
            if touched {
                slop = CLOCK_SKEW_SLOP;
            } else if state.in_heap_interesting.is_empty() {
                slop = slop.saturating_sub(1);
            }
        } else {
            state.in_heap_interesting.remove(&oid);
            if !state.expanded_interesting.insert(oid) {
                continue;
            }
            let commit = state.load_cached(&oid)?;
            let kept = is_kept_commit(&commit, style);
            let parents: Vec<ObjectHash> = state
                .shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                .to_vec();
            if state.nodes.insert(oid, commit).is_none() && kept {
                state.kept_in_nodes += 1;
            }
            slop = CLOCK_SKEW_SLOP;

            if state.nodes.len() > budget.included_walk
                || (state.in_heap_excluded.is_empty()
                    && state.kept_in_nodes > budget.commits_per_side)
            {
                return Err(range_limit_error(budget.commits_per_side));
            }

            for parent in parents {
                if !state.excluded.contains(&parent)
                    && !state.nodes.contains_key(&parent)
                    && !state.expanded_interesting.contains(&parent)
                    && state.in_heap_interesting.insert(parent)
                {
                    let parent_commit = state.load_cached(&parent)?;
                    state.heap.push((parent_commit.committer.timestamp, parent));
                }
            }
        }
    }

    let mut nodes: HashMap<ObjectHash, (Commit, Vec<ObjectHash>)> =
        HashMap::with_capacity(state.nodes.len());
    for (oid, commit) in state.nodes {
        if state.excluded.contains(&oid) {
            continue;
        }
        let parents: Vec<ObjectHash> = shallow
            .parents_for_walk(&commit.id, &commit.parent_commit_ids)
            .iter()
            .copied()
            .filter(|p| !state.excluded.contains(p))
            .collect();
        nodes.insert(oid, (commit, parents));
    }

    // Kahn's topological sort from oldest (zero in-range parents) to newest.
    let mut in_degree: HashMap<ObjectHash, usize> = HashMap::with_capacity(nodes.len());
    let mut children: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::with_capacity(nodes.len());
    for (oid, (_, parents)) in &nodes {
        in_degree.insert(*oid, parents.len());
        for parent in parents {
            children.entry(*parent).or_default().push(*oid);
        }
    }

    // Break ties by committer timestamp ascending, then commit id ascending.
    let mut ready: BinaryHeap<Reverse<(usize, ObjectHash)>> = BinaryHeap::new();
    for (oid, &deg) in &in_degree {
        if deg == 0
            && let Some((commit, _)) = nodes.get(oid)
        {
            ready.push(Reverse((commit.committer.timestamp, *oid)));
        }
    }

    let mut ordered = Vec::with_capacity(nodes.len());
    while let Some(Reverse((_, oid))) = ready.pop() {
        if let Some((commit, _)) = nodes.get(&oid)
            && is_kept_commit(commit, style)
        {
            ordered.push(commit.clone());
            if ordered.len() > budget.commits_per_side {
                return Err(range_limit_error(budget.commits_per_side));
            }
        }
        if let Some(kids) = children.get(&oid) {
            for kid in kids {
                if let Some(deg) = in_degree.get_mut(kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0
                        && let Some((commit, _)) = nodes.get(kid)
                    {
                        ready.push(Reverse((commit.committer.timestamp, *kid)));
                    }
                }
            }
        }
    }

    Ok(ordered)
}

async fn normalize_commit_patch(
    commit: &Commit,
    notes_ref: Option<&str>,
    style: DiffMergeStyle,
    patch_budget: &mut PatchByteBudget,
) -> CliResult<CollectedCommit> {
    let mut builder = PatchBuilder::new(patch_budget);
    builder.push_line(" ## Metadata ##")?;
    builder.push_line(&format!(
        "Author: {} <{}>",
        commit.author.name.trim(),
        commit.author.email.trim()
    ))?;
    builder.push_line("")?;
    builder.push_line(" ## Commit message ##")?;

    let (parsed_msg, _) = crate::common_utils::parse_commit_msg(&commit.message);
    let msg_trimmed = parsed_msg.trim_matches(&['\r', '\n'][..]);
    if !msg_trimmed.is_empty() {
        for line in msg_trimmed.lines() {
            if line.is_empty() {
                builder.push_line("")?;
            } else {
                builder.push_line(&format!("    {line}"))?;
            }
        }
    }

    if let Some(nref) = notes_ref {
        match show_note(nref, Some(&commit.id.to_string())).await {
            Ok((_, _, note_text)) => {
                let trimmed = note_text.trim_end_matches(&['\r', '\n'][..]);
                if !trimmed.is_empty() {
                    builder.push_line("")?;
                    builder.push_line("")?;
                    builder.push_line(" ## Notes ##")?;
                    for line in trimmed.lines() {
                        if line.is_empty() {
                            builder.push_line("")?;
                        } else {
                            builder.push_line(&format!("    {line}"))?;
                        }
                    }
                }
            }
            Err(NotesError::NotFound { .. }) => {}
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to load notes from '{nref}' for {}: {err}",
                    commit.id
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    let diff_files = compute_commit_diff_files(commit, style).await?;
    for file in &diff_files {
        append_normalized_file_patch(&mut builder, file)?;
    }

    let subject = msg_trimmed.lines().next().unwrap_or("").trim().to_string();
    let (scored_lines, normalized_text) = builder.finish();

    Ok(CollectedCommit {
        id: commit.id,
        subject,
        scored_lines,
        normalized_text,
    })
}

fn collect_changed_blob_oids_with_loader<F>(
    old_tree_id: Option<&ObjectHash>,
    new_tree_id: &ObjectHash,
    max_entries: usize,
    max_depth: usize,
    mut load_tree: F,
) -> CliResult<Vec<ObjectHash>>
where
    F: FnMut(&ObjectHash) -> CliResult<Tree>,
{
    let mut stack = vec![(old_tree_id.copied(), Some(*new_tree_id), 0usize)];
    let mut seen_blobs = HashSet::new();
    let mut blob_oids = Vec::new();
    let mut visited_entries = 0usize;

    let mut record_blob = |mode: TreeItemMode, id: ObjectHash| {
        if matches!(
            mode,
            TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link
        ) && seen_blobs.insert(id)
        {
            blob_oids.push(id);
        }
    };

    while let Some((old_opt, new_opt, depth)) = stack.pop() {
        if old_opt == new_opt {
            continue;
        }
        let old_items = match old_opt {
            Some(oid) => load_tree(&oid)?.tree_items,
            None => Vec::new(),
        };
        let new_items = match new_opt {
            Some(oid) => load_tree(&oid)?.tree_items,
            None => Vec::new(),
        };

        let mut by_name: HashMap<String, (TreeItemMode, ObjectHash)> =
            HashMap::with_capacity(old_items.len());
        for item in old_items {
            visited_entries = visited_entries.saturating_add(1);
            if visited_entries > max_entries {
                return Err(
                    CliError::fatal("range-diff tree traversal exceeded entry budget")
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(128),
                );
            }
            by_name.insert(item.name, (item.mode, item.id));
        }

        let child_depth = depth.saturating_add(1);
        for new_item in new_items {
            visited_entries = visited_entries.saturating_add(1);
            if visited_entries > max_entries {
                return Err(
                    CliError::fatal("range-diff tree traversal exceeded entry budget")
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(128),
                );
            }
            match by_name.remove(&new_item.name) {
                Some((old_mode, old_id)) => {
                    if old_mode == new_item.mode && old_id == new_item.id {
                        continue;
                    }
                    if old_mode == TreeItemMode::Tree && new_item.mode == TreeItemMode::Tree {
                        if child_depth > max_depth {
                            return Err(CliError::fatal(
                                "range-diff tree traversal exceeded depth budget",
                            )
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                            .with_exit_code(128));
                        }
                        stack.push((Some(old_id), Some(new_item.id), child_depth));
                    } else {
                        if old_mode == TreeItemMode::Tree {
                            if child_depth > max_depth {
                                return Err(CliError::fatal(
                                    "range-diff tree traversal exceeded depth budget",
                                )
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                                .with_exit_code(128));
                            }
                            stack.push((Some(old_id), None, child_depth));
                        } else {
                            record_blob(old_mode, old_id);
                        }
                        if new_item.mode == TreeItemMode::Tree {
                            if child_depth > max_depth {
                                return Err(CliError::fatal(
                                    "range-diff tree traversal exceeded depth budget",
                                )
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                                .with_exit_code(128));
                            }
                            stack.push((None, Some(new_item.id), child_depth));
                        } else {
                            record_blob(new_item.mode, new_item.id);
                        }
                    }
                }
                None => {
                    if new_item.mode == TreeItemMode::Tree {
                        if child_depth > max_depth {
                            return Err(CliError::fatal(
                                "range-diff tree traversal exceeded depth budget",
                            )
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                            .with_exit_code(128));
                        }
                        stack.push((None, Some(new_item.id), child_depth));
                    } else {
                        record_blob(new_item.mode, new_item.id);
                    }
                }
            }
        }

        for (_, (old_mode, old_id)) in by_name {
            if old_mode == TreeItemMode::Tree {
                if child_depth > max_depth {
                    return Err(
                        CliError::fatal("range-diff tree traversal exceeded depth budget")
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                            .with_exit_code(128),
                    );
                }
                stack.push((Some(old_id), None, child_depth));
            } else {
                record_blob(old_mode, old_id);
            }
        }
    }

    Ok(blob_oids)
}

fn enforce_changed_blob_budget(
    commit_id: &ObjectHash,
    max_blob_bytes: u64,
    sizes_result: Result<Vec<Option<u64>>, GitError>,
) -> CliResult<()> {
    let sizes = match sizes_result {
        Ok(sizes) => sizes,
        Err(err) => {
            if matches!(&err, GitError::InvalidObjectInfo(detail) if detail.contains("exceeds"))
                || ClientStorage::classify_read_failure(&err) == ObjectReadFailure::TooLarge
            {
                return Err(CliError::fatal(format!(
                    "range-diff commit {commit_id} diff inputs exceed maximum allowed blob budget of {max_blob_bytes} bytes"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            }
            let code = match ClientStorage::classify_read_failure(&err) {
                ObjectReadFailure::Corrupt => StableErrorCode::RepoCorrupt,
                _ => StableErrorCode::IoReadFailed,
            };
            return Err(CliError::fatal(format!(
                "failed to inspect blob sizes for commit {commit_id}: {err}"
            ))
            .with_stable_code(code)
            .with_exit_code(128));
        }
    };

    let mut total = 0u64;
    for size in sizes.into_iter().flatten() {
        total = total.checked_add(size).ok_or_else(|| {
            CliError::fatal(format!(
                "range-diff commit {commit_id} diff inputs exceed maximum allowed blob budget of {max_blob_bytes} bytes"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
        })?;
        if total > max_blob_bytes {
            return Err(CliError::fatal(format!(
                "range-diff commit {commit_id} diff inputs exceed maximum allowed blob budget of {max_blob_bytes} bytes"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
    }
    Ok(())
}

fn classify_bounded_object_read_error(
    err: GitError,
    max_bytes: u64,
    label: &str,
    oid: &ObjectHash,
) -> CliError {
    if matches!(&err, GitError::InvalidObjectInfo(detail) if detail.contains("exceeds"))
        || ClientStorage::classify_read_failure(&err) == ObjectReadFailure::TooLarge
    {
        return CliError::fatal(format!(
            "{label} '{oid}' exceeds maximum allowed object size of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128);
    }
    let code = match ClientStorage::classify_read_failure(&err) {
        ObjectReadFailure::Corrupt => StableErrorCode::RepoCorrupt,
        _ => StableErrorCode::IoReadFailed,
    };
    CliError::fatal(format!("failed to load {label} '{oid}': {err}"))
        .with_stable_code(code)
        .with_exit_code(128)
}

pub(crate) fn load_typed_object_bounded<T: ObjectTrait>(
    storage: &ClientStorage,
    oid: &ObjectHash,
    expected_type: ObjectType,
    max_bytes: u64,
    label: &str,
    resolve_replace: bool,
) -> CliResult<(T, u64)> {
    let resolved = if resolve_replace {
        crate::command::replace::resolve(*oid)
    } else {
        *oid
    };
    if let Ok(Some(size)) = storage.object_size(&resolved)
        && size > max_bytes
    {
        return Err(CliError::fatal(format!(
            "{label} '{oid}' exceeds maximum allowed object size of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    let (bytes, obj_type) = storage
        .get_typed_with_limit(&resolved, max_bytes)
        .map_err(|err| classify_bounded_object_read_error(err, max_bytes, label, oid))?;
    if obj_type != expected_type {
        return Err(CliError::fatal(format!(
            "expected {expected_type} '{oid}' for {label}, got {obj_type}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    let len = bytes.len() as u64;
    let parsed = T::from_bytes(&bytes, resolved).map_err(|err| {
        CliError::fatal(format!("failed to parse {label} '{oid}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    Ok((parsed, len))
}

pub(crate) fn check_remerge_parent_count(
    commit_id: &ObjectHash,
    parent_count: usize,
    max_parents: usize,
) -> CliResult<()> {
    if parent_count > max_parents {
        return Err(CliError::fatal(format!(
            "range-diff commit {commit_id} has {parent_count} parent commits, exceeding maximum allowed remerge parent count of {max_parents}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    Ok(())
}

pub(crate) fn accumulate_parent_commit_budget(
    commit_id: &ObjectHash,
    total_bytes: &mut u64,
    added_bytes: u64,
    max_bytes: u64,
) -> CliResult<()> {
    let next = total_bytes.checked_add(added_bytes).ok_or_else(|| {
        CliError::fatal(format!(
            "range-diff commit {commit_id} parent commits exceed maximum allowed metadata budget of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
    })?;
    if next > max_bytes {
        return Err(CliError::fatal(format!(
            "range-diff commit {commit_id} parent commits exceed maximum allowed metadata budget of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    *total_bytes = next;
    Ok(())
}

fn open_range_diff_storage() -> CliResult<ClientStorage> {
    util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })
}

fn check_commit_diff_blob_budget(
    commit: &Commit,
    old_tree_id: Option<&ObjectHash>,
    new_tree_id: &ObjectHash,
    max_blob_bytes: u64,
) -> CliResult<()> {
    let storage = open_range_diff_storage()?;
    let changed_blobs = collect_changed_blob_oids_with_loader(
        old_tree_id,
        new_tree_id,
        MAX_COMMIT_DIFF_TREE_ENTRIES,
        MAX_COMMIT_DIFF_TREE_DEPTH,
        |tree_oid| {
            load_typed_object_bounded::<Tree>(
                &storage,
                tree_oid,
                ObjectType::Tree,
                MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
                "tree",
                true,
            )
            .map(|(tree, _)| tree)
        },
    )?;
    if changed_blobs.is_empty() {
        return Ok(());
    }
    let sizes_result = storage.object_sizes_with_total_limit(&changed_blobs, max_blob_bytes);
    enforce_changed_blob_budget(&commit.id, max_blob_bytes, sizes_result)
}

#[derive(Debug, Clone)]
struct NormalizedFileDiff {
    path: String,
    status: String,
    rename_from: Option<String>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    binary: bool,
    raw_diff: String,
}

impl From<&DiffFileStat> for NormalizedFileDiff {
    fn from(file: &DiffFileStat) -> Self {
        Self {
            path: file.path.clone(),
            status: file.status.clone(),
            rename_from: file.rename_from.clone(),
            old_mode: file.old_mode,
            new_mode: file.new_mode,
            binary: file.binary.is_some(),
            raw_diff: file.raw_diff.clone(),
        }
    }
}

fn tree_item_mode_bits(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
    }
}

fn path_to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

struct VirtualDiffRenameSource<'a> {
    commit_id: ObjectHash,
    storage: ClientStorage,
    virtual_blobs: &'a HashMap<ObjectHash, Vec<u8>>,
    cache: HashMap<ObjectHash, Rc<Vec<u8>>>,
    max_blob_bytes: u64,
    fatal_error: Option<CliError>,
}

fn classify_virtual_diff_blob_error(
    commit_id: &ObjectHash,
    oid: &ObjectHash,
    err: &GitError,
) -> Result<SkipReason, CliError> {
    match ClientStorage::classify_read_failure(err) {
        ObjectReadFailure::Missing => Ok(SkipReason::ObjectMissing),
        ObjectReadFailure::TooLarge => Ok(SkipReason::ObjectTooLarge),
        ObjectReadFailure::Corrupt => {
            if matches!(
                err,
                GitError::InvalidObjectInfo(detail)
                    if detail.contains("exceeds ")
                        && (detail.contains(" bytes") || detail.contains("bounded read"))
            ) {
                Ok(SkipReason::ObjectTooLarge)
            } else {
                Err(CliError::fatal(format!(
                    "failed to read blob '{oid}' for range-diff commit {commit_id}: {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128))
            }
        }
        ObjectReadFailure::Unavailable | ObjectReadFailure::Other => Err(CliError::fatal(format!(
            "failed to read blob '{oid}' for range-diff commit {commit_id}: {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128)),
    }
}

impl<'a> VirtualDiffRenameSource<'a> {
    fn new(
        commit_id: ObjectHash,
        storage: ClientStorage,
        virtual_blobs: &'a HashMap<ObjectHash, Vec<u8>>,
        max_blob_bytes: u64,
    ) -> Self {
        Self {
            commit_id,
            storage,
            virtual_blobs,
            cache: HashMap::new(),
            max_blob_bytes,
            fatal_error: None,
        }
    }

    fn load_blob(&mut self, blob: &BlobRef) -> ContentOutcome {
        if self.fatal_error.is_some() {
            return ContentOutcome::Skipped(SkipReason::ObjectUnavailable);
        }
        let BlobEvidence::KnownObjectId { oid } = blob.evidence else {
            return ContentOutcome::Skipped(SkipReason::ObjectUnavailable);
        };
        if let Some(cached) = self.cache.get(&oid) {
            return ContentOutcome::Content(Rc::clone(cached));
        }
        if let Some(data) = self.virtual_blobs.get(&oid) {
            if (data.len() as u64) > self.max_blob_bytes {
                return ContentOutcome::Skipped(SkipReason::ObjectTooLarge);
            }
            let rc = Rc::new(data.clone());
            self.cache.insert(oid, Rc::clone(&rc));
            return ContentOutcome::Content(rc);
        }
        match self.storage.object_size(&oid) {
            Ok(Some(cost)) if cost > self.max_blob_bytes => {
                return ContentOutcome::Skipped(SkipReason::ObjectTooLarge);
            }
            Ok(_) => {}
            Err(err) => {
                return match classify_virtual_diff_blob_error(&self.commit_id, &oid, &err) {
                    Ok(reason) => ContentOutcome::Skipped(reason),
                    Err(cli_err) => {
                        self.fatal_error = Some(cli_err);
                        ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
                    }
                };
            }
        }
        match self.storage.get_typed_with_limit(&oid, self.max_blob_bytes) {
            Ok((bytes, ObjectType::Blob)) => {
                let rc = Rc::new(bytes);
                self.cache.insert(oid, Rc::clone(&rc));
                ContentOutcome::Content(rc)
            }
            Ok((_, other_type)) => {
                self.fatal_error = Some(
                    CliError::fatal(format!(
                        "expected blob '{oid}' for range-diff commit {}, got {other_type}",
                        self.commit_id
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128),
                );
                ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
            }
            Err(err) => match classify_virtual_diff_blob_error(&self.commit_id, &oid, &err) {
                Ok(reason) => ContentOutcome::Skipped(reason),
                Err(cli_err) => {
                    self.fatal_error = Some(cli_err);
                    ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
                }
            },
        }
    }
}

impl RenameContentSource for VirtualDiffRenameSource<'_> {
    fn old_content(&mut self, _path: &Path, blob: &BlobRef) -> ContentOutcome {
        self.load_blob(blob)
    }

    fn new_content(&mut self, _path: &Path, blob: &BlobRef) -> ContentOutcome {
        self.load_blob(blob)
    }
}

fn load_virtual_entry_bytes(
    entry: &MergeTreeEntry,
    virtual_blobs: &HashMap<ObjectHash, Vec<u8>>,
    storage: &ClientStorage,
    max_blob_bytes: u64,
) -> CliResult<Vec<u8>> {
    if entry.mode == TreeItemMode::Commit {
        return Ok(format!("Subproject commit {}\n", entry.hash).into_bytes());
    }
    if let Some(data) = virtual_blobs.get(&entry.hash) {
        return Ok(data.clone());
    }
    let (bytes, obj_type) = storage
        .get_typed_with_limit(&entry.hash, max_blob_bytes)
        .map_err(|err| {
            let code = match ClientStorage::classify_read_failure(&err) {
                ObjectReadFailure::Corrupt => StableErrorCode::RepoCorrupt,
                _ => StableErrorCode::IoReadFailed,
            };
            CliError::fatal(format!(
                "failed to load blob '{}' for range-diff: {err}",
                entry.hash
            ))
            .with_stable_code(code)
            .with_exit_code(128)
        })?;
    if obj_type != ObjectType::Blob {
        return Err(CliError::fatal(format!(
            "expected blob '{}' for range-diff, got {obj_type}",
            entry.hash
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    Ok(bytes)
}

fn check_remerge_parent_blob_budget(commit: &Commit, max_blob_bytes: u64) -> CliResult<()> {
    check_remerge_parent_count(
        &commit.id,
        commit.parent_commit_ids.len(),
        MAX_REMERGE_PARENTS,
    )?;
    if commit.parent_commit_ids.is_empty() {
        return Ok(());
    }
    let storage = open_range_diff_storage()?;
    let mut total_parent_commit_bytes: u64 = 0;
    let mut parent_tree_ids = Vec::with_capacity(commit.parent_commit_ids.len());
    for parent_id in &commit.parent_commit_ids {
        let remaining = MAX_REMERGE_PARENT_COMMIT_BYTES.saturating_sub(total_parent_commit_bytes);
        let per_limit = MAX_RANGE_DIFF_METADATA_OBJECT_BYTES.min(remaining);
        if per_limit == 0 {
            return Err(CliError::fatal(format!(
                "range-diff commit {} parent commits exceed maximum allowed metadata budget of {MAX_REMERGE_PARENT_COMMIT_BYTES} bytes",
                commit.id
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
        let (parent, read_bytes) = load_typed_object_bounded::<Commit>(
            &storage,
            parent_id,
            ObjectType::Commit,
            per_limit,
            "parent commit",
            true,
        )?;
        accumulate_parent_commit_budget(
            &commit.id,
            &mut total_parent_commit_bytes,
            read_bytes,
            MAX_REMERGE_PARENT_COMMIT_BYTES,
        )?;
        parent_tree_ids.push(parent.tree_id);
    }
    let Some((first_tree_id, rest_tree_ids)) = parent_tree_ids.split_first() else {
        return Ok(());
    };

    let mut load_tree = |tree_oid: &ObjectHash| -> CliResult<Tree> {
        load_typed_object_bounded::<Tree>(
            &storage,
            tree_oid,
            ObjectType::Tree,
            MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
            "tree",
            true,
        )
        .map(|(tree, _)| tree)
    };

    let mut seen = HashSet::new();
    let mut changed_blobs = Vec::new();
    for other_tree in rest_tree_ids.iter().chain(std::iter::once(&commit.tree_id)) {
        let blobs = collect_changed_blob_oids_with_loader(
            Some(first_tree_id),
            other_tree,
            MAX_COMMIT_DIFF_TREE_ENTRIES,
            MAX_COMMIT_DIFF_TREE_DEPTH,
            &mut load_tree,
        )?;
        for oid in blobs {
            if seen.insert(oid) {
                changed_blobs.push(oid);
            }
        }
    }

    if changed_blobs.is_empty() {
        return Ok(());
    }
    let sizes_result = storage.object_sizes_with_total_limit(&changed_blobs, max_blob_bytes);
    enforce_changed_blob_budget(&commit.id, max_blob_bytes, sizes_result)
}

fn diff_virtual_tree_against_commit(
    commit: &Commit,
    virtual_parent: &VirtualMergedTree,
    max_blob_bytes: u64,
) -> CliResult<Vec<NormalizedFileDiff>> {
    let old_items = &virtual_parent.items;
    let new_items = crate::command::merge_tree::load_tree_snapshot_for_range_diff(&commit.tree_id)?;

    let mut deleted: HashMap<PathBuf, MergeTreeEntry> = HashMap::new();
    let mut added: HashMap<PathBuf, MergeTreeEntry> = HashMap::new();
    let mut modified: Vec<(PathBuf, MergeTreeEntry, MergeTreeEntry)> = Vec::new();

    for (path, old_entry) in old_items {
        match new_items.get(path) {
            None => {
                deleted.insert(path.clone(), *old_entry);
            }
            Some(new_entry) if new_entry != old_entry => {
                modified.push((path.clone(), *old_entry, *new_entry));
            }
            Some(_) => {}
        }
    }
    for (path, new_entry) in &new_items {
        if !old_items.contains_key(path) {
            added.insert(path.clone(), *new_entry);
        }
    }

    if deleted.is_empty() && added.is_empty() && modified.is_empty() {
        return Ok(Vec::new());
    }

    let mut virtual_total = 0u64;
    let mut store_seen = HashSet::new();
    let mut store_oids = Vec::new();
    for entry in deleted
        .values()
        .chain(added.values())
        .chain(modified.iter().flat_map(|(_, o, n)| [o, n]))
    {
        if entry.mode == TreeItemMode::Commit {
            continue;
        }
        if let Some(bytes) = virtual_parent.virtual_blobs.get(&entry.hash) {
            virtual_total = virtual_total
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| {
                    CliError::fatal(format!(
                        "range-diff commit {} diff inputs exceed maximum allowed blob budget of {max_blob_bytes} bytes",
                        commit.id
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
                })?;
            if virtual_total > max_blob_bytes {
                return Err(CliError::fatal(format!(
                    "range-diff commit {} diff inputs exceed maximum allowed blob budget of {max_blob_bytes} bytes",
                    commit.id
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            }
        } else if store_seen.insert(entry.hash) {
            store_oids.push(entry.hash);
        }
    }

    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;
    if !store_oids.is_empty() {
        let remaining = max_blob_bytes - virtual_total;
        let sizes_result = storage.object_sizes_with_total_limit(&store_oids, remaining);
        enforce_changed_blob_budget(&commit.id, remaining, sizes_result)?;
    }

    let mut old_map = HashMap::new();
    for (path, entry) in &deleted {
        if entry.mode == TreeItemMode::Commit {
            continue;
        }
        let mode = tree_item_mode_bits(entry.mode);
        old_map.insert(
            path.clone(),
            BlobRef {
                kind: BlobKind::from_mode(mode),
                mode,
                size: None,
                evidence: BlobEvidence::KnownObjectId { oid: entry.hash },
            },
        );
    }
    let mut new_map = HashMap::new();
    for (path, entry) in &added {
        if entry.mode == TreeItemMode::Commit {
            continue;
        }
        let mode = tree_item_mode_bits(entry.mode);
        new_map.insert(
            path.clone(),
            BlobRef {
                kind: BlobKind::from_mode(mode),
                mode,
                size: None,
                evidence: BlobEvidence::KnownObjectId { oid: entry.hash },
            },
        );
    }

    let mut renames = Vec::new();
    if !old_map.is_empty() && !new_map.is_empty() {
        let snapshot = RenameSnapshot { old_map, new_map };
        let config = RenameDetectConfig {
            threshold: 30_000,
            rename_limit: 7000,
            comparison_budget: None,
        };
        let mut source = VirtualDiffRenameSource::new(
            commit.id,
            storage.clone(),
            &virtual_parent.virtual_blobs,
            max_blob_bytes,
        );
        let outcome = match_pairs(&snapshot, &config, &mut source);
        if let Some(err) = source.fatal_error {
            return Err(err);
        }
        renames = outcome.matches;
    }

    struct PendingDiffEntry {
        path: String,
        status: &'static str,
        rename_from: Option<String>,
        old_entry: Option<MergeTreeEntry>,
        new_entry: Option<MergeTreeEntry>,
    }

    let mut pending = Vec::new();
    for m in renames {
        let Some(old_entry) = deleted.remove(&m.old) else {
            continue;
        };
        let Some(new_entry) = added.remove(&m.new) else {
            continue;
        };
        pending.push(PendingDiffEntry {
            path: path_to_posix(&m.new),
            status: "R",
            rename_from: Some(path_to_posix(&m.old)),
            old_entry: Some(old_entry),
            new_entry: Some(new_entry),
        });
    }
    for (path, old_entry, new_entry) in modified {
        pending.push(PendingDiffEntry {
            path: path_to_posix(&path),
            status: "M",
            rename_from: None,
            old_entry: Some(old_entry),
            new_entry: Some(new_entry),
        });
    }
    for (path, old_entry) in deleted {
        pending.push(PendingDiffEntry {
            path: path_to_posix(&path),
            status: "D",
            rename_from: None,
            old_entry: Some(old_entry),
            new_entry: None,
        });
    }
    for (path, new_entry) in added {
        pending.push(PendingDiffEntry {
            path: path_to_posix(&path),
            status: "A",
            rename_from: None,
            old_entry: None,
            new_entry: Some(new_entry),
        });
    }

    pending.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.status.cmp(b.status))
            .then_with(|| a.rename_from.cmp(&b.rename_from))
    });

    let mut files = Vec::with_capacity(pending.len());
    for entry in pending {
        let old_bytes = match entry.old_entry {
            Some(ref e) => load_virtual_entry_bytes(
                e,
                &virtual_parent.virtual_blobs,
                &storage,
                max_blob_bytes,
            )?,
            None => Vec::new(),
        };
        let new_bytes = match entry.new_entry {
            Some(ref e) => load_virtual_entry_bytes(
                e,
                &virtual_parent.virtual_blobs,
                &storage,
                max_blob_bytes,
            )?,
            None => Vec::new(),
        };
        let binary = merge_input_is_binary(&old_bytes) || merge_input_is_binary(&new_bytes);
        let raw_diff = if binary {
            String::new()
        } else {
            let old_text = String::from_utf8_lossy(&old_bytes);
            let new_text = String::from_utf8_lossy(&new_bytes);
            diff::compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers)
        };
        files.push(NormalizedFileDiff {
            path: entry.path,
            status: entry.status.to_string(),
            rename_from: entry.rename_from,
            old_mode: entry.old_entry.map(|e| tree_item_mode_bits(e.mode)),
            new_mode: entry.new_entry.map(|e| tree_item_mode_bits(e.mode)),
            binary,
            raw_diff,
        });
    }
    Ok(files)
}

async fn compute_commit_diff_files(
    commit: &Commit,
    style: DiffMergeStyle,
) -> CliResult<Vec<NormalizedFileDiff>> {
    if commit.parent_commit_ids.len() > 1 && style == DiffMergeStyle::Remerge {
        check_remerge_parent_blob_budget(commit, MAX_COMMIT_DIFF_BLOB_BYTES)?;
        let virtual_parent = crate::command::merge_tree::merge_parents_virtual_for_range_diff(
            &commit.parent_commit_ids,
        )
        .await?;
        return diff_virtual_tree_against_commit(
            commit,
            &virtual_parent,
            MAX_COMMIT_DIFF_BLOB_BYTES,
        );
    }

    let mut diff_args = if commit.parent_commit_ids.is_empty() {
        check_commit_diff_blob_budget(commit, None, &commit.tree_id, MAX_COMMIT_DIFF_BLOB_BYTES)?;
        let mut args = DiffArgs::for_service(false, None, Vec::new());
        args.plumbing_empty_old = true;
        args.new = Some(commit.id.to_string());
        args
    } else {
        let parent = commit.parent_commit_ids[0];
        let storage = open_range_diff_storage()?;
        let (parent_commit, _) = load_typed_object_bounded::<Commit>(
            &storage,
            &parent,
            ObjectType::Commit,
            MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
            "parent commit",
            true,
        )?;
        check_commit_diff_blob_budget(
            commit,
            Some(&parent_commit.tree_id),
            &commit.tree_id,
            MAX_COMMIT_DIFF_BLOB_BYTES,
        )?;
        let mut args = DiffArgs::for_service(false, Some(parent.to_string()), Vec::new());
        args.new = Some(commit.id.to_string());
        args
    };
    diff_args.find_renames = Some(String::new());
    let output = diff::run_diff_for_service(diff_args)
        .await
        .map_err(CliError::from)?;
    Ok(output.files.iter().map(NormalizedFileDiff::from).collect())
}

fn append_normalized_file_patch(
    builder: &mut PatchBuilder<'_>,
    file: &NormalizedFileDiff,
) -> CliResult<()> {
    builder.push_line("")?;
    builder.push_line(&format!(" ## {} ##", format_file_section_label(file)))?;

    if file.binary {
        let old_name = file.rename_from.as_deref().unwrap_or(&file.path);
        builder.push_line(&format!(
            "Binary files {} and {} differ",
            old_name, file.path
        ))?;
        return Ok(());
    }

    let mut in_hunk = false;
    for raw_line in file.raw_diff.lines() {
        if let Some(after_at) = raw_line.strip_prefix("@@ ") {
            in_hunk = true;
            if let Some((_, rest)) = after_at.split_once("@@") {
                let func_ctx = rest.trim_start_matches(' ');
                if func_ctx.is_empty() {
                    builder.push_line("@@")?;
                } else {
                    builder.push_line(&format!("@@ {func_ctx}"))?;
                }
            } else {
                builder.push_line("@@")?;
            }
        } else if in_hunk
            && (raw_line.starts_with(' ')
                || raw_line.starts_with('+')
                || raw_line.starts_with('-')
                || raw_line.starts_with('\\'))
        {
            builder.push_line(raw_line)?;
        }
    }
    Ok(())
}

fn format_file_section_label(file: &NormalizedFileDiff) -> String {
    let base = if let Some(old_path) = &file.rename_from {
        format!("{old_path} => {}", file.path)
    } else {
        file.path.clone()
    };

    let mode_change = match (file.old_mode, file.new_mode) {
        (Some(old_m), Some(new_m))
            if old_m != new_m && file.status != "A" && file.status != "D" =>
        {
            Some(format!("mode change {:06o} => {:06o}", old_m, new_m))
        }
        _ => None,
    };

    match (file.status.as_str(), mode_change) {
        ("A", _) => format!("{base} (new)"),
        ("D", _) => format!("{base} (deleted)"),
        (_, Some(mc)) => format!("{base} ({mc})"),
        _ => base,
    }
}

fn match_commit_series(
    left: &[CollectedCommit],
    right: &[CollectedCommit],
    creation_factor: u32,
    left_only: bool,
    right_only: bool,
    no_patch: bool,
) -> Vec<RangeDiffEntry> {
    let mut left_match: Vec<Option<usize>> = vec![None; left.len()];
    let mut right_match: Vec<Option<usize>> = vec![None; right.len()];

    // Step 1: Exact normalized-patch matching (always pairs identical patches
    // deterministically regardless of `--creation-factor`).
    let mut by_patch: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (idx, commit) in left.iter().enumerate() {
        by_patch
            .entry(commit.normalized_text.as_str())
            .or_default()
            .push_back(idx);
    }
    for (r_idx, r_commit) in right.iter().enumerate() {
        if let Some(queue) = by_patch.get_mut(r_commit.normalized_text.as_str())
            && let Some(l_idx) = queue.pop_front()
        {
            left_match[l_idx] = Some(r_idx);
            right_match[r_idx] = Some(l_idx);
        }
    }

    // Step 2: Minimum-cost bipartite assignment over remaining unmatched commits.
    let rem_left: Vec<usize> = (0..left.len())
        .filter(|&i| left_match[i].is_none())
        .collect();
    let rem_right: Vec<usize> = (0..right.len())
        .filter(|&j| right_match[j].is_none())
        .collect();

    if creation_factor > 0 && !rem_left.is_empty() && !rem_right.is_empty() {
        let pairs = assign_fuzzy_matches(left, right, &rem_left, &rem_right, creation_factor);
        for (l_idx, r_idx) in pairs {
            left_match[l_idx] = Some(r_idx);
            right_match[r_idx] = Some(l_idx);
        }
    }

    // Emit interleaved entries matching Git's range-diff order:
    // walk the right series; before each right commit, flush any leading unmatched left commits.
    let mut entries = Vec::new();
    let mut next_left = 0usize;

    for (r_idx, r_commit) in right.iter().enumerate() {
        while next_left < left.len() && left_match[next_left].is_none() {
            if !right_only {
                entries.push(RangeDiffEntry {
                    kind: CorrespondenceKind::Deleted,
                    left_index: Some(next_left + 1),
                    left_id: Some(left[next_left].id),
                    right_index: None,
                    right_id: None,
                    subject: left[next_left].subject.clone(),
                    diff_lines: Vec::new(),
                });
            }
            next_left += 1;
        }

        if let Some(l_idx) = right_match[r_idx] {
            let l_commit = &left[l_idx];
            if l_commit.normalized_text == r_commit.normalized_text {
                entries.push(RangeDiffEntry {
                    kind: CorrespondenceKind::Equal,
                    left_index: Some(l_idx + 1),
                    left_id: Some(l_commit.id),
                    right_index: Some(r_idx + 1),
                    right_id: Some(r_commit.id),
                    subject: r_commit.subject.clone(),
                    diff_lines: Vec::new(),
                });
            } else {
                let diff_lines = if no_patch {
                    Vec::new()
                } else {
                    compute_diff_of_diffs(l_commit, r_commit)
                };
                entries.push(RangeDiffEntry {
                    kind: CorrespondenceKind::Modified,
                    left_index: Some(l_idx + 1),
                    left_id: Some(l_commit.id),
                    right_index: Some(r_idx + 1),
                    right_id: Some(r_commit.id),
                    subject: r_commit.subject.clone(),
                    diff_lines,
                });
            }
            if l_idx == next_left {
                next_left += 1;
                while next_left < left.len() && left_match[next_left].is_some_and(|m| m <= r_idx) {
                    next_left += 1;
                }
            }
        } else if !left_only {
            entries.push(RangeDiffEntry {
                kind: CorrespondenceKind::Added,
                left_index: None,
                left_id: None,
                right_index: Some(r_idx + 1),
                right_id: Some(r_commit.id),
                subject: r_commit.subject.clone(),
                diff_lines: Vec::new(),
            });
        }
    }

    while next_left < left.len() {
        if left_match[next_left].is_none() && !right_only {
            entries.push(RangeDiffEntry {
                kind: CorrespondenceKind::Deleted,
                left_index: Some(next_left + 1),
                left_id: Some(left[next_left].id),
                right_index: None,
                right_id: None,
                subject: left[next_left].subject.clone(),
                diff_lines: Vec::new(),
            });
        }
        next_left += 1;
    }

    entries
}

fn is_scored_range_diff_line(line: &str) -> bool {
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    !trimmed.is_empty()
        && trimmed != " ## Metadata ##"
        && trimmed != " ## Commit message ##"
        && trimmed != " ## Notes ##"
        && trimmed != "@@"
}

fn creation_cost(line_count: usize, creation_factor: u32) -> i64 {
    ((line_count as u64) * (creation_factor as u64) / 100) as i64
}

fn diff_changed_lines(left: &CollectedCommit, right: &CollectedCommit) -> i64 {
    let diff = TextDiff::from_lines(&left.normalized_text, &right.normalized_text);
    diff.iter_all_changes()
        .filter(|c| {
            matches!(c.tag(), ChangeTag::Delete | ChangeTag::Insert)
                && is_scored_range_diff_line(c.value())
        })
        .count() as i64
}

fn assign_fuzzy_matches(
    left: &[CollectedCommit],
    right: &[CollectedCommit],
    rem_left: &[usize],
    rem_right: &[usize],
    creation_factor: u32,
) -> Vec<(usize, usize)> {
    let n = rem_left.len();
    let m = rem_right.len();
    let dim = n + m;
    let mut matrix = vec![0_i64; dim * dim];

    let del_costs: Vec<i64> = rem_left
        .iter()
        .map(|&li| creation_cost(left[li].scored_lines, creation_factor))
        .collect();
    let cre_costs: Vec<i64> = rem_right
        .iter()
        .map(|&rj| creation_cost(right[rj].scored_lines, creation_factor))
        .collect();

    for i in 0..n {
        let l_commit = &left[rem_left[i]];
        let l_scored = l_commit.scored_lines;
        let del_i = del_costs[i];
        let row_offset = i * dim;
        for j in 0..m {
            let r_commit = &right[rem_right[j]];
            let bound = del_i + cre_costs[j];
            let len_diff = l_scored.abs_diff(r_commit.scored_lines) as i64;
            let cost = if len_diff >= bound {
                bound.saturating_add(1)
            } else {
                diff_changed_lines(l_commit, r_commit)
            };
            matrix[row_offset + j] = cost;
        }
        matrix[row_offset + m..row_offset + dim].fill(del_i);
    }

    for row in n..dim {
        let row_offset = row * dim;
        matrix[row_offset..row_offset + m].copy_from_slice(&cre_costs);
    }

    let row_to_col = jonker_volgenant_min_cost(&matrix, dim);
    let mut pairs = Vec::new();
    for (i, &col) in row_to_col.iter().take(n).enumerate() {
        if col < m {
            pairs.push((rem_left[i], rem_right[col]));
        }
    }
    pairs
}

/// Shortest-augmenting-path $O(N^3)$ minimum-cost square assignment solver
/// (Jonker-Volgenant) over a row-major `dim x dim` cost matrix.
fn jonker_volgenant_min_cost(cost: &[i64], dim: usize) -> Vec<usize> {
    if dim == 0 {
        return Vec::new();
    }
    debug_assert_eq!(cost.len(), dim * dim);
    let n = dim;
    let inf = i64::MAX / 4;
    let mut u = vec![0_i64; n + 1];
    let mut v = vec![0_i64; n + 1];
    let mut p = vec![0_usize; n + 1];
    let mut way = vec![0_usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0_usize;
        let mut minv = vec![inf; n + 1];
        let mut used = vec![false; n + 1];

        loop {
            used[j0] = true;
            let i0 = p[j0];
            let row_offset = (i0 - 1) * dim;
            let mut delta = inf;
            let mut j1 = 0_usize;

            for j in 1..=n {
                if !used[j] {
                    let cur = cost[row_offset + (j - 1)] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }

            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }

            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }

        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut result = vec![0_usize; n];
    for j in 1..=n {
        if p[j] > 0 {
            result[p[j] - 1] = j - 1;
        }
    }
    result
}

fn section_name_from_line(line: &str) -> Option<&str> {
    line.strip_prefix(" ## ")?.strip_suffix(" ##")
}

fn compute_diff_of_diffs(left: &CollectedCommit, right: &CollectedCommit) -> Vec<DiffOfDiffLine> {
    let diff = TextDiff::from_lines(&left.normalized_text, &right.normalized_text);
    let mut out = Vec::new();
    let unified = diff.unified_diff();

    for hunk in unified.iter_hunks() {
        // Find the nearest preceding ` ## <section> ##` header strictly before
        // the hunk's first line in `left` (matching Git's `xfuncname` rule).
        let old_start = hunk
            .ops()
            .first()
            .map(|op| op.old_range().start)
            .unwrap_or(0);
        let mut section: Option<String> = None;
        for line in left.normalized_text.lines().take(old_start) {
            if let Some(name) = section_name_from_line(line) {
                section = Some(name.to_string());
            }
        }
        out.push(DiffOfDiffLine::HunkHeader(section));

        for change in hunk.iter_changes() {
            let line = change
                .value()
                .trim_end_matches(&['\r', '\n'][..])
                .to_string();
            match change.tag() {
                ChangeTag::Equal => out.push(DiffOfDiffLine::Context(line)),
                ChangeTag::Delete => out.push(DiffOfDiffLine::Delete(line)),
                ChangeTag::Insert => out.push(DiffOfDiffLine::Insert(line)),
            }
        }
    }
    out
}

fn compute_oid_display_len(oids: &[ObjectHash], abbrev: RangeDiffAbbrev) -> usize {
    let full_len = oids
        .first()
        .map(|oid| oid.to_string().len())
        .unwrap_or(64);
    match abbrev {
        RangeDiffAbbrev::Full => full_len,
        RangeDiffAbbrev::Default => compute_short_oid_len_with_min(oids, full_len, None),
        RangeDiffAbbrev::Width(width) => {
            compute_short_oid_len_with_min(oids, full_len, Some(width.max(4).min(full_len)))
        }
    }
}

fn compute_short_oid_len_with_min(
    oids: &[ObjectHash],
    full_len: usize,
    requested_len: Option<usize>,
) -> usize {
    if oids.is_empty() {
        return requested_len.unwrap_or(7).min(full_len);
    }
    let sample = short_display_hash(&oids[0].to_string()).len();
    let mut min_len = requested_len.unwrap_or_else(|| sample.max(7).min(full_len));
    let hexes: Vec<String> = oids.iter().map(ToString::to_string).collect();
    'len_loop: while min_len < full_len {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for hex in &hexes {
            let prefix = hex.get(..min_len).unwrap_or(hex.as_str());
            if let Some(prev) = seen.insert(prefix, hex.as_str())
                && prev != hex.as_str()
            {
                min_len += 1;
                continue 'len_loop;
            }
        }
        break;
    }
    min_len
}

fn format_abbrev_id(id: Option<ObjectHash>, short_len: usize) -> String {
    match id {
        Some(oid) => {
            let full = oid.to_string();
            full.get(..short_len).unwrap_or(&full).to_string()
        }
        None => "-".repeat(short_len),
    }
}

fn format_index(index: Option<usize>, width: usize) -> String {
    match index {
        Some(idx) => format!("{idx:>width$}"),
        None => format!("{:>width$}", "-"),
    }
}

fn format_entry_header(
    entry: &RangeDiffEntry,
    idx_width: usize,
    short_len: usize,
    colors: Option<&RangeDiffColors>,
) -> String {
    let l_idx = format_index(entry.left_index, idx_width);
    let r_idx = format_index(entry.right_index, idx_width);
    let l_oid = format_abbrev_id(entry.left_id, short_len);
    let r_oid = format_abbrev_id(entry.right_id, short_len);
    let op = entry.kind.marker();

    let Some(c) = colors else {
        return format!("{l_idx}:  {l_oid} {op} {r_idx}:  {r_oid} {}", entry.subject);
    };

    match entry.kind {
        CorrespondenceKind::Equal => format!(
            "{}{l_idx}:  {l_oid} = {r_idx}:  {r_oid} {}{ANSI_RESET}",
            c.commit, entry.subject
        ),
        CorrespondenceKind::Deleted => format!(
            "{}{l_idx}:  {l_oid} < {r_idx}:  {r_oid} {}{ANSI_RESET}",
            c.old, entry.subject
        ),
        CorrespondenceKind::Added => format!(
            "{}{l_idx}:  {l_oid} > {r_idx}:  {r_oid} {}{ANSI_RESET}",
            c.new, entry.subject
        ),
        CorrespondenceKind::Modified => format!(
            "{}{l_idx}:  {l_oid} {ANSI_RESET}{}!{ANSI_RESET}{} {r_idx}:  {r_oid}{ANSI_RESET}{} {}{ANSI_RESET}",
            c.old, c.commit, c.new, c.commit, entry.subject
        ),
    }
}

fn classify_inner_prefix_code(line: &str) -> Option<&'static str> {
    if line.starts_with('-') {
        Some("31")
    } else if line.starts_with('+') {
        Some("32")
    } else if line.starts_with("@@") {
        Some("36")
    } else {
        None
    }
}

fn format_diff_of_diff_line(
    line: &DiffOfDiffLine,
    colors: Option<&RangeDiffColors>,
    dual_color: bool,
) -> String {
    let Some(c) = colors else {
        return match line {
            DiffOfDiffLine::HunkHeader(Some(section)) => format!("    @@ {section}"),
            DiffOfDiffLine::HunkHeader(None) => "    @@".to_string(),
            DiffOfDiffLine::Context(text) => format!("     {text}"),
            DiffOfDiffLine::Delete(text) => format!("    -{text}"),
            DiffOfDiffLine::Insert(text) => format!("    +{text}"),
        };
    };

    if !dual_color {
        return match line {
            DiffOfDiffLine::HunkHeader(Some(section)) => {
                format!(
                    "    {}@@{ANSI_RESET} {ANSI_RESET}{section}{ANSI_RESET}",
                    c.frag
                )
            }
            DiffOfDiffLine::HunkHeader(None) => format!("    {}@@{ANSI_RESET}", c.frag),
            DiffOfDiffLine::Context(text) => format!("     {text}{ANSI_RESET}"),
            DiffOfDiffLine::Delete(text) => format!("    {}-{text}{ANSI_RESET}", c.old),
            DiffOfDiffLine::Insert(text) => format!("    {}+{text}{ANSI_RESET}", c.new),
        };
    }

    match line {
        DiffOfDiffLine::HunkHeader(Some(section)) => format!(
            "    \x1b[7m{}@@{ANSI_RESET} {ANSI_RESET}{section}{ANSI_RESET}",
            c.frag
        ),
        DiffOfDiffLine::HunkHeader(None) => format!("    \x1b[7m{}@@{ANSI_RESET}", c.frag),
        DiffOfDiffLine::Context(text) => {
            if let Some(code) = classify_inner_prefix_code(text) {
                format!("    \x1b[{code}m {text}{ANSI_RESET}")
            } else {
                format!("     {text}{ANSI_RESET}")
            }
        }
        DiffOfDiffLine::Delete(text) => {
            if text.is_empty() {
                format!("    \x1b[7m{}-{ANSI_RESET}", c.old)
            } else if let Some(code) = classify_inner_prefix_code(text) {
                format!(
                    "    \x1b[7m{}-{ANSI_RESET}\x1b[2;{code}m{text}{ANSI_RESET}",
                    c.old
                )
            } else {
                format!("    \x1b[7m{}-{ANSI_RESET}\x1b[2m{text}{ANSI_RESET}", c.old)
            }
        }
        DiffOfDiffLine::Insert(text) => {
            if text.is_empty() {
                format!("    \x1b[7m{}+{ANSI_RESET}", c.new)
            } else if let Some(code) = classify_inner_prefix_code(text) {
                format!(
                    "    \x1b[7m{}+{ANSI_RESET}\x1b[1;{code}m{text}{ANSI_RESET}",
                    c.new
                )
            } else {
                format!("    \x1b[7m{}+{ANSI_RESET}\x1b[1m{text}{ANSI_RESET}", c.new)
            }
        }
    }
}

fn build_json_output(creation_factor: u32, entries: &[RangeDiffEntry]) -> RangeDiffJsonOutput {
    let entries = entries
        .iter()
        .map(|entry| RangeDiffJsonEntry {
            status: entry.kind.as_str(),
            left_index: entry.left_index,
            left_commit: entry.left_id.map(|id| id.to_string()),
            right_index: entry.right_index,
            right_commit: entry.right_id.map(|id| id.to_string()),
            subject: entry.subject.clone(),
            patch_diff: entry
                .diff_lines
                .iter()
                .map(|line| format_diff_of_diff_line(line, None, false))
                .collect(),
        })
        .collect();
    RangeDiffJsonOutput {
        creation_factor,
        entries,
    }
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

async fn resolve_range_diff_color(output: &OutputConfig) -> CliResult<bool> {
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

    let color_diff = read_color_when("color.diff").await?;
    let color_ui = read_color_when("color.ui").await?;
    let effective = color_diff.or(color_ui).unwrap_or(GitColorWhen::Auto);
    Ok(match effective {
        GitColorWhen::Always => true,
        GitColorWhen::Never => false,
        GitColorWhen::Auto => is_tty,
    })
}

async fn load_range_diff_colors() -> RangeDiffColors {
    let diff_palette = load_diff_color_palette().await;
    let commit = match read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "color.diff.commit",
    )
    .await
    {
        Ok(Some(raw)) => parse_git_color(&raw).unwrap_or_else(|_| "\x1b[33m".to_string()),
        _ => "\x1b[33m".to_string(),
    };
    RangeDiffColors {
        old: diff_palette.old,
        new: diff_palette.new,
        frag: diff_palette.frag,
        commit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_commit(seed: u8, subject: &str, lines: &[&str]) -> CollectedCommit {
        let oid = ObjectHash::from_bytes(&[seed; 20]).unwrap();
        let scored_lines = lines
            .iter()
            .filter(|line| is_scored_range_diff_line(line))
            .count();
        let mut normalized_text = lines.join("\n");
        if !normalized_text.is_empty() {
            normalized_text.push('\n');
        }
        CollectedCommit {
            id: oid,
            subject: subject.to_string(),
            scored_lines,
            normalized_text,
        }
    }

    #[test]
    fn exact_and_fuzzy_matching_respect_creation_factor() {
        let l1 = sample_commit(
            1,
            "first commit",
            &[
                " ## Metadata ##",
                "Author: A <a@b>",
                "",
                " ## Commit message ##",
                "    first commit",
                "",
                " ## f ##",
                "@@",
                " line1",
                "+added_v1",
                " line3",
            ],
        );
        let l2 = sample_commit(
            2,
            "dropped commit",
            &[
                " ## Metadata ##",
                "Author: A <a@b>",
                "",
                " ## Commit message ##",
                "    dropped commit",
                "",
                " ## g ##",
                "@@",
                "+unrelated_g",
            ],
        );

        let r1 = sample_commit(
            3,
            "first commit",
            &[
                " ## Metadata ##",
                "Author: A <a@b>",
                "",
                " ## Commit message ##",
                "    first commit",
                "",
                " ## f ##",
                "@@",
                " line1",
                "+added_v2",
                " line3",
            ],
        );

        let entries = match_commit_series(&[l1, l2], &[r1], 60, false, false, false);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, CorrespondenceKind::Modified);
        assert_eq!(entries[0].left_index, Some(1));
        assert_eq!(entries[0].right_index, Some(1));
        assert_eq!(entries[1].kind, CorrespondenceKind::Deleted);
        assert_eq!(entries[1].left_index, Some(2));
    }

    #[test]
    fn jonker_volgenant_solves_minimum_assignment() {
        assert_eq!(MAX_COMMITS_PER_SIDE, 256);
        #[rustfmt::skip]
        let matrix = vec![
            10, 2, 100, 100,
            3, 15, 100, 100,
            100, 100, 0, 0,
            100, 100, 0, 0,
        ];
        let assign = jonker_volgenant_min_cost(&matrix, 4);
        assert_eq!(assign[0], 1);
        assert_eq!(assign[1], 0);
    }

    #[test]
    fn diff_of_diffs_dual_color_formats_nested_prefix() {
        let colors = RangeDiffColors {
            old: "\x1b[31m".to_string(),
            new: "\x1b[32m".to_string(),
            frag: "\x1b[36m".to_string(),
            commit: "\x1b[33m".to_string(),
        };
        let del = format_diff_of_diff_line(
            &DiffOfDiffLine::Delete("+old".to_string()),
            Some(&colors),
            true,
        );
        let ins = format_diff_of_diff_line(
            &DiffOfDiffLine::Insert("+new".to_string()),
            Some(&colors),
            true,
        );
        assert_eq!(del, "    \x1b[7m\x1b[31m-\x1b[m\x1b[2;32m+old\x1b[m");
        assert_eq!(ins, "    \x1b[7m\x1b[32m+\x1b[m\x1b[1;32m+new\x1b[m");
    }

    #[test]
    fn parse_diff_merge_styles_handles_variants() {
        let args = RangeDiffArgs {
            remerge_diff: true,
            ..Default::default()
        };
        assert_eq!(
            parse_diff_merge_style(&args).unwrap(),
            DiffMergeStyle::Remerge
        );

        let args = RangeDiffArgs {
            diff_merges: Some("first-parent".to_string()),
            ..Default::default()
        };
        assert_eq!(
            parse_diff_merge_style(&args).unwrap(),
            DiffMergeStyle::FirstParent
        );

        let args = RangeDiffArgs {
            diff_merges: Some("invalid".to_string()),
            ..Default::default()
        };
        assert!(parse_diff_merge_style(&args).is_err());
    }

    #[test]
    fn collect_range_commits_bounds_deep_base_clock_skew_and_overflow() {
        use git_internal::internal::object::signature::{Signature, SignatureType};

        let sig = |ts: usize| Signature {
            signature_type: SignatureType::Committer,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: ts,
            timezone: "+0000".to_string(),
        };
        let tree = ObjectHash::from_bytes(&[0u8; 20]).unwrap();
        let mk_commit = |ts: usize, parents: Vec<ObjectHash>, msg: &str| {
            Commit::new(sig(ts), sig(ts), tree, parents, msg)
        };

        // 1. Deep 100-commit base history + 2 commits on topic/main: must NOT walk full base.
        let mut graph: HashMap<ObjectHash, Commit> = HashMap::new();
        let mut prev = Vec::new();
        let mut base_tip = tree;
        for i in 1..=100usize {
            let c = mk_commit(i, prev, &format!("base-{i}\n"));
            base_tip = c.id;
            prev = vec![c.id];
            graph.insert(c.id, c);
        }
        let main1 = mk_commit(101, vec![base_tip], "main1\n");
        let topic1 = mk_commit(102, vec![base_tip], "topic1\n");
        let topic2 = mk_commit(103, vec![topic1.id], "topic2\n");
        let main1_id = main1.id;
        let topic1_id = topic1.id;
        let topic2_id = topic2.id;
        for c in [main1, topic1, topic2] {
            graph.insert(c.id, c);
        }

        let shallow = ShallowSet::empty();
        let mut load_count = 0usize;
        let collected = collect_range_commits_with_loader(
            main1_id,
            topic2_id,
            &shallow,
            DiffMergeStyle::Off,
            RangeWalkBudget::default(),
            |oid| {
                load_count += 1;
                graph
                    .get(oid)
                    .cloned()
                    .ok_or_else(|| CliError::fatal("missing commit"))
            },
        )
        .expect("small range over deep base");
        assert_eq!(
            collected.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![topic1_id, topic2_id]
        );
        assert!(
            load_count < 30,
            "bounded walk loaded too many commits from 100-commit base: {load_count}"
        );

        // 2. Clock-skewed shared ancestor popped early into `nodes` is purged when `exclude` reaches it.
        let root = mk_commit(10, vec![], "root\n");
        let shared = mk_commit(9999, vec![root.id], "skewed-shared\n");
        let exc = mk_commit(500, vec![shared.id], "exc\n");
        let inc = mk_commit(600, vec![shared.id], "inc\n");
        let mut skew_graph = HashMap::new();
        let exc_id = exc.id;
        let inc_id = inc.id;
        for c in [root, shared, exc, inc] {
            skew_graph.insert(c.id, c);
        }
        let skew_out = collect_range_commits_with_loader(
            exc_id,
            inc_id,
            &shallow,
            DiffMergeStyle::Off,
            RangeWalkBudget::default(),
            |oid| {
                skew_graph
                    .get(oid)
                    .cloned()
                    .ok_or_else(|| CliError::fatal("missing commit"))
            },
        )
        .expect("clock-skew range");
        assert_eq!(
            skew_out.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![inc_id]
        );

        // 3. Over-limit range fails closed DURING traversal with exit 128 without walking everything.
        let mut long_graph: HashMap<ObjectHash, Commit> = HashMap::new();
        let base_root = mk_commit(1, vec![], "long-root\n");
        let base_root_id = base_root.id;
        long_graph.insert(base_root_id, base_root);
        let mut tail = vec![base_root_id];
        let mut tip = base_root_id;
        for i in 2..=50usize {
            let c = mk_commit(i, tail, &format!("c-{i}\n"));
            tip = c.id;
            tail = vec![c.id];
            long_graph.insert(c.id, c);
        }
        let mut limited_loads = 0usize;
        let over_err = collect_range_commits_with_loader(
            base_root_id,
            tip,
            &shallow,
            DiffMergeStyle::Off,
            RangeWalkBudget {
                commits_per_side: 3,
                included_walk: 6,
                total_traversal: 100,
            },
            |oid| {
                limited_loads += 1;
                long_graph
                    .get(oid)
                    .cloned()
                    .ok_or_else(|| CliError::fatal("missing commit"))
            },
        )
        .expect_err("over-limit walk must fail during traversal");
        assert_eq!(over_err.exit_code(), 128);
        assert!(
            limited_loads < 20,
            "traversal should stop early instead of walking all 50 commits: {limited_loads}"
        );

        // 4. Exact commits_per_side + 1 failure (even within included_walk) returns exit 128.
        let small_over = collect_range_commits_with_loader(
            base_root_id,
            tip,
            &shallow,
            DiffMergeStyle::Off,
            RangeWalkBudget {
                commits_per_side: 5,
                included_walk: 60,
                total_traversal: 100,
            },
            |oid| {
                long_graph
                    .get(oid)
                    .cloned()
                    .ok_or_else(|| CliError::fatal("missing commit"))
            },
        )
        .expect_err("range > commits_per_side must fail");
        assert_eq!(small_over.exit_code(), 128);
    }

    #[test]
    fn patch_byte_budget_enforces_per_commit_and_aggregate_caps() {
        let mut budget = PatchByteBudget {
            per_commit_limit: 32,
            total_limit: 48,
            total_used: 0,
        };

        let mut first = PatchBuilder::new(&mut budget);
        first.push_line(" ## Metadata ##").expect("16 bytes fits");
        first.push_line("Author: A").expect("26 bytes fits");
        let (scored, text) = first.finish();
        assert_eq!(scored, 1);
        assert_eq!(text, " ## Metadata ##\nAuthor: A\n");

        // Second commit exceeds aggregate budget before per-commit limit.
        let mut second = PatchBuilder::new(&mut budget);
        second.push_line("012345678901234").expect("16+26=42 fits");
        let agg_err = second
            .push_line("0123456789")
            .expect_err("exceeding aggregate total_limit must fail");
        assert_eq!(agg_err.exit_code(), 128);
        assert!(agg_err.message().contains("aggregate limit"));

        // Per-commit limit triggers even when aggregate limit is ample.
        let mut wide_budget = PatchByteBudget {
            per_commit_limit: 16,
            total_limit: 1024,
            total_used: 0,
        };
        let mut third = PatchBuilder::new(&mut wide_budget);
        let commit_err = third
            .push_line("0123456789abcdef")
            .expect_err("17 bytes (> 16) must trigger per-commit limit");
        assert_eq!(commit_err.exit_code(), 128);
        assert!(commit_err.message().contains("per-commit limit"));
    }

    #[test]
    fn changed_blob_budget_skips_identical_subtrees_and_rejects_oversize_diff_inputs() {
        use git_internal::internal::object::tree::TreeItem;

        let oid = |seed: u8| ObjectHash::from_bytes(&[seed; 20]).unwrap();
        let make_tree = |items: Vec<TreeItem>| Tree::from_tree_items(items).unwrap();

        let same_sub_id = oid(10);
        let old_changed_sub_id = oid(11);
        let new_changed_sub_id = oid(12);
        let old_blob_id = oid(21);
        let new_blob_id = oid(22);
        let unchanged_top_blob_id = oid(23);

        let old_root = make_tree(vec![
            TreeItem::new(TreeItemMode::Tree, same_sub_id, "same".to_string()),
            TreeItem::new(TreeItemMode::Tree, old_changed_sub_id, "sub".to_string()),
            TreeItem::new(
                TreeItemMode::Blob,
                unchanged_top_blob_id,
                "top.txt".to_string(),
            ),
        ]);
        let new_root = make_tree(vec![
            TreeItem::new(TreeItemMode::Tree, same_sub_id, "same".to_string()),
            TreeItem::new(TreeItemMode::Tree, new_changed_sub_id, "sub".to_string()),
            TreeItem::new(
                TreeItemMode::Blob,
                unchanged_top_blob_id,
                "top.txt".to_string(),
            ),
        ]);
        let old_sub = make_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            old_blob_id,
            "file.bin".to_string(),
        )]);
        let new_sub = make_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            new_blob_id,
            "file.bin".to_string(),
        )]);

        let old_root_id = old_root.id;
        let new_root_id = new_root.id;
        let mut trees = HashMap::new();
        trees.insert(old_root_id, old_root);
        trees.insert(new_root_id, new_root);
        trees.insert(old_changed_sub_id, old_sub);
        trees.insert(new_changed_sub_id, new_sub);
        // Intentionally omit `same_sub_id`: identical subtrees must not even be loaded.

        let blobs = collect_changed_blob_oids_with_loader(
            Some(&old_root_id),
            &new_root_id,
            MAX_COMMIT_DIFF_TREE_ENTRIES,
            MAX_COMMIT_DIFF_TREE_DEPTH,
            |id| {
                trees
                    .get(id)
                    .cloned()
                    .ok_or_else(|| CliError::fatal(format!("unexpected tree load {id}")))
            },
        )
        .expect("collect changed blobs");
        assert_eq!(blobs.len(), 2);
        assert!(blobs.contains(&old_blob_id));
        assert!(blobs.contains(&new_blob_id));
        assert!(!blobs.contains(&unchanged_top_blob_id));

        let commit_id = oid(99);
        assert!(enforce_changed_blob_budget(&commit_id, 100, Ok(vec![Some(40), Some(60)])).is_ok());

        let over_sum = enforce_changed_blob_budget(&commit_id, 100, Ok(vec![Some(60), Some(41)]))
            .expect_err("sum > max_blob_bytes must fail");
        assert_eq!(over_sum.exit_code(), 128);

        let over_limit_err = enforce_changed_blob_budget(
            &commit_id,
            100,
            Err(GitError::InvalidObjectInfo(
                "preview aggregate cache load cost exceeds 100 bytes".to_string(),
            )),
        )
        .expect_err("oversize error from storage must fail closed");
        assert_eq!(over_limit_err.exit_code(), 128);
        assert!(over_limit_err.message().contains("blob budget"));
    }

    #[test]
    fn remerge_parent_budget_rejects_excessive_parent_count() {
        let tree = ObjectHash::from_bytes(&[1u8; 20]).unwrap();
        let mut commit = Commit::from_tree_id(tree, Vec::new(), "octopus merge");
        commit.parent_commit_ids = (0..=MAX_REMERGE_PARENTS)
            .map(|i| {
                let mut bytes = [0u8; 20];
                bytes[0] = (i & 0xff) as u8;
                bytes[1] = ((i >> 8) & 0xff) as u8;
                ObjectHash::from_bytes(&bytes).unwrap()
            })
            .collect();

        let err = check_remerge_parent_blob_budget(&commit, MAX_COMMIT_DIFF_BLOB_BYTES)
            .expect_err("excessive parent count must fail before loading storage");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(err.message().contains("remerge parent count"));
    }

    #[test]
    fn remerge_parent_budget_helper_enforces_commit_byte_cap() {
        let commit_id = ObjectHash::from_bytes(&[42u8; 20]).unwrap();
        let mut total = 0u64;
        accumulate_parent_commit_budget(&commit_id, &mut total, 16 * 1024 * 1024, 32 * 1024 * 1024)
            .expect("within budget");
        accumulate_parent_commit_budget(&commit_id, &mut total, 16 * 1024 * 1024, 32 * 1024 * 1024)
            .expect("exact budget");
        assert_eq!(total, 32 * 1024 * 1024);

        let err = accumulate_parent_commit_budget(&commit_id, &mut total, 1, 32 * 1024 * 1024)
            .expect_err("exceeding aggregate parent commit byte cap must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(err.message().contains("metadata budget"));
    }
}
