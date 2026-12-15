//! Implements `rev-list` to enumerate commits reachable from revisions.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::Read,
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        object::{commit::Commit, tree::TreeItemMode},
        pack::pack_index::{parse_idx_v1, parse_idx_v2},
    },
};
use libra_core::internal::pack_bitmap::{EwahBitmap, parse_pack_bitmap};

#[cfg(test)]
use crate::command::rev_list_input::ref_is_hidden;
use crate::{
    command::rev_list_input::{
        RevListInputItem, git_namespace_prefix, normalize_full_ref_glob, normalize_short_ref_glob,
        ref_is_hidden_in_namespace, wildmatch,
    },
    internal::{branch::Branch, config::ConfigKv, head::Head},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        storage::local::DiskInfoReader,
        util,
    },
};

#[path = "rev_list_cherry.rs"]
mod rev_list_cherry;
#[path = "rev_list_children.rs"]
mod rev_list_children;
#[path = "rev_list_filter.rs"]
mod rev_list_filter;
#[path = "rev_list_filter_spec.rs"]
mod rev_list_filter_spec;
pub(crate) use rev_list_filter_spec::{ObjectFilterSpec, parse_filter_spec};
#[path = "rev_list_objects.rs"]
mod rev_list_objects;
#[path = "rev_list_output.rs"]
mod rev_list_output;
#[path = "rev_list_spec.rs"]
mod rev_list_spec;

use rev_list_cherry::{RevListSelectedCommit, apply_cherry_filters, attach_cherry_metadata};
#[cfg(test)]
use rev_list_cherry::{mark_cherry_equivalents_with_source, patch_signature_from_blobs};
use rev_list_children::build_rev_list_children;
#[cfg(test)]
use rev_list_filter::{
    ParentCountFilter, commit_changes_matching_pathspecs, one_relevant_parent,
    parse_rev_list_count, rewrite_commit_parents,
};
use rev_list_filter::{
    ResolvedRevListCounts, commit_matches_author, commit_matches_committer, commit_matches_message,
    commit_matches_parent_count, commit_matches_time_window, filter_commits_by_pathspecs,
    filter_commits_full_history, parent_count_filter, resolve_rev_list_counts,
    rev_list_author_filter, rev_list_committer_filter, rev_list_message_filter,
    rev_list_time_window, sort_rev_list_commits, sort_rev_list_commits_topo,
};
use rev_list_filter_spec::{CompiledSparsePatterns, ObjectFilter, resolve_object_filter};
use rev_list_objects::{
    HASH_SET_ENTRY_BYTES, MAX_TAG_PEEL_DEPTH, ObjectWalkBudget, ObjectWalkOptions,
    ObjectWalkSource, RevListEvent, collect_rev_list_events_with_budget, commit_memory_bytes,
    is_missing_object_error, load_local_blob_bounded, load_local_commit_bounded,
    load_local_tree_bounded, object_load_cli_error, string_set_entry_bytes,
    tree_items_memory_bytes,
};
#[cfg(test)]
use rev_list_objects::{
    LoadedCommit, LoadedTag, LoadedTree, PendingObject, PendingObjectKind, UninterestingObject,
    collect_rev_list_events,
};
use rev_list_output::{
    REV_LIST_EXAMPLES, RevListEntry, RevListMissingInfo, RevListOutput, emit_human_rev_list,
    parse_rev_list_pretty,
};
#[cfg(test)]
use rev_list_output::{
    RevListObject, commit_prefix_marker, format_rev_list_object, format_rev_list_object_nul,
    indent_commit_message, write_rev_list_header_output_with_source,
};
use rev_list_spec::{
    EvaluatedRevInput, RevListDebugHookGuard, RevisionTerm, classify_positional_specs,
    collect_date_priority_selection, filter_commits_by_ancestry_path, load_shallow_set,
    parse_revision_term, reset_rev_list_debug_counters, resolve_ancestry_path_anchor,
    resolve_revision_selection, single_positive_tip_spec,
};
#[cfg(test)]
use rev_list_spec::{
    ResolvedTarget, RevProbeResult, classify_rev_list_items, collect_head_tree_closure_with_budget,
    collect_reachable_commits_with_budget, include_tip_hash_with_budget,
    peel_object_endpoint_with_budget, stage_index_entries_with_budget,
    walk_date_priority_with_budget,
};

const ANCESTRY_PATH_IMPLICIT_SENTINEL: &str = "\0";

/// `--missing=<action>` (Git's rev-list missing-object policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MissingAction {
    /// Fail with `LBR-REPO-002` on the first missing object.
    Error,
    /// Skip missing objects.
    AllowAny,
    /// Skip missing objects and append `?<oid>` lines.
    Print,
    /// Skip missing objects and append `?<oid>` lines with path and object type metadata.
    #[value(name = "print-info")]
    PrintInfo,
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

    /// Do not include refs that would be hidden by `git-<SECTION>` according
    /// to `transfer.hideRefs` and `<SECTION>.hideRefs` configuration
    /// (`fetch`, `receive`, or `uploadpack`). Applies to the following `--all`
    /// or `--glob`; cannot be combined before `--branches`, `--tags`, or
    /// `--remotes`.
    #[clap(
        long = "exclude-hidden",
        value_name = "SECTION",
        require_equals = true,
        action = clap::ArgAction::Append
    )]
    pub exclude_hidden: Vec<String>,

    /// Show commits in committer-date order (newest first).
    #[clap(long)]
    pub date_order: bool,

    /// Show commits in topological order (children before parents, without
    /// interleaving parallel lines of history).
    #[clap(long = "topo-order")]
    pub topo_order: bool,

    /// Draw a text-based graphical representation of the commit history on the
    /// left-hand side of the output. Implies `--topo-order`.
    #[clap(long = "graph")]
    pub graph: bool,

    /// Pretty-print commit contents using a built-in format (`oneline`, `short`,
    /// `medium`, `full`, `fuller`, `reference`, `raw`) or custom `format:<string>`
    /// / `tformat:<string>` template.
    #[clap(
        long = "pretty",
        value_name = "FORMAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "medium"
    )]
    pub pretty: Option<String>,

    /// Pretty-print commit contents using `<FORMAT>` (equivalent to `--pretty=<FORMAT>`).
    #[clap(long = "format", value_name = "FORMAT")]
    pub format: Option<String>,

    /// Shorthand for `--pretty=oneline --abbrev-commit`.
    #[clap(long = "oneline")]
    pub oneline: bool,

    /// Omit the `commit <oid>` header line when printing custom `--format` output.
    #[clap(long = "no-commit-header", overrides_with = "commit_header")]
    pub no_commit_header: bool,

    /// Include the `commit <oid>` header line when printing custom `--format` output.
    #[clap(long = "commit-header", overrides_with = "no_commit_header")]
    pub commit_header: bool,

    /// Read additional revision arguments (and optional `--` followed by paths)
    /// from standard input.
    #[clap(long = "stdin")]
    pub stdin: bool,

    /// Stop parsing options; treat subsequent tokens before `--` as revisions.
    #[clap(long = "end-of-options")]
    pub end_of_options: bool,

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

    /// Do not prune history when pathspecs are given: traverse all parents and
    /// apply Git's full-history TREESAME filtering and parent rewriting (with
    /// `--parents`).
    #[clap(long = "full-history")]
    pub full_history: bool,

    /// Only display commits that exist directly on the ancestry chain between
    /// the excluded bottom commits (or explicitly given `<COMMIT>` anchors) and
    /// the tips. Repeatable; implies full-history semantics under pathspecs.
    #[clap(
        long = "ancestry-path",
        value_name = "COMMIT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ANCESTRY_PATH_IMPLICIT_SENTINEL,
        action = clap::ArgAction::Append
    )]
    pub ancestry_path: Vec<String>,

    /// Use packfile reachability bitmaps (`.bitmap`) when available to
    /// accelerate counting and disk-usage queries, falling back to normal
    /// traversal when no usable bitmap exists.
    #[clap(long = "use-bitmap-index")]
    pub use_bitmap_index: bool,

    /// Print only objects that are not stored in a packfile.
    #[clap(long = "unpacked")]
    pub unpacked: bool,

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

    /// Pretend as if all objects mentioned as entries in the index are listed
    /// on the command line at this position. Repeatable; respects preceding
    /// `--not`.
    #[clap(long = "indexed-objects", action = clap::ArgAction::Count)]
    pub indexed_objects: u8,

    /// Also list the tree and blob objects reachable from the printed commits
    /// (deduplicated), each as `<oid> <path>` after the commit lines.
    #[clap(long)]
    pub objects: bool,

    /// Emit reachable trees and blobs immediately after the commit that
    /// references them under `--objects` instead of listing all commits first.
    #[clap(long = "in-commit-order")]
    pub in_commit_order: bool,

    /// Omit objects from `--objects` output matching `<FILTER_SPEC>`
    /// (`blob:none`, `blob:limit=<n>[kmg]`, `tree:<depth>`,
    /// `object:type=<commit|tag|tree|blob>`, `sparse:oid=<blob>`,
    /// `combine:<a>+<b>`). Repeatable (filters are intersected); `--no-filter`
    /// clears previous filters.
    #[clap(
        long = "filter",
        value_name = "FILTER_SPEC",
        allow_hyphen_values = true,
        action = clap::ArgAction::Append
    )]
    pub filter: Vec<String>,

    /// Clear any preceding `--filter=<spec>` options.
    #[clap(long = "no-filter", action = clap::ArgAction::Count)]
    pub no_filter: u8,

    /// Apply `--filter=<spec>` to objects explicitly provided on the command
    /// line as well as objects reached during traversal.
    #[clap(long = "filter-provided-objects")]
    pub filter_provided_objects: bool,

    /// Print a list of objects omitted by `--filter=<spec>`, each prefixed
    /// with `~`.
    #[clap(long = "filter-print-omitted")]
    pub filter_print_omitted: bool,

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
    /// drops them and appends `?<oid>` lines, `print-info` also includes
    /// path and type metadata, and `allow-promisor` drops missing objects
    /// reachable from a configured promisor remote's tracking refs
    /// (`remote.<name>.promisor=true`) while failing on unattributed missing
    /// objects. None of these actions trigger on-demand promisor fetches.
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
    /// Defaults to raw byte count; pass `human` for human-readable units.
    #[clap(long = "disk-usage", value_name = "FORMAT", num_args = 0..=1, default_missing_value = "raw", require_equals = true)]
    pub disk_usage: Option<String>,

    /// Paths to limit the commit list after an explicit `--` separator
    #[clap(last = true, value_name = "PATH")]
    pub pathspecs: Vec<String>,

    /// Ordered pre-`--` argv input stream captured by `src/cli.rs` via
    /// `scan_rev_list_inputs` (ADR-RL-06 / RL-06 / RL-07).
    #[clap(skip)]
    pub(crate) scanned_inputs: Option<Vec<RevListInputItem>>,
}

/// Total on-disk size of the resolved objects using [`DiskInfoReader`]
/// (loose objects use compressed file size; packed objects use pack entry size
/// across v1/v2 pack indexes and alternates).
fn disk_usage_bytes_from_output(result: &RevListOutput, want_objects: bool) -> CliResult<u64> {
    let mut reader = DiskInfoReader::new(&path::objects());
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut total: u64 = 0;

    for id in &result.commits {
        let hash = crate::internal::object_format::parse_repo_oid(id)
            .map_err(|error| CliError::fatal(format!("bad object id '{id}': {error}")))?;
        if seen.insert(hash)
            && let Ok(Some(info)) = reader.object_disk_info(&hash)
        {
            total = total.saturating_add(info.disk_size);
        }
    }
    if want_objects {
        for obj in &result.objects {
            let hash =
                crate::internal::object_format::parse_repo_oid(&obj.oid).map_err(|error| {
                    CliError::fatal(format!("bad object id '{}': {error}", obj.oid))
                })?;
            if seen.insert(hash)
                && let Ok(Some(info)) = reader.object_disk_info(&hash)
            {
                total = total.saturating_add(info.disk_size);
            }
        }
    }
    Ok(total)
}

/// Bitwise helpers on [`EwahBitmap`] for reachability queries.
fn bitmap_xor(a: &EwahBitmap, b: &EwahBitmap) -> EwahBitmap {
    let max_bits = a.bit_size().max(b.bit_size());
    let mut out = EwahBitmap::with_capacity(max_bits);
    let mut a_bits = HashSet::new();
    for pos in a.iter_ones() {
        a_bits.insert(pos);
    }
    let mut b_bits = HashSet::new();
    for pos in b.iter_ones() {
        b_bits.insert(pos);
    }
    for &pos in a_bits.symmetric_difference(&b_bits) {
        out.set(pos);
    }
    out
}

fn bitmap_and_not(included: &EwahBitmap, excluded: &EwahBitmap) -> EwahBitmap {
    let mut out = EwahBitmap::with_capacity(included.bit_size());
    for pos in included.iter_ones() {
        if !excluded.get(pos) {
            out.set(pos);
        }
    }
    out
}

fn bitmap_and(a: &EwahBitmap, b: &EwahBitmap) -> EwahBitmap {
    let mut out = EwahBitmap::with_capacity(a.bit_size().min(b.bit_size()));
    for pos in a.iter_ones() {
        if b.get(pos) {
            out.set(pos);
        }
    }
    out
}

struct LoadedPackBitmap {
    pack_sizes_by_pos: Vec<u64>,
    oid_to_pack_pos: HashMap<ObjectHash, usize>,
    commits_type: EwahBitmap,
    trees_type: EwahBitmap,
    blobs_type: EwahBitmap,
    tags_type: EwahBitmap,
    commit_bitmaps: HashMap<ObjectHash, EwahBitmap>,
}

const MAX_BITMAP_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IDX_FILE_BYTES: u64 = 64 * 1024 * 1024;

fn read_bounded_file(file_path: &std::path::Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = std::fs::File::open(file_path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

fn load_first_valid_pack_bitmap(objects_dir: &std::path::Path) -> Option<LoadedPackBitmap> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let hash_len = hash_kind.size();
    let pack_dir = objects_dir.join("pack");
    let entries = std::fs::read_dir(&pack_dir).ok()?;
    let mut bitmap_paths: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|ext| ext.to_str()) == Some("bitmap"))
        .collect();
    bitmap_paths.sort();

    for bitmap_path in bitmap_paths {
        let idx_path = bitmap_path.with_extension("idx");
        let pack_path = bitmap_path.with_extension("pack");
        let pack_len = std::fs::metadata(&pack_path).ok()?.len();
        if pack_len < (hash_len as u64).saturating_add(12) {
            continue;
        }
        let Some(bitmap_bytes) = read_bounded_file(&bitmap_path, MAX_BITMAP_FILE_BYTES) else {
            continue;
        };
        let Ok(parsed_bm) = parse_pack_bitmap(&bitmap_bytes, hash_kind) else {
            continue;
        };
        let Some(idx_bytes) = read_bounded_file(&idx_path, MAX_IDX_FILE_BYTES) else {
            continue;
        };
        let (idx_entries, idx_pack_checksum): (Vec<(ObjectHash, u64)>, Vec<u8>) =
            if idx_bytes.len() >= 8 && &idx_bytes[0..4] == b"\xfftOc" {
                let Ok(idx) = parse_idx_v2(&idx_bytes, hash_kind) else {
                    continue;
                };
                if idx_bytes.len() < hash_len * 2 {
                    continue;
                }
                let pack_cs =
                    idx_bytes[idx_bytes.len() - hash_len * 2..idx_bytes.len() - hash_len].to_vec();
                let entries = idx
                    .entries
                    .into_iter()
                    .map(|e| (e.hash, e.offset))
                    .collect();
                (entries, pack_cs)
            } else if hash_kind == git_internal::hash::HashKind::Sha1 {
                let Ok(idx) = parse_idx_v1(&idx_bytes) else {
                    continue;
                };
                if idx_bytes.len() < hash_len * 2 {
                    continue;
                }
                let pack_cs =
                    idx_bytes[idx_bytes.len() - hash_len * 2..idx_bytes.len() - hash_len].to_vec();
                let entries = idx
                    .entries
                    .into_iter()
                    .map(|e| (e.hash, e.offset))
                    .collect();
                (entries, pack_cs)
            } else {
                continue;
            };

        if parsed_bm.pack_checksum != idx_pack_checksum {
            continue;
        }

        let mut by_offset: Vec<(u64, ObjectHash)> = idx_entries
            .iter()
            .map(|(oid, offset)| (*offset, *oid))
            .collect();
        by_offset.sort_by_key(|(offset, _)| *offset);

        let pack_data_end = pack_len.saturating_sub(hash_len as u64);
        let mut pack_sizes_by_pos = Vec::with_capacity(by_offset.len());
        let mut oid_to_pack_pos = HashMap::with_capacity(by_offset.len());
        for (pos, &(offset, oid)) in by_offset.iter().enumerate() {
            let next_offset = by_offset
                .get(pos + 1)
                .map(|(next_off, _)| *next_off)
                .unwrap_or(pack_data_end);
            let entry_size = next_offset.saturating_sub(offset);
            pack_sizes_by_pos.push(entry_size);
            oid_to_pack_pos.insert(oid, pos);
        }

        // Decode XOR-chained commit bitmaps into standalone commit reachability sets.
        let mut decoded_entries: Vec<EwahBitmap> =
            Vec::with_capacity(parsed_bm.commit_bitmaps.len());
        let mut commit_bitmaps: HashMap<ObjectHash, EwahBitmap> =
            HashMap::with_capacity(parsed_bm.commit_bitmaps.len());
        let mut valid_entries = true;
        for (idx, entry) in parsed_bm.commit_bitmaps.iter().enumerate() {
            let Some((commit_oid, _)) = idx_entries.get(entry.commit_idx_pos as usize) else {
                valid_entries = false;
                break;
            };
            let full_bm = if entry.xor_offset == 0 {
                entry.bitmap.clone()
            } else {
                let offset = entry.xor_offset as usize;
                if offset > idx {
                    valid_entries = false;
                    break;
                }
                bitmap_xor(&entry.bitmap, &decoded_entries[idx - offset])
            };
            commit_bitmaps.insert(*commit_oid, full_bm.clone());
            decoded_entries.push(full_bm);
        }
        if !valid_entries {
            continue;
        }

        return Some(LoadedPackBitmap {
            pack_sizes_by_pos,
            oid_to_pack_pos,
            commits_type: parsed_bm.commits_type,
            trees_type: parsed_bm.trees_type,
            blobs_type: parsed_bm.blobs_type,
            tags_type: parsed_bm.tags_type,
            commit_bitmaps,
        });
    }
    None
}

fn fill_bitmap_from_commit_tip(
    bm_index: &LoadedPackBitmap,
    storage: &ClientStorage,
    shallow: &crate::internal::shallow::ShallowSet,
    tip: ObjectHash,
    want_objects: bool,
    out: &mut EwahBitmap,
    budget: &mut ObjectWalkBudget,
) -> Option<()> {
    let mut queue = VecDeque::new();
    let mut seen_commits = HashSet::new();
    let mut seen_trees = HashSet::new();
    queue.push_back(tip);

    while let Some(commit_id) = queue.pop_front() {
        if !seen_commits.insert(commit_id) {
            continue;
        }
        if let Some(commit_bm) = bm_index.commit_bitmaps.get(&commit_id) {
            out.union_with(commit_bm);
            continue;
        }
        let &pack_pos = bm_index.oid_to_pack_pos.get(&commit_id)?;
        out.set(pack_pos);
        let commit_limit = budget
            .commit_read_limit("rev-list --use-bitmap-index")
            .ok()?;
        let loaded = load_local_commit_bounded(storage, &commit_id, commit_limit).ok()?;
        budget
            .charge_decoded(loaded.raw_bytes, "rev-list --use-bitmap-index")
            .ok()?;
        if want_objects {
            let mut tree_queue = VecDeque::new();
            tree_queue.push_back(loaded.commit.tree_id);
            while let Some(tree_id) = tree_queue.pop_front() {
                if !seen_trees.insert(tree_id) {
                    continue;
                }
                let &t_pos = bm_index.oid_to_pack_pos.get(&tree_id)?;
                if out.get(t_pos) {
                    continue;
                }
                out.set(t_pos);
                let tree_limit = budget.tree_read_limit("rev-list --use-bitmap-index").ok()?;
                let loaded_tree = load_local_tree_bounded(storage, &tree_id, tree_limit).ok()?;
                budget
                    .charge_decoded(loaded_tree.raw_bytes, "rev-list --use-bitmap-index")
                    .ok()?;
                for item in &loaded_tree.tree.tree_items {
                    match item.mode {
                        TreeItemMode::Tree => tree_queue.push_back(item.id),
                        TreeItemMode::Commit => {}
                        _ => {
                            let &b_pos = bm_index.oid_to_pack_pos.get(&item.id)?;
                            out.set(b_pos);
                        }
                    }
                }
            }
        }
        for &parent in shallow.parents_for_walk(&loaded.commit.id, &loaded.commit.parent_commit_ids)
        {
            queue.push_back(parent);
        }
    }
    Some(())
}

/// Attempt to satisfy `--use-bitmap-index` (`--disk-usage` or `--count`) directly
/// from a verified `.bitmap` index when all requested tips live in the bitmapped
/// pack and no incompatible flags are active. Returns `Ok(None)` to fall back
/// cleanly to the standard traversal whenever no usable bitmap applies.
#[allow(clippy::too_many_arguments)]
async fn try_bitmap_index_fast_path(
    args: &RevListArgs,
    counts: ResolvedRevListCounts,
    argv_items: &[RevListInputItem],
    hidden_rules: &[Vec<String>],
    object_filter: &ObjectFilter,
    want_objects: bool,
    effective_pathspecs: &[String],
    walk_budget: &mut ObjectWalkBudget,
) -> CliResult<Option<(usize, u64)>> {
    if !args.use_bitmap_index || (args.disk_usage.is_none() && !args.count) {
        return Ok(None);
    }
    let ineligible = args.unpacked
        || !effective_pathspecs.is_empty()
        || args.first_parent
        || args.full_history
        || !args.ancestry_path.is_empty()
        || args.author.is_some()
        || args.committer.is_some()
        || !args.grep.is_empty()
        || args.since.is_some()
        || args.until.is_some()
        || args.merges
        || args.no_merges
        || counts.min_parents.is_some()
        || counts.max_parents.is_some()
        || counts.max_count.is_some()
        || counts.skip > 0
        || args.boundary
        || args.objects_edge
        || args.objects_edge_aggressive
        || args.left_right
        || args.left_only
        || args.right_only
        || args.cherry_pick
        || args.cherry_mark
        || args.cherry
        || (!args.do_walk && args.no_walk.is_some())
        || args.filter_provided_objects
        || args.missing != MissingAction::Error
        || !object_filter.is_bitmap_compatible();
    if ineligible {
        return Ok(None);
    }

    let Some(bm_index) = load_first_valid_pack_bitmap(&path::objects()) else {
        return Ok(None);
    };

    let (evaluated_inputs, _display_inputs) =
        evaluate_ordered_rev_list_inputs(argv_items, hidden_rules, walk_budget).await?;
    let storage = ClientStorage::try_init(path::objects())?;
    let shallow = load_shallow_set()?;

    let mut included_bm = EwahBitmap::new();
    let mut excluded_bm = EwahBitmap::new();

    for input in &evaluated_inputs {
        let EvaluatedRevInput::Single { spec, negated } = input else {
            return Ok(None);
        };
        let (tag_limit, commit_limit, tree_limit, remaining) =
            walk_budget.spec_read_limits("rev-list --use-bitmap-index")?;
        let Ok((initial_oid, decoded_bytes)) = util::resolve_object_spec_bounded_with_limits_typed(
            spec,
            tag_limit,
            commit_limit,
            tree_limit,
            remaining,
        )
        .await
        else {
            return Ok(None);
        };
        walk_budget.charge_decoded(decoded_bytes, "rev-list --use-bitmap-index")?;
        let Ok(endpoint) = rev_list_spec::peel_object_endpoint_with_budget(
            &storage,
            initial_oid,
            spec,
            walk_budget,
        ) else {
            return Ok(None);
        };
        walk_budget.release_frame(endpoint.tags_frame_bytes);
        if !endpoint.tags.is_empty() {
            return Ok(None);
        }
        let rev_list_spec::ResolvedTarget::Commit(commit_id) = endpoint.target else {
            return Ok(None);
        };
        let target_bm = if *negated {
            &mut excluded_bm
        } else {
            &mut included_bm
        };
        if fill_bitmap_from_commit_tip(
            &bm_index,
            &storage,
            &shallow,
            commit_id,
            want_objects,
            target_bm,
            walk_budget,
        )
        .is_none()
        {
            return Ok(None);
        }
    }

    let reachable = bitmap_and_not(&included_bm, &excluded_bm);
    let filtered = if !want_objects {
        bitmap_and(&reachable, &bm_index.commits_type)
    } else if object_filter.is_active() {
        let mut allowed_types = EwahBitmap::new();
        if object_filter.allows_commit() {
            allowed_types.union_with(&bm_index.commits_type);
        }
        if object_filter.allows_tree_at_depth(0) {
            allowed_types.union_with(&bm_index.trees_type);
        }
        if object_filter.allows_blob_without_size_limit(0) {
            allowed_types.union_with(&bm_index.blobs_type);
        }
        if object_filter.allows_tag() {
            allowed_types.union_with(&bm_index.tags_type);
        }
        bitmap_and(&reachable, &allowed_types)
    } else {
        reachable
    };

    let mut total_bytes: u64 = 0;
    let ones = filtered.iter_ones();
    let count = ones.len();
    for pos in ones {
        if let Some(&sz) = bm_index.pack_sizes_by_pos.get(pos) {
            total_bytes = total_bytes.saturating_add(sz);
        }
    }
    Ok(Some((count, total_bytes)))
}

/// Render bytes matching Git's `strbuf_humanise_bytes` (`strbuf.c`):
/// `<N> bytes` (or `1 byte`) below 1024, otherwise two decimal places in
/// `KiB`, `MiB`, or `GiB`.
pub(super) fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= (1u64 << 30) {
        format!("{:.2} GiB", (bytes as f64) / GIB)
    } else if bytes >= (1u64 << 20) {
        format!("{:.2} MiB", (bytes as f64) / MIB)
    } else if bytes >= (1u64 << 10) {
        format!("{:.2} KiB", (bytes as f64) / KIB)
    } else if bytes == 1 {
        "1 byte".to_string()
    } else {
        format!("{bytes} bytes")
    }
}

/// Validate `--disk-usage=<format>` before any revision resolution or walk (RL-19 / ADR-RL-03).
/// Accepts `human` (Git) and `raw` (retained for backward compatibility); rejects
/// any other value with Git's U-type diagnostic (`LBR-CLI-002`, exit 129).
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

/// Classify recognized-but-unsupported Git `rev-list` options before any
/// revision resolution or walk.
pub(super) fn classify_unsupported_options(_args: &RevListArgs) -> CliResult<()> {
    Ok(())
}

/// Validate `-z` incompatible option combinations before any revision resolution
/// or walk (RL-04 / RL-17 / ADR-RL-04 / ADR-RL-11). Rejects combinations Git
/// forbids with U-type `LBR-CLI-002` and exit 129.
pub(super) fn validate_nul_terminated_combinations(args: &RevListArgs) -> CliResult<()> {
    if args.nul_terminated
        && (args.timestamp
            || args.header
            || args.disk_usage.is_some()
            || args.use_bitmap_index
            || args.objects_edge
            || args.objects_edge_aggressive
            || args.left_right
            || args.cherry_mark
            || args.cherry
            || args.graph
            || args.pretty.is_some()
            || args.format.is_some()
            || args.oneline)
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
    // GC-RL-02 / RL-20: classify unsupported options before any walk or output.
    classify_unsupported_options(&args)?;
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

    if args.graph && args.reverse {
        return Err(CliError::command_usage(
            "options '--graph' and '--reverse' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129));
    }
    let pretty_spec = parse_rev_list_pretty(
        args.pretty.as_deref(),
        args.format.as_deref(),
        args.oneline,
        args.no_commit_header && !args.commit_header,
    )?;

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

    let mut walk_budget = ObjectWalkBudget::default();
    let result = resolve_rev_list(&args, counts, pretty_spec, &mut walk_budget).await?;

    if let Some(format) = &args.disk_usage {
        let bytes = match result.bitmap_disk_usage_bytes {
            Some(bitmap_bytes) => bitmap_bytes,
            None => disk_usage_bytes_from_output(&result, want_objects)?,
        };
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
        emit_human_rev_list(output, &result, &mut walk_budget)
    }
}

const MAX_STDIN_BYTES: u64 = 64 * 1024 * 1024;

/// Read additional revision inputs and optional `--` pathspecs from standard
/// input for `--stdin`.
fn read_rev_list_stdin_inputs() -> CliResult<(Vec<RevListInputItem>, Vec<String>)> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_STDIN_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| {
            CliError::fatal(format!("failed to read rev-list --stdin: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
    if (raw.len() as u64) > MAX_STDIN_BYTES {
        return Err(CliError::fatal(format!(
            "rev-list --stdin input exceeded maximum size ({MAX_STDIN_BYTES} bytes)"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    let text = String::from_utf8_lossy(&raw);
    let mut items = Vec::new();
    let mut paths = Vec::new();
    let mut in_paths = false;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if !in_paths {
            if line == "--" {
                in_paths = true;
                continue;
            }
            if line == "--not" {
                items.push(RevListInputItem::Not);
            } else if line == "--all" {
                items.push(RevListInputItem::All);
            } else if line == "--branches" {
                items.push(RevListInputItem::Branches {
                    pattern: None,
                    raw: line.to_string(),
                });
            } else if let Some(pat) = line.strip_prefix("--branches=") {
                items.push(RevListInputItem::Branches {
                    pattern: Some(pat.to_string()),
                    raw: line.to_string(),
                });
            } else if line == "--tags" {
                items.push(RevListInputItem::Tags {
                    pattern: None,
                    raw: line.to_string(),
                });
            } else if let Some(pat) = line.strip_prefix("--tags=") {
                items.push(RevListInputItem::Tags {
                    pattern: Some(pat.to_string()),
                    raw: line.to_string(),
                });
            } else if line == "--remotes" {
                items.push(RevListInputItem::Remotes {
                    pattern: None,
                    raw: line.to_string(),
                });
            } else if let Some(pat) = line.strip_prefix("--remotes=") {
                items.push(RevListInputItem::Remotes {
                    pattern: Some(pat.to_string()),
                    raw: line.to_string(),
                });
            } else if let Some(pat) = line.strip_prefix("--glob=") {
                items.push(RevListInputItem::Glob {
                    pattern: pat.to_string(),
                    raw: line.to_string(),
                });
            } else if let Some(pat) = line.strip_prefix("--exclude=") {
                items.push(RevListInputItem::Exclude {
                    pattern: pat.to_string(),
                    raw: line.to_string(),
                });
            } else {
                items.push(RevListInputItem::Spec(line.to_string()));
            }
        } else {
            paths.push(line.to_string());
        }
    }
    Ok((items, paths))
}

async fn load_sparse_filter_matchers(
    object_filter: &mut ObjectFilter,
    storage: &ClientStorage,
    walk_budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let oid_specs = object_filter.sparse_oid_specs();
    if oid_specs.is_empty() {
        return Ok(());
    }
    let mut matchers = Vec::with_capacity(oid_specs.len());
    for oid_spec in oid_specs {
        let parse_err = || {
            CliError::fatal(format!("unable to parse sparse filter data in {oid_spec}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
        };
        let (tag_limit, commit_limit, tree_limit, remaining) =
            walk_budget.spec_read_limits("rev-list --filter=sparse:oid")?;
        let (oid, decoded_bytes) = util::resolve_object_spec_bounded_with_limits_typed(
            &oid_spec,
            tag_limit,
            commit_limit,
            tree_limit,
            remaining,
        )
        .await
        .map_err(|_| parse_err())?;
        walk_budget.charge_decoded(decoded_bytes, "rev-list --filter=sparse:oid")?;
        let blob_limit = walk_budget.blob_read_limit("rev-list --filter=sparse:oid")?;
        let bytes = load_local_blob_bounded(storage, &oid, blob_limit).map_err(|_| parse_err())?;
        walk_budget.charge_decoded(bytes.len(), "rev-list --filter=sparse:oid")?;
        matchers.push(CompiledSparsePatterns::parse(&bytes));
    }
    object_filter.set_sparse_matchers(matchers);
    Ok(())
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
    for section in &args.exclude_hidden {
        items.push(RevListInputItem::ExcludeHidden {
            section: section.clone(),
            raw: format!("--exclude-hidden={section}"),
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
    for _ in 0..args.indexed_objects {
        items.push(RevListInputItem::IndexedObjects);
    }
    for spec in &args.filter {
        items.push(RevListInputItem::Filter {
            spec: spec.clone(),
            raw: format!("--filter={spec}"),
        });
    }
    for _ in 0..args.no_filter {
        items.push(RevListInputItem::NoFilter);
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
    pretty_spec: Option<rev_list_output::RevListPrettySpec>,
    walk_budget: &mut ObjectWalkBudget,
) -> CliResult<RevListOutput> {
    // Reuse the BRL-03 load-count hook so eligible walker calls can assert
    // exact fixture load counts via `LIBRA_TEST_LOG_COMMITS_LOADED_PATH`.
    reset_rev_list_debug_counters();
    let _debug_hooks = RevListDebugHookGuard;

    let want_objects = args.objects || args.objects_edge || args.objects_edge_aggressive;
    let want_edge = args.objects_edge || args.objects_edge_aggressive;

    // RL-05 / RL-06 / ADR-RL-06: use the ordered argv scan produced by `cli.rs`,
    // failing closed if the scanned positional count ever disagrees with clap's
    // parsed `args.specs`.
    let (mut argv_items, saw_dash_dash) = match &args.scanned_inputs {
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
    let mut stdin_pathspecs = Vec::new();
    if args.stdin {
        let (stdin_items, stdin_paths) = read_rev_list_stdin_inputs()?;
        if argv_items.last() == Some(&RevListInputItem::DashDash) {
            let dash = argv_items.pop();
            argv_items.extend(stdin_items);
            if let Some(d) = dash {
                argv_items.push(d);
            }
        } else {
            argv_items.extend(stdin_items);
        }
        stdin_pathspecs = stdin_paths;
    }
    // GC-RL-02 / RL-08: validate `--exclude-hidden=<section>` and load its
    // hideRefs rules fail-closed BEFORE any ref enumeration or object reads.
    let hidden_rules = validate_and_load_exclude_hidden(&argv_items).await?;
    // GC-RL-02 / RL-12: validate ordered `--filter=<spec>` / `--no-filter`
    // before any revision resolution or object walk.
    let filter_ops: Vec<Option<&str>> = argv_items
        .iter()
        .filter_map(|item| match item {
            RevListInputItem::Filter { spec, .. } => Some(Some(spec.as_str())),
            RevListInputItem::NoFilter => Some(None),
            _ => None,
        })
        .collect();
    let mut object_filter = resolve_object_filter(&filter_ops, want_objects)?;
    let (ordered_rev_items, implicit_paths) =
        classify_positional_specs(&argv_items, saw_dash_dash, walk_budget).await?;

    let mut effective_pathspecs = implicit_paths;
    effective_pathspecs.extend(args.pathspecs.iter().cloned());
    effective_pathspecs.extend(stdin_pathspecs);
    // GC-RL-02 / RL-15 / RL-16 / ADR-RL-10 / ADR-RL-11: validate unsupported
    // `--full-history` / `--ancestry-path` combinations with pathspecs before
    // any revision walk or output.
    const HINT_DROP_OR_NO_PATHSPEC: &str = "drop the option, or run without a pathspec";
    if args.full_history && !effective_pathspecs.is_empty() {
        if args.children {
            return Err(CliError::failure(
                "--children with --full-history and a pathspec is not supported by libra rev-list",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_exit_code(128)
            .with_hint(HINT_DROP_OR_NO_PATHSPEC));
        }
        if args.first_parent {
            return Err(CliError::failure(
                "--first-parent with --full-history and a pathspec is not supported by libra rev-list",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_exit_code(128)
            .with_hint(HINT_DROP_OR_NO_PATHSPEC));
        }
    }
    if !args.ancestry_path.is_empty() && !effective_pathspecs.is_empty() {
        if args.children {
            return Err(CliError::failure(
                "--children with --ancestry-path and a pathspec is not supported by libra rev-list",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_exit_code(128)
            .with_hint(HINT_DROP_OR_NO_PATHSPEC));
        }
        if args.first_parent {
            return Err(CliError::failure(
                "--first-parent with --ancestry-path and a pathspec is not supported by libra rev-list",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_exit_code(128)
            .with_hint(HINT_DROP_OR_NO_PATHSPEC));
        }
    }
    let storage = ClientStorage::try_init(path::objects())?;
    load_sparse_filter_matchers(&mut object_filter, &storage, walk_budget).await?;

    // Fast path for `--use-bitmap-index` with `--disk-usage` or `--count`:
    // satisfy directly from a verified `.bitmap` index when eligible, falling
    // back seamlessly to the standard walk otherwise.
    if let Some((bm_count, bm_disk_bytes)) = try_bitmap_index_fast_path(
        args,
        counts,
        &ordered_rev_items,
        &hidden_rules,
        &object_filter,
        want_objects,
        &effective_pathspecs,
        walk_budget,
    )
    .await?
    {
        return Ok(RevListOutput {
            input: args
                .specs
                .first()
                .cloned()
                .unwrap_or_else(|| "HEAD".to_string()),
            inputs: args.specs.clone(),
            commits: Vec::new(),
            boundary: Vec::new(),
            objects: Vec::new(),
            missing: Vec::new(),
            missing_info: Vec::new(),
            missing_print_info: false,
            omitted: Vec::new(),
            graph: false,
            pretty_spec: None,
            commit_objects: Vec::new(),
            bitmap_disk_usage_bytes: args.disk_usage.is_some().then_some(bm_disk_bytes),
            entries: None,
            total: bm_count,
            count_fields: if args.count {
                vec![bm_count]
            } else {
                Vec::new()
            },
            count_only: args.count,
            objects_edge: false,
            no_object_names: args.no_object_names,
            header: args.header,
            nul_terminated: args.nul_terminated,
            in_commit_order: args.in_commit_order,
            events: None,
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
        });
    }
    // GC-RL-02 / RL-16: resolve explicit `--ancestry-path=<commit>` anchors
    // using bounded spec resolution before walking history.
    let mut has_implicit_ancestry_path = false;
    let mut explicit_ancestry_anchors: HashSet<ObjectHash> = HashSet::new();
    for raw_anchor in &args.ancestry_path {
        if raw_anchor == ANCESTRY_PATH_IMPLICIT_SENTINEL {
            has_implicit_ancestry_path = true;
        } else {
            let anchor_oid =
                resolve_ancestry_path_anchor(raw_anchor, &storage, walk_budget).await?;
            if explicit_ancestry_anchors.insert(anchor_oid) {
                walk_budget.charge_retained(HASH_SET_ENTRY_BYTES, "rev-list --ancestry-path")?;
            }
        }
    }
    // Normalize pathspecs once (`util::to_workdir_path`) for both cherry
    // patch-id scoping (RL-13) and `--objects` walk pruning.
    let normalized_pathspecs: Vec<String> = effective_pathspecs
        .iter()
        .map(|spec| {
            util::to_workdir_path(spec)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();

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
    let mut selection = if let Some(tip) =
        date_priority_walker_tip(args, &plain_specs, effective_pathspecs.is_empty())
    {
        collect_date_priority_selection(
            &tip,
            args.first_parent,
            counts.skip,
            counts.max_count,
            walk_budget,
        )
        .await?
    } else {
        let (evaluated_inputs, display_inputs) =
            evaluate_ordered_rev_list_inputs(&ordered_rev_items, &hidden_rules, walk_budget)
                .await?;
        let mut selection = resolve_revision_selection(
            &evaluated_inputs,
            display_inputs,
            args.first_parent,
            no_walk,
            walk_budget,
        )
        .await?;
        if !unsorted {
            sort_rev_list_commits(&mut selection.commits);
            if args.topo_order || args.graph {
                let shallow = load_shallow_set()?;
                selection.commits = sort_rev_list_commits_topo(selection.commits, &shallow);
            }
        }
        selection
    };
    let mut commits = selection.commits;
    let use_ancestry_path = !args.ancestry_path.is_empty();
    let shallow_for_filters =
        if use_ancestry_path || (!effective_pathspecs.is_empty() && args.full_history) {
            Some(load_shallow_set()?)
        } else {
            None
        };
    if use_ancestry_path {
        let mut anchors = explicit_ancestry_anchors;
        if has_implicit_ancestry_path {
            let bottom_hashes = parse_oid_set(&selection.bottoms)?;
            anchors.extend(bottom_hashes);
            if anchors.is_empty() {
                return Err(CliError::fatal(
                    "--ancestry-path given but there are no bottom commits",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129));
            }
        }
        let shallow = shallow_for_filters.as_ref().ok_or_else(|| {
            CliError::fatal("internal error: shallow set not loaded for --ancestry-path")
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?;
        let (kept_commits, dropped_ids) =
            filter_commits_by_ancestry_path(commits, &anchors, shallow, walk_budget)?;
        for dropped in dropped_ids {
            let id = dropped.to_string();
            if selection.excluded.insert(id.clone()) {
                walk_budget.charge_retained(
                    string_set_entry_bytes(id.len()),
                    "rev-list --ancestry-path",
                )?;
            }
        }
        commits = kept_commits;
    }
    let children = build_rev_list_children(&commits);
    let (commits, rewritten_parents) =
        if !effective_pathspecs.is_empty() && (args.full_history || use_ancestry_path) {
            let shallow = shallow_for_filters.as_ref().ok_or_else(|| {
                CliError::fatal("internal error: shallow set not loaded for --full-history")
                    .with_stable_code(StableErrorCode::InternalInvariant)
            })?;
            let excluded_hashes = parse_oid_set(&selection.excluded)?;
            let bottom_hashes = parse_oid_set(&selection.bottoms)?;
            filter_commits_full_history(
                commits,
                &effective_pathspecs,
                &excluded_hashes,
                &bottom_hashes,
                args.parents,
                &storage,
                shallow,
                walk_budget,
            )?
        } else {
            (
                filter_commits_by_pathspecs(commits, &effective_pathspecs, &storage, walk_budget)?,
                None,
            )
        };
    let commits = attach_cherry_metadata(commits, &selection.sides);
    let commits =
        apply_cherry_filters(commits, args, &normalized_pathspecs, &storage, walk_budget)?;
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
    let boundary = if args.boundary || want_edge {
        compute_boundary_entries_with_parents_and_budget(
            &storage,
            &commits,
            args,
            rewritten_parents.as_ref(),
            walk_budget,
        )?
    } else {
        Vec::new()
    };

    // `--reverse` reverses the already-limited selection BEFORE object
    // enumeration so `--in-commit-order --objects --reverse` walks each
    // reversed commit's tree in output order (matching Git's
    // `traverse_commit_list`). Order-independent `--count` is unaffected.
    if args.reverse {
        commits.reverse();
    }

    // `--objects`: enumerate deduplicated tag, tree, and blob objects via the
    // single unified walker in `rev_list_objects.rs` (RL-09..RL-12).
    let (mut objects, mut object_types, mut omitted_objects, mut walk_events) = if want_objects {
        walk_budget.release_frame(selection.pending_frame_bytes);
        let outcome = collect_rev_list_events_with_budget(
            &storage,
            &commits,
            &ObjectWalkOptions {
                excluded_commits: &selection.excluded,
                pending_objects: &selection.pending_objects,
                uninteresting_objects: &selection.uninteresting_objects,
                provided_commits: &selection.provided_commits,
                pathspecs: &normalized_pathspecs,
                in_commit_order: args.in_commit_order,
                filter: &object_filter,
                filter_provided_objects: args.filter_provided_objects,
                filter_print_omitted: args.filter_print_omitted,
            },
            walk_budget,
        )?;
        let mut old_to_new: HashMap<usize, usize> =
            HashMap::with_capacity(outcome.kept_commit_indices.len());
        let mut kept_commits = Vec::with_capacity(outcome.kept_commit_indices.len());
        for (new_idx, old_idx) in outcome.kept_commit_indices.into_iter().enumerate() {
            old_to_new.insert(old_idx, new_idx);
            kept_commits.push(commits[old_idx].clone());
        }
        commits = kept_commits;
        let remapped_events: Vec<RevListEvent> = outcome
            .events
            .into_iter()
            .filter_map(|event| match event {
                RevListEvent::Commit(old_idx) => {
                    old_to_new.get(&old_idx).copied().map(RevListEvent::Commit)
                }
                RevListEvent::Object(obj_idx) => Some(RevListEvent::Object(obj_idx)),
            })
            .collect();
        (
            outcome.objects,
            outcome.object_types,
            outcome.omitted_objects,
            Some(remapped_events),
        )
    } else {
        walk_budget.release_frame(selection.pending_frame_bytes);
        (Vec::new(), Vec::new(), Vec::new(), None)
    };
    // `--unpacked`: suppress commits and non-commit objects that are present
    // in any packfile (while keeping unpacked objects reachable through them).
    if args.unpacked {
        let mut disk_reader = DiskInfoReader::new(&path::objects());
        let packed_set = disk_reader.packed_object_set().map_err(|error| {
            CliError::fatal(format!(
                "failed to inspect pack indexes for --unpacked: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
        })?;
        if !packed_set.is_empty() {
            let mut old_to_new_commit: Vec<Option<usize>> = vec![None; commits.len()];
            let mut unpacked_commits = Vec::with_capacity(commits.len());
            for (old_idx, selected) in commits.into_iter().enumerate() {
                if !packed_set.contains(&selected.commit.id) {
                    old_to_new_commit[old_idx] = Some(unpacked_commits.len());
                    unpacked_commits.push(selected);
                }
            }
            commits = unpacked_commits;

            let mut old_to_new_obj: Vec<Option<usize>> = vec![None; objects.len()];
            let mut unpacked_objects = Vec::with_capacity(objects.len());
            let mut unpacked_types = Vec::with_capacity(object_types.len());
            for (old_idx, (object, otype)) in objects.into_iter().zip(object_types).enumerate() {
                let is_packed = crate::internal::object_format::parse_repo_oid(&object.oid)
                    .ok()
                    .is_some_and(|oid| packed_set.contains(&oid));
                if !is_packed {
                    old_to_new_obj[old_idx] = Some(unpacked_objects.len());
                    unpacked_objects.push(object);
                    unpacked_types.push(otype);
                }
            }
            objects = unpacked_objects;
            object_types = unpacked_types;

            if let Some(events) = walk_events.as_mut() {
                let mut write_idx = 0usize;
                for read_idx in 0..events.len() {
                    match events[read_idx] {
                        RevListEvent::Commit(old_idx) => {
                            if let Some(new_idx) = old_to_new_commit.get(old_idx).copied().flatten()
                            {
                                events[write_idx] = RevListEvent::Commit(new_idx);
                                write_idx += 1;
                            }
                        }
                        RevListEvent::Object(old_idx) => {
                            if let Some(new_idx) = old_to_new_obj.get(old_idx).copied().flatten() {
                                events[write_idx] = RevListEvent::Object(new_idx);
                                write_idx += 1;
                            }
                        }
                    }
                }
                events.truncate(write_idx);
            }

            omitted_objects.retain(|oid_str| {
                crate::internal::object_format::parse_repo_oid(oid_str)
                    .ok()
                    .is_none_or(|oid| !packed_set.contains(&oid))
            });
        }
    }
    // `--missing`: probe the enumerated objects in one bounded batch. Storage
    // errors are reported (never treated as "missing"), matching
    // `exist_checked_many`'s contract. Probing existence does not read object
    // payloads and never triggers promisor lazy fetches.
    let mut missing_objects: Vec<String> = Vec::new();
    let mut missing_info: Vec<RevListMissingInfo> = Vec::new();
    if want_objects && !objects.is_empty() {
        let hashes: Vec<_> = objects
            .iter()
            .filter_map(|object| crate::internal::object_format::parse_repo_oid(&object.oid).ok())
            .collect();
        let existence = storage.exist_checked_many(&hashes).map_err(|error| {
            CliError::fatal(format!("failed to probe rev-list objects: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let any_missing = objects.iter().any(|object| {
            !crate::internal::object_format::parse_repo_oid(&object.oid)
                .ok()
                .and_then(|hash| existence.get(&hash).copied())
                .unwrap_or(true)
        });
        if any_missing {
            let mut present = Vec::with_capacity(objects.len());
            let mut old_to_new_obj: Vec<Option<usize>> = vec![None; objects.len()];
            for (old_idx, object) in objects.drain(..).enumerate() {
                let exists = crate::internal::object_format::parse_repo_oid(&object.oid)
                    .ok()
                    .and_then(|hash| existence.get(&hash).copied())
                    .unwrap_or(true);
                if exists {
                    old_to_new_obj[old_idx] = Some(present.len());
                    present.push(object);
                } else {
                    let expected_type = object_types
                        .get(old_idx)
                        .copied()
                        .flatten()
                        .map(|t| t.to_string());
                    let path = (!object.path.is_empty()).then_some(object.path);
                    missing_info.push(RevListMissingInfo {
                        oid: object.oid.clone(),
                        path,
                        object_type: expected_type,
                    });
                    missing_objects.push(object.oid);
                }
            }
            objects = present;
            if let Some(events) = walk_events.as_mut() {
                let mut write_idx = 0usize;
                for read_idx in 0..events.len() {
                    match events[read_idx] {
                        RevListEvent::Commit(idx) => {
                            events[write_idx] = RevListEvent::Commit(idx);
                            write_idx += 1;
                        }
                        RevListEvent::Object(old_idx) => {
                            if let Some(new_idx) = old_to_new_obj.get(old_idx).copied().flatten() {
                                events[write_idx] = RevListEvent::Object(new_idx);
                                write_idx += 1;
                            }
                        }
                    }
                }
                events.truncate(write_idx);
            }
        }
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
                        unattributed_promisor_missing(&storage, &missing_objects, walk_budget)
                            .await?;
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
                    missing_info.clear();
                }
                MissingAction::AllowAny => {
                    missing_objects.clear();
                    missing_info.clear();
                }
                MissingAction::Print | MissingAction::PrintInfo => {}
            }
        }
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
                        rewritten_parents
                            .as_ref()
                            .and_then(|map| map.get(&selected.commit.id))
                            .map(Vec::as_slice)
                            .unwrap_or(&selected.commit.parent_commit_ids) // SHALLOW-DISPLAY: --parents prints shown/rewritten ids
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
    let commit_objects = if args.graph || pretty_spec.is_some() {
        commits
            .iter()
            .map(|selected| selected.commit.clone())
            .collect()
    } else {
        Vec::new()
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
        missing_info,
        missing_print_info: args.missing == MissingAction::PrintInfo,
        omitted: omitted_objects,
        graph: args.graph,
        pretty_spec,
        commit_objects,
        bitmap_disk_usage_bytes: None,
        entries,
        total,
        count_fields,
        count_only: args.count,
        objects_edge: args.objects_edge || args.objects_edge_aggressive,
        no_object_names: args.no_object_names,
        header: args.header,
        nul_terminated: args.nul_terminated,
        in_commit_order: args.in_commit_order,
        events: walk_events,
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
        || args.in_commit_order
        || !args.filter.is_empty()
        || args.no_filter > 0
        || args.filter_provided_objects
        || args.indexed_objects > 0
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
        || !args.exclude_hidden.is_empty()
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
        || args.full_history
        || !args.ancestry_path.is_empty()
        || args.unpacked
        || args.filter_print_omitted
        || args.stdin
        || args.topo_order
        || args.graph
        || args.pretty.is_some()
        || args.format.is_some()
        || args.oneline
        || args.end_of_options
        || args.use_bitmap_index
        || (!args.do_walk && args.no_walk.is_some())
        || args.disk_usage.is_some()
        || !pathspecs_empty;
    if disallowed {
        return None;
    }
    // `date_order`, `first_parent`, `max_count`, and `skip` are the whitelist.
    single_positive_tip_spec(classified_revs, true)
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
    budget: &mut ObjectWalkBudget,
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
    const PROMISOR_CONTEXT: &str = "rev-list --missing=allow-promisor";
    let mut seen_commits: HashSet<ObjectHash> = HashSet::new();
    let mut seen_trees: HashSet<ObjectHash> = HashSet::new();
    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();

    while let Some(commit_id) = commit_queue.pop_front() {
        if !seen_commits.insert(commit_id) {
            continue;
        }
        budget.charge_retained(HASH_SET_ENTRY_BYTES, PROMISOR_CONTEXT)?;
        unattributed.remove(&commit_id);
        if unattributed.is_empty() {
            return Ok(Vec::new());
        }
        let commit_limit = budget.commit_read_limit(PROMISOR_CONTEXT)?;
        let loaded_commit = match load_local_commit_bounded(storage, &commit_id, commit_limit) {
            Ok(loaded) => loaded,
            Err(err) if is_missing_object_error(&err) => continue,
            Err(err) => {
                return Err(object_load_cli_error("commit", &commit_id, None, err));
            }
        };
        budget.charge_decoded(loaded_commit.raw_bytes, PROMISOR_CONTEXT)?;
        let commit = loaded_commit.commit;
        tree_queue.push_back(commit.tree_id);
        while let Some(tree_id) = tree_queue.pop_front() {
            if !seen_trees.insert(tree_id) {
                continue;
            }
            budget.charge_retained(HASH_SET_ENTRY_BYTES, PROMISOR_CONTEXT)?;
            unattributed.remove(&tree_id);
            if unattributed.is_empty() {
                return Ok(Vec::new());
            }
            let tree_limit = budget.tree_read_limit(PROMISOR_CONTEXT)?;
            let loaded_tree = match load_local_tree_bounded(storage, &tree_id, tree_limit) {
                Ok(loaded) => loaded,
                Err(err) if is_missing_object_error(&err) => continue,
                Err(err) => {
                    return Err(object_load_cli_error("tree", &tree_id, None, err));
                }
            };
            budget.charge_decoded(loaded_tree.raw_bytes, PROMISOR_CONTEXT)?;
            let frame_bytes = tree_items_memory_bytes(&loaded_tree.tree.tree_items);
            budget.charge_frame(frame_bytes, PROMISOR_CONTEXT)?;
            for item in &loaded_tree.tree.tree_items {
                budget.charge_entry(PROMISOR_CONTEXT)?;
                match item.mode {
                    TreeItemMode::Tree => {
                        unattributed.remove(&item.id);
                        if unattributed.is_empty() {
                            return Ok(Vec::new());
                        }
                        if !seen_trees.contains(&item.id) {
                            tree_queue.push_back(item.id);
                        }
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
            budget.release_frame(frame_bytes);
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
fn rev_list_entry_memory_bytes(entry: &RevListEntry) -> usize {
    let parents_bytes = entry.parents.iter().fold(0usize, |acc, s| {
        acc.saturating_add(std::mem::size_of::<String>().saturating_add(s.len()))
    });
    let children_bytes = entry.children.iter().fold(0usize, |acc, s| {
        acc.saturating_add(std::mem::size_of::<String>().saturating_add(s.len()))
    });
    std::mem::size_of::<RevListEntry>()
        .saturating_add(entry.commit.len())
        .saturating_add(parents_bytes)
        .saturating_add(children_bytes)
}

fn parse_oid_set(ids: &HashSet<String>) -> CliResult<HashSet<ObjectHash>> {
    let mut out = HashSet::with_capacity(ids.len());
    for id in ids {
        let oid = crate::internal::object_format::parse_repo_oid(id).map_err(|error| {
            CliError::fatal(format!("bad object id '{id}': {error}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
        })?;
        out.insert(oid);
    }
    Ok(out)
}

#[cfg(test)]
fn compute_boundary_entries_with_budget<S: ObjectWalkSource>(
    source: &S,
    output: &[RevListSelectedCommit],
    args: &RevListArgs,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<RevListEntry>> {
    compute_boundary_entries_with_parents_and_budget(source, output, args, None, budget)
}

fn compute_boundary_entries_with_parents_and_budget<S: ObjectWalkSource>(
    source: &S,
    output: &[RevListSelectedCommit],
    args: &RevListArgs,
    rewritten_parents: Option<&HashMap<ObjectHash, Vec<ObjectHash>>>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<RevListEntry>> {
    const BOUNDARY_CONTEXT: &str = "rev-list --boundary";
    let mut transient_frame_bytes = 0usize;

    let mut output_ids: HashSet<String> = HashSet::new();
    for selected in output {
        let id = selected.commit.id.to_string();
        if output_ids.contains(&id) {
            continue;
        }
        let charge = string_set_entry_bytes(id.len());
        if let Err(err) = budget.charge_frame(charge, BOUNDARY_CONTEXT) {
            budget.release_frame(transient_frame_bytes);
            return Err(err);
        }
        transient_frame_bytes = transient_frame_bytes.saturating_add(charge);
        output_ids.insert(id);
    }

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
            let parents = rewritten_parents
                .and_then(|map| map.get(&selected.commit.id))
                .map(Vec::as_slice)
                .unwrap_or(&selected.commit.parent_commit_ids); // SHALLOW-DISPLAY: --boundary/--children edges among shown commits
            for parent in parents {
                let pid = parent.to_string();
                if !output_ids.contains(&pid) {
                    let mut charge = std::mem::size_of::<String>().saturating_add(child_id.len());
                    if !boundary_children.contains_key(&pid) {
                        charge = charge
                            .saturating_add(string_set_entry_bytes(pid.len()))
                            .saturating_add(std::mem::size_of::<Vec<String>>());
                    }
                    if let Err(err) = budget.charge_frame(charge, BOUNDARY_CONTEXT) {
                        budget.release_frame(transient_frame_bytes);
                        return Err(err);
                    }
                    transient_frame_bytes = transient_frame_bytes.saturating_add(charge);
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
    let mut first_parent_boundary: HashSet<String> = HashSet::new();
    if args.first_parent && args.parents {
        for selected in output {
            let parents = rewritten_parents
                .and_then(|map| map.get(&selected.commit.id))
                .map(Vec::as_slice)
                .unwrap_or(&selected.commit.parent_commit_ids); // SHALLOW-DISPLAY: first-parent boundary metadata tracking
            if let Some(first_parent) = parents.first() {
                let pid = first_parent.to_string();
                if !output_ids.contains(&pid) && !first_parent_boundary.contains(&pid) {
                    let charge = string_set_entry_bytes(pid.len());
                    if let Err(err) = budget.charge_frame(charge, BOUNDARY_CONTEXT) {
                        budget.release_frame(transient_frame_bytes);
                        return Err(err);
                    }
                    transient_frame_bytes = transient_frame_bytes.saturating_add(charge);
                    first_parent_boundary.insert(pid);
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut boundary: Vec<Commit> = Vec::new();
    for selected in output {
        let parents = rewritten_parents
            .and_then(|map| map.get(&selected.commit.id))
            .map(Vec::as_slice)
            .unwrap_or(&selected.commit.parent_commit_ids); // SHALLOW-DISPLAY: --boundary lists shown/rewritten missing-side parents
        for parent in parents {
            let pid = parent.to_string();
            if output_ids.contains(&pid) || seen.contains(&pid) {
                continue;
            }
            let seen_charge = string_set_entry_bytes(pid.len());
            if let Err(err) = budget.charge_frame(seen_charge, BOUNDARY_CONTEXT) {
                budget.release_frame(transient_frame_bytes);
                return Err(err);
            }
            transient_frame_bytes = transient_frame_bytes.saturating_add(seen_charge);
            seen.insert(pid);

            let commit_limit = match budget.commit_read_limit(BOUNDARY_CONTEXT) {
                Ok(limit) => limit,
                Err(err) => {
                    budget.release_frame(transient_frame_bytes);
                    return Err(err);
                }
            };
            match source.load_commit_local(parent, commit_limit) {
                Ok(loaded_parent) => {
                    if let Err(err) =
                        budget.charge_decoded(loaded_parent.raw_bytes, BOUNDARY_CONTEXT)
                    {
                        budget.release_frame(transient_frame_bytes);
                        return Err(err);
                    }
                    let commit_charge = commit_memory_bytes(&loaded_parent.commit);
                    if let Err(err) = budget.charge_frame(commit_charge, BOUNDARY_CONTEXT) {
                        budget.release_frame(transient_frame_bytes);
                        return Err(err);
                    }
                    transient_frame_bytes = transient_frame_bytes.saturating_add(commit_charge);
                    boundary.push(loaded_parent.commit);
                }
                Err(err) if is_missing_object_error(&err) => {
                    // Shallow graft parents may legitimately be absent locally.
                }
                Err(err) => {
                    budget.release_frame(transient_frame_bytes);
                    return Err(object_load_cli_error("commit", parent, None, err));
                }
            }
        }
    }
    boundary.sort_by(|a, b| {
        b.committer
            .timestamp
            .cmp(&a.committer.timestamp)
            .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
    });
    let entries: Vec<RevListEntry> = boundary
        .into_iter()
        .map(|commit| RevListEntry {
            commit: commit.id.to_string(),
            side: None,
            cherry_equivalent: None,
            parents: if args.parents
                && (!args.first_parent || first_parent_boundary.contains(&commit.id.to_string()))
            {
                rewritten_parents
                    .and_then(|map| map.get(&commit.id))
                    .map(Vec::as_slice)
                    .unwrap_or(&commit.parent_commit_ids) // SHALLOW-DISPLAY: boundary --parents metadata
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
        .collect();
    drop(seen);
    drop(first_parent_boundary);
    drop(boundary_children);
    drop(output_ids);
    budget.release_frame(transient_frame_bytes);
    for entry in &entries {
        budget.charge_retained(rev_list_entry_memory_bytes(entry), BOUNDARY_CONTEXT)?;
    }
    Ok(entries)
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

fn oid_peels_to_commit<S: ObjectWalkSource>(
    source: &S,
    oid: ObjectHash,
    ref_name: &str,
    budget: &mut ObjectWalkBudget,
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
        let tag_limit = budget.tag_read_limit("rev-list")?;
        match source.probe_object_type_local(&current, tag_limit) {
            Ok(git_internal::internal::object::types::ObjectType::Commit) => return Ok(true),
            Ok(git_internal::internal::object::types::ObjectType::Tag) => {
                let loaded_tag = source
                    .load_tag_local(&current, tag_limit)
                    .map_err(|error| {
                        object_load_cli_error("tag", &current, Some(ref_name), error)
                    })?;
                budget.charge_decoded(loaded_tag.raw_bytes, "rev-list")?;
                current = loaded_tag.tag.object_hash;
            }
            Ok(_) => return Ok(false),
            Err(error) => {
                return Err(object_load_cli_error(
                    "object",
                    &current,
                    Some(ref_name),
                    error,
                ));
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

struct StoredRefInventory {
    remotes: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    namespace_refs: Vec<(String, ObjectHash)>,
}

async fn load_stored_refs_inventory(
    load_remotes: bool,
    load_tags: bool,
    load_namespace_refs: bool,
) -> CliResult<StoredRefInventory> {
    let mut remotes = Vec::new();
    let mut tags = Vec::new();
    let mut namespace_refs = Vec::new();
    if !load_remotes && !load_tags && !load_namespace_refs {
        return Ok(StoredRefInventory {
            remotes,
            tags,
            namespace_refs,
        });
    }

    match crate::storage::runtime::detect_current_repo_backend().map_err(|source| {
        CliError::fatal(format!("failed to detect repository backend: {source}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            if load_remotes || load_tags || load_namespace_refs {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to open git store: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                if load_remotes || load_tags {
                    let records = store.list_refs(None).await.map_err(|source| {
                        CliError::fatal(format!("failed to list stored references: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                    for rec in records {
                        match rec.key {
                            crate::storage::RefKey::RemoteBranch { remote, name }
                                if load_remotes =>
                            {
                                if let crate::storage::RefTarget::Direct(commit_str) = rec.target {
                                    let commit = crate::internal::object_format::parse_repo_oid(
                                        &commit_str,
                                    )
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
                            crate::storage::RefKey::Tag { name: stored_name } if load_tags => {
                                let target_str = match rec.target {
                                    crate::storage::RefTarget::Direct(s)
                                    | crate::storage::RefTarget::Symbolic(s) => s,
                                };
                                let oid = crate::internal::object_format::parse_repo_oid(
                                    &target_str,
                                )
                                .map_err(|source| {
                                    CliError::fatal(format!(
                                        "stored tag '{stored_name}' has invalid object id '{target_str}': {source}"
                                    ))
                                    .with_exit_code(128)
                                    .with_stable_code(StableErrorCode::RepoCorrupt)
                                })?;
                                let short = stored_name
                                    .strip_prefix("refs/tags/")
                                    .unwrap_or(&stored_name)
                                    .to_string();
                                tags.push((short, oid.to_string()));
                            }
                            _ => {}
                        }
                    }
                }
                if load_namespace_refs {
                    let generic_rows = Branch::list_generic_refs_result_with_store(store.as_ref())
                        .await
                        .map_err(map_generic_refs_error)?;
                    namespace_refs.extend(generic_rows);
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

            if load_tags {
                let rows = reference::Entity::find()
                    .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                    .all(&db)
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to list tags: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                for row in rows {
                    let stored_name = row.name.ok_or_else(|| {
                        CliError::fatal("stored tag reference is missing its name")
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    let target_str = row.commit.ok_or_else(|| {
                        CliError::fatal(format!(
                            "stored tag '{stored_name}' is missing its object id"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    let oid = crate::internal::object_format::parse_repo_oid(&target_str)
                        .map_err(|source| {
                            CliError::fatal(format!(
                                "stored tag '{stored_name}' has invalid object id '{target_str}': {source}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        })?;
                    let short = stored_name
                        .strip_prefix("refs/tags/")
                        .unwrap_or(&stored_name)
                        .to_string();
                    tags.push((short, oid.to_string()));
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
                let generic_rows = Branch::list_generic_refs_result_with_conn(&db)
                    .await
                    .map_err(map_generic_refs_error)?;
                namespace_refs.extend(generic_rows);
            }
        }
    }

    Ok(StoredRefInventory {
        remotes,
        tags,
        namespace_refs,
    })
}

fn map_generic_refs_error(source: crate::internal::branch::BranchStoreError) -> CliError {
    let stable_code = match source {
        crate::internal::branch::BranchStoreError::Corrupt { .. } => StableErrorCode::RepoCorrupt,
        _ => StableErrorCode::IoReadFailed,
    };
    CliError::fatal(format!("failed to list generic references: {source}"))
        .with_exit_code(128)
        .with_stable_code(stable_code)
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
    async fn load(needs: RefInventoryNeeds, budget: &mut ObjectWalkBudget) -> CliResult<Self> {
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

        let StoredRefInventory {
            mut remotes,
            mut tags,
            namespace_refs: db_extra_refs,
        } = load_stored_refs_inventory(needs.remotes, needs.tags, needs.all_refs).await?;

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
                && !oid_peels_to_commit(storage, oid, &full, budget)?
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
                        && !oid_peels_to_commit(storage, *oid, full, budget)?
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
                            && !oid_peels_to_commit(storage, oid, &full, budget)?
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

const VALID_HIDE_REF_SECTIONS: [&str; 3] = ["fetch", "receive", "uploadpack"];

/// Validate all `--exclude-hidden=<section>` occurrences and load their
/// `transfer.hideRefs` + `<section>.hideRefs` rules fail-closed before any
/// ref inventory load or object read (GC-RL-02 / ADR-RL-06 / RL-08).
async fn validate_and_load_exclude_hidden(
    items: &[RevListInputItem],
) -> CliResult<Vec<Vec<String>>> {
    let mut sections_to_load: Vec<&str> = Vec::new();
    let mut pending_hidden = false;

    for item in items {
        match item {
            RevListInputItem::ExcludeHidden { section, .. } => {
                if !VALID_HIDE_REF_SECTIONS.contains(&section.as_str()) {
                    return Err(CliError::fatal(format!(
                        "unsupported section for hidden refs: {section}"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(129));
                }
                if pending_hidden {
                    return Err(CliError::fatal("--exclude-hidden= passed more than once")
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(129));
                }
                sections_to_load.push(section.as_str());
                pending_hidden = true;
            }
            RevListInputItem::Branches { .. } => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--branches' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevListInputItem::Tags { .. } => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--tags' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevListInputItem::Remotes { .. } => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--remotes' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevListInputItem::All | RevListInputItem::Glob { .. } => {
                pending_hidden = false;
            }
            _ => {}
        }
    }

    let mut loaded_rules = Vec::with_capacity(sections_to_load.len());
    for section in sections_to_load {
        let section_key = format!("{section}.hideRefs");
        let entries = crate::internal::config::read_cascaded_config_values_fail_closed(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            &["transfer.hideRefs", &section_key],
        )
        .await
        .map_err(|err| {
            tracing::error!(
                scope = err.scope.as_str(),
                section,
                error = %format!("{:#}", err.source),
                "failed to read hideRefs configuration"
            );
            CliError::fatal(format!(
                "failed to read hideRefs configuration from {} config",
                err.scope.as_str()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
        })?;
        loaded_rules.push(entries.into_iter().map(|(value, _scope)| value).collect());
    }

    Ok(loaded_rules)
}

/// Evaluate ordered revision inputs (`--not`, `--exclude`, `--exclude-hidden`,
/// `--all`, `--branches`, `--tags`, `--remotes`, `--glob`, and positional
/// revision specs) into polarity-resolved [`EvaluatedRevInput`] entries (ADR-RL-06).
async fn evaluate_ordered_rev_list_inputs(
    items: &[RevListInputItem],
    hidden_rules: &[Vec<String>],
    budget: &mut ObjectWalkBudget,
) -> CliResult<(Vec<EvaluatedRevInput>, Vec<String>)> {
    let needs = RefInventoryNeeds::from_items(items);
    let inventory = if needs.any() {
        Some(RevListRefInventory::load(needs, budget).await?)
    } else {
        None
    };

    let mut negated = false;
    let mut pending_excludes: Vec<String> = Vec::new();
    let mut pending_hidden: Option<&[String]> = None;
    let mut hidden_cursor = 0usize;
    let mut evaluated: Vec<EvaluatedRevInput> = Vec::new();
    let mut display_inputs: Vec<String> = Vec::new();
    let mut saw_revision_source = false;

    let namespace_prefix = std::env::var("GIT_NAMESPACE")
        .ok()
        .and_then(|raw| git_namespace_prefix(&raw));

    for item in items {
        match item {
            RevListInputItem::Not => {
                negated = !negated;
            }
            RevListInputItem::Exclude { pattern, .. } => {
                pending_excludes.push(pattern.clone());
            }
            RevListInputItem::ExcludeHidden { .. } => {
                pending_hidden = hidden_rules.get(hidden_cursor).map(Vec::as_slice);
                hidden_cursor += 1;
            }
            RevListInputItem::All => {
                saw_revision_source = true;
                if let Some(inv) = inventory.as_ref() {
                    for (full_name, oid) in inv.all_full_refs() {
                        if !ref_is_excluded(&full_name, &pending_excludes)
                            && !pending_hidden.is_some_and(|rules| {
                                ref_is_hidden_in_namespace(
                                    &full_name,
                                    rules,
                                    namespace_prefix.as_deref(),
                                )
                            })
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
                pending_hidden = None;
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
                            && !pending_hidden.is_some_and(|rules| {
                                ref_is_hidden_in_namespace(
                                    &full_name,
                                    rules,
                                    namespace_prefix.as_deref(),
                                )
                            })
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
                pending_hidden = None;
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
            RevListInputItem::IndexedObjects => {
                saw_revision_source = true;
                display_inputs.push("--indexed-objects".to_string());
                evaluated.push(EvaluatedRevInput::IndexedObjects { negated });
            }
            RevListInputItem::Filter { .. }
            | RevListInputItem::NoFilter
            | RevListInputItem::Opt { .. }
            | RevListInputItem::DashDash => {}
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

#[cfg(test)]
mod generic_ref_parity_tests {
    use super::*;

    #[test]
    fn map_generic_refs_error_preserves_corrupt_and_query_codes() {
        let corrupt = map_generic_refs_error(crate::internal::branch::BranchStoreError::Corrupt {
            name: "refs/custom/bad".to_string(),
            detail: "invalid hex oid".to_string(),
        });
        assert_eq!(corrupt.exit_code(), 128);
        assert_eq!(corrupt.stable_code(), StableErrorCode::RepoCorrupt);
        assert!(
            corrupt
                .message()
                .contains("failed to list generic references")
        );
        assert!(corrupt.message().contains("refs/custom/bad"));

        let query = map_generic_refs_error(crate::internal::branch::BranchStoreError::Query(
            "io failure".to_string(),
        ));
        assert_eq!(query.exit_code(), 128);
        assert_eq!(query.stable_code(), StableErrorCode::IoReadFailed);
    }
}
